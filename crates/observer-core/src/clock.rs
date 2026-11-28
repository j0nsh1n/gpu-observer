//! Calendar dates, local-zone day clock, and epoch millisecond helpers.
//!
//! Extracted from `home-server-dashboard` (`ecb1101`): `src/energy.rs`
//! (`Date`, `DayClock`, `ZoneClock`, `fixed_offset`, `LibcClock`) and
//! `src/snapshot.rs` (`Millis`, `now_millis`).

use std::fmt;

/// Milliseconds since 1970-01-01 UTC.
pub type Millis = u64;

pub fn now_millis() -> Millis {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as Millis)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Dates and the day clock
// ---------------------------------------------------------------------------

/// A calendar date in the server's local zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl Date {
    pub fn new(year: i32, month: u8, day: u8) -> Self {
        Date { year, month, day }
    }

    /// Days since 1970-01-01 (proleptic Gregorian).
    pub fn to_days(self) -> i64 {
        let m = i64::from(self.month);
        let y = i64::from(self.year) - i64::from(m <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let mp = if m > 2 { m - 3 } else { m + 9 };
        let doy = (153 * mp + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    pub fn from_days(days: i64) -> Self {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        Date {
            year: year as i32,
            month: month as u8,
            day: day as u8,
        }
    }

    pub fn add_days(self, n: i64) -> Self {
        Date::from_days(self.to_days() + n)
    }

    /// 0 = Monday ... 6 = Sunday. 1970-01-01 was a Thursday.
    pub fn weekday_from_monday(self) -> i64 {
        (self.to_days() + 3).rem_euclid(7)
    }

    pub fn week_start(self) -> Self {
        self.add_days(-self.weekday_from_monday())
    }

    pub fn month_start(self) -> Self {
        Date::new(self.year, self.month, 1)
    }

    /// Parses `YYYY-MM-DD`; rejects dates that do not exist.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }
        let year: i32 = text.get(0..4)?.parse().ok()?;
        let month: u8 = text.get(5..7)?.parse().ok()?;
        let day: u8 = text.get(8..10)?.parse().ok()?;
        let date = Date::new(year, month, day);
        if !(1..=12).contains(&month) || day == 0 || Date::from_days(date.to_days()) != date {
            return None;
        }
        Some(date)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// The server's local calendar, injected so tests can script a zone.
/// Times are milliseconds since the Unix epoch.
pub trait DayClock {
    /// The local date that contains this instant.
    fn local_date(&self, ms: i64) -> Date;
    /// The instant local `date` begins. If the zone skips local midnight, the
    /// first valid local time of that date.
    fn start_of_day(&self, date: Date) -> i64;
    /// The zone's offset from UTC in seconds at this instant.
    fn offset_s(&self, ms: i64) -> i32;

    /// The first local midnight strictly after `ms`.
    fn next_midnight_after(&self, ms: i64) -> i64 {
        let mut date = self.local_date(ms).add_days(1);
        loop {
            let midnight = self.start_of_day(date);
            if midnight > ms {
                return midnight;
            }
            date = date.add_days(1);
        }
    }
}

/// A zone described by its UTC offset (seconds) at each UTC instant (seconds).
pub struct ZoneClock<F: Fn(i64) -> i32> {
    offset_at: F,
}

impl<F: Fn(i64) -> i32> ZoneClock<F> {
    pub fn new(offset_at: F) -> Self {
        ZoneClock { offset_at }
    }

    fn local_seconds(&self, utc_s: i64) -> i64 {
        utc_s + i64::from((self.offset_at)(utc_s))
    }
}

/// A zone with one fixed offset (UTC is 0).
pub fn fixed_offset(offset_s: i32) -> ZoneClock<impl Fn(i64) -> i32> {
    ZoneClock::new(move |_| offset_s)
}

impl<F: Fn(i64) -> i32> DayClock for ZoneClock<F> {
    fn local_date(&self, ms: i64) -> Date {
        Date::from_days(self.local_seconds(ms.div_euclid(1000)).div_euclid(86_400))
    }

    fn start_of_day(&self, date: Date) -> i64 {
        let local_midnight = date.to_days() * 86_400;
        // The offset in force a day before and a day after bracket any
        // transition near this midnight; the earliest candidate whose local
        // time has reached midnight is the start (a skipped midnight lands on
        // the transition itself).
        let before = local_midnight - i64::from((self.offset_at)(local_midnight - 86_400));
        let after = local_midnight - i64::from((self.offset_at)(local_midnight + 86_400));
        let start = [before, after]
            .into_iter()
            .filter(|utc| self.local_seconds(*utc) >= local_midnight)
            .min()
            .unwrap_or(before);
        start * 1000
    }

    fn offset_s(&self, ms: i64) -> i32 {
        (self.offset_at)(ms.div_euclid(1000))
    }
}

/// The machine's own local zone, through the C library.
pub struct LibcClock;

impl DayClock for LibcClock {
    fn local_date(&self, ms: i64) -> Date {
        let secs = ms.div_euclid(1000) as libc::time_t;
        // SAFETY: tm is plain data; localtime_r fills it from secs.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let filled = unsafe { libc::localtime_r(&secs, &mut tm) };
        if filled.is_null() {
            return Date::from_days(ms.div_euclid(1000).div_euclid(86_400));
        }
        Date::new(tm.tm_year + 1900, (tm.tm_mon + 1) as u8, tm.tm_mday as u8)
    }

    fn start_of_day(&self, date: Date) -> i64 {
        // SAFETY: tm is plain data; mktime normalises a skipped midnight
        // forward to the first valid local time.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = date.year - 1900;
        tm.tm_mon = i32::from(date.month) - 1;
        tm.tm_mday = i32::from(date.day);
        tm.tm_isdst = -1;
        let secs = unsafe { libc::mktime(&mut tm) };
        if secs == -1 {
            return date.to_days() * 86_400_000;
        }
        secs * 1000
    }

    fn offset_s(&self, ms: i64) -> i32 {
        let secs = ms.div_euclid(1000) as libc::time_t;
        // SAFETY: tm is plain data; localtime_r fills it from secs.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let filled = unsafe { libc::localtime_r(&secs, &mut tm) };
        if filled.is_null() {
            return 0;
        }
        tm.tm_gmtoff as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-11-26 12:00:00 UTC (day 20783).
    const T0: i64 = (20_783 * 86_400 + 12 * 3600) * 1000;
    // 2026-11-27 00:00:00 UTC.
    const MIDNIGHT_27: i64 = 20_784 * 86_400 * 1000;

    fn d(y: i32, m: u8, day: u8) -> Date {
        Date::new(y, m, day)
    }

    fn utc() -> ZoneClock<impl Fn(i64) -> i32> {
        fixed_offset(0)
    }

    #[test]
    fn date_arithmetic_matches_known_days() {
        assert_eq!(d(1970, 1, 1).to_days(), 0);
        assert_eq!(d(2026, 3, 8).to_days(), 20_520);
        assert_eq!(d(2026, 11, 1).to_days(), 20_758);
        assert_eq!(Date::from_days(20_783), d(2026, 11, 26));
        // 2026-11-26 is a Thursday, 2026-11-23 the Monday before it.
        assert_eq!(d(2026, 11, 26).weekday_from_monday(), 3);
        assert_eq!(d(2026, 11, 26).week_start(), d(2026, 11, 23));
        assert_eq!(d(2024, 2, 28).add_days(1), d(2024, 2, 29));
        assert_eq!(d(2026, 2, 28).add_days(1), d(2026, 3, 1));
    }

    #[test]
    fn date_parse_rejects_impossible_dates() {
        assert_eq!(Date::parse("2026-11-26"), Some(d(2026, 11, 26)));
        for bad in [
            "2026-02-30",
            "2026-13-01",
            "2026-00-10",
            "2026-11-00",
            "26-11-26",
            "2026/11/26",
            "",
        ] {
            assert_eq!(Date::parse(bad), None, "{bad}");
        }
        assert_eq!(d(2026, 3, 8).to_string(), "2026-03-08");
    }

    #[test]
    fn utc_clock_matches_hand_values() {
        let clock = utc();
        assert_eq!(clock.local_date(T0), d(2026, 11, 26));
        assert_eq!(clock.local_date(MIDNIGHT_27 - 1), d(2026, 11, 26));
        assert_eq!(clock.local_date(MIDNIGHT_27), d(2026, 11, 27));
        assert_eq!(clock.start_of_day(d(2026, 11, 27)), MIDNIGHT_27);
        assert_eq!(clock.next_midnight_after(T0), MIDNIGHT_27);
        assert_eq!(
            clock.next_midnight_after(MIDNIGHT_27),
            MIDNIGHT_27 + 86_400_000
        );
    }

    #[test]
    fn fixed_offset_shifts_the_day() {
        // UTC+2: 23:00 UTC on the 26th is already the 27th locally.
        let clock = fixed_offset(7200);
        assert_eq!(clock.local_date(MIDNIGHT_27 - 3_600_000), d(2026, 11, 27));
        assert_eq!(clock.start_of_day(d(2026, 11, 27)), MIDNIGHT_27 - 7_200_000);
    }

    // 2026-03-08 02:00 EST = 07:00Z = 1_772_953_200; 2026-11-01 02:00 EDT = 06:00Z = 1_793_512_800.
    fn new_york() -> ZoneClock<impl Fn(i64) -> i32> {
        ZoneClock::new(|utc_s| {
            if !(1_772_953_200..1_793_512_800).contains(&utc_s) {
                -18_000
            } else {
                -14_400
            }
        })
    }

    #[test]
    fn scripted_new_york_day_lengths() {
        let clock = new_york();
        // Hand: 2026-03-08 00:00 EST = 05:00Z = 1_772_946_000; next local midnight 04:00Z on the 9th.
        assert_eq!(clock.start_of_day(d(2026, 3, 8)), 1_772_946_000_000);
        assert_eq!(clock.start_of_day(d(2026, 3, 9)), 1_773_028_800_000);
        // 2026-11-01 00:00 EDT = 04:00Z = 1_793_505_600; next midnight 05:00Z on the 2nd.
        assert_eq!(clock.start_of_day(d(2026, 11, 1)), 1_793_505_600_000);
        assert_eq!(clock.start_of_day(d(2026, 11, 2)), 1_793_595_600_000);
    }

    #[test]
    fn skipped_local_midnight_starts_at_the_transition() {
        // Local time jumps 00:00 -> 01:00 at 2026-06-10 00:00Z (day 20614 x 86400).
        let jump = 1_781_049_600;
        let clock = ZoneClock::new(move |utc_s| if utc_s >= jump { 3600 } else { 0 });
        assert_eq!(clock.start_of_day(d(2026, 6, 10)), jump * 1000);
        assert_eq!(clock.local_date(jump * 1000 - 1), d(2026, 6, 9));
        assert_eq!(clock.local_date(jump * 1000), d(2026, 6, 10));
    }

    #[test]
    fn now_millis_is_nonzero() {
        assert!(now_millis() > 0);
    }
}

/// The real-zone check: run as `TZ=America/New_York cargo test clock::real_zone`.
/// The shell sets TZ (`set_var` is unsafe in edition 2024); without it the
/// test stops at the first assert so it can never pass silently.
#[cfg(test)]
mod real_zone {
    use super::*;

    #[test]
    fn libc_clock_matches_scripted_boundaries() {
        let tz = std::env::var("TZ").unwrap_or_default();
        if tz != "America/New_York" {
            eprintln!("skipped: TZ is {tz:?}, not America/New_York");
            return;
        }
        let clock = LibcClock;
        let d = Date::new;
        // Spring forward: 05:00Z on the 8th to 04:00Z on the 9th (23 h).
        assert_eq!(clock.start_of_day(d(2026, 3, 8)), 1_772_946_000_000);
        assert_eq!(clock.start_of_day(d(2026, 3, 9)), 1_773_028_800_000);
        assert_eq!(
            clock.next_midnight_after(1_772_946_000_000),
            1_773_028_800_000
        );
        // Fall back: 04:00Z on 1 Nov to 05:00Z on 2 Nov (25 h).
        assert_eq!(clock.start_of_day(d(2026, 11, 1)), 1_793_505_600_000);
        assert_eq!(clock.start_of_day(d(2026, 11, 2)), 1_793_595_600_000);
        assert_eq!(clock.local_date(1_793_595_600_000 - 1), d(2026, 11, 1));
        assert_eq!(clock.local_date(1_793_595_600_000), d(2026, 11, 2));
        assert_eq!(clock.local_date(1_772_946_000_000 - 1), d(2026, 3, 7));
    }
}
