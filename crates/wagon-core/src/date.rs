//! Reading an ISO 8601 instant as epoch milliseconds.
//!
//! Wagon dates are epoch milliseconds. Clients send instants as strings, and
//! they send them on both paths: in a document being written and as the bound
//! of a range query. This module is where both read them, so that a timestamp
//! a write accepted cannot be refused by a query against the field it was
//! written to -- which is exactly the asymmetry that existed while the only
//! parser lived in the Elasticsearch compatibility layer.
//!
//! Date *math* -- `now-3d/h` -- is Elasticsearch syntax and stays there. This
//! is only the plain instant, which is what every client library sends.

use crate::error::WagonError;

type Result<T> = std::result::Result<T, WagonError>;

fn bad(msg: impl Into<String>) -> WagonError {
    WagonError::Query(msg.into())
}

/// `YYYY-MM-DD`, optionally `THH:MM[:SS[.sss]]`, optionally `Z`.
///
/// Offsets other than `Z` are refused rather than ignored: reading `+05:30` as
/// UTC would move the instant by five and a half hours and look like it worked.
pub fn parse_iso_millis(s: &str) -> Result<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', ' ']).unwrap_or((s, ""));
    let mut parts = date.split('-');
    let y: i64 = num(parts.next(), "year", s)?;
    let mo: i64 = parts
        .next()
        .map(|p| num(Some(p), "month", s))
        .transpose()?
        .unwrap_or(1);
    let d: i64 = parts
        .next()
        .map(|p| num(Some(p), "day", s))
        .transpose()?
        .unwrap_or(1);
    if parts.next().is_some() {
        return Err(bad(format!("cannot read {s:?} as a date")));
    }

    let rest = rest.trim_end_matches('Z');
    if rest.contains('+') || rest.matches('-').count() > 0 {
        return Err(bad(format!(
            "{s:?} carries a time zone offset. Wagon dates are UTC epoch \
             milliseconds; convert the value before sending it"
        )));
    }
    let mut t = rest.split(':');
    let h: i64 = t
        .next()
        .filter(|p| !p.is_empty())
        .map(|p| num(Some(p), "hour", s))
        .transpose()?
        .unwrap_or(0);
    let mi: i64 = t
        .next()
        .map(|p| num(Some(p), "minute", s))
        .transpose()?
        .unwrap_or(0);
    let (sec, milli) = match t.next() {
        Some(p) => match p.split_once('.') {
            Some((whole, frac)) => {
                let frac: String = frac.chars().take(3).collect();
                let scale = 10i64.pow(3 - frac.len() as u32);
                (
                    num(Some(whole), "second", s)?,
                    num(Some(&frac), "millisecond", s)? * scale,
                )
            }
            None => (num(Some(p), "second", s)?, 0),
        },
        None => (0, 0),
    };

    let days = days_from_civil(y, mo, d);
    Ok(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + milli)
}

fn num(part: Option<&str>, what: &str, whole: &str) -> Result<i64> {
    part.ok_or_else(|| bad(format!("{whole:?} has no {what}")))?
        .trim()
        .parse()
        .map_err(|_| bad(format!("cannot read the {what} in {whole:?}")))
}

/// Days since 1970-01-01 for a civil date, exact for every year.
///
/// Howard Hinnant's algorithm: the year is shifted so that it starts in March,
/// which makes the leap day the last day of the year and removes every special
/// case from the arithmetic.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const MS_DAY: i64 = 86_400_000;

/// Add `n` months, keeping the time of day and clamping the day of the month.
///
/// 31 January plus one month is 28 or 29 February, not 2 or 3 March. Clamping is
/// what Elasticsearch does and what anyone writing `now-1M` means.
pub fn add_months(at: i64, n: i64) -> i64 {
    let days = at.div_euclid(MS_DAY);
    let time_of_day = at - days * MS_DAY;
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + n;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let d = d.min(days_in_month(ny, nm));
    days_from_civil(ny, nm, d) * MS_DAY + time_of_day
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

/// The inverse of [`days_from_civil`].
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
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

/// A unit whose length depends on when it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalendarUnit {
    Minute,
    Hour,
    Day,
    /// Starting on Monday, as ISO 8601 and Elasticsearch have it.
    Week,
    Month,
    Quarter,
    Year,
}

impl CalendarUnit {
    /// The first millisecond of the unit an instant falls in.
    pub fn start(self, ms: i64) -> i64 {
        let days = ms.div_euclid(MS_DAY);
        let first_of = |months: i64| {
            let (y, m, _) = civil_from_days(days);
            days_from_civil(y, (m - 1) / months * months + 1, 1) * MS_DAY
        };
        match self {
            CalendarUnit::Minute => ms.div_euclid(60_000) * 60_000,
            CalendarUnit::Hour => ms.div_euclid(3_600_000) * 3_600_000,
            CalendarUnit::Day => days * MS_DAY,
            // 1 January 1970 was a Thursday, three days into its week.
            CalendarUnit::Week => (days - (days + 3).rem_euclid(7)) * MS_DAY,
            CalendarUnit::Month => first_of(1),
            CalendarUnit::Quarter => first_of(3),
            CalendarUnit::Year => first_of(12),
        }
    }

    /// The start of the unit after the one starting at `start`.
    pub fn next(self, start: i64) -> i64 {
        match self {
            CalendarUnit::Month => add_months(start, 1),
            CalendarUnit::Quarter => add_months(start, 3),
            CalendarUnit::Year => add_months(start, 12),
            _ => start + self.shortest(),
        }
    }

    /// The shortest one of these can be.
    fn shortest(self) -> i64 {
        match self {
            CalendarUnit::Minute => 60_000,
            CalendarUnit::Hour => 3_600_000,
            CalendarUnit::Day => MS_DAY,
            CalendarUnit::Week => 7 * MS_DAY,
            CalendarUnit::Month => 28 * MS_DAY,
            CalendarUnit::Quarter => 90 * MS_DAY,
            CalendarUnit::Year => 365 * MS_DAY,
        }
    }
}

/// How a histogram cuts time into buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buckets {
    /// The width of every bucket. Unused with a `calendar`.
    pub interval_ms: i64,
    pub calendar: Option<CalendarUnit>,
    /// How far ahead of UTC the boundaries are cut.
    pub offset_ms: i64,
}

impl Buckets {
    pub fn check(&self) -> Result<()> {
        match (self.calendar, self.interval_ms) {
            (None, ms) if ms <= 0 => Err(WagonError::BadRequest(format!(
                "a date_histogram's interval must be positive, and this one is {ms}ms"
            ))),
            (Some(_), ms) if ms != 0 => Err(WagonError::BadRequest(
                "a date_histogram takes `interval_ms` or `calendar`, not both".into(),
            )),
            _ if self.offset_ms.abs() > MS_DAY => Err(WagonError::BadRequest(format!(
                "a date_histogram's offset is at most a day, and this one is {}ms",
                self.offset_ms
            ))),
            _ => Ok(()),
        }
    }

    /// The start of the bucket an instant falls in.
    #[inline]
    pub fn start(&self, ms: i64) -> i64 {
        // Shifted so that a local midnight looks like a UTC one, and back.
        let local = ms.saturating_add(self.offset_ms);
        let start = match self.calendar {
            Some(unit) => unit.start(local),
            // Towards negative infinity, not towards zero: Rust's `/`
            // truncates, which would put a timestamp before 1970 in the bucket
            // above the one it belongs to.
            None => local.div_euclid(self.interval_ms) * self.interval_ms,
        };
        start - self.offset_ms
    }

    /// The start of the bucket after the one starting at `start`.
    pub fn next(&self, start: i64) -> i64 {
        match self.calendar {
            Some(unit) => unit.next(start + self.offset_ms) - self.offset_ms,
            None => start + self.interval_ms,
        }
    }

    /// No fewer buckets than there are from `first` to `last`. Exact unless
    /// the unit is a month or longer.
    pub fn at_most_between(&self, first: i64, last: i64) -> usize {
        let width = self.calendar.map_or(self.interval_ms, |u| u.shortest());
        ((last - first) / width).saturating_add(1).max(0) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> i64 {
        parse_iso_millis(s).unwrap()
    }

    #[test]
    fn calendar_units_start_and_end_where_the_calendar_says() {
        use CalendarUnit::*;
        for (unit, instant, start, next) in [
            (Month, "2024-02-29T23:59:59.999", "2024-02-01", "2024-03-01"),
            (Month, "2023-12-31T12:00:00", "2023-12-01", "2024-01-01"),
            (Quarter, "2024-06-30", "2024-04-01", "2024-07-01"),
            (Quarter, "2024-11-01", "2024-10-01", "2025-01-01"),
            (Year, "1969-12-31T23:59:59", "1969-01-01", "1970-01-01"),
            (Week, "2024-01-07T23:00:00", "2024-01-01", "2024-01-08"),
            (Week, "1969-12-31", "1969-12-29", "1970-01-05"),
            (Day, "1969-12-31T00:00:01", "1969-12-31", "1970-01-01"),
        ] {
            assert_eq!(unit.start(at(instant)), at(start), "{unit:?} {instant}");
            assert_eq!(unit.next(at(start)), at(next), "{unit:?} after {start}");
        }
    }

    #[test]
    fn every_bucket_starts_where_the_last_one_ended() {
        use CalendarUnit::*;
        for unit in [Week, Month, Quarter, Year] {
            for offset_ms in [0, 19_800_000, -12_600_000] {
                let b = Buckets {
                    interval_ms: 0,
                    calendar: Some(unit),
                    offset_ms,
                };
                let first = b.start(at("1965-05-17T03:00:00"));
                let mut start = first;
                for n in 1..400 {
                    let next = b.next(start);
                    assert_eq!(b.start(next - 1), start, "{unit:?} {offset_ms}");
                    assert_eq!(b.start(next), next, "{unit:?} {offset_ms}");
                    assert!(b.at_most_between(first, next) > n);
                    start = next;
                }
            }
        }
    }

    #[test]
    fn an_offset_moves_the_boundary_to_local_midnight() {
        let india = Buckets {
            interval_ms: 0,
            calendar: Some(CalendarUnit::Month),
            offset_ms: 19_800_000,
        };
        // 1 March in India begins at 18:30 on 29 February in UTC.
        let boundary = at("2024-02-29T18:30:00");
        assert_eq!(india.start(boundary), boundary);
        assert_eq!(india.start(boundary - 1), at("2024-01-31T18:30:00"));
    }
}
