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

/// How far from 1970 an instant may be, either way: a quarter of a million
/// years, as in JavaScript. Far enough for anyone, and near enough that
/// arithmetic on two of them cannot overflow.
pub const FARTHEST_MS: i64 = 8_640_000_000_000_000;

/// How much of an instant was written out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Precision {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    Milli,
}

/// An ISO 8601 date or date-time, as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IsoInstant {
    /// The first millisecond it covers, on the clock it was written for.
    pub local_ms: i64,
    /// How far that clock is ahead of UTC, where the text says.
    pub offset_ms: Option<i64>,
    precision: Precision,
}

impl IsoInstant {
    /// The last millisecond of the day, hour, minute or second it names.
    ///
    /// A month or a year alone is its first day here and not all of it, which
    /// is how Elasticsearch and OpenSearch fill in a date: `"lte": "2024"`
    /// ends with 1 January.
    pub fn local_end_ms(&self) -> i64 {
        let at = self.local_ms;
        let next = match self.precision {
            Precision::Year | Precision::Month | Precision::Day => at + MS_DAY,
            Precision::Hour => at + 3_600_000,
            Precision::Minute => at + 60_000,
            Precision::Second => at + 1000,
            Precision::Milli => at + 1,
        };
        next - 1
    }
}

/// Epoch milliseconds for `YYYY-MM-DD`, optionally `THH:MM[:SS[.sss]]`, and
/// optionally `Z` or an offset such as `+05:30`. UTC where it does not say.
pub fn parse_iso_millis(s: &str) -> Result<i64> {
    let at = parse_iso(s)?;
    Ok(at.local_ms - at.offset_ms.unwrap_or(0))
}

/// Read an instant and keep what [`parse_iso_millis`] has no use for.
pub fn parse_iso(s: &str) -> Result<IsoInstant> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', ' ']).unwrap_or((s, ""));
    let mut parts = date.split('-');
    let y: i64 = num(parts.next(), "year", s)?;
    let mo = parts.next().map(|p| num(Some(p), "month", s)).transpose()?;
    let d = parts.next().map(|p| num(Some(p), "day", s)).transpose()?;
    if parts.next().is_some() {
        return Err(bad(format!("cannot read {s:?} as a date")));
    }
    let mut precision = match (mo, d) {
        (None, _) => Precision::Year,
        (_, None) => Precision::Month,
        _ => Precision::Day,
    };
    let (mo, d) = (mo.unwrap_or(1), d.unwrap_or(1));

    let (time, offset_ms) = match rest.find(['Z', '+', '-']) {
        None => (rest, None),
        Some(at) => {
            let (time, zone) = rest.split_at(at);
            let offset = parse_offset(zone)
                .ok_or_else(|| bad(format!("cannot read the time zone {zone:?} in {s:?}")))?;
            (time, Some(offset))
        }
    };
    let mut t = time.trim().split(':');
    let (mut h, mut mi, mut sec, mut milli) = (0, 0, 0, 0);
    if let Some(p) = t.next().filter(|p| !p.is_empty()) {
        h = num(Some(p), "hour", s)?;
        precision = Precision::Hour;
    }
    if let Some(p) = t.next() {
        mi = num(Some(p), "minute", s)?;
        precision = Precision::Minute;
    }
    if let Some(p) = t.next() {
        let (whole, frac) = p.split_once('.').map_or((p, None), |(w, f)| (w, Some(f)));
        sec = num(Some(whole), "second", s)?;
        precision = Precision::Second;
        if let Some(frac) = frac {
            let frac: String = frac.chars().take(3).collect();
            let scale = 10i64.pow(3 - frac.chars().count() as u32);
            milli = num(Some(&frac), "millisecond", s)? * scale;
            precision = Precision::Milli;
        }
    }
    if t.next().is_some() {
        return Err(bad(format!("cannot read {s:?} as a date")));
    }
    if y.abs() > FARTHEST_MS / (366 * MS_DAY) {
        return Err(bad(format!("the year in {s:?} is out of range")));
    }
    // Arithmetic would take 31 February and hand back 2 March. A leap second
    // is let through, as the first moment of the minute after it.
    if !(1..=12).contains(&mo)
        || !(1..=days_in_month(y, mo)).contains(&d)
        || !(0..=24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..=60).contains(&sec)
    {
        return Err(bad(format!("{s:?} is not a date that exists")));
    }

    let days = days_from_civil(y, mo, d);
    Ok(IsoInstant {
        local_ms: ((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + milli,
        offset_ms,
        precision,
    })
}

/// `Z`, `+05`, `+0530` or `-05:30`, in milliseconds ahead of UTC.
pub fn parse_offset(zone: &str) -> Option<i64> {
    let zone = zone.trim();
    if zone == "Z" {
        return Some(0);
    }
    let (sign, rest) = match zone.split_at_checked(1)? {
        ("+", rest) => (1, rest),
        ("-", rest) => (-1, rest),
        _ => return None,
    };
    let (h, m) = match rest.split_once(':') {
        Some(parts) => parts,
        None if rest.len() == 4 => rest.split_at_checked(2)?,
        None => (rest, "00"),
    };
    let two = |s: &str| {
        let digits = s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| s.parse::<i64>().ok()).flatten()
    };
    let (h, m) = (two(h)?, two(m)?);
    (h <= 18 && m < 60).then_some(sign * (h * 60 + m) * 60_000)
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

/// An instant as OpenSearch writes one, `2024-01-31T00:00:00.000Z`, on a clock
/// `offset_ms` ahead of UTC.
pub fn format_iso(ms: i64, offset_ms: i64) -> String {
    let local = ms.saturating_add(offset_ms);
    let (days, of_day) = (local.div_euclid(MS_DAY), local.rem_euclid(MS_DAY));
    let (y, m, d) = civil_from_days(days);
    let (minutes, seconds) = (of_day / 60_000, of_day % 60_000);
    let zone = match offset_ms / 60_000 {
        0 => "Z".to_string(),
        ahead => {
            let sign = if ahead < 0 { '-' } else { '+' };
            format!("{sign}{:02}:{:02}", ahead.abs() / 60, ahead.abs() % 60)
        }
    };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}{zone}",
        minutes / 60,
        minutes % 60,
        seconds / 1000,
        seconds % 1000
    )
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
            _ if self.offset_ms.unsigned_abs() > MS_DAY as u64 => {
                Err(WagonError::BadRequest(format!(
                    "a date_histogram's offset is at most a day, and this one is {}ms",
                    self.offset_ms
                )))
            }
            _ => Ok(()),
        }
    }

    /// The start of the bucket an instant falls in.
    #[inline]
    pub fn start(&self, ms: i64) -> i64 {
        // Shifted so that a local midnight looks like a UTC one, and back.
        let local = ms.saturating_add(self.offset_ms);
        let start = match self.calendar {
            // A histogram may be over any number, and the calendar does not
            // reach as far as the largest of them.
            Some(unit) => unit.start(local.clamp(-FARTHEST_MS, FARTHEST_MS)),
            // Towards negative infinity, not towards zero: Rust's `/`
            // truncates, which would put a timestamp before 1970 in the bucket
            // above the one it belongs to.
            None => local
                .div_euclid(self.interval_ms)
                .saturating_mul(self.interval_ms),
        };
        start.saturating_sub(self.offset_ms)
    }

    /// The start of the bucket after the one starting at `start`.
    pub fn next(&self, start: i64) -> i64 {
        let local = start.saturating_add(self.offset_ms);
        let next = match self.calendar {
            Some(unit) => unit.next(local.clamp(-FARTHEST_MS, FARTHEST_MS)),
            // Counted from zero and not from `start`, which is not on a
            // boundary where the boundary itself was out of range.
            None => local
                .div_euclid(self.interval_ms)
                .saturating_add(1)
                .saturating_mul(self.interval_ms),
        };
        next.saturating_sub(self.offset_ms)
    }

    /// Every bucket from the one starting at `first` to the one starting at
    /// `last`.
    pub fn between(self, first: i64, last: i64) -> impl Iterator<Item = i64> {
        std::iter::successors(Some(first), move |at| {
            // At the end of the range there is no next one, and `next` stands
            // still.
            Some(self.next(*at)).filter(|next| next > at)
        })
        .take_while(move |at| *at <= last)
    }

    /// No fewer buckets than there are from `first` to `last`. Exact unless
    /// the unit is a month or longer.
    pub fn at_most_between(&self, first: i64, last: i64) -> usize {
        let width = self.calendar.map_or(self.interval_ms, |u| u.shortest());
        (last.saturating_sub(first) / width)
            .saturating_add(1)
            .max(0) as usize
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
    fn a_histogram_over_the_largest_numbers_ends() {
        let ends = [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX];
        for interval_ms in [1 << 62, i64::MAX] {
            for offset_ms in [0, -MS_DAY, MS_DAY] {
                let b = Buckets {
                    interval_ms,
                    calendar: None,
                    offset_ms,
                };
                b.check().unwrap();
                let mut starts = ends.map(|v| b.start(v)).to_vec();
                starts.dedup();
                assert!(starts.is_sorted());
                let (first, last) = (starts[0], starts[starts.len() - 1]);
                let all: Vec<i64> = b.between(first, last).take(100).collect();
                assert!(all.len() <= 6, "{interval_ms} {offset_ms}: {all:?}");
                assert!(
                    starts.iter().all(|s| all.contains(s)),
                    "{interval_ms} {offset_ms}: {starts:?} {all:?}"
                );
            }
        }
        let one = Buckets {
            interval_ms: 1,
            calendar: None,
            offset_ms: 0,
        };
        assert_eq!(one.between(i64::MAX - 1, i64::MAX).take(9).count(), 2);
        for unit in [CalendarUnit::Minute, CalendarUnit::Week, CalendarUnit::Year] {
            let b = Buckets {
                interval_ms: 0,
                calendar: Some(unit),
                offset_ms: MS_DAY,
            };
            for v in ends {
                assert!(b.next(b.start(v)) > b.start(v), "{unit:?} {v}");
            }
            b.at_most_between(b.start(i64::MIN), b.start(i64::MAX));
        }
        let far = Buckets {
            interval_ms: 1,
            calendar: None,
            offset_ms: i64::MIN,
        };
        assert!(far.check().is_err());
    }

    #[test]
    fn an_instant_is_written_the_way_it_is_read() {
        for (text, offset_ms) in [
            ("2024-02-29T23:59:58.007Z", 0),
            ("1969-12-31T00:00:00.000Z", 0),
            ("2024-01-01T00:00:00.000+05:30", 19_800_000),
            ("2024-01-01T12:34:56.000-03:30", -12_600_000),
        ] {
            assert_eq!(format_iso(at(text), offset_ms), text);
        }
    }

    #[test]
    fn a_year_out_of_range_is_refused() {
        assert!(parse_iso_millis("9999-12-31").is_ok());
        assert!(parse_iso_millis("9999999999999-01-01").is_err());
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
