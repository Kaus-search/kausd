//! Elasticsearch date math, resolved to epoch milliseconds.
//!
//! `"gte": "now-3d/h"` is how a date range is nearly always written, and Kaus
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
//! Everything is UTC, which is also what Elasticsearch does unless a time zone
//! is given, so there is no daylight saving to get wrong.

use kaus_core::{KausError, Result};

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
    let expr = expr.trim();

    // `<anchor>||<math>`, or a bare anchor, or `now<math>`.
    let (anchor, math) = match expr.split_once("||") {
        Some((a, m)) => (parse_anchor(a)?, m),
        None => match expr.strip_prefix("now") {
            Some(rest) => (now_ms, rest),
            None => (parse_anchor(expr)?, ""),
        },
    };

    apply(anchor, math, bound, expr)
}

/// True when a value looks like date math rather than a plain instant.
pub fn looks_like_math(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("now") || t.contains("||")
}

/// An anchor: epoch milliseconds, or an ISO 8601 date or date-time.
fn parse_anchor(s: &str) -> Result<i64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(bad("a date expression needs an anchor"));
    }
    if let Ok(ms) = s.parse::<i64>() {
        return Ok(ms);
    }
    kaus_core::date::parse_iso_millis(s)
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
                at = shift(at, sign * n, unit, whole)?;
            }
            b'/' => {
                i += 1;
                let unit = bytes
                    .get(i)
                    .copied()
                    .ok_or_else(|| bad(format!("{whole:?} rounds to nothing")))?;
                i += 1;
                at = round(at, unit, bound, whole)?;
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

fn shift(at: i64, n: i64, unit: u8, whole: &str) -> Result<i64> {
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
            kaus_core::date::days_from_civil(y, m, 1) * MS_DAY
        }
        b'y' => {
            let (y, _, _) = civil_from_days(at.div_euclid(MS_DAY));
            kaus_core::date::days_from_civil(y, 1, 1) * MS_DAY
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

fn unit_error(unit: u8, whole: &str) -> KausError {
    KausError::Query(format!(
        "`{}` in {whole:?} is not a date unit; Elasticsearch uses y, M, w, d, h, \
         m and s",
        unit as char
    ))
}

/// Add `n` months, keeping the time of day and clamping the day of the month.
///
/// 31 January plus one month is 28 or 29 February, not 2 or 3 March. Clamping is
/// what Elasticsearch does and what anyone writing `now-1M` means.
fn add_months(at: i64, n: i64) -> i64 {
    let days = at.div_euclid(MS_DAY);
    let time_of_day = at - days * MS_DAY;
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + n;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let d = d.min(days_in_month(ny, nm));
    kaus_core::date::days_from_civil(ny, nm, d) * MS_DAY + time_of_day
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        _ => 30,
    }
}

/// The inverse of [`kaus_core::date::days_from_civil`].
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn bad(msg: impl Into<String>) -> KausError {
    KausError::Query(msg.into())
}

#[cfg(test)]
mod tests;
