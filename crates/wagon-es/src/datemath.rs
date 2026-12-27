//! Elasticsearch date math, resolved to epoch milliseconds.
//!
//! `"gte": "now-3d/h"` is how a date range is nearly always written, and Wagon
//! dates are epoch milliseconds with no calendar at all. The expressions are
//! small and their meaning is exact, so they are resolved here rather than
//! refused: `now` is the instant the request began, the arithmetic is UTC, and
//! the result is the same number Elasticsearch would have computed.
//!
//! # The rounding is not symmetric
//!
//! `/h` means "rounded to the hour", and which end of the hour depends on which
//! bound it is. `"gte": "now/h"` means from the *start* of this hour;
//! `"lte": "now/h"` means up to its *last millisecond*. Getting that backwards
//! silently moves a range by an hour, so the bound is passed in rather than
//! assumed.
//!
//! Everything is UTC unless a `time_zone` is given, which is also what
//! Elasticsearch does. Only fixed offsets are taken, so there is no daylight
//! saving to get wrong.

use wagon_core::date::{add_months, civil_from_days, FARTHEST_MS};
use wagon_core::{Result, WagonError};

/// Which end of a range a value is, because rounding differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// `gte` and `lt`: the first millisecond of the rounded unit.
    Lower,
    /// `lte` and `gt`: the last millisecond of the rounded unit.
    Upper,
}

/// Resolve a date expression to epoch milliseconds.
///
/// Takes `now`, rather than reading the clock, so that every clause of one
/// request resolves against the same instant -- which is what Elasticsearch
/// does, and what stops two bounds of the same range disagreeing about when
/// "now" was.
pub fn resolve(expr: &str, now_ms: i64, bound: Bound) -> Result<i64> {
    resolve_in(expr, now_ms, bound, 0)
}

/// The same, on a clock `offset_ms` ahead of UTC.
///
/// The offset says which clock a date without a zone of its own was written
/// for, and where a day rounded with `/d` starts. `now` is an instant and is
/// the same one everywhere.
pub fn resolve_in(expr: &str, now_ms: i64, bound: Bound, offset_ms: i64) -> Result<i64> {
    let expr = expr.trim();

    // `<anchor>||<math>`, or a bare anchor, or `now<math>`.
    let (local, math) = match expr.split_once("||") {
        Some((a, m)) => (anchor(a, Bound::Lower, offset_ms)?, m),
        None => match expr.strip_prefix("now") {
            Some(rest) => (now_ms + offset_ms, rest),
            None => (anchor(expr, bound, offset_ms)?, ""),
        },
    };

    Ok(apply(local, math, bound, expr)?.saturating_sub(offset_ms))
}

/// True when a value looks like date math rather than a plain instant.
pub fn looks_like_math(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("now") || t.contains("||")
}

/// An anchor: epoch milliseconds, or an ISO 8601 date or date-time. On the
/// clock `offset_ms` ahead of UTC.
///
/// A date that leaves something out is all of what it names, so the upper end
/// of a range takes its last millisecond: `"lte": "2024-01-31"` includes the
/// 31st, and `"gt": "2024-01-31"` starts after it.
fn anchor(s: &str, bound: Bound, offset_ms: i64) -> Result<i64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(bad("a date expression needs an anchor"));
    }
    // Four digits are a year, as Elasticsearch's default format has it. Read
    // as milliseconds they would be two seconds into 1970.
    let year = s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit());
    if let (false, Ok(ms)) = (year, s.parse::<i64>()) {
        return Ok(ms.saturating_add(offset_ms));
    }
    let at = wagon_core::date::parse_iso(s)?;
    let local = match bound {
        Bound::Lower => at.local_ms,
        Bound::Upper => at.local_end_ms(),
    };
    Ok(match at.offset_ms {
        Some(own) => local - own + offset_ms,
        None => local,
    })
}

/// Apply `+3d`, `-1M`, `/h` and so on, in order.
fn apply(mut at: i64, math: &str, bound: Bound, whole: &str) -> Result<i64> {
    let bytes = math.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' | b'-' => {
                let sign = if bytes[i] == b'-' { -1 } else { 1 };
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                // `now-d` means one day, the same as `now-1d`.
                let n: i64 = if i == start {
                    1
                } else {
                    math[start..i]
                        .parse()
                        .map_err(|_| bad(format!("cannot read the number in {whole:?}")))?
                };
                let unit = bytes
                    .get(i)
                    .copied()
                    .ok_or_else(|| bad(format!("{whole:?} ends without a unit")))?;
                i += 1;
                at = within_reach(
                    shift(within_reach(at, whole)?, sign * n, unit, whole)?,
                    whole,
                )?;
            }
            b'/' => {
                i += 1;
                let unit = bytes
                    .get(i)
                    .copied()
                    .ok_or_else(|| bad(format!("{whole:?} rounds to nothing")))?;
                i += 1;
                at = round(within_reach(at, whole)?, unit, bound, whole)?;
            }
            c if (c as char).is_whitespace() => i += 1,
            c => {
                return Err(bad(format!(
                    "cannot read `{}` in {whole:?}; date math is `+`, `-` and `/` \
                     with a unit of y, M, w, d, h, m or s",
                    c as char
                )))
            }
        }
    }
    Ok(at)
}

const MS_SECOND: i64 = 1_000;
const MS_MINUTE: i64 = 60 * MS_SECOND;
const MS_HOUR: i64 = 60 * MS_MINUTE;
const MS_DAY: i64 = 24 * MS_HOUR;

/// An instant is not moved to where the arithmetic on it would overflow.
fn within_reach(at: i64, whole: &str) -> Result<i64> {
    if at.saturating_abs() > FARTHEST_MS {
        return Err(bad(format!("{whole:?} is too far away to be a date")));
    }
    Ok(at)
}

fn shift(at: i64, n: i64, unit: u8, whole: &str) -> Result<i64> {
    // A month is at least 28 days, and a year is twelve of them.
    let least = match unit {
        b's' => MS_SECOND,
        b'm' => MS_MINUTE,
        b'h' | b'H' => MS_HOUR,
        b'd' => MS_DAY,
        b'w' => 7 * MS_DAY,
        b'M' => 28 * MS_DAY,
        _ => 12 * 28 * MS_DAY,
    };
    within_reach(n.saturating_mul(least), whole)?;
    Ok(match unit {
        b's' => at + n * MS_SECOND,
        b'm' => at + n * MS_MINUTE,
        // `h` and `H` are both hours in Elasticsearch.
        b'h' | b'H' => at + n * MS_HOUR,
        b'd' => at + n * MS_DAY,
        b'w' => at + n * 7 * MS_DAY,
        // Months and years need the calendar: a month is not a fixed number of
        // milliseconds, and pretending it is drifts by days over a year.
        b'M' => add_months(at, n),
        b'y' => add_months(at, n * 12),
        other => return Err(unit_error(other, whole)),
    })
}

fn round(at: i64, unit: u8, bound: Bound, whole: &str) -> Result<i64> {
    let floor = match unit {
        b's' => at.div_euclid(MS_SECOND) * MS_SECOND,
        b'm' => at.div_euclid(MS_MINUTE) * MS_MINUTE,
        b'h' | b'H' => at.div_euclid(MS_HOUR) * MS_HOUR,
        b'd' => at.div_euclid(MS_DAY) * MS_DAY,
        b'w' => {
            // Elasticsearch's week starts on Monday. 1 January 1970 was a
            // Thursday, so the epoch is three days into its week.
            let days = at.div_euclid(MS_DAY);
            let monday = days - (days + 3).rem_euclid(7);
            monday * MS_DAY
        }
        b'M' => {
            let (y, m, _) = civil_from_days(at.div_euclid(MS_DAY));
            wagon_core::date::days_from_civil(y, m, 1) * MS_DAY
        }
        b'y' => {
            let (y, _, _) = civil_from_days(at.div_euclid(MS_DAY));
            wagon_core::date::days_from_civil(y, 1, 1) * MS_DAY
        }
        other => return Err(unit_error(other, whole)),
    };
    Ok(match bound {
        Bound::Lower => floor,
        // The last millisecond still inside the unit: one before the next one
        // starts. Computed by stepping a whole unit on and flooring again, so
        // that a month or a year lands on the right boundary.
        Bound::Upper => next_unit(floor, unit) - 1,
    })
}

fn next_unit(floor: i64, unit: u8) -> i64 {
    match unit {
        b's' => floor + MS_SECOND,
        b'm' => floor + MS_MINUTE,
        b'h' | b'H' => floor + MS_HOUR,
        b'd' => floor + MS_DAY,
        b'w' => floor + 7 * MS_DAY,
        b'M' => add_months(floor, 1),
        b'y' => add_months(floor, 12),
        _ => floor,
    }
}

fn unit_error(unit: u8, whole: &str) -> WagonError {
    WagonError::Query(format!(
        "`{}` in {whole:?} is not a date unit; Elasticsearch uses y, M, w, d, h, \
         m and s",
        unit as char
    ))
}

fn bad(msg: impl Into<String>) -> WagonError {
    WagonError::Query(msg.into())
}

#[cfg(test)]
mod tests;
