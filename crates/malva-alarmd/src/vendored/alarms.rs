//! Alarms: a time of day, the days it repeats on, a label. Which one rings next, which are due, snoozing, and the file they are kept in.
//! Times are wall-clock times in local seconds (`civil::local_now`), like the calendar's.

use crate::civil::{self, Date, SECS_PER_DAY};

pub const MON_FRI: u8 = 0b001_1111;
pub const SAT_SUN: u8 = 0b110_0000;
pub const EVERY_DAY: u8 = 0b111_1111;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alarm {
    pub id: u32,
    pub hour: u8,
    pub minute: u8,
    pub label: String,
    /// Bit 0 Monday ... bit 6 Sunday. No bits: rings once, then switches itself off.
    pub days: u8,
    pub enabled: bool,
    pub snooze: bool,
}

impl Alarm {
    pub fn new(id: u32, hour: u8, minute: u8) -> Alarm {
        Alarm {
            id,
            hour: hour % 24,
            minute: minute % 60,
            label: String::new(),
            days: 0,
            enabled: true,
            snooze: true,
        }
    }

    pub fn minute_of_day(&self) -> u32 {
        self.hour as u32 * 60 + self.minute as u32
    }

    /// The next time it rings: the first moment after `now` (local seconds) that is its time of day on a day it is set for.
    pub fn next_fire(&self, now: i64) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        let today = Date::from_days(now.div_euclid(SECS_PER_DAY));
        for ahead in 0..8 {
            let day = today.add_days(ahead);
            if self.days != 0 && self.days & (1 << day.weekday()) == 0 {
                continue;
            }
            let at = civil::to_secs(day, self.hour as u32, self.minute as u32, 0);
            if at > now {
                return Some(at);
            }
        }
        None
    }

    /// `Once`, `Every day`, `Weekdays`, `Weekends`, or the days: `Mon, Wed, Fri`.
    pub fn days_text(&self) -> String {
        match self.days {
            0 => "Once".into(),
            EVERY_DAY => "Every day".into(),
            MON_FRI => "Weekdays".into(),
            SAT_SUN => "Weekends".into(),
            d => (0..7)
                .filter(|i| d & (1 << i) != 0)
                .map(|i| civil::WEEKDAY_SHORT[i])
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// The line under the time: the label, then the days (`Work, Weekdays`).
    pub fn subtitle(&self) -> String {
        if self.label.trim().is_empty() {
            self.days_text()
        } else {
            format!("{}, {}", self.label.trim(), self.days_text())
        }
    }
}

/// `in 7 h 20 min`, `in 3 min`, `in 1 day 2 h`, `in less than a minute`.
pub fn until_text(secs: i64) -> String {
    let m = (secs.max(0) + 59) / 60; // a started minute counts: at 59 s it is still "in 1 min"
    if secs <= 0 || m == 0 {
        return "now".into();
    }
    let (d, h, mi) = (m / 1440, m % 1440 / 60, m % 60);
    let mut parts = Vec::new();
    if d > 0 {
        parts.push(format!("{d} day{}", if d == 1 { "" } else { "s" }));
    }
    if h > 0 {
        parts.push(format!("{h} h"));
    }
    if mi > 0 && d == 0 {
        parts.push(format!("{mi} min"));
    }
    format!("in {}", parts.join(" "))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Alarms {
    pub list: Vec<Alarm>,
    next_id: u32,
}

/// An alarm that is ringing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ring {
    pub alarm: u32,
    pub label: String,
    pub hour: u8,
    pub minute: u8,
    pub snooze: bool,
}

impl Alarms {
    pub fn add(&mut self, mut a: Alarm) -> u32 {
        self.next_id = self
            .next_id
            .max(self.list.iter().map(|x| x.id + 1).max().unwrap_or(1));
        a.id = self.next_id;
        self.next_id += 1;
        let id = a.id;
        self.list.push(a);
        self.sort();
        id
    }

    pub fn get(&self, id: u32) -> Option<&Alarm> {
        self.list.iter().find(|a| a.id == id)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Alarm> {
        self.list.iter_mut().find(|a| a.id == id)
    }

    pub fn remove(&mut self, id: u32) {
        self.list.retain(|a| a.id != id);
    }

    /// Replaces an alarm with the same id (the editor's Save), keeping the list in time order.
    pub fn update(&mut self, a: Alarm) {
        if let Some(x) = self.get_mut(a.id) {
            *x = a;
            self.sort();
        }
    }

    pub fn sort(&mut self) {
        self.list.sort_by_key(|a| (a.minute_of_day(), a.id));
    }

    /// The alarm that rings first, and when (local seconds).
    pub fn next(&self, now: i64) -> Option<(u32, i64)> {
        self.list
            .iter()
            .filter_map(|a| a.next_fire(now).map(|t| (a.id, t)))
            .min_by_key(|(_, t)| *t)
    }

    /// The alarms whose moment passed in `(from, to]`; a one-time alarm is switched off. A moment more than `grace` seconds
    /// before `to` is let go: an alarm missed while the computer slept for an hour is not a useful thing to ring.
    pub fn due(&mut self, from: i64, to: i64, grace: i64) -> Vec<Ring> {
        let from = from.max(to - grace);
        let mut out = Vec::new();
        for a in &mut self.list {
            if !a.enabled {
                continue;
            }
            if let Some(t) = a.next_fire(from) {
                if t <= to {
                    out.push(Ring {
                        alarm: a.id,
                        label: a.label.clone(),
                        hour: a.hour,
                        minute: a.minute,
                        snooze: a.snooze,
                    });
                    if a.days == 0 {
                        a.enabled = false;
                    }
                }
            }
        }
        out
    }

    pub fn parse(text: &str) -> Alarms {
        let mut a = Alarms::default();
        let mut cur: Option<Alarm> = None;
        let flush = |cur: &mut Option<Alarm>, a: &mut Alarms| {
            if let Some(x) = cur.take() {
                a.next_id = a.next_id.max(x.id + 1);
                a.list.push(x);
            }
        };
        for line in text.lines() {
            let line = line.trim();
            if line == "[alarm]" {
                flush(&mut cur, &mut a);
                cur = Some(Alarm::new(a.next_id.max(1), 7, 0));
                continue;
            }
            let (Some(x), Some((k, v))) = (cur.as_mut(), line.split_once('=')) else {
                continue;
            };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "id" => x.id = v.parse().unwrap_or(x.id),
                "time" => {
                    if let Some((h, m)) = v.split_once(':') {
                        if let (Ok(h), Ok(m)) = (h.parse::<u8>(), m.parse::<u8>()) {
                            if h < 24 && m < 60 {
                                x.hour = h;
                                x.minute = m;
                            }
                        }
                    }
                }
                "label" => x.label = unescape(v),
                "days" => x.days = v.parse::<u8>().map(|d| d & EVERY_DAY).unwrap_or(0),
                "enabled" => x.enabled = v == "true",
                "snooze" => x.snooze = v != "false",
                _ => {}
            }
        }
        flush(&mut cur, &mut a);
        // ids must be unique: a hand-edited file may repeat one
        let mut seen = Vec::new();
        for x in &mut a.list {
            if seen.contains(&x.id) {
                x.id = a.next_id;
                a.next_id += 1;
            }
            seen.push(x.id);
        }
        a.sort();
        a
    }

    pub fn format(&self) -> String {
        let mut o = String::from("# Malva Clock: the alarms. `days` is a bit set, Monday = 1 ... Sunday = 64; 0 rings once.\n");
        for a in &self.list {
            o.push_str(&format!(
                "[alarm]\nid={}\ntime={:02}:{:02}\nlabel={}\ndays={}\nenabled={}\nsnooze={}\n",
                a.id,
                a.hour,
                a.minute,
                escape(&a.label),
                a.days,
                a.enabled,
                a.snooze
            ));
        }
        o
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

fn unescape(s: &str) -> String {
    let mut o = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => o.push('\n'),
                Some(x) => o.push(x),
                None => {}
            }
        } else {
            o.push(c);
        }
    }
    o
}

/// A snoozed alarm: rings again at `at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snoozed {
    pub ring: Ring,
    pub at: i64,
}

/// What rings now and what is waiting to ring again. The window shows the first of `ringing`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scheduler {
    pub ringing: Vec<Ring>,
    pub snoozed: Vec<Snoozed>,
}

impl Scheduler {
    /// New rings since the last look: alarms that came due, snoozed ones whose time came. Returns how many are new.
    pub fn poll(&mut self, alarms: &mut Alarms, from: i64, to: i64, grace: i64) -> usize {
        let mut fresh = alarms.due(from, to, grace);
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.snoozed)
            .into_iter()
            .partition(|s| s.at <= to);
        self.snoozed = waiting;
        fresh.extend(ready.into_iter().map(|s| s.ring));
        let mut n = 0;
        for r in fresh {
            if !self.ringing.contains(&r) {
                self.ringing.push(r);
                n += 1;
            }
        }
        n
    }

    /// Silences the first ringing alarm and has it ring again in `minutes`.
    pub fn snooze(&mut self, now: i64, minutes: u32) -> Option<Ring> {
        if self.ringing.is_empty() {
            return None;
        }
        let r = self.ringing.remove(0);
        self.snoozed.push(Snoozed {
            ring: r.clone(),
            at: now + minutes as i64 * 60,
        });
        Some(r)
    }

    pub fn stop(&mut self) -> Option<Ring> {
        if self.ringing.is_empty() {
            None
        } else {
            Some(self.ringing.remove(0))
        }
    }

    pub fn stop_all(&mut self) {
        self.ringing.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        civil::to_secs(Date::new(y, m, d), h, mi, s)
    }

    #[test]
    fn once_rings_today_or_tomorrow() {
        let a = Alarm::new(1, 7, 30);
        assert_eq!(
            a.next_fire(at(2024, 6, 5, 7, 0, 0)),
            Some(at(2024, 6, 5, 7, 30, 0))
        );
        assert_eq!(
            a.next_fire(at(2024, 6, 5, 7, 30, 0)),
            Some(at(2024, 6, 6, 7, 30, 0))
        ); // strictly after
        assert_eq!(
            a.next_fire(at(2024, 6, 5, 22, 0, 0)),
            Some(at(2024, 6, 6, 7, 30, 0))
        );
        let mut off = a.clone();
        off.enabled = false;
        assert_eq!(off.next_fire(0), None);
    }

    #[test]
    fn repeating_finds_the_next_day_it_is_set_for() {
        let mut a = Alarm::new(1, 6, 45);
        a.days = MON_FRI;
        // 2024-06-07 is a Friday; after it rings the next is Monday the 10th
        assert_eq!(
            a.next_fire(at(2024, 6, 7, 7, 0, 0)),
            Some(at(2024, 6, 10, 6, 45, 0))
        );
        assert_eq!(
            a.next_fire(at(2024, 6, 8, 12, 0, 0)),
            Some(at(2024, 6, 10, 6, 45, 0))
        ); // a Saturday
        assert_eq!(
            a.next_fire(at(2024, 6, 7, 6, 0, 0)),
            Some(at(2024, 6, 7, 6, 45, 0))
        );
        a.days = 1 << 2; // Wednesdays only
        assert_eq!(
            a.next_fire(at(2024, 6, 5, 6, 45, 0)),
            Some(at(2024, 6, 12, 6, 45, 0))
        );
        a.days = 1 << 6;
        assert_eq!(
            a.next_fire(at(2024, 6, 5, 0, 0, 0)),
            Some(at(2024, 6, 9, 6, 45, 0))
        );
    }

    #[test]
    fn the_words() {
        let mut a = Alarm::new(1, 9, 0);
        assert_eq!(a.days_text(), "Once");
        a.days = EVERY_DAY;
        assert_eq!(a.days_text(), "Every day");
        a.days = MON_FRI;
        assert_eq!(a.days_text(), "Weekdays");
        a.days = SAT_SUN;
        assert_eq!(a.days_text(), "Weekends");
        a.days = 0b101_0001;
        assert_eq!(a.days_text(), "Mon, Fri, Sun");
        assert_eq!(a.subtitle(), "Mon, Fri, Sun");
        a.label = " Gym ".into();
        assert_eq!(a.subtitle(), "Gym, Mon, Fri, Sun");
        assert_eq!(until_text(0), "now");
        assert_eq!(until_text(30), "in 1 min");
        assert_eq!(until_text(61), "in 2 min");
        assert_eq!(until_text(3600), "in 1 h");
        assert_eq!(until_text(7 * 3600 + 20 * 60), "in 7 h 20 min");
        assert_eq!(until_text(86400 + 2 * 3600 + 5 * 60), "in 1 day 2 h");
        assert_eq!(until_text(3 * 86400), "in 3 days");
    }

    #[test]
    fn due_alarms_ring_once_and_a_one_time_alarm_switches_off() {
        let mut al = Alarms::default();
        let id = al.add(Alarm::new(0, 7, 0));
        let mut daily = Alarm::new(0, 7, 0);
        daily.days = EVERY_DAY;
        let did = al.add(daily);
        let rings = al.due(at(2024, 6, 5, 6, 59, 58), at(2024, 6, 5, 7, 0, 1), 300);
        assert_eq!(rings.len(), 2);
        assert!(!al.get(id).unwrap().enabled);
        assert!(al.get(did).unwrap().enabled);
        // looking again over the same stretch finds nothing new for the daily one only if we move on
        assert!(al
            .due(at(2024, 6, 5, 7, 0, 1), at(2024, 6, 5, 7, 0, 5), 300)
            .is_empty());
    }

    #[test]
    fn a_long_sleep_does_not_ring_old_alarms() {
        let mut al = Alarms::default();
        al.add(Alarm::new(0, 7, 0));
        // the computer slept from 06:00 to 09:00: 07:00 is two hours old
        assert!(al
            .due(at(2024, 6, 5, 6, 0, 0), at(2024, 6, 5, 9, 0, 0), 300)
            .is_empty());
        // but woke at 07:03: within the five minutes' grace
        assert_eq!(
            al.due(at(2024, 6, 5, 6, 0, 0), at(2024, 6, 5, 7, 3, 0), 300)
                .len(),
            1
        );
    }

    #[test]
    fn the_next_one_to_ring() {
        let mut al = Alarms::default();
        let a = al.add(Alarm::new(0, 8, 0));
        let b = al.add(Alarm::new(0, 6, 0));
        let now = at(2024, 6, 5, 5, 0, 0);
        assert_eq!(al.next(now), Some((b, at(2024, 6, 5, 6, 0, 0))));
        al.get_mut(b).unwrap().enabled = false;
        assert_eq!(al.next(now), Some((a, at(2024, 6, 5, 8, 0, 0))));
        al.get_mut(a).unwrap().enabled = false;
        assert_eq!(al.next(now), None);
    }

    #[test]
    fn ids_are_kept_unique_and_the_list_stays_in_time_order() {
        let mut al = Alarms::default();
        let a = al.add(Alarm::new(99, 9, 0));
        let b = al.add(Alarm::new(99, 7, 0));
        assert_ne!(a, b);
        assert_eq!(al.list[0].id, b);
        let mut moved = al.get(b).unwrap().clone();
        moved.hour = 10;
        al.update(moved);
        assert_eq!(al.list[1].id, b);
        al.remove(a);
        assert_eq!(al.list.len(), 1);
        al.update(Alarm::new(12345, 1, 1)); // no such alarm: nothing happens
        assert_eq!(al.list.len(), 1);
    }

    #[test]
    fn the_file_round_trips() {
        let mut al = Alarms::default();
        let mut a = Alarm::new(0, 6, 5);
        a.label = "Gym\nand a \\ slash".into();
        a.days = MON_FRI;
        a.snooze = false;
        al.add(a);
        let mut b = Alarm::new(0, 23, 59);
        b.enabled = false;
        al.add(b);
        let again = Alarms::parse(&al.format());
        assert_eq!(again.list, al.list);
        // new alarms after a reload do not reuse an id
        let mut again = again;
        let c = again.add(Alarm::new(0, 1, 0));
        assert!(al.list.iter().all(|x| x.id != c));
    }

    #[test]
    fn a_hand_edited_file_is_taken_gently() {
        let al = Alarms::parse("junk\n[alarm]\nid=4\ntime=25:00\ndays=300\nenabled=maybe\nlabel=x\n[alarm]\nid=4\ntime=7:5\nbogus line\n");
        assert_eq!(al.list.len(), 2);
        assert_ne!(al.list[0].id, al.list[1].id);
        let first = al.list.iter().find(|a| a.label == "x").unwrap();
        assert_eq!((first.hour, first.minute), (7, 0)); // the bad time is ignored
        assert_eq!(first.days, 0); // 300 is no set of seven days: the alarm rings once
        assert!(!first.enabled);
        let second = al.list.iter().find(|a| a.label != "x").unwrap();
        assert_eq!((second.hour, second.minute), (7, 5));
    }

    #[test]
    fn ringing_snoozing_and_stopping() {
        let mut al = Alarms::default();
        al.add(Alarm::new(0, 7, 0));
        let mut s = Scheduler::default();
        let t0 = at(2024, 6, 5, 7, 0, 2);
        assert_eq!(s.poll(&mut al, t0 - 4, t0, 300), 1);
        assert_eq!(s.ringing.len(), 1);
        let r = s.snooze(t0 + 1, 9).unwrap();
        assert_eq!((r.hour, r.minute), (7, 0));
        assert!(s.ringing.is_empty());
        assert_eq!(s.poll(&mut al, t0, t0 + 300, 600), 0); // not yet
        assert_eq!(s.poll(&mut al, t0 + 300, t0 + 9 * 60 + 2, 600), 1);
        assert_eq!(s.stop().unwrap().alarm, r.alarm);
        assert!(s.stop().is_none());
        assert!(s.snooze(0, 5).is_none());
        // the same alarm ringing twice is shown once
        s.ringing.push(r.clone());
        let before = s.ringing.len();
        s.snoozed.push(Snoozed { ring: r, at: 0 });
        assert_eq!(s.poll(&mut al, 0, 1, 1), 0);
        assert_eq!(s.ringing.len(), before);
        s.stop_all();
        assert!(s.ringing.is_empty());
    }
}
