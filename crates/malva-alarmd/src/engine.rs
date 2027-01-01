//! Deciding what rings. No clock, no files, no sockets: the caller says what time it is and hands over the alarms, timers and
//! events, so every rule here is tested by writing down a time.
//!
//! Two kinds of time are in play. The Clock keeps alarms and the Calendar keeps events as *floating local* seconds (the
//! wall-clock reading, counted from 1970-01-01 00:00 as if local time were UTC); the Clock keeps timers as Unix milliseconds.
//! `Env` carries both views of "now".

use malva_core::conf::Conf;
use malva_core::notify::{Notification, Urgency};

use crate::civil::{self, Date, SECS_PER_DAY};
use crate::model::Event;
use crate::rrule::expand;
use crate::sources::Sources;
use crate::timers::{self, State};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// An alarm that is later than this when noticed (the computer slept) is reported as missed, not rung.
    pub grace: i64,
    /// Reminders and missed alarms older than this are forgotten.
    pub missed_window: i64,
    pub clock_alarms: bool,
    pub clock_timers: bool,
    pub calendar_reminders: bool,
    /// Stay quiet about alarms and timers while this program runs: the Clock rings them itself.
    pub clock_program: String,
    /// Write `enabled=false` into the Clock's file for a one-time alarm that rang (what the Clock does itself).
    pub update_clock_files: bool,
    /// The most reminders sent in one go after a long sleep; the rest become one "and N more".
    pub max_burst: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            grace: 300,
            missed_window: 12 * 3600,
            clock_alarms: true,
            clock_timers: true,
            calendar_reminders: true,
            clock_program: "malva-clock".into(),
            update_clock_files: true,
            max_burst: 8,
        }
    }
}

impl Config {
    pub fn from_conf(c: &Conf) -> Config {
        let d = Config::default();
        Config {
            grace: c.u64("grace-seconds", d.grace as u64).min(86_400) as i64,
            missed_window: (c.u64("missed-hours", 12).min(168) * 3600) as i64,
            clock_alarms: c.bool("clock-alarms", d.clock_alarms),
            clock_timers: c.bool("clock-timers", d.clock_timers),
            calendar_reminders: c.bool("calendar-reminders", d.calendar_reminders),
            clock_program: c.string("clock-program", &d.clock_program),
            update_clock_files: c.bool("update-clock-files", d.update_clock_files),
            max_burst: c.u64("max-burst", d.max_burst as u64).clamp(1, 100) as usize,
        }
    }
}

/// The moment being looked at.
#[derive(Clone, Copy, Debug)]
pub struct Env {
    pub now_ms: u64,
    /// Local UTC offset in seconds.
    pub offset: i32,
    /// The Clock app is open (it rings alarms and timers by itself).
    pub clock_running: bool,
    pub twelve_hour: bool,
}

impl Env {
    pub fn local(&self) -> i64 {
        (self.now_ms / 1000) as i64 + i64::from(self.offset)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Alarm,
    Timer,
    Reminder,
    Missed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fire {
    pub kind: Kind,
    pub note: Notification,
    /// Play the alarm sound.
    pub ring: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Poll {
    pub fires: Vec<Fire>,
    /// The alarms were changed (a one-time alarm switched off): the file needs saving.
    pub alarms_changed: bool,
    pub timers_changed: bool,
}

/// Where the last look stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine {
    pub last_ms: u64,
}

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn time_text(h: u32, m: u32, twelve: bool) -> String {
    civil::format_time(h, m, twelve)
}

fn day_text(d: Date) -> String {
    format!("{} {} {}", WEEKDAYS[d.weekday() as usize], d.d, MONTHS[d.m as usize - 1])
}

/// "Today at 15:00 · Room 4", "Tomorrow, all day", "Wed 9 Dec at 09:30": the line under the title of a reminder.
pub fn reminder_body(e: &Event, occ_start: i64, now_local: i64, twelve: bool) -> String {
    let today = civil::date_of_secs(now_local);
    let day = civil::date_of_secs(occ_start);
    let when = if day == today {
        "Today".to_string()
    } else if day == today.add_days(1) {
        "Tomorrow".to_string()
    } else {
        day_text(day)
    };
    let mut s = if e.all_day {
        format!("{when}, all day")
    } else {
        let (h, m, _) = civil::hms_of_secs(occ_start);
        format!("{when} at {}", time_text(h, m, twelve))
    };
    if !e.location.is_empty() {
        s.push_str(" · ");
        s.push_str(&e.location);
    }
    s
}

fn alarm_note(a: &crate::alarms::Ring, twelve: bool, id_tail: i64, missed: bool) -> Notification {
    let label = a.label.trim();
    let time = time_text(u32::from(a.hour), u32::from(a.minute), twelve);
    let (title, body) = if missed {
        ("Missed alarm".to_string(), if label.is_empty() { time } else { format!("{time} · {label}") })
    } else {
        (if label.is_empty() { "Alarm".to_string() } else { label.to_string() }, time)
    };
    let mut n = Notification::new("Clock", &title, &body);
    n.icon = "malva-clock".into();
    n.urgency = if missed { Urgency::Normal } else { Urgency::Critical };
    n.id = Some(format!("clock-{}-{}-{id_tail}", if missed { "missed" } else { "alarm" }, a.alarm));
    n
}

impl Engine {
    /// Continues from `last_ms` (the time of the previous look, from the saved state), or from now on a first run.
    pub fn starting_at(last_ms: u64) -> Engine {
        Engine { last_ms }
    }

    /// Looks at the time between the last look and `env.now_ms` and says what has to ring or be sent. Advances the position.
    /// Alarms and timers are left alone (not even marked done) while the Clock app is open: it owns them then.
    pub fn poll(&mut self, env: &Env, cfg: &Config, src: &mut Sources) -> Poll {
        let mut out = Poll::default();
        let (from_ms, to_ms) = (self.last_ms, env.now_ms);
        // when the clock was set back nothing is due, and the new position is where we are now
        self.last_ms = to_ms;
        if to_ms < from_ms {
            return out;
        }
        let to = env.local();
        let from_raw = (from_ms / 1000) as i64 + i64::from(env.offset);
        let from = from_raw.max(to - cfg.missed_window);

        if cfg.clock_alarms && !env.clock_running {
            let before: Vec<(u32, bool)> = src.alarms.list.iter().map(|a| (a.id, a.enabled)).collect();
            // missed: moments in (from, to - grace]; they are reported, not rung
            if to - cfg.grace > from {
                for r in src.alarms.due(from, to - cfg.grace, cfg.missed_window) {
                    out.fires.push(Fire { kind: Kind::Missed, note: alarm_note(&r, env.twelve_hour, to, true), ring: false });
                }
            }
            // due: moments in (max(from, to - grace), to]
            for r in src.alarms.due(from, to, cfg.grace) {
                out.fires.push(Fire { kind: Kind::Alarm, note: alarm_note(&r, env.twelve_hour, to, false), ring: true });
            }
            let after: Vec<(u32, bool)> = src.alarms.list.iter().map(|a| (a.id, a.enabled)).collect();
            out.alarms_changed = before != after;
        }

        if cfg.clock_timers && !env.clock_running {
            let ends: std::collections::HashMap<u32, u64> = src
                .timers
                .list
                .iter()
                .filter_map(|t| match t.state {
                    State::Running { ends_at } => Some((t.id, ends_at)),
                    _ => None,
                })
                .collect();
            for t in src.timers.tick(to_ms) {
                out.timers_changed = true;
                let late_secs = ends.get(&t.id).map_or(0, |e| to_ms.saturating_sub(*e) / 1000);
                let late = late_secs > cfg.grace as u64;
                let mut body = if t.label.is_empty() { timers::words(t.total) } else { t.label.clone() };
                if late {
                    body = format!("{body} (ended {})", ago(late_secs / 60));
                }
                let mut n = Notification::new("Clock", "Time's up", &body);
                n.icon = "malva-clock".into();
                n.urgency = if late { Urgency::Normal } else { Urgency::Critical };
                n.id = Some(format!("clock-timer-{}-{}", t.id, ends.get(&t.id).copied().unwrap_or(to_ms) / 1000));
                out.fires.push(Fire { kind: Kind::Timer, note: n, ring: !late });
            }
        }

        if cfg.calendar_reminders {
            let mut alerts = due_alerts(&src.events, from, to);
            alerts.retain(|a| a.event_end > to); // a reminder for something that is already over is no use
            let total = alerts.len();
            for a in alerts.iter().take(cfg.max_burst) {
                let e = &src.events[a.index];
                let mut n = Notification::new("Calendar", &e.title, &reminder_body(e, a.start, to, env.twelve_hour));
                n.icon = "calendar".into();
                // the same id the Calendar app uses, so the panel shows one card even when both send it
                n.id = Some(format!("calendar-{}-{}", e.uid, a.start));
                out.fires.push(Fire { kind: Kind::Reminder, note: n, ring: false });
            }
            if total > cfg.max_burst {
                let mut n =
                    Notification::new("Calendar", &format!("{} more reminders", total - cfg.max_burst), "Open the calendar to see them");
                n.icon = "calendar".into();
                n.id = Some(format!("calendar-more-{to}"));
                out.fires.push(Fire { kind: Kind::Reminder, note: n, ring: false });
            }
        }
        out
    }
}

fn ago(mins: u64) -> String {
    if mins >= 120 {
        format!("{} h ago", mins / 60)
    } else {
        format!("{mins} min ago")
    }
}

/// A reminder that came due.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    /// Index into the events slice.
    pub index: usize,
    /// When the occurrence starts (floating local seconds).
    pub start: i64,
    pub event_end: i64,
    /// When the reminder was due.
    pub at: i64,
}

/// Reminders due in `(from, to]`, in time order: the occurrence's start minus the event's lead time.
pub fn due_alerts(events: &[Event], from: i64, to: i64) -> Vec<Alert> {
    let mut out = Vec::new();
    for (index, e) in events.iter().enumerate() {
        let Some(min) = e.alarm_min else { continue };
        let lead = i64::from(min) * 60;
        for o in expand(e, from + lead.min(0), to + lead.max(0) + 1) {
            let at = o.start - lead;
            if at > from && at <= to {
                out.push(Alert { index, start: o.start, event_end: o.end, at });
            }
        }
    }
    out.sort_by_key(|a| (a.at, events[a.index].uid.clone()));
    out
}

/// Something coming up, for `status` and `next`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upcoming {
    pub kind: Kind,
    /// Floating local seconds.
    pub at_local: i64,
    pub label: String,
}

/// The next things, soonest first: alarms, running timers and reminders within `horizon` seconds that `cfg` has switched on.
/// This is what `next` shows, so it includes alarms and timers even while the Clock app is open.
pub fn upcoming(env: &Env, cfg: &Config, src: &Sources, horizon: i64, limit: usize) -> Vec<Upcoming> {
    collect(env, cfg, src, horizon, true, limit)
}

fn collect(env: &Env, cfg: &Config, src: &Sources, horizon: i64, with_clock: bool, limit: usize) -> Vec<Upcoming> {
    let now = env.local();
    let mut v = Vec::new();
    if with_clock && cfg.clock_alarms {
        for a in &src.alarms.list {
            if let Some(t) = a.next_fire(now) {
                if t - now <= horizon {
                    let label = if a.label.trim().is_empty() { "Alarm".to_string() } else { a.label.trim().to_string() };
                    v.push(Upcoming { kind: Kind::Alarm, at_local: t, label });
                }
            }
        }
    }
    if with_clock && cfg.clock_timers {
        for t in &src.timers.list {
            if let State::Running { ends_at } = t.state {
                let at = (ends_at / 1000) as i64 + i64::from(env.offset);
                if at - now <= horizon {
                    v.push(Upcoming { kind: Kind::Timer, at_local: at.max(now), label: t.label.clone() });
                }
            }
        }
    }
    if cfg.calendar_reminders {
        for a in due_alerts(&src.events, now, now + horizon) {
            v.push(Upcoming { kind: Kind::Reminder, at_local: a.at, label: src.events[a.index].title.clone() });
        }
    }
    v.sort_by_key(|u| u.at_local);
    v.truncate(limit);
    v
}

/// Milliseconds until the first thing the daemon itself has to act on is due, looking at most `cap_ms` ahead; `cap_ms` when
/// nothing is. Alarms and timers do not count while the Clock app is open (it rings them) or when they are switched off, or
/// the daemon would wake up again and again for something it is not going to do.
pub fn sleep_for(env: &Env, cfg: &Config, src: &Sources, cap_ms: u64) -> u64 {
    let horizon = (cap_ms / 1000 + 2) as i64;
    let first = collect(env, cfg, src, horizon, !env.clock_running, 1).into_iter().next();
    let Some(u) = first else { return cap_ms };
    // alarms and reminders fire on whole local seconds; a timer on its millisecond
    let target_ms = u.at_local * 1000 - i64::from(env.offset) * 1000;
    let wait = (target_ms - env.now_ms as i64).max(0) as u64 + 30;
    wait.min(cap_ms)
}

/// The day number helper the tests use.
pub fn day(secs: i64) -> i64 {
    secs.div_euclid(SECS_PER_DAY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alarms::Alarm;
    use crate::civil::{to_secs, Date};
    use crate::model::{Freq, Rule};

    const OFFSET: i32 = 3600;

    /// Monday 2026-12-14 at h:m:s, as floating local seconds.
    fn local(h: u32, m: u32, s: u32) -> i64 {
        to_secs(Date::new(2026, 12, 14), h, m, s)
    }

    /// The Unix milliseconds at which the wall clock (offset +01:00) reads `local`.
    fn ms(local: i64) -> u64 {
        ((local - i64::from(OFFSET)) * 1000) as u64
    }

    fn env(at: i64) -> Env {
        Env { now_ms: ms(at), offset: OFFSET, clock_running: false, twelve_hour: false }
    }

    fn alarm(src: &mut Sources, h: u8, m: u8, label: &str, days: u8) -> u32 {
        let mut a = Alarm::new(0, h, m);
        a.label = label.into();
        a.days = days;
        src.alarms.add(a)
    }

    fn reminder(uid: &str, title: &str, start: i64, minutes_before: i32) -> Event {
        let mut e = Event::new(uid, "home", title, start, start + 3600);
        e.alarm_min = Some(minutes_before);
        e
    }

    #[test]
    fn an_alarm_rings_once_with_the_clocks_own_wording() {
        let mut src = Sources::default();
        let id = alarm(&mut src, 7, 30, "Wake up", 0);
        let cfg = Config::default();
        let mut e = Engine::starting_at(ms(local(7, 29, 0)));

        let p = e.poll(&env(local(7, 29, 30)), &cfg, &mut src);
        assert!(p.fires.is_empty() && !p.alarms_changed);

        let p = e.poll(&env(local(7, 30, 0)), &cfg, &mut src);
        assert_eq!(p.fires.len(), 1);
        let f = &p.fires[0];
        assert_eq!(f.kind, Kind::Alarm);
        assert!(f.ring);
        assert_eq!((f.note.app.as_str(), f.note.title.as_str(), f.note.body.as_str()), ("Clock", "Wake up", "07:30"));
        assert_eq!(f.note.icon, "malva-clock");
        assert_eq!(f.note.urgency, Urgency::Critical);
        assert_eq!(f.note.id.as_deref(), Some(format!("clock-alarm-{id}-{}", local(7, 30, 0)).as_str()));
        assert!(p.alarms_changed, "a one-time alarm is switched off");
        assert!(!src.alarms.get(id).unwrap().enabled);

        let p = e.poll(&env(local(7, 30, 20)), &cfg, &mut src);
        assert!(p.fires.is_empty(), "never twice");
    }

    #[test]
    fn an_unlabelled_alarm_is_called_alarm_and_times_follow_the_12_hour_setting() {
        let mut src = Sources::default();
        alarm(&mut src, 18, 5, "", 0);
        let mut e = Engine::starting_at(ms(local(18, 4, 0)));
        let mut en = env(local(18, 5, 0));
        en.twelve_hour = true;
        let p = e.poll(&en, &Config::default(), &mut src);
        assert_eq!((p.fires[0].note.title.as_str(), p.fires[0].note.body.as_str()), ("Alarm", "6:05 PM"));
    }

    #[test]
    fn a_repeating_alarm_stays_on_and_rings_on_its_days_only() {
        let mut src = Sources::default();
        let id = alarm(&mut src, 7, 0, "", 1 | 4); // Monday and Wednesday
        let cfg = Config::default();
        let mut e = Engine::starting_at(ms(local(6, 59, 0)));
        let p = e.poll(&env(local(7, 0, 0)), &cfg, &mut src);
        assert_eq!(p.fires.len(), 1);
        assert!(!p.alarms_changed);
        assert!(src.alarms.get(id).unwrap().enabled);

        // Tuesday 07:00: nothing
        let tue = local(7, 0, 0) + 86_400;
        e.last_ms = ms(tue - 60);
        assert!(e.poll(&env(tue), &cfg, &mut src).fires.is_empty());
    }

    #[test]
    fn a_switched_off_alarm_is_silent() {
        let mut src = Sources::default();
        let id = alarm(&mut src, 7, 30, "", 127);
        src.alarms.get_mut(id).unwrap().enabled = false;
        let mut e = Engine::starting_at(ms(local(7, 29, 0)));
        assert!(e.poll(&env(local(7, 30, 0)), &Config::default(), &mut src).fires.is_empty());
    }

    #[test]
    fn an_alarm_noticed_late_is_reported_as_missed_not_rung() {
        let mut src = Sources::default();
        let id = alarm(&mut src, 7, 30, "Gym", 0);
        let cfg = Config::default();
        // the computer slept from 07:00 to 08:10
        let mut e = Engine::starting_at(ms(local(7, 0, 0)));
        let p = e.poll(&env(local(8, 10, 0)), &cfg, &mut src);
        assert_eq!(p.fires.len(), 1);
        let f = &p.fires[0];
        assert_eq!(f.kind, Kind::Missed);
        assert!(!f.ring);
        assert_eq!((f.note.title.as_str(), f.note.body.as_str()), ("Missed alarm", "07:30 · Gym"));
        assert_eq!(f.note.urgency, Urgency::Normal);
        assert!(f.note.id.as_deref().unwrap().starts_with(&format!("clock-missed-{id}-")));
        assert!(p.alarms_changed && !src.alarms.get(id).unwrap().enabled, "a missed one-time alarm is used up too");
    }

    #[test]
    fn an_alarm_just_inside_the_grace_still_rings() {
        let mut src = Sources::default();
        alarm(&mut src, 7, 30, "", 0);
        let cfg = Config { grace: 300, ..Config::default() };
        let mut e = Engine::starting_at(ms(local(7, 29, 0)));
        // noticed 4 min 59 s late (a slow wake-up)
        let p = e.poll(&env(local(7, 34, 59)), &cfg, &mut src);
        assert_eq!(p.fires.len(), 1);
        assert_eq!(p.fires[0].kind, Kind::Alarm);
    }

    #[test]
    fn what_was_missed_long_ago_is_forgotten() {
        let mut src = Sources::default();
        alarm(&mut src, 7, 30, "", 127);
        let cfg = Config { missed_window: 12 * 3600, ..Config::default() };
        let mut e = Engine::starting_at(ms(local(7, 0, 0)));
        // off for two days: only the 12 hours before now are looked at, so Monday's and Tuesday's 07:30 are gone and Wednesday's is not due yet
        let p = e.poll(&env(local(7, 0, 0) + 2 * 86_400), &cfg, &mut src);
        assert!(p.fires.is_empty(), "{:?}", p.fires);
    }

    #[test]
    fn a_repeating_alarm_missed_on_several_days_is_one_notice() {
        let mut src = Sources::default();
        alarm(&mut src, 7, 30, "", 127);
        let cfg = Config { missed_window: 48 * 3600, ..Config::default() };
        let mut e = Engine::starting_at(ms(local(7, 0, 0)));
        let p = e.poll(&env(local(7, 0, 0) + 3 * 86_400 + 3600), &cfg, &mut src);
        assert_eq!(p.fires.len(), 1);
        assert_eq!(p.fires[0].kind, Kind::Missed);
    }

    #[test]
    fn the_clock_set_back_rings_nothing_and_does_not_ring_again_later() {
        let mut src = Sources::default();
        alarm(&mut src, 7, 30, "", 127);
        let cfg = Config::default();
        let mut e = Engine::starting_at(ms(local(7, 30, 30)));
        let p = e.poll(&env(local(6, 0, 0)), &cfg, &mut src);
        assert!(p.fires.is_empty());
        assert_eq!(e.last_ms, ms(local(6, 0, 0)));
        // and the alarm still rings at its time, once
        assert_eq!(e.poll(&env(local(7, 30, 0)), &cfg, &mut src).fires.len(), 1);
    }

    #[test]
    fn while_the_clock_app_is_open_it_owns_alarms_and_timers() {
        let mut src = Sources::default();
        let id = alarm(&mut src, 7, 30, "", 0);
        src.timers.start(60, "tea", ms(local(7, 29, 0)));
        let cfg = Config::default();
        let mut e = Engine::starting_at(ms(local(7, 29, 0)));
        let mut en = env(local(7, 31, 0));
        en.clock_running = true;
        let p = e.poll(&en, &cfg, &mut src);
        assert!(p.fires.is_empty() && !p.alarms_changed && !p.timers_changed);
        assert!(src.alarms.get(id).unwrap().enabled, "left exactly as it was");
        assert!(src.timers.any_running());
    }

    #[test]
    fn the_switches_turn_each_kind_off() {
        let mut src = Sources::default();
        alarm(&mut src, 7, 30, "", 0);
        src.timers.start(60, "", ms(local(7, 29, 0)));
        src.events.push(reminder("u1", "Dentist", local(7, 40, 0), 10));
        let cfg = Config { clock_alarms: false, clock_timers: false, calendar_reminders: false, ..Config::default() };
        let mut e = Engine::starting_at(ms(local(7, 29, 0)));
        assert!(e.poll(&env(local(7, 31, 0)), &cfg, &mut src).fires.is_empty());
    }

    #[test]
    fn a_timer_that_ends_rings_with_the_clocks_wording() {
        let mut src = Sources::default();
        let started = ms(local(9, 0, 0));
        let id = src.timers.start(300, "", started).unwrap();
        let id2 = src.timers.start(600, "Pasta", started).unwrap();
        let cfg = Config::default();
        let mut e = Engine::starting_at(started);

        let p = e.poll(&env(local(9, 4, 59)), &cfg, &mut src);
        assert!(p.fires.is_empty() && !p.timers_changed);

        let p = e.poll(&env(local(9, 5, 0)), &cfg, &mut src);
        assert_eq!(p.fires.len(), 1);
        let f = &p.fires[0];
        assert_eq!(f.kind, Kind::Timer);
        assert!(f.ring && p.timers_changed);
        assert_eq!((f.note.app.as_str(), f.note.title.as_str(), f.note.body.as_str()), ("Clock", "Time's up", "5 min"));
        assert_eq!(f.note.urgency, Urgency::Critical);
        assert_eq!(f.note.id.as_deref(), Some(format!("clock-timer-{id}-{}", started / 1000 + 300).as_str()));
        assert_eq!(src.timers.list.iter().find(|t| t.id == id).unwrap().state, timers::State::Done);

        let p = e.poll(&env(local(9, 10, 0)), &cfg, &mut src);
        assert_eq!(p.fires.len(), 1);
        assert_eq!(p.fires[0].note.body, "Pasta");
        assert!(p.fires[0].note.id.as_deref().unwrap().starts_with(&format!("clock-timer-{id2}-")));
        assert!(e.poll(&env(local(9, 11, 0)), &cfg, &mut src).fires.is_empty());
    }

    #[test]
    fn a_timer_that_ended_during_sleep_is_quiet_and_says_how_long_ago() {
        let mut src = Sources::default();
        let started = ms(local(9, 0, 0));
        src.timers.start(300, "Laundry", started);
        let mut e = Engine::starting_at(started);
        let p = e.poll(&env(local(12, 30, 0)), &Config::default(), &mut src);
        assert_eq!(p.fires.len(), 1);
        let f = &p.fires[0];
        assert!(!f.ring);
        assert_eq!(f.note.urgency, Urgency::Normal);
        assert_eq!(f.note.body, "Laundry (ended 3 h ago)");
        assert!(p.timers_changed);
    }

    #[test]
    fn a_paused_timer_does_not_ring() {
        let mut src = Sources::default();
        let started = ms(local(9, 0, 0));
        let id = src.timers.start(300, "", started).unwrap();
        src.timers.pause(id, started + 1000);
        let mut e = Engine::starting_at(started);
        assert!(e.poll(&env(local(9, 20, 0)), &Config::default(), &mut src).fires.is_empty());
    }

    #[test]
    fn a_reminder_is_sent_with_the_calendars_own_id() {
        let mut src = Sources::default();
        let start = local(10, 0, 0);
        let mut ev = reminder("abc@malva", "Dentist", start, 15);
        ev.location = "Main St 4".into();
        src.events.push(ev);
        let cfg = Config::default();
        let mut e = Engine::starting_at(ms(local(9, 40, 0)));

        assert!(e.poll(&env(local(9, 44, 59)), &cfg, &mut src).fires.is_empty());
        let p = e.poll(&env(local(9, 45, 0)), &cfg, &mut src);
        assert_eq!(p.fires.len(), 1);
        let n = &p.fires[0].note;
        assert_eq!(p.fires[0].kind, Kind::Reminder);
        assert!(!p.fires[0].ring);
        assert_eq!((n.app.as_str(), n.title.as_str(), n.body.as_str()), ("Calendar", "Dentist", "Today at 10:00 · Main St 4"));
        assert_eq!(n.icon, "calendar");
        assert_eq!(n.urgency, Urgency::Normal);
        assert_eq!(n.id.as_deref(), Some(format!("calendar-abc@malva-{start}").as_str()));
        assert!(e.poll(&env(local(9, 50, 0)), &cfg, &mut src).fires.is_empty(), "once");
    }

    #[test]
    fn a_reminder_for_something_already_over_is_not_sent() {
        let mut src = Sources::default();
        src.events.push(reminder("old@x", "Standup", local(8, 0, 0), 10)); // ends 09:00
        let mut e = Engine::starting_at(ms(local(7, 0, 0)));
        // woke at 09:30: the reminder was due at 07:50, the event ended at 09:00
        assert!(e.poll(&env(local(9, 30, 0)), &Config::default(), &mut src).fires.is_empty());
    }

    #[test]
    fn a_reminder_missed_while_asleep_still_comes_if_the_event_is_not_over() {
        let mut src = Sources::default();
        src.events.push(reminder("u@x", "Workshop", local(9, 0, 0), 10)); // 09:00-10:00
        let mut e = Engine::starting_at(ms(local(8, 0, 0)));
        let p = e.poll(&env(local(9, 20, 0)), &Config::default(), &mut src);
        assert_eq!(p.fires.len(), 1);
        assert_eq!(p.fires[0].note.body, "Today at 09:00");
    }

    #[test]
    fn a_daily_event_reminds_every_day() {
        let mut src = Sources::default();
        let mut ev = reminder("daily@x", "Standup", local(9, 30, 0), 5);
        ev.rule = Some(Rule::simple(Freq::Daily));
        src.events.push(ev);
        let cfg = Config::default();
        let mut e = Engine::starting_at(ms(local(9, 0, 0)));
        let mut seen = Vec::new();
        for day in 0..3 {
            let off = day * 86_400;
            let p = e.poll(&env(local(9, 26, 0) + off), &cfg, &mut src);
            seen.extend(p.fires.iter().map(|f| f.note.id.clone().unwrap()));
            e.poll(&env(local(9, 40, 0) + off), &cfg, &mut src);
        }
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[1], format!("calendar-daily@x-{}", local(9, 30, 0) + 86_400));
    }

    #[test]
    fn a_reminder_names_tomorrow_and_all_day() {
        let tomorrow = local(0, 0, 0) + 86_400;
        let mut ev = Event::all_day("a@x", "home", "Holiday", tomorrow, 1);
        ev.alarm_min = Some(0);
        assert_eq!(reminder_body(&ev, tomorrow, local(20, 0, 0), false), "Tomorrow, all day");
        let mut timed = Event::new("b@x", "home", "Flight", tomorrow + 3600 * 14 + 1800, tomorrow + 3600 * 16);
        assert_eq!(reminder_body(&timed, timed.start, local(20, 0, 0), true), "Tomorrow at 2:30 PM");
        timed.location = "Gate 4".into();
        let later = local(0, 0, 0) + 3 * 86_400 + 3600 * 9;
        assert_eq!(reminder_body(&timed, later, local(20, 0, 0), false), "Thu 17 Dec at 09:00 · Gate 4");
    }

    #[test]
    fn a_flood_of_reminders_after_a_long_sleep_is_capped() {
        let mut src = Sources::default();
        for i in 0..12 {
            src.events.push(reminder(&format!("e{i}@x"), &format!("Event {i}"), local(11, 0, 0) + i * 60, 30));
        }
        let cfg = Config { max_burst: 3, ..Config::default() };
        let mut e = Engine::starting_at(ms(local(9, 0, 0)));
        let p = e.poll(&env(local(10, 45, 0)), &cfg, &mut src);
        assert_eq!(p.fires.len(), 4);
        assert_eq!(p.fires[0].note.title, "Event 0");
        assert_eq!(p.fires[3].note.title, "9 more reminders");
    }

    #[test]
    fn reminders_come_in_time_order() {
        let mut src = Sources::default();
        src.events.push(reminder("late@x", "Late", local(12, 0, 0), 10));
        src.events.push(reminder("early@x", "Early", local(11, 0, 0), 10));
        let mut e = Engine::starting_at(ms(local(10, 0, 0)));
        let p = e.poll(&env(local(11, 55, 0)), &Config::default(), &mut src);
        let titles: Vec<_> = p.fires.iter().map(|f| f.note.title.as_str()).collect();
        assert_eq!(titles, ["Early", "Late"]);
    }

    #[test]
    fn a_reminder_set_after_the_event_starts_leads_by_zero() {
        let mut src = Sources::default();
        src.events.push(reminder("z@x", "Now", local(10, 0, 0), 0));
        let mut e = Engine::starting_at(ms(local(9, 59, 0)));
        assert_eq!(e.poll(&env(local(10, 0, 1)), &Config::default(), &mut src).fires.len(), 1);
    }

    #[test]
    fn upcoming_lists_everything_soonest_first() {
        let mut src = Sources::default();
        alarm(&mut src, 7, 30, "Wake", 0);
        src.timers.start(45, "Egg", ms(local(7, 0, 0)));
        src.events.push(reminder("u@x", "Dentist", local(7, 45, 0), 5));
        let en = env(local(7, 0, 0));
        let cfg = Config::default();
        let u = upcoming(&en, &cfg, &src, 86_400, 10);
        let got: Vec<_> = u.iter().map(|x| (x.kind, x.label.as_str())).collect();
        assert_eq!(got, [(Kind::Timer, "Egg"), (Kind::Alarm, "Wake"), (Kind::Reminder, "Dentist")]);
        assert_eq!(upcoming(&en, &cfg, &src, 86_400, 2).len(), 2);
        assert_eq!(upcoming(&en, &cfg, &src, 60, 10).len(), 1, "within a minute only the timer");
        let no_timers = Config { clock_timers: false, ..Config::default() };
        assert_eq!(upcoming(&en, &no_timers, &src, 86_400, 10).len(), 2, "a switched-off kind is not listed");
    }

    #[test]
    fn sleeping_wakes_for_the_next_thing_and_never_longer_than_the_cap() {
        let mut src = Sources::default();
        let en = env(local(7, 0, 0));
        let cfg = Config::default();
        assert_eq!(sleep_for(&en, &cfg, &src, 30_000), 30_000, "nothing scheduled");
        alarm(&mut src, 7, 0, "", 0);
        src.alarms.list[0].minute = 0;
        src.alarms.list[0].hour = 7;
        let a = src.alarms.list[0].clone();
        assert!(a.next_fire(en.local()).unwrap() > en.local());
        // the alarm is tomorrow: far away, so the cap decides
        assert_eq!(sleep_for(&en, &cfg, &src, 30_000), 30_000);
        let en = env(local(6, 59, 50));
        let w = sleep_for(&en, &cfg, &src, 30_000);
        assert!((10_000..=10_100).contains(&w), "{w}");
    }

    #[test]
    fn a_timer_the_daemon_will_not_act_on_does_not_keep_it_awake() {
        // an overdue timer, but the Clock app is open (it rings it) or timers are switched off: sleeping the full cap, not 30 ms
        let mut src = Sources::default();
        src.timers.start(1, "", ms(local(7, 0, 0)));
        let cfg = Config::default();
        let mut en = env(local(7, 5, 0));
        assert!(sleep_for(&en, &cfg, &src, 30_000) <= 100, "it is due now and the daemon is the one to ring it");
        en.clock_running = true;
        assert_eq!(sleep_for(&en, &cfg, &src, 30_000), 30_000);
        en.clock_running = false;
        let off = Config { clock_timers: false, ..Config::default() };
        assert_eq!(sleep_for(&en, &off, &src, 30_000), 30_000);
        // reminders still count while the Clock app is open
        src.events.push(reminder("r@x", "Soon", local(7, 5, 20), 0));
        en.clock_running = true;
        let w = sleep_for(&en, &cfg, &src, 30_000);
        assert!((19_000..=20_100).contains(&w), "{w}");
    }

    #[test]
    fn config_reads_the_conf_and_keeps_sane_limits() {
        let c = malva_core::conf::Conf::parse(
            "grace-seconds = 60\nmissed-hours = 99999\nclock-timers = false\nmax-burst = 0\nclock-program = other\n",
        );
        let cfg = Config::from_conf(&c);
        assert_eq!(cfg.grace, 60);
        assert_eq!(cfg.missed_window, 168 * 3600);
        assert!(!cfg.clock_timers && cfg.clock_alarms);
        assert_eq!(cfg.max_burst, 1);
        assert_eq!(cfg.clock_program, "other");
        assert_eq!(Config::from_conf(&malva_core::conf::Conf::parse("")), Config::default());
    }
}
