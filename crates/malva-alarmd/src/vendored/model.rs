//! The data the calendar works with: events, repeat rules and the calendars that hold them.

use crate::civil::SECS_PER_DAY;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

impl Freq {
    pub fn name(self) -> &'static str {
        match self {
            Freq::Daily => "DAILY",
            Freq::Weekly => "WEEKLY",
            Freq::Monthly => "MONTHLY",
            Freq::Yearly => "YEARLY",
        }
    }
}

/// An iCalendar RRULE, the subset the app understands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub freq: Freq,
    pub interval: u32,
    pub count: Option<u32>,
    /// Inclusive, floating local seconds.
    pub until: Option<i64>,
    /// (ordinal, weekday): ordinal 0 = every such weekday, 2 = the second, -1 = the last; weekday 0 = Monday.
    pub by_day: Vec<(i8, u8)>,
    /// 1..=31, or negative to count from the month's end.
    pub by_month_day: Vec<i8>,
}

impl Rule {
    pub fn simple(freq: Freq) -> Rule {
        Rule {
            freq,
            interval: 1,
            count: None,
            until: None,
            by_day: Vec::new(),
            by_month_day: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub uid: String,
    /// The id of the calendar this event lives in (not stored in the file itself).
    pub calendar: String,
    pub title: String,
    pub location: String,
    pub notes: String,
    /// Floating local seconds. For all-day events: midnight of the first day.
    pub start: i64,
    /// Exclusive. For all-day events: midnight of the day after the last one.
    pub end: i64,
    pub all_day: bool,
    pub rule: Option<Rule>,
    /// Start times (floating seconds) of occurrences removed from the series.
    pub exdates: Vec<i64>,
    /// Minutes before the start; `Some(0)` = at the start.
    pub alarm_min: Option<i32>,
    /// Properties the app does not edit, kept as they were read so a save does not lose them.
    pub extra: Vec<String>,
}

impl Event {
    pub fn new(uid: &str, calendar: &str, title: &str, start: i64, end: i64) -> Event {
        Event {
            uid: uid.to_string(),
            calendar: calendar.to_string(),
            title: title.to_string(),
            location: String::new(),
            notes: String::new(),
            start,
            end: end.max(start),
            all_day: false,
            rule: None,
            exdates: Vec::new(),
            alarm_min: None,
            extra: Vec::new(),
        }
    }

    pub fn all_day(uid: &str, calendar: &str, title: &str, first_day: i64, days: i64) -> Event {
        let start = first_day.div_euclid(SECS_PER_DAY) * SECS_PER_DAY;
        let mut e = Event::new(
            uid,
            calendar,
            title,
            start,
            start + days.max(1) * SECS_PER_DAY,
        );
        e.all_day = true;
        e
    }

    pub fn duration(&self) -> i64 {
        self.end - self.start
    }
}

/// One concrete showing of an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Occurrence {
    pub start: i64,
    pub end: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarInfo {
    pub id: String,
    pub name: String,
    /// 0..=7, an index into the kit's calendar colours.
    pub color: u8,
    pub visible: bool,
}

pub const COLOR_SLOTS: u8 = 8;

/// Makes a file-name-safe id from a calendar's name: "Work & Home" -> "work-home".
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("calendar");
    }
    out
}

/// A slug not in `taken`: "home", "home-2", "home-3" ...
pub fn unique_id(name: &str, taken: &[String]) -> String {
    let base = slug(name);
    if !taken.contains(&base) {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Work & Home"), "work-home");
        assert_eq!(slug("  Family  "), "family");
        assert_eq!(slug("日本語"), "日本語");
        assert_eq!(slug("!!!"), "calendar");
        assert_eq!(slug("A--B"), "a-b");
    }

    #[test]
    fn unique_ids() {
        let taken = vec!["home".to_string(), "home-2".to_string()];
        assert_eq!(unique_id("Home", &taken), "home-3");
        assert_eq!(unique_id("Work", &taken), "work");
    }

    #[test]
    fn all_day_events_snap_to_midnight() {
        let e = Event::all_day("u", "c", "x", 3 * SECS_PER_DAY + 5000, 2);
        assert_eq!(e.start, 3 * SECS_PER_DAY);
        assert_eq!(e.end, 5 * SECS_PER_DAY);
        assert!(e.all_day);
        assert_eq!(Event::all_day("u", "c", "x", 0, 0).duration(), SECS_PER_DAY);
    }

    #[test]
    fn event_end_never_precedes_start() {
        assert_eq!(Event::new("u", "c", "x", 100, 50).end, 100);
    }
}
