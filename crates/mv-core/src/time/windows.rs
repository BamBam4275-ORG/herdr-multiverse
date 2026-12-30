//! Local time on Windows: `TZ` if it is set, otherwise the system's zone.
//!
//! `tz::TimeZone::local` must never be called here. tz-rs knows no system
//! zone on Windows, and answers UTC without an error.

#[cfg(windows)]
use std::sync::OnceLock;

use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

/// The zone a set `TZ` names; `None` if the value cannot be used.
///
/// The same reading as on Unix, except that no file is ever opened. Off Unix,
/// tz-rs would take the whole value for a path, from the current folder on: a
/// file named like the rule would be read in its place, and `CON` or a network
/// path would be opened. So only what tz-rs parses by itself is left.
fn zone_from_tz(value: &str) -> Option<tz::TimeZone> {
    if value.is_empty() {
        return Some(tz::TimeZone::utc());
    }
    tz::TimeZoneSettings::new(&[], |_| Err("zone files are not read on Windows".into()))
        .parse_posix_tz(value)
        .ok()
}

/// A date and a clock from Windows as the type every system gives. Windows
/// was asked for whole seconds; the fraction is that of `instant`, as it is on
/// Unix. `None` for a date `time` cannot hold.
fn to_datetime(
    instant: OffsetDateTime,
    (year, month, day): (u16, u16, u16),
    (hour, minute, second): (u16, u16, u16),
) -> Option<PrimitiveDateTime> {
    let small = |value: u16| u8::try_from(value).ok();
    let month = Month::try_from(small(month)?).ok()?;
    let date = Date::from_calendar_date(i32::from(year), month, small(day)?).ok()?;
    let clock = Time::from_hms_nano(
        small(hour)?,
        small(minute)?,
        small(second)?,
        instant.nanosecond(),
    )
    .ok()?;
    Some(PrimitiveDateTime::new(date, clock))
}

#[cfg(windows)]
fn system_local_datetime(instant: OffsetDateTime) -> Option<PrimitiveDateTime> {
    let zone = mv_win::TimeZone::current().ok()?;
    let local = zone.local_time(instant.unix_timestamp()).ok()?;
    to_datetime(
        instant,
        (local.year, local.month, local.day),
        (local.hour, local.minute, local.second),
    )
}

/// `instant`'s local date and clock, by `TZ` if it is set and by the system's
/// time zone otherwise, with the offset in effect at that exact instant.
///
/// `TZ` must be empty (UTC) or a POSIX rule such as `EST5EDT,M3.2.0,M11.1.0`.
/// Any other value gives `None`, as an unusable value does on Unix. That
/// includes names such as `Europe/Berlin` or `UTC`, because Windows has no
/// zone database that tz-rs can read. `None` also means that Windows gave no
/// answer; it is never replaced by UTC.
///
/// `TZ` is read once per process, as on Unix. The system's zone is asked for
/// on every call, so a long-running program notices when it changes.
#[cfg(windows)]
pub fn local_datetime(instant: OffsetDateTime) -> Option<PrimitiveDateTime> {
    // The outer `None` is a `TZ` that is not set, the inner one an unusable
    // value. A value that is not Unicode counts as not set, as on Unix.
    static TZ: OnceLock<Option<Option<tz::TimeZone>>> = OnceLock::new();
    match TZ.get_or_init(|| std::env::var("TZ").ok().map(|value| zone_from_tz(&value))) {
        Some(zone) => super::local_datetime_in(zone.as_ref()?, instant),
        None => system_local_datetime(instant),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn hours_in(value: &str) -> Option<(u8, u8)> {
        let zone = zone_from_tz(value)?;
        let hour = |instant| {
            crate::time::local_datetime_in(&zone, instant)
                .unwrap()
                .hour()
        };
        Some((
            hour(datetime!(2026-01-15 12:00:00 UTC)),
            hour(datetime!(2026-07-15 12:00:00 UTC)),
        ))
    }

    /// Fails if a rule is refused, or read with the wrong sign or season.
    #[test]
    fn a_posix_rule_or_an_empty_tz_is_used() {
        for (value, expected) in [
            ("", (12, 12)),
            ("UTC0", (12, 12)),
            ("EST5", (7, 7)),
            ("<+0530>-5:30", (17, 17)),
            ("EST5EDT,M3.2.0,M11.1.0", (7, 8)),
            ("AEST-10AEDT,M10.1.0,M4.1.0/3", (23, 22)),
        ] {
            assert_eq!(hours_in(value), Some(expected), "{value:?}");
        }
    }

    /// Fails if an unusable value becomes UTC or any other zone, or if a file
    /// is read: `/etc/localtime` exists where this runs on Unix.
    #[test]
    fn a_name_a_path_or_nonsense_is_refused() {
        for value in [
            "Europe/Berlin",
            "UTC",
            "EST5EDT",
            "localtime",
            "/etc/localtime",
            ":/etc/localtime",
            ":UTC0",
            "CON",
            "nonsense",
        ] {
            assert_eq!(hours_in(value), None, "{value:?}");
        }
    }

    /// Fails if the fraction of the second is lost or a field is swapped.
    #[test]
    fn a_clock_from_windows_keeps_the_fraction_of_the_instant() {
        assert_eq!(
            to_datetime(
                datetime!(2026-02-03 23:05:06.789_012_345 UTC),
                (2026, 2, 4),
                (4, 35, 6)
            ),
            Some(datetime!(2026-02-04 04:35:06.789_012_345))
        );
    }

    /// Fails if a date that cannot be is bent into another one, or panics.
    #[test]
    fn an_impossible_answer_is_none() {
        let instant = datetime!(2026-02-03 12:00:00 UTC);
        for (date, clock) in [
            ((2026, 0, 1), (0, 0, 0)),
            ((2026, 13, 1), (0, 0, 0)),
            ((2026, 2, 29), (0, 0, 0)),
            ((2026, 1, 257), (0, 0, 0)),
            ((10_000, 1, 1), (0, 0, 0)),
            ((2026, 1, 1), (24, 0, 0)),
            ((2026, 1, 1), (0, 60, 0)),
            ((2026, 1, 1), (0, 0, 60)),
        ] {
            assert_eq!(
                to_datetime(instant, date, clock),
                None,
                "{date:?} {clock:?}"
            );
        }
    }
}
