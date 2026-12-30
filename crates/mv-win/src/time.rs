//! The system's time zone, and what a UTC time is on its clock.

use std::io;
use std::mem::MaybeUninit;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::{
    FileTimeToSystemTime, GetDynamicTimeZoneInformation, SystemTimeToTzSpecificLocalTime,
    SystemTimeToTzSpecificLocalTimeEx, DYNAMIC_TIME_ZONE_INFORMATION, TIME_ZONE_ID_INVALID,
    TIME_ZONE_INFORMATION,
};

/// Seconds from 1601-01-01, where Windows starts counting, to 1970-01-01.
const SECONDS_BEFORE_1970: i64 = 11_644_473_600;
/// Windows counts in steps of 100 nanoseconds.
const TICKS_PER_SECOND: i64 = 10_000_000;

/// A date and a clock without a zone, as Windows gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: u16,
    /// 1 to 12.
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

impl LocalTime {
    fn new(time: &SYSTEMTIME) -> Self {
        Self {
            year: time.wYear,
            month: time.wMonth,
            day: time.wDay,
            hour: time.wHour,
            minute: time.wMinute,
            second: time.wSecond,
        }
    }
}

/// A time zone with its daylight rules.
pub struct TimeZone(DYNAMIC_TIME_ZONE_INFORMATION);

impl TimeZone {
    /// The zone the system is set to now. Nothing is kept between calls, so a
    /// caller that wants to notice a change asks again. `TZ` is not looked at.
    ///
    /// Microsoft: [GetDynamicTimeZoneInformation](https://learn.microsoft.com/en-us/windows/win32/api/timezoneapi/nf-timezoneapi-getdynamictimezoneinformation).
    pub fn current() -> io::Result<Self> {
        let mut info = MaybeUninit::<DYNAMIC_TIME_ZONE_INFORMATION>::zeroed();
        // SAFETY: `info` is live, writable memory of exactly the type this
        // function fills, and Windows keeps no pointer to it.
        let id = unsafe { GetDynamicTimeZoneInformation(info.as_mut_ptr()) };
        if id == TIME_ZONE_ID_INVALID {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: every byte was zeroed and then possibly written by Windows,
        // so all are initialized. Integers may hold any value. The one `bool`
        // may only hold 0 or 1, but Windows has a byte there where anything
        // but 0 is true, so it is read as a byte and stored again as a `bool`.
        let info = unsafe {
            let disabled = &raw mut (*info.as_mut_ptr()).DynamicDaylightTimeDisabled;
            let is_disabled = disabled.cast::<u8>().read() != 0;
            disabled.write(is_disabled);
            info.assume_init()
        };
        Ok(Self(info))
    }

    /// The date and the clock in this zone, `unix_seconds` after the start of
    /// 1970 in UTC, with the offset valid at that instant.
    ///
    /// The daylight rules can differ from year to year, and only the `Ex` call
    /// knows them. It looks them up by the zone's name and does not use the
    /// dates in the zone itself, not even with dynamic daylight time disabled:
    /// CI on Windows showed that, Microsoft's page does not say it. So a zone
    /// without yearly rules, or without a name, goes to the older
    /// [SystemTimeToTzSpecificLocalTime](https://learn.microsoft.com/en-us/windows/win32/api/timezoneapi/nf-timezoneapi-systemtimetotzspecificlocaltime),
    /// which uses the zone's own dates for every year, and none if there are
    /// none. That is the case when the user switched the adjustment for
    /// daylight saving time off.
    ///
    /// Fails before 1601, where Windows starts counting, in UTC or local time.
    ///
    /// Microsoft: [SystemTimeToTzSpecificLocalTimeEx](https://learn.microsoft.com/en-us/windows/win32/api/timezoneapi/nf-timezoneapi-systemtimetotzspecificlocaltimeex),
    /// [DYNAMIC_TIME_ZONE_INFORMATION](https://learn.microsoft.com/en-us/windows/win32/api/timezoneapi/ns-timezoneapi-dynamic_time_zone_information).
    pub fn local_time(&self, unix_seconds: i64) -> io::Result<LocalTime> {
        let ticks = unix_seconds
            .checked_add(SECONDS_BEFORE_1970)
            .and_then(|seconds| seconds.checked_mul(TICKS_PER_SECOND))
            .and_then(|ticks| u64::try_from(ticks).ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the time is outside the range Windows can express",
                )
            })?;
        let file_time = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut utc = SYSTEMTIME::default();
        // SAFETY: both pointers are to live values of exactly the types this
        // function reads and fills, and Windows keeps neither.
        if unsafe { FileTimeToSystemTime(&raw const file_time, &raw mut utc) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut local = SYSTEMTIME::default();
        let ok = if self.0.DynamicDaylightTimeDisabled || self.0.TimeZoneKeyName[0] == 0 {
            let zone = self.own_dates();
            // SAFETY: all three pointers are to live values of exactly the
            // types this function reads and fills, and Windows keeps none.
            unsafe {
                SystemTimeToTzSpecificLocalTime(&raw const zone, &raw const utc, &raw mut local)
            }
        } else {
            // SAFETY: as above.
            unsafe {
                SystemTimeToTzSpecificLocalTimeEx(&raw const self.0, &raw const utc, &raw mut local)
            }
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(LocalTime::new(&local))
    }

    /// The zone without its name and yearly rules.
    fn own_dates(&self) -> TIME_ZONE_INFORMATION {
        TIME_ZONE_INFORMATION {
            Bias: self.0.Bias,
            StandardName: self.0.StandardName,
            StandardDate: self.0.StandardDate,
            StandardBias: self.0.StandardBias,
            DaylightName: self.0.DaylightName,
            DaylightDate: self.0.DaylightDate,
            DaylightBias: self.0.DaylightBias,
        }
    }
}

/// The zones are built here or taken from the list Windows keeps, never from
/// the machine's setting, because CI runs in UTC. One test is the exception,
/// and says so.
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    use windows_sys::Win32::System::Time::EnumDynamicTimeZoneInformation;

    /// The `nth` Sunday of `month` at `hour`, each year; 5 is the last one.
    fn sunday(month: u16, nth: u16, hour: u16) -> SYSTEMTIME {
        SYSTEMTIME {
            wMonth: month,
            wDay: nth,
            wHour: hour,
            ..SYSTEMTIME::default()
        }
    }

    /// A zone `minutes` ahead of UTC without daylight time. Dynamic daylight
    /// time is disabled, so that Windows uses only what is written here.
    fn fixed(minutes: i32) -> TimeZone {
        TimeZone(DYNAMIC_TIME_ZONE_INFORMATION {
            Bias: -minutes,
            DynamicDaylightTimeDisabled: true,
            ..DYNAMIC_TIME_ZONE_INFORMATION::default()
        })
    }

    /// Like [`fixed`], and an hour more from `start` to `end`.
    fn with_summer(minutes: i32, start: SYSTEMTIME, end: SYSTEMTIME) -> TimeZone {
        TimeZone(DYNAMIC_TIME_ZONE_INFORMATION {
            DaylightDate: start,
            DaylightBias: -60,
            StandardDate: end,
            ..fixed(minutes).0
        })
    }

    /// The zone Windows itself keeps under `name`.
    fn registered(name: &str) -> TimeZone {
        let mut index = 0;
        loop {
            let mut info = DYNAMIC_TIME_ZONE_INFORMATION::default();
            // SAFETY: `info` is a live, writable value of exactly the type
            // this function fills. Its one `bool` is documented as TRUE or
            // FALSE. Windows keeps no pointer to it.
            let status = unsafe { EnumDynamicTimeZoneInformation(index, &raw mut info) };
            assert_eq!(status, ERROR_SUCCESS, "Windows has no zone {name}");
            let key = info.TimeZoneKeyName.iter().copied();
            if key.take_while(|unit| *unit != 0).eq(name.encode_utf16()) {
                return TimeZone(info);
            }
            index += 1;
        }
    }

    /// Seconds since 1970 of a UTC date and clock.
    fn utc(date: (i64, i64, i64), clock: (i64, i64, i64)) -> i64 {
        // Years start in March here, so that a leap day is the last day.
        let year = if date.1 <= 2 { date.0 - 1 } else { date.0 };
        let month = (date.1 + 9) % 12;
        let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + date.2
            - 719_469;
        ((days * 24 + clock.0) * 60 + clock.1) * 60 + clock.2
    }

    fn text(time: LocalTime) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            time.year, time.month, time.day, time.hour, time.minute, time.second
        )
    }

    fn local(zone: &TimeZone, date: (i64, i64, i64), clock: (i64, i64, i64)) -> String {
        text(zone.local_time(utc(date, clock)).unwrap())
    }

    /// Fails if one offset is used for the whole year, or if the change comes
    /// a second early or late, or if seconds are lost.
    #[test]
    fn summer_time_starts_and_ends_at_its_own_second() {
        let berlin = with_summer(60, sunday(3, 5, 2), sunday(10, 5, 3));
        for (date, clock, expected) in [
            ((2026, 1, 15), (12, 0, 7), "2026-01-15 13:00:07"),
            ((2026, 3, 29), (0, 59, 59), "2026-03-29 01:59:59"),
            ((2026, 3, 29), (1, 0, 0), "2026-03-29 03:00:00"),
            ((2026, 7, 15), (12, 0, 7), "2026-07-15 14:00:07"),
            ((2026, 10, 25), (0, 59, 59), "2026-10-25 02:59:59"),
            ((2026, 10, 25), (1, 0, 0), "2026-10-25 02:00:00"),
        ] {
            assert_eq!(local(&berlin, date, clock), expected);
        }
    }

    /// Fails if summer time is taken to lie inside one calendar year. South of
    /// the equator it runs over New Year.
    #[test]
    fn southern_summer_time_runs_over_new_year() {
        let sydney = with_summer(600, sunday(10, 1, 2), sunday(4, 1, 3));
        for (date, clock, expected) in [
            ((2025, 12, 31), (12, 59, 59), "2025-12-31 23:59:59"),
            ((2025, 12, 31), (13, 0, 0), "2026-01-01 00:00:00"),
            ((2026, 4, 4), (15, 59, 59), "2026-04-05 02:59:59"),
            ((2026, 4, 4), (16, 0, 0), "2026-04-05 02:00:00"),
            ((2026, 7, 15), (12, 0, 0), "2026-07-15 22:00:00"),
            ((2026, 10, 3), (15, 59, 59), "2026-10-04 01:59:59"),
            ((2026, 10, 3), (16, 0, 0), "2026-10-04 03:00:00"),
        ] {
            assert_eq!(local(&sydney, date, clock), expected);
        }
    }

    /// Fails if an offset is rounded to hours, has the wrong sign, or moves in
    /// a zone without daylight time.
    #[test]
    fn a_half_hour_zone_and_zones_without_summer_time() {
        for (date, india, japan, arizona) in [
            (
                (2026, 1, 15),
                "2026-01-16 01:45:09",
                "2026-01-16 05:15:09",
                "2026-01-15 13:15:09",
            ),
            (
                (2026, 7, 15),
                "2026-07-16 01:45:09",
                "2026-07-16 05:15:09",
                "2026-07-15 13:15:09",
            ),
        ] {
            let clock = (20, 15, 9);
            assert_eq!(local(&fixed(330), date, clock), india);
            assert_eq!(local(&fixed(540), date, clock), japan);
            assert_eq!(local(&fixed(-420), date, clock), arizona);
        }
    }

    /// Fails if the rules of one year are used for another. The United States
    /// moved the start of summer time from April to March in 2007, so
    /// 20 March is winter in 2006 and summer in 2007.
    #[test]
    fn the_rules_are_those_of_the_year_asked_about() {
        let mut eastern = registered("Eastern Standard Time");
        eastern.0.DynamicDaylightTimeDisabled = false;
        let noon = (12, 0, 0);
        assert_eq!(local(&eastern, (2006, 3, 20), noon), "2006-03-20 07:00:00");
        assert_eq!(local(&eastern, (2007, 3, 20), noon), "2007-03-20 08:00:00");
        // With the yearly rules disabled the zone's own dates hold for every
        // year: the wrong answer above, and the right one here.
        eastern.0.DynamicDaylightTimeDisabled = true;
        assert_eq!(local(&eastern, (2006, 3, 20), noon), "2006-03-20 08:00:00");
    }

    /// Fails if Windows looks up the zone's rules by name although "adjust for
    /// daylight saving time" is off. Off means: disabled, and no dates.
    #[test]
    fn with_adjustment_off_there_is_no_summer_time() {
        let mut eastern = registered("Eastern Standard Time");
        eastern.0.DynamicDaylightTimeDisabled = true;
        eastern.0.StandardDate = SYSTEMTIME::default();
        eastern.0.DaylightDate = SYSTEMTIME::default();
        let noon = (12, 0, 0);
        assert_eq!(local(&eastern, (2026, 1, 15), noon), "2026-01-15 07:00:00");
        assert_eq!(local(&eastern, (2026, 7, 15), noon), "2026-07-15 07:00:00");
    }

    /// Fails if a time Windows cannot express gives a made-up date instead of
    /// an error. That the local side of 1601 is an error too is not on
    /// Microsoft's page; this test is what shows it.
    #[test]
    fn the_limits_of_the_range_are_exact_or_an_error() {
        let start = (1601, 1, 1);
        assert_eq!(local(&fixed(0), start, (0, 0, 0)), "1601-01-01 00:00:00");
        assert_eq!(local(&fixed(-300), start, (5, 0, 0)), "1601-01-01 00:00:00");
        let too_early = utc(start, (0, 0, 0)) - 1;
        let error = fixed(0).local_time(too_early).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(fixed(-300).local_time(utc(start, (4, 59, 59))).is_err());
        assert_eq!(
            local(&fixed(60), (9999, 12, 31), (23, 59, 59)),
            "10000-01-01 00:59:59"
        );
        for seconds in [i64::MIN, i64::MAX] {
            assert!(fixed(0).local_time(seconds).is_err());
        }
    }

    /// Compares the machine's own zone with the clock Windows shows. On a
    /// machine in UTC, as in CI, this passes even if the zone is ignored; it
    /// proves something only on a machine in another zone.
    #[test]
    fn the_current_zone_gives_the_clock_windows_shows() {
        let now = || {
            let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            i64::try_from(elapsed.as_secs()).unwrap()
        };
        let before = now();
        let mut shown = SYSTEMTIME::default();
        // SAFETY: `shown` is a live, writable value of exactly the type this
        // function fills, and Windows keeps no pointer to it.
        unsafe { GetLocalTime(&raw mut shown) };
        let after = now();
        let zone = TimeZone::current().unwrap();
        // GetLocalTime moves in ticks, so it can be a moment behind.
        let possible: Vec<_> = (before - 1..=after)
            .map(|seconds| zone.local_time(seconds).unwrap())
            .collect();
        let shown = LocalTime::new(&shown);
        assert!(possible.contains(&shown), "{shown:?} not in {possible:?}");
    }
}
