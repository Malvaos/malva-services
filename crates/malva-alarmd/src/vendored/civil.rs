//! Civil (proleptic Gregorian) date and time maths on plain integers. Standard library only.
//!
//! Times in Malva apps are "floating local time": a count of seconds since 1970-01-01 00:00:00 *in the
//! user's own wall clock*, with no zone attached (the iCalendar "floating" form). That keeps the maths
//! free of daylight-saving surprises; the zone only matters when asking the system what "now" is.

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SECS_PER_DAY: i64 = 86_400;

pub const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
pub const MONTH_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
/// Weekday 0 is Monday.
pub const WEEKDAY_NAMES: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];
pub const WEEKDAY_SHORT: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

pub fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((y + i64::from(m <= 2)) as i32, m, d)
}

/// 0 = Monday ... 6 = Sunday, for a day count since 1970-01-01 (a Thursday).
pub fn weekday_of_days(days: i64) -> u32 {
    (days + 3).rem_euclid(7) as u32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub y: i32,
    pub m: u32,
    pub d: u32,
}

impl Date {
    pub fn new(y: i32, m: u32, d: u32) -> Date {
        Date { y, m, d }
    }

    pub fn is_valid(y: i32, m: u32, d: u32) -> bool {
        (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m)
    }

    pub fn from_days(days: i64) -> Date {
        let (y, m, d) = civil_from_days(days);
        Date { y, m, d }
    }

    pub fn days(self) -> i64 {
        days_from_civil(self.y, self.m, self.d)
    }

    pub fn add_days(self, n: i64) -> Date {
        Date::from_days(self.days() + n)
    }

    /// Adds calendar months, clamping the day (31 Jan + 1 month = 28/29 Feb).
    pub fn add_months(self, n: i32) -> Date {
        let total = self.y * 12 + (self.m as i32 - 1) + n;
        let y = total.div_euclid(12);
        let m = total.rem_euclid(12) as u32 + 1;
        Date {
            y,
            m,
            d: self.d.min(days_in_month(y, m)),
        }
    }

    pub fn first_of_month(self) -> Date {
        Date { d: 1, ..self }
    }

    /// 0 = Monday.
    pub fn weekday(self) -> u32 {
        weekday_of_days(self.days())
    }

    pub fn day_of_year(self) -> u32 {
        (self.days() - Date::new(self.y, 1, 1).days()) as u32 + 1
    }

    /// The Monday-based week's first day, or the `first_dow`-based one (0 = Monday, 6 = Sunday).
    pub fn week_start(self, first_dow: u32) -> Date {
        let back = (self.weekday() + 7 - first_dow % 7) % 7;
        self.add_days(-i64::from(back))
    }

    /// ISO 8601 (year, week).
    pub fn iso_week(self) -> (i32, u32) {
        let wd = i64::from(self.weekday());
        let thursday = self.add_days(3 - wd);
        let year = thursday.y;
        let week = (thursday.day_of_year() - 1) / 7 + 1;
        (year, week)
    }

    /// "2026-12-01"
    pub fn iso(self) -> String {
        format!("{:04}-{:02}-{:02}", self.y, self.m, self.d)
    }

    /// "20261201"
    pub fn compact(self) -> String {
        format!("{:04}{:02}{:02}", self.y, self.m, self.d)
    }

    pub fn parse_compact(s: &str) -> Option<Date> {
        let b = s.as_bytes();
        if b.len() != 8 || !b.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let y: i32 = s[0..4].parse().ok()?;
        let m: u32 = s[4..6].parse().ok()?;
        let d: u32 = s[6..8].parse().ok()?;
        Date::is_valid(y, m, d).then_some(Date { y, m, d })
    }

    pub fn parse_iso(s: &str) -> Option<Date> {
        let mut it = s.trim().split('-');
        let y: i32 = it.next()?.parse().ok()?;
        let m: u32 = it.next()?.parse().ok()?;
        let d: u32 = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        Date::is_valid(y, m, d).then_some(Date { y, m, d })
    }
}

/// The 6 x 7 days a month view shows, starting on `first_dow` (0 = Monday).
pub fn month_grid(y: i32, m: u32, first_dow: u32) -> [Date; 42] {
    let start = Date::new(y, m, 1).week_start(first_dow);
    let mut out = [start; 42];
    for (i, cell) in out.iter_mut().enumerate() {
        *cell = start.add_days(i as i64);
    }
    out
}

/// Seconds since 1970-01-01 00:00:00 floating local time.
pub fn to_secs(date: Date, h: u32, mi: u32, s: u32) -> i64 {
    date.days() * SECS_PER_DAY + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s)
}

pub fn date_of_secs(secs: i64) -> Date {
    Date::from_days(secs.div_euclid(SECS_PER_DAY))
}

/// (hour, minute, second) of a floating time.
pub fn hms_of_secs(secs: i64) -> (u32, u32, u32) {
    let r = secs.rem_euclid(SECS_PER_DAY) as u32;
    (r / 3600, r % 3600 / 60, r % 60)
}

pub fn minute_of_day(secs: i64) -> u32 {
    secs.rem_euclid(SECS_PER_DAY) as u32 / 60
}

/// "09:05" or "9:05 AM".
pub fn format_time(h: u32, m: u32, twelve: bool) -> String {
    if twelve {
        let hh = if h % 12 == 0 { 12 } else { h % 12 };
        format!("{}:{:02} {}", hh, m, if h < 12 { "AM" } else { "PM" })
    } else {
        format!("{:02}:{:02}", h, m)
    }
}

/// "9 AM", "9:30 AM" or "09:30" for a time-grid label.
pub fn format_time_short(h: u32, m: u32, twelve: bool) -> String {
    if twelve {
        let hh = if h % 12 == 0 { 12 } else { h % 12 };
        if m == 0 {
            format!("{} {}", hh, if h < 12 { "AM" } else { "PM" })
        } else {
            format!("{}:{:02} {}", hh, m, if h < 12 { "AM" } else { "PM" })
        }
    } else {
        format!("{:02}:{:02}", h, m)
    }
}

/// Parses `date +%z` output such as "+0530", "-0800" or "+05:30" to seconds east of UTC.
pub fn parse_utc_offset(s: &str) -> Option<i32> {
    let s = s.trim();
    let sign = match s.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits: String = s[1..].chars().filter(|c| *c != ':').collect();
    if digits.len() != 4 && digits.len() != 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h: i32 = digits[0..2].parse().ok()?;
    let m: i32 = if digits.len() == 4 {
        digits[2..4].parse().ok()?
    } else {
        0
    };
    if h > 14 || m > 59 {
        return None;
    }
    Some(sign * (h * 3600 + m * 60))
}

/// The user's current offset from UTC in seconds, from the system (`date +%z`); 0 when it cannot be read.
pub fn local_offset_secs() -> i32 {
    Command::new("date")
        .arg("+%z")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| parse_utc_offset(&s))
        .unwrap_or(0)
}

/// Seconds since the Unix epoch (UTC).
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Floating local "now": the wall-clock time as seconds since 1970-01-01 00:00:00.
pub fn local_now() -> i64 {
    unix_now() + i64::from(local_offset_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_is_a_thursday() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(weekday_of_days(0), 3);
        assert_eq!(Date::new(1970, 1, 1).weekday(), 3);
    }

    #[test]
    fn known_weekdays() {
        assert_eq!(Date::new(2026, 12, 1).weekday(), 1); // Tuesday
        assert_eq!(Date::new(2000, 1, 1).weekday(), 5); // Saturday
        assert_eq!(Date::new(2024, 2, 29).weekday(), 3); // Thursday
        assert_eq!(Date::new(1969, 12, 31).weekday(), 2); // Wednesday, before the epoch
    }

    #[test]
    fn round_trip_over_four_centuries() {
        let mut z = days_from_civil(1800, 1, 1);
        let end = days_from_civil(2200, 12, 31);
        while z <= end {
            let (y, m, d) = civil_from_days(z);
            assert!(Date::is_valid(y, m, d), "{y}-{m}-{d}");
            assert_eq!(days_from_civil(y, m, d), z);
            z += 1;
        }
    }

    #[test]
    fn leap_years() {
        assert!(
            is_leap(2000) && is_leap(2024) && !is_leap(1900) && !is_leap(2026) && is_leap(2400)
        );
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(2026, 12), 31);
        assert_eq!(days_in_month(2026, 4), 30);
    }

    #[test]
    fn add_months_clamps() {
        assert_eq!(Date::new(2026, 1, 31).add_months(1), Date::new(2026, 2, 28));
        assert_eq!(Date::new(2024, 1, 31).add_months(1), Date::new(2024, 2, 29));
        assert_eq!(
            Date::new(2026, 12, 15).add_months(1),
            Date::new(2027, 1, 15)
        );
        assert_eq!(
            Date::new(2026, 1, 15).add_months(-1),
            Date::new(2025, 12, 15)
        );
        assert_eq!(
            Date::new(2026, 3, 31).add_months(-13),
            Date::new(2025, 2, 28)
        );
        assert_eq!(Date::new(2026, 5, 5).add_months(0), Date::new(2026, 5, 5));
    }

    #[test]
    fn add_days_crosses_boundaries() {
        assert_eq!(Date::new(2026, 12, 31).add_days(1), Date::new(2027, 1, 1));
        assert_eq!(Date::new(2024, 2, 28).add_days(1), Date::new(2024, 2, 29));
        assert_eq!(Date::new(2026, 3, 1).add_days(-1), Date::new(2026, 2, 28));
        assert_eq!(Date::new(2026, 1, 1).add_days(-365), Date::new(2025, 1, 1));
    }

    #[test]
    fn iso_weeks() {
        assert_eq!(Date::new(2021, 1, 3).iso_week(), (2020, 53));
        assert_eq!(Date::new(2024, 12, 30).iso_week(), (2025, 1));
        assert_eq!(Date::new(2026, 1, 1).iso_week(), (2026, 1));
        assert_eq!(Date::new(2026, 12, 31).iso_week(), (2026, 53));
        assert_eq!(Date::new(2026, 12, 1).iso_week(), (2026, 49));
        assert_eq!(Date::new(2016, 1, 1).iso_week(), (2015, 53));
    }

    #[test]
    fn week_start_depends_on_the_first_day() {
        let tue = Date::new(2026, 12, 1);
        assert_eq!(tue.week_start(0), Date::new(2026, 11, 30)); // Monday
        assert_eq!(tue.week_start(6), Date::new(2026, 11, 29)); // Sunday
        assert_eq!(tue.week_start(1), tue); // Tuesday
        assert_eq!(
            Date::new(2026, 11, 30).week_start(6),
            Date::new(2026, 11, 29)
        );
    }

    #[test]
    fn month_grid_covers_the_month() {
        let g = month_grid(2026, 12, 0);
        assert_eq!(g[0], Date::new(2026, 11, 30));
        assert_eq!(g[41], Date::new(2027, 1, 10));
        assert!(g.contains(&Date::new(2026, 12, 31)));
        let g = month_grid(2026, 2, 6);
        assert_eq!(g[0], Date::new(2026, 2, 1)); // 1 Feb 2026 is a Sunday
        assert_eq!(g[0].weekday(), 6);
    }

    #[test]
    fn day_of_year() {
        assert_eq!(Date::new(2026, 1, 1).day_of_year(), 1);
        assert_eq!(Date::new(2026, 12, 31).day_of_year(), 365);
        assert_eq!(Date::new(2024, 12, 31).day_of_year(), 366);
    }

    #[test]
    fn parse_and_format_dates() {
        assert_eq!(
            Date::parse_compact("20261201"),
            Some(Date::new(2026, 12, 1))
        );
        assert_eq!(Date::parse_compact("20260230"), None);
        assert_eq!(Date::parse_compact("2026120"), None);
        assert_eq!(Date::parse_compact("2026120a"), None);
        assert_eq!(Date::parse_iso("2026-12-01"), Some(Date::new(2026, 12, 1)));
        assert_eq!(Date::parse_iso("2026-13-01"), None);
        assert_eq!(Date::parse_iso("2026-12-01-5"), None);
        assert_eq!(Date::parse_iso("x"), None);
        assert_eq!(Date::new(2026, 3, 4).iso(), "2026-03-04");
        assert_eq!(Date::new(2026, 3, 4).compact(), "20260304");
    }

    #[test]
    fn seconds_round_trip() {
        let t = to_secs(Date::new(2026, 12, 1), 6, 14, 5);
        assert_eq!(date_of_secs(t), Date::new(2026, 12, 1));
        assert_eq!(hms_of_secs(t), (6, 14, 5));
        assert_eq!(minute_of_day(t), 6 * 60 + 14);
        let before = to_secs(Date::new(1969, 12, 31), 23, 59, 59);
        assert_eq!(before, -1);
        assert_eq!(date_of_secs(before), Date::new(1969, 12, 31));
        assert_eq!(hms_of_secs(before), (23, 59, 59));
    }

    #[test]
    fn time_formatting() {
        assert_eq!(format_time(0, 5, false), "00:05");
        assert_eq!(format_time(0, 5, true), "12:05 AM");
        assert_eq!(format_time(12, 0, true), "12:00 PM");
        assert_eq!(format_time(13, 30, true), "1:30 PM");
        assert_eq!(format_time_short(9, 0, true), "9 AM");
        assert_eq!(format_time_short(15, 30, true), "3:30 PM");
        assert_eq!(format_time_short(15, 30, false), "15:30");
    }

    #[test]
    fn utc_offsets() {
        assert_eq!(parse_utc_offset("+0530\n"), Some(19_800));
        assert_eq!(parse_utc_offset("-0800"), Some(-28_800));
        assert_eq!(parse_utc_offset("+05:30"), Some(19_800));
        assert_eq!(parse_utc_offset("+00"), Some(0));
        assert_eq!(parse_utc_offset("0530"), None);
        assert_eq!(parse_utc_offset("+9999"), None);
        assert_eq!(parse_utc_offset(""), None);
        assert_eq!(parse_utc_offset("+05xx"), None);
    }
}
