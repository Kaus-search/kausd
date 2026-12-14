//! Reading an ISO 8601 instant as epoch milliseconds.
//!
//! Kaus dates are epoch milliseconds. Clients send instants as strings, and
//! they send them on both paths: in a document being written and as the bound
//! of a range query. This module is where both read them, so that a timestamp
//! a write accepted cannot be refused by a query against the field it was
//! written to -- which is exactly the asymmetry that existed while the only
//! parser lived in the Elasticsearch compatibility layer.
//!
//! Date *math* -- `now-3d/h` -- is Elasticsearch syntax and stays there. This
//! is only the plain instant, which is what every client library sends.

use crate::error::KausError;

type Result<T> = std::result::Result<T, KausError>;

fn bad(msg: impl Into<String>) -> KausError {
    KausError::Query(msg.into())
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
            "{s:?} carries a time zone offset. Kaus dates are UTC epoch \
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
