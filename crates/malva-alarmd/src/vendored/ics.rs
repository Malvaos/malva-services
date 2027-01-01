//! Reading and writing iCalendar (RFC 5545) files: the VEVENT subset the calendar edits, keeping every
//! property it does not understand so that saving a file written by another program loses nothing.
//!
//! Times are "floating": `20261201T093000` is read as local wall-clock time. A trailing `Z` (UTC) is
//! converted with the offset the caller passes in, so the maths stays pure and testable.

use crate::civil::{to_secs, Date, SECS_PER_DAY};
use crate::model::{Event, Freq, Rule};

/// One logical content line: name, parameters, raw value.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

/// Joins folded lines (a continuation starts with one space or tab) and drops empty ones.
fn unfold(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some(last) = out.last_mut() {
                last.push_str(rest);
                continue;
            }
        }
        if !line.is_empty() {
            out.push(line.to_string());
        }
    }
    out
}

fn parse_line(s: &str) -> Option<Line> {
    // The first ':' that is not inside a quoted parameter value ends the name and parameters.
    let mut in_quotes = false;
    let mut colon = None;
    for (i, c) in s.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = (&s[..colon], &s[colon + 1..]);
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    for c in head.chars() {
        match c {
            '"' => {
                q = !q;
                cur.push(c);
            }
            ';' if !q => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    parts.push(cur);
    let name = parts.remove(0).trim().to_ascii_uppercase();
    if name.is_empty() {
        return None;
    }
    let params = parts
        .into_iter()
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((
                k.trim().to_ascii_uppercase(),
                v.trim().trim_matches('"').to_string(),
            ))
        })
        .collect();
    Some(Line {
        name,
        params,
        value: value.to_string(),
    })
}

pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

/// Folds a line to at most 75 octets per physical line, never splitting a UTF-8 character.
pub fn fold(line: &str) -> String {
    let mut out = String::new();
    let mut len = 0;
    for c in line.chars() {
        let w = c.len_utf8();
        if len + w > 75 {
            out.push_str("\r\n ");
            len = 1;
        }
        out.push(c);
        len += w;
    }
    out.push_str("\r\n");
    out
}

/// Parses `YYYYMMDD` or `YYYYMMDDTHHMMSS[Z]`. Returns (floating seconds, is_date_only).
fn parse_datetime(value: &str, utc_offset: i32) -> Option<(i64, bool)> {
    let v = value.trim();
    if v.len() == 8 {
        let d = Date::parse_compact(v)?;
        return Some((d.days() * SECS_PER_DAY, true));
    }
    let utc = v.ends_with('Z') || v.ends_with('z');
    let v = v.trim_end_matches(['Z', 'z']);
    if v.len() != 15 || v.as_bytes()[8] != b'T' {
        return None;
    }
    let d = Date::parse_compact(&v[..8])?;
    let t = &v[9..];
    if !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m, s): (u32, u32, u32) = (
        t[0..2].parse().ok()?,
        t[2..4].parse().ok()?,
        t[4..6].parse().ok()?,
    );
    if h > 23 || m > 59 || s > 60 {
        return None;
    }
    let secs = to_secs(d, h, m, s.min(59));
    Some((
        if utc {
            secs + i64::from(utc_offset)
        } else {
            secs
        },
        false,
    ))
}

/// Parses an ISO 8601 duration such as `P1D`, `PT1H30M`, `-PT15M`, `P1W`.
pub fn parse_duration(v: &str) -> Option<i64> {
    let v = v.trim();
    let (neg, v) = match v.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, v.strip_prefix('+').unwrap_or(v)),
    };
    let v = v.strip_prefix('P')?;
    let mut total: i64 = 0;
    let mut num = String::new();
    let mut in_time = false;
    let mut any = false;
    for c in v.chars() {
        match c {
            'T' => in_time = true,
            '0'..='9' => num.push(c),
            'W' | 'D' | 'H' | 'M' | 'S' => {
                let n: i64 = num.parse().ok()?;
                num.clear();
                any = true;
                total += n * match (c, in_time) {
                    ('W', false) => 7 * SECS_PER_DAY,
                    ('D', false) => SECS_PER_DAY,
                    ('H', true) => 3600,
                    ('M', true) => 60,
                    ('S', true) => 1,
                    _ => return None,
                };
            }
            _ => return None,
        }
    }
    if !num.is_empty() || !any {
        return None;
    }
    Some(if neg { -total } else { total })
}

fn weekday_code(code: &str) -> Option<u8> {
    Some(match code {
        "MO" => 0,
        "TU" => 1,
        "WE" => 2,
        "TH" => 3,
        "FR" => 4,
        "SA" => 5,
        "SU" => 6,
        _ => return None,
    })
}

const WEEKDAY_CODES: [&str; 7] = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];

pub fn parse_rrule(value: &str, utc_offset: i32) -> Option<Rule> {
    let mut rule = Rule::simple(Freq::Daily);
    let mut have_freq = false;
    for part in value.split(';') {
        let (k, v) = part.split_once('=')?;
        match k.trim().to_ascii_uppercase().as_str() {
            "FREQ" => {
                rule.freq = match v.trim().to_ascii_uppercase().as_str() {
                    "DAILY" => Freq::Daily,
                    "WEEKLY" => Freq::Weekly,
                    "MONTHLY" => Freq::Monthly,
                    "YEARLY" => Freq::Yearly,
                    _ => return None,
                };
                have_freq = true;
            }
            "INTERVAL" => rule.interval = v.trim().parse::<u32>().ok().filter(|n| *n >= 1)?,
            "COUNT" => rule.count = Some(v.trim().parse().ok()?),
            "UNTIL" => {
                let (secs, date_only) = parse_datetime(v, utc_offset)?;
                rule.until = Some(if date_only {
                    secs + SECS_PER_DAY - 1
                } else {
                    secs
                });
            }
            "BYDAY" => {
                for item in v.split(',') {
                    let item = item.trim().to_ascii_uppercase();
                    if item.len() < 2 {
                        return None;
                    }
                    let (num, code) = item.split_at(item.len() - 2);
                    let wd = weekday_code(code)?;
                    let ord: i8 = if num.is_empty() { 0 } else { num.parse().ok()? };
                    rule.by_day.push((ord, wd));
                }
            }
            "BYMONTHDAY" => {
                for item in v.split(',') {
                    let n: i8 = item.trim().parse().ok()?;
                    if n == 0 || !(-31..=31).contains(&n) {
                        return None;
                    }
                    rule.by_month_day.push(n);
                }
            }
            _ => {} // WKST, BYMONTH, BYSETPOS ... are not supported; the rule is still kept as far as it goes.
        }
    }
    have_freq.then_some(rule)
}

pub fn format_rrule(rule: &Rule) -> String {
    let mut s = format!("FREQ={}", rule.freq.name());
    if rule.interval > 1 {
        s.push_str(&format!(";INTERVAL={}", rule.interval));
    }
    if let Some(c) = rule.count {
        s.push_str(&format!(";COUNT={c}"));
    }
    if let Some(u) = rule.until {
        s.push_str(&format!(";UNTIL={}", format_datetime(u, false)));
    }
    if !rule.by_day.is_empty() {
        let items: Vec<String> = rule
            .by_day
            .iter()
            .map(|&(o, w)| {
                if o == 0 {
                    WEEKDAY_CODES[w as usize % 7].to_string()
                } else {
                    format!("{o}{}", WEEKDAY_CODES[w as usize % 7])
                }
            })
            .collect();
        s.push_str(&format!(";BYDAY={}", items.join(",")));
    }
    if !rule.by_month_day.is_empty() {
        let items: Vec<String> = rule.by_month_day.iter().map(|n| n.to_string()).collect();
        s.push_str(&format!(";BYMONTHDAY={}", items.join(",")));
    }
    s
}

pub fn format_datetime(secs: i64, date_only: bool) -> String {
    let d = crate::civil::date_of_secs(secs);
    if date_only {
        d.compact()
    } else {
        let (h, m, s) = crate::civil::hms_of_secs(secs);
        format!("{}T{:02}{:02}{:02}", d.compact(), h, m, s)
    }
}

/// Reads every VEVENT of an iCalendar file. Broken events are skipped, never fatal. `calendar` is the id
/// stored on each event; `utc_offset` converts UTC (`...Z`) times to local ones.
pub fn parse(text: &str, calendar: &str, utc_offset: i32) -> Vec<Event> {
    let lines = unfold(text);
    let mut events = Vec::new();
    let mut i = 0;
    let mut serial = 0;
    while i < lines.len() {
        if lines[i].trim().eq_ignore_ascii_case("BEGIN:VEVENT") {
            let mut j = i + 1;
            let mut depth = 0;
            let mut body: Vec<&String> = Vec::new();
            while j < lines.len() {
                let up = lines[j].trim().to_ascii_uppercase();
                if up == "END:VEVENT" && depth == 0 {
                    break;
                }
                if up.starts_with("BEGIN:") {
                    depth += 1;
                } else if up.starts_with("END:") && depth > 0 {
                    depth -= 1;
                }
                body.push(&lines[j]);
                j += 1;
            }
            if let Some(mut ev) = parse_event(&body, calendar, utc_offset) {
                if ev.uid.is_empty() {
                    ev.uid = format!("imported-{}-{serial}", ev.start);
                }
                serial += 1;
                events.push(ev);
            }
            i = j;
        }
        i += 1;
    }
    events
}

fn parse_event(body: &[&String], calendar: &str, utc_offset: i32) -> Option<Event> {
    let mut ev = Event::new("", calendar, "", 0, 0);
    let mut have_start = false;
    let mut end: Option<i64> = None;
    let mut duration: Option<i64> = None;
    let mut start_date_only = false;
    let mut depth = 0;
    let mut in_alarm = false;
    for raw in body {
        let up = raw.trim().to_ascii_uppercase();
        if up == "BEGIN:VALARM" && depth == 0 {
            in_alarm = true;
            depth = 1;
            continue;
        }
        if up.starts_with("BEGIN:") {
            depth += 1;
            if !in_alarm {
                ev.extra.push((*raw).clone());
            }
            continue;
        }
        if up.starts_with("END:") {
            depth -= 1;
            if depth == 0 && in_alarm {
                in_alarm = false;
            } else {
                ev.extra.push((*raw).clone());
            }
            continue;
        }
        let Some(line) = parse_line(raw) else {
            continue;
        };
        if in_alarm {
            if line.name == "TRIGGER" && ev.alarm_min.is_none() {
                let related_end = line
                    .params
                    .iter()
                    .any(|(k, v)| k == "RELATED" && v.eq_ignore_ascii_case("END"));
                if let Some(d) = parse_duration(&line.value) {
                    ev.alarm_min = Some(if related_end { 0 } else { (-d / 60) as i32 });
                }
            }
            continue;
        }
        if depth > 0 {
            ev.extra.push((*raw).clone());
            continue;
        }
        match line.name.as_str() {
            "UID" => ev.uid = line.value.trim().to_string(),
            "SUMMARY" => ev.title = unescape(&line.value),
            "LOCATION" => ev.location = unescape(&line.value),
            "DESCRIPTION" => ev.notes = unescape(&line.value),
            "DTSTART" => {
                let (s, d) = parse_datetime(&line.value, utc_offset)?;
                ev.start = s;
                start_date_only = d;
                have_start = true;
            }
            "DTEND" => end = parse_datetime(&line.value, utc_offset).map(|(s, _)| s),
            "DURATION" => duration = parse_duration(&line.value),
            "RRULE" => ev.rule = parse_rrule(&line.value, utc_offset),
            "EXDATE" => {
                for item in line.value.split(',') {
                    if let Some((s, d)) = parse_datetime(item, utc_offset) {
                        // A date-only EXDATE removes the occurrence that day; keep the event's own time of day.
                        ev.exdates.push(if d && !start_date_only {
                            s + ev.start.rem_euclid(SECS_PER_DAY)
                        } else {
                            s
                        });
                    }
                }
            }
            "DTSTAMP" | "PRODID" | "VERSION" => {}
            _ => ev.extra.push((*raw).clone()),
        }
    }
    if !have_start {
        return None;
    }
    ev.all_day = start_date_only;
    ev.end = match (end, duration) {
        (Some(e), _) if e >= ev.start => e,
        (_, Some(d)) if d >= 0 => ev.start + d,
        _ => {
            if ev.all_day {
                ev.start + SECS_PER_DAY
            } else {
                ev.start
            }
        }
    };
    if ev.all_day && ev.end <= ev.start {
        ev.end = ev.start + SECS_PER_DAY;
    }
    Some(ev)
}

/// Writes a whole calendar file (CRLF line ends, folded). `stamp` fills DTSTAMP, e.g. "20261201T060000Z".
pub fn write(events: &[Event], name: &str, stamp: &str) -> String {
    let mut out = String::new();
    let mut put = |s: &str| out.push_str(&fold(s));
    put("BEGIN:VCALENDAR");
    put("VERSION:2.0");
    put("PRODID:-//Malva OS//Malva Calendar 0.1//EN");
    put("CALSCALE:GREGORIAN");
    put(&format!("X-WR-CALNAME:{}", escape(name)));
    for e in events {
        put("BEGIN:VEVENT");
        put(&format!("UID:{}", e.uid));
        put(&format!("DTSTAMP:{stamp}"));
        if e.all_day {
            put(&format!(
                "DTSTART;VALUE=DATE:{}",
                format_datetime(e.start, true)
            ));
            put(&format!(
                "DTEND;VALUE=DATE:{}",
                format_datetime(e.end, true)
            ));
        } else {
            put(&format!("DTSTART:{}", format_datetime(e.start, false)));
            put(&format!("DTEND:{}", format_datetime(e.end, false)));
        }
        put(&format!("SUMMARY:{}", escape(&e.title)));
        if !e.location.is_empty() {
            put(&format!("LOCATION:{}", escape(&e.location)));
        }
        if !e.notes.is_empty() {
            put(&format!("DESCRIPTION:{}", escape(&e.notes)));
        }
        if let Some(r) = &e.rule {
            put(&format!("RRULE:{}", format_rrule(r)));
        }
        for x in &e.exdates {
            if e.all_day {
                put(&format!("EXDATE;VALUE=DATE:{}", format_datetime(*x, true)));
            } else {
                put(&format!("EXDATE:{}", format_datetime(*x, false)));
            }
        }
        for x in &e.extra {
            put(x);
        }
        if let Some(m) = e.alarm_min {
            put("BEGIN:VALARM");
            put("ACTION:DISPLAY");
            put(&format!("DESCRIPTION:{}", escape(&e.title)));
            put(&if m == 0 {
                "TRIGGER:PT0S".to_string()
            } else {
                format!("TRIGGER:-PT{m}M")
            });
            put("END:VALARM");
        }
        put("END:VEVENT");
    }
    put("END:VCALENDAR");
    out
}

/// The display name stored in a file (`X-WR-CALNAME`), if any.
pub fn calendar_name(text: &str) -> Option<String> {
    unfold(text)
        .iter()
        .filter_map(|l| parse_line(l))
        .find(|l| l.name == "X-WR-CALNAME")
        .map(|l| unescape(&l.value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//y//EN\r\nX-WR-CALNAME:Work\r\n\
BEGIN:VEVENT\r\nUID:a1@example\r\nDTSTAMP:20261201T000000Z\r\nDTSTART:20261203T093000\r\nDTEND:20261203T103000\r\n\
SUMMARY:Stand-up\\, daily\r\nLOCATION:Room 4\r\nDESCRIPTION:Line one\\nLine two\r\nRRULE:FREQ=WEEKLY;BYDAY=MO,TU;COUNT=10\r\n\
CATEGORIES:WORK\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:a2\r\nDTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261227\r\nSUMMARY:Holiday\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn parses_the_sample() {
        let ev = parse(SAMPLE, "work", 0);
        assert_eq!(ev.len(), 2);
        let a = &ev[0];
        assert_eq!(a.uid, "a1@example");
        assert_eq!(a.calendar, "work");
        assert_eq!(a.title, "Stand-up, daily");
        assert_eq!(a.location, "Room 4");
        assert_eq!(a.notes, "Line one\nLine two");
        assert_eq!(a.start, to_secs(Date::new(2026, 12, 3), 9, 30, 0));
        assert_eq!(a.duration(), 3600);
        assert_eq!(a.alarm_min, Some(15));
        assert_eq!(a.extra, vec!["CATEGORIES:WORK".to_string()]);
        let r = a.rule.as_ref().unwrap();
        assert_eq!(r.freq, Freq::Weekly);
        assert_eq!(r.count, Some(10));
        assert_eq!(r.by_day, vec![(0, 0), (0, 1)]);
        let b = &ev[1];
        assert!(b.all_day);
        assert_eq!(b.end - b.start, 3 * SECS_PER_DAY);
        assert_eq!(calendar_name(SAMPLE).as_deref(), Some("Work"));
    }

    #[test]
    fn round_trip_keeps_everything() {
        let ev = parse(SAMPLE, "work", 0);
        let text = write(&ev, "Work", "20261201T000000Z");
        let again = parse(&text, "work", 0);
        assert_eq!(ev, again);
        assert!(text.contains("\r\nCATEGORIES:WORK\r\n"));
        assert!(text.contains("TRIGGER:-PT15M"));
        assert!(text.starts_with("BEGIN:VCALENDAR\r\n") && text.ends_with("END:VCALENDAR\r\n"));
    }

    #[test]
    fn unfolds_long_lines_and_folds_on_write() {
        let long = "x".repeat(200);
        let mut e = Event::new("u", "c", &long, 0, 3600);
        e.notes = "é".repeat(100); // two octets each
        let text = write(&[e.clone()], "n", "20260101T000000Z");
        for line in text.split("\r\n") {
            assert!(line.len() <= 75, "line of {} octets", line.len());
        }
        let back = parse(&text, "c", 0);
        assert_eq!(back[0].title, long);
        assert_eq!(back[0].notes, e.notes);
    }

    #[test]
    fn escapes_round_trip() {
        let s = "a, b; c\\d\nnew line";
        assert_eq!(unescape(&escape(s)), s);
        assert_eq!(escape("a,b"), "a\\,b");
        assert_eq!(unescape("x\\Ny"), "x\ny");
        assert_eq!(unescape("trailing\\"), "trailing\\");
    }

    #[test]
    fn utc_times_use_the_offset() {
        let t = "BEGIN:VEVENT\nUID:u\nDTSTART:20261201T090000Z\nDTEND:20261201T100000Z\nSUMMARY:x\nEND:VEVENT\n";
        let ev = parse(t, "c", 19_800);
        assert_eq!(ev[0].start, to_secs(Date::new(2026, 12, 1), 14, 30, 0));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("PT1H30M"), Some(5400));
        assert_eq!(parse_duration("-PT15M"), Some(-900));
        assert_eq!(parse_duration("P1D"), Some(86_400));
        assert_eq!(parse_duration("P2W"), Some(14 * 86_400));
        assert_eq!(parse_duration("P1DT2H"), Some(86_400 + 7200));
        assert_eq!(parse_duration("PT0S"), Some(0));
        assert_eq!(parse_duration("P"), None);
        assert_eq!(parse_duration("PT5"), None);
        assert_eq!(parse_duration("1H"), None);
        assert_eq!(parse_duration("P1H"), None);
    }

    #[test]
    fn duration_instead_of_dtend() {
        let t =
            "BEGIN:VEVENT\nUID:u\nDTSTART:20261201T090000\nDURATION:PT45M\nSUMMARY:x\nEND:VEVENT\n";
        assert_eq!(parse(t, "c", 0)[0].duration(), 2700);
    }

    #[test]
    fn all_day_without_end_lasts_a_day() {
        let t = "BEGIN:VEVENT\nUID:u\nDTSTART;VALUE=DATE:20261201\nSUMMARY:x\nEND:VEVENT\n";
        let e = &parse(t, "c", 0)[0];
        assert!(e.all_day);
        assert_eq!(e.duration(), SECS_PER_DAY);
    }

    #[test]
    fn rrule_parsing_and_formatting() {
        let r = parse_rrule("FREQ=MONTHLY;INTERVAL=2;BYDAY=2TU,-1FR;UNTIL=20271231", 0).unwrap();
        assert_eq!(r.freq, Freq::Monthly);
        assert_eq!(r.interval, 2);
        assert_eq!(r.by_day, vec![(2, 1), (-1, 4)]);
        assert_eq!(r.until, Some(to_secs(Date::new(2027, 12, 31), 23, 59, 59)));
        assert_eq!(parse_rrule(&format_rrule(&r), 0).unwrap(), r);
        assert!(parse_rrule("INTERVAL=2", 0).is_none());
        assert!(parse_rrule("FREQ=HOURLY", 0).is_none());
        assert!(parse_rrule("FREQ=DAILY;INTERVAL=0", 0).is_none());
        assert!(parse_rrule("FREQ=WEEKLY;BYDAY=XX", 0).is_none());
        assert!(parse_rrule("FREQ=MONTHLY;BYMONTHDAY=0", 0).is_none());
        assert_eq!(format_rrule(&Rule::simple(Freq::Daily)), "FREQ=DAILY");
        let r = parse_rrule("FREQ=MONTHLY;BYMONTHDAY=-1", 0).unwrap();
        assert_eq!(format_rrule(&r), "FREQ=MONTHLY;BYMONTHDAY=-1");
    }

    #[test]
    fn exdates_on_all_day_and_timed_events() {
        let t = "BEGIN:VEVENT\nUID:u\nDTSTART:20261201T090000\nRRULE:FREQ=DAILY\nEXDATE:20261202T090000,20261203T090000\nEXDATE;VALUE=DATE:20261204\nSUMMARY:x\nEND:VEVENT\n";
        let e = &parse(t, "c", 0)[0];
        assert_eq!(e.exdates.len(), 3);
        assert_eq!(e.exdates[2], to_secs(Date::new(2026, 12, 4), 9, 0, 0));
        let text = write(std::slice::from_ref(e), "n", "x");
        assert_eq!(parse(&text, "c", 0)[0].exdates, e.exdates);
    }

    #[test]
    fn keeps_unknown_properties_and_nested_components() {
        let t = "BEGIN:VEVENT\nUID:u\nDTSTART:20261201T090000\nSUMMARY:x\nURL:https://example.org/a\nX-FOO;BAR=1:baz\nEND:VEVENT\n";
        let e = parse(t, "c", 0).remove(0);
        assert_eq!(
            e.extra,
            vec![
                "URL:https://example.org/a".to_string(),
                "X-FOO;BAR=1:baz".to_string()
            ]
        );
        let back = parse(&write(std::slice::from_ref(&e), "n", "x"), "c", 0);
        assert_eq!(back[0].extra, e.extra);
    }

    #[test]
    fn garbage_never_panics() {
        for t in [
            "",
            "BEGIN:VEVENT",
            "BEGIN:VEVENT\nEND:VEVENT",
            "BEGIN:VEVENT\nDTSTART:garbage\nEND:VEVENT",
            "BEGIN:VEVENT\nDTSTART:20261301T000000\nEND:VEVENT",
            "BEGIN:VEVENT\nDTSTART:20261201T250000\nEND:VEVENT",
            "no colons here\nat all",
            ":::\n;;;:",
            "BEGIN:VEVENT\nDTSTART:20261201T090000\nRRULE:FREQ=\nEND:VEVENT",
            "BEGIN:VEVENT\nBEGIN:VALARM\nDTSTART:20261201T090000\nEND:VEVENT",
            "\u{0}\u{1}\u{2}BEGIN:VEVENT\u{ff}",
            "BEGIN:VEVENT\nDTSTART:20261201T090000\nTRIGGER:",
        ] {
            let _ = parse(t, "c", 0);
        }
        // a broken event does not take the good one down with it
        let t = "BEGIN:VEVENT\nDTSTART:nope\nEND:VEVENT\nBEGIN:VEVENT\nUID:ok\nDTSTART:20261201T090000\nSUMMARY:fine\nEND:VEVENT\n";
        let ev = parse(t, "c", 0);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].title, "fine");
    }

    #[test]
    fn missing_uid_gets_one() {
        let t = "BEGIN:VEVENT\nDTSTART:20261201T090000\nSUMMARY:x\nEND:VEVENT\n";
        assert!(!parse(t, "c", 0)[0].uid.is_empty());
    }

    #[test]
    fn quoted_parameter_with_colon() {
        let l = parse_line("ATTENDEE;CN=\"Doe: John\":mailto:j@x.org").unwrap();
        assert_eq!(l.name, "ATTENDEE");
        assert_eq!(l.params, vec![("CN".to_string(), "Doe: John".to_string())]);
        assert_eq!(l.value, "mailto:j@x.org");
    }

    #[test]
    fn alarm_at_start_round_trips() {
        let mut e = Event::new("u", "c", "x", 1000, 2000);
        e.alarm_min = Some(0);
        let back = parse(&write(&[e.clone()], "n", "x"), "c", 0);
        assert_eq!(back[0].alarm_min, Some(0));
        e.alarm_min = Some(1440);
        let back = parse(&write(&[e], "n", "x"), "c", 0);
        assert_eq!(back[0].alarm_min, Some(1440));
    }
}
