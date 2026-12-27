use super::{resolve, Bound};

/// 2026-06-16T12:34:56.789Z, a Tuesday.
const NOW: i64 = 1_781_613_296_789;

fn lo(expr: &str) -> i64 {
    resolve(expr, NOW, Bound::Lower).unwrap_or_else(|e| panic!("{expr:?}: {e}"))
}

fn hi(expr: &str) -> i64 {
    resolve(expr, NOW, Bound::Upper).unwrap_or_else(|e| panic!("{expr:?}: {e}"))
}

fn refused(expr: &str) -> String {
    match resolve(expr, NOW, Bound::Lower) {
        Ok(v) => panic!("{expr:?} should have been refused, gave {v}"),
        Err(e) => e.to_string(),
    }
}

const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

#[test]
fn now_is_the_instant_given() {
    assert_eq!(lo("now"), NOW);
}

#[test]
fn simple_arithmetic() {
    assert_eq!(lo("now-3d"), NOW - 3 * DAY);
    assert_eq!(lo("now+1h"), NOW + HOUR);
    assert_eq!(lo("now-30m"), NOW - 30 * MINUTE);
    assert_eq!(lo("now+45s"), NOW + 45 * SECOND);
    assert_eq!(lo("now-2w"), NOW - 14 * DAY);
    // `H` is hours too.
    assert_eq!(lo("now-6H"), NOW - 6 * HOUR);
}

#[test]
fn a_missing_number_means_one() {
    assert_eq!(lo("now-d"), NOW - DAY);
}

#[test]
fn arithmetic_chains() {
    assert_eq!(lo("now-1d-2h"), NOW - DAY - 2 * HOUR);
    assert_eq!(lo("now+1d-1d"), NOW);
}

/// The whole reason the bound is passed in.
#[test]
fn rounding_depends_on_which_end_of_the_range_it_is() {
    // `gte: now/h` is from the start of this hour.
    let start = lo("now/h");
    // `lte: now/h` is up to its last millisecond.
    let end = hi("now/h");
    assert_eq!(end - start, HOUR - 1);
    assert_eq!(start % HOUR, 0);
    assert!(start <= NOW && NOW <= end);
}

#[test]
fn rounding_to_each_unit() {
    for (unit, size) in [("s", SECOND), ("m", MINUTE), ("h", HOUR), ("d", DAY)] {
        let start = lo(&format!("now/{unit}"));
        let end = hi(&format!("now/{unit}"));
        assert_eq!(end - start, size - 1, "unit {unit}");
        assert_eq!(start % size, 0, "unit {unit}");
    }
}

#[test]
fn rounding_to_a_week_lands_on_monday() {
    let start = lo("now/w");
    // 1970-01-01 was a Thursday, so a Monday is three days after a multiple of
    // seven from the epoch.
    assert_eq!((start / DAY + 3) % 7, 0);
    assert_eq!(hi("now/w") - start, 7 * DAY - 1);
}

#[test]
fn rounding_to_a_month_and_a_year() {
    // June 2026 has 30 days.
    assert_eq!(hi("now/M") - lo("now/M"), 30 * DAY - 1);
    // 2026 is not a leap year.
    assert_eq!(hi("now/y") - lo("now/y"), 365 * DAY - 1);
}

#[test]
fn arithmetic_then_rounding() {
    assert_eq!(lo("now-3d/h"), (NOW - 3 * DAY) / HOUR * HOUR);
    assert_eq!(lo("now-1d/d"), (NOW - DAY) / DAY * DAY);
}

#[test]
fn an_anchor_date_with_math() {
    // 1970-01-02T00:00:00Z plus one day.
    assert_eq!(lo("1970-01-02||+1d"), 2 * DAY);
    assert_eq!(lo("1970-01-01||"), 0);
}

#[test]
fn iso_anchors_in_their_usual_spellings() {
    assert_eq!(lo("1970-01-01T00:00:00Z"), 0);
    assert_eq!(lo("1970-01-01T00:00:01Z"), SECOND);
    assert_eq!(lo("1970-01-01T00:00:00.123Z"), 123);
    assert_eq!(lo("1970-01-02"), DAY);
    // Epoch milliseconds pass straight through.
    assert_eq!(lo("86400000"), DAY);
}

#[test]
fn a_time_zone_offset_is_honoured() {
    // Reading `+05:30` as UTC would move the instant and look like it worked.
    let noon = lo("2026-01-01T12:00:00Z");
    for same in [
        "2026-01-01T17:30:00+05:30",
        "2026-01-01T17:30:00+0530",
        "2026-01-01T04:00:00.000-08",
        "2026-01-01T12:00:00+00:00",
    ] {
        assert_eq!(lo(same), noon, "{same}");
    }
    for bad in ["2026-01-01T12:00:00+5", "2026-01-01T12:00:00+25:00"] {
        assert!(refused(bad).contains("time zone"), "{bad}");
    }
}

#[test]
fn a_date_that_does_not_exist_is_refused() {
    for bad in [
        "2026-02-30",
        "2026-13-01",
        "2026-00-01",
        "2026-01-01T25:00",
        "2026-01-01T00:61",
        "2026-01-01T00:00:00:00",
    ] {
        refused(bad);
    }
    assert_eq!(lo("2024-02-29"), lo("2024-02-28") + DAY);
}

/// A month is not a fixed number of milliseconds, and the day is clamped.
#[test]
fn months_use_the_calendar() {
    // 2026-03-31 minus one month is 28 February, not 3 March.
    let march31 = lo("2026-03-31||");
    let feb = resolve("2026-03-31||-1M", NOW, Bound::Lower).unwrap();
    assert_eq!(feb, lo("2026-02-28||"));
    assert!(march31 > feb);

    // And a leap year gives the 29th.
    assert_eq!(
        resolve("2024-03-31||-1M", NOW, Bound::Lower).unwrap(),
        lo("2024-02-29||")
    );
}

#[test]
fn years_cross_leap_days_correctly() {
    // 2024-02-29 plus one year clamps to 28 February 2025.
    assert_eq!(
        resolve("2024-02-29||+1y", NOW, Bound::Lower).unwrap(),
        lo("2025-02-28||")
    );
}

#[test]
fn a_bad_unit_is_refused_by_name() {
    let msg = refused("now-3q");
    assert!(msg.contains('q'), "{msg}");
    assert!(msg.contains("y, M, w, d, h"), "{msg}");
}

#[test]
fn nonsense_is_refused() {
    assert!(!refused("now-3").is_empty());
    assert!(!refused("now/").is_empty());
    assert!(!refused("not-a-date").is_empty());
}

#[test]
fn round_trips_through_the_calendar() {
    // Every day for twelve years, to catch an off-by-one in the leap rules.
    let mut day = wagon_core::date::days_from_civil(2020, 1, 1);
    let end = wagon_core::date::days_from_civil(2032, 1, 1);
    while day < end {
        let (y, m, d) = super::civil_from_days(day);
        assert_eq!(
            wagon_core::date::days_from_civil(y, m, d),
            day,
            "{y}-{m}-{d}"
        );
        day += 1;
    }
}
