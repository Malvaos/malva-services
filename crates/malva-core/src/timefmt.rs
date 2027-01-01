//! Time helpers with no time-zone database: Unix seconds, and a UTC stamp for log lines.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch.
pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Milliseconds since the Unix epoch.
pub fn unix_now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The local UTC offset in seconds at `unix_secs` (`localtime_r`: follows `TZ`, `/etc/localtime` and daylight saving).
pub fn local_offset(unix_secs: i64) -> i32 {
    let t = unix_secs as libc::time_t;
    // SAFETY: `tm` is zeroed and `localtime_r` fills it in; `t` is a valid time_t.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return 0;
        }
        tm.tm_gmtoff as i32
    }
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian (Howard Hinnant's algorithm).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (year, month, day) to days since 1970-01-01.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (if m > 2 { m - 3 } else { m + 9 }) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2026-12-12 15:04:05` in UTC.
pub fn format_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", tod / 3600, tod / 60 % 60, tod % 60)
}

/// `2026-12-12T15:04:05`: the form of a trash `DeletionDate`, for `secs` already shifted to the wall clock.
pub fn format_iso(secs: i64) -> String {
    format_utc(secs).replacen(' ', "T", 1)
}

/// Parses `2026-12-12T15:04:05` (or with a space) to seconds on the same floating scale `format_iso` writes.
pub fn parse_iso(text: &str) -> Option<i64> {
    let t = text.trim();
    let (date, time) = t.split_once(['T', ' '])?;
    let mut d = date.splitn(3, '-');
    let (y, m, day) = (d.next()?.parse::<i64>().ok()?, d.next()?.parse::<u32>().ok()?, d.next()?.parse::<u32>().ok()?);
    let mut tt = time.trim_end_matches('Z').splitn(3, ':');
    let (h, mi, sec) = (tt.next()?.parse::<i64>().ok()?, tt.next()?.parse::<i64>().ok()?, tt.next().unwrap_or("0").parse::<i64>().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || !(0..24).contains(&h) || !(0..60).contains(&mi) || !(0..61).contains(&sec) {
        return None;
    }
    Some(days_from_civil(y, m, day) * 86_400 + h * 3600 + mi * 60 + sec)
}

/// `2h 5m`, `45s`, `3d 4h`: a span of seconds as short words.
pub fn span_words(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00");
        assert_eq!(format_utc(1_786_546_445), "2026-08-12 14:54:05");
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
    }

    #[test]
    fn civil_round_trip_over_a_long_range() {
        for z in (-800_000..800_000).step_by(997) {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
    }

    #[test]
    fn iso_round_trip_and_garbage() {
        let t = days_from_civil(2026, 12, 13) * 86_400 + 5 * 3600 + 6 * 60 + 7;
        assert_eq!(format_iso(t), "2026-12-13T05:06:07");
        assert_eq!(parse_iso("2026-12-13T05:06:07"), Some(t));
        assert_eq!(parse_iso(" 2026-12-13 05:06:07 "), Some(t));
        assert_eq!(parse_iso("2026-13-13T05:06:07"), None);
        assert_eq!(parse_iso("yesterday"), None);
        assert_eq!(parse_iso("2026-12-13"), None);
    }

    #[test]
    fn the_local_offset_follows_tz() {
        // set by the test runner's environment; at least it is a sane number of seconds
        assert!(local_offset(unix_now()).abs() <= 14 * 3600);
    }

    #[test]
    fn words() {
        assert_eq!(span_words(45), "45s");
        assert_eq!(span_words(125), "2m 5s");
        assert_eq!(span_words(7500), "2h 5m");
        assert_eq!(span_words(90_000), "1d 1h");
    }
}
