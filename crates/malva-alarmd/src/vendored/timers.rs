//! Timers: several can run at once. They are kept as the moment they end (Unix milliseconds), so they carry on across a
//! restart of the program, and the logic is told the time instead of reading it.

pub const MAX_TIMERS: usize = 6;
pub const PRESETS: [u32; 6] = [60, 180, 300, 600, 900, 1800];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Running { ends_at: u64 },
    Paused { remaining: u64 },
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timer {
    pub id: u32,
    pub label: String,
    /// What it was set to, in seconds.
    pub total: u32,
    pub state: State,
}

impl Timer {
    pub fn remaining(&self, now: u64) -> u64 {
        match self.state {
            State::Running { ends_at } => ends_at.saturating_sub(now),
            State::Paused { remaining } => remaining,
            State::Done => 0,
        }
    }

    /// 1 when it was just started, 0 when it is done.
    pub fn fraction(&self, now: u64) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        (self.remaining(now) as f32 / (self.total as f32 * 1000.0)).clamp(0.0, 1.0)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timers {
    pub list: Vec<Timer>,
    next_id: u32,
}

impl Timers {
    /// Starts a timer of `secs` seconds. None for no time or when there are too many.
    pub fn start(&mut self, secs: u32, label: &str, now: u64) -> Option<u32> {
        if secs == 0 || self.list.len() >= MAX_TIMERS {
            return None;
        }
        self.next_id = self
            .next_id
            .max(self.list.iter().map(|t| t.id + 1).max().unwrap_or(1));
        let id = self.next_id;
        self.next_id += 1;
        self.list.push(Timer {
            id,
            label: label.trim().to_string(),
            total: secs,
            state: State::Running {
                ends_at: now + secs as u64 * 1000,
            },
        });
        Some(id)
    }

    fn get_mut(&mut self, id: u32) -> Option<&mut Timer> {
        self.list.iter_mut().find(|t| t.id == id)
    }

    pub fn pause(&mut self, id: u32, now: u64) {
        if let Some(t) = self.get_mut(id) {
            if let State::Running { ends_at } = t.state {
                t.state = State::Paused {
                    remaining: ends_at.saturating_sub(now),
                };
            }
        }
    }

    pub fn resume(&mut self, id: u32, now: u64) {
        if let Some(t) = self.get_mut(id) {
            if let State::Paused { remaining } = t.state {
                t.state = State::Running {
                    ends_at: now + remaining,
                };
            }
        }
    }

    /// Back to the full time, running.
    pub fn restart(&mut self, id: u32, now: u64) {
        if let Some(t) = self.get_mut(id) {
            t.state = State::Running {
                ends_at: now + t.total as u64 * 1000,
            };
        }
    }

    pub fn remove(&mut self, id: u32) {
        self.list.retain(|t| t.id != id);
    }

    pub fn any_running(&self) -> bool {
        self.list
            .iter()
            .any(|t| matches!(t.state, State::Running { .. }))
    }

    /// Marks the timers that ran out as done and returns them (once each).
    pub fn tick(&mut self, now: u64) -> Vec<Timer> {
        let mut out = Vec::new();
        for t in &mut self.list {
            if let State::Running { ends_at } = t.state {
                if ends_at <= now {
                    t.state = State::Done;
                    out.push(t.clone());
                }
            }
        }
        out
    }

    pub fn parse(text: &str) -> Timers {
        let mut t = Timers::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let p: Vec<&str> = line.splitn(5, '|').collect();
            if p.len() < 5 {
                continue;
            }
            let (Ok(id), Ok(total), Ok(value)) = (
                p[0].parse::<u32>(),
                p[2].parse::<u32>(),
                p[4].parse::<u64>(),
            ) else {
                continue;
            };
            let state = match p[3] {
                "running" => State::Running { ends_at: value },
                "paused" => State::Paused { remaining: value },
                "done" => State::Done,
                _ => continue,
            };
            if total == 0 || t.list.iter().any(|x| x.id == id) || t.list.len() >= MAX_TIMERS {
                continue;
            }
            t.next_id = t.next_id.max(id + 1);
            t.list.push(Timer {
                id,
                label: p[1].replace('\u{1}', "|"),
                total,
                state,
            });
        }
        t
    }

    pub fn format(&self) -> String {
        let mut o = String::from("# Malva Clock: the timers, `id|label|seconds|state|value` (value: the end as Unix ms, or what remains in ms)\n");
        for t in &self.list {
            let (s, v) = match t.state {
                State::Running { ends_at } => ("running", ends_at),
                State::Paused { remaining } => ("paused", remaining),
                State::Done => ("done", 0),
            };
            o.push_str(&format!(
                "{}|{}|{}|{}|{}\n",
                t.id,
                t.label.replace('|', "\u{1}").replace('\n', " "),
                t.total,
                s,
                v
            ));
        }
        o
    }
}

/// `4:59`, `59`, `1:02:03`: what a countdown shows for `ms` left (a started second counts).
pub fn countdown(ms: u64) -> String {
    let s = ms.div_ceil(1000);
    let (h, m, sec) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

/// A duration as words: `1 min`, `90 min`, `1 h 30 min`, `45 s`.
pub fn words(secs: u32) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let mut p = Vec::new();
    if h > 0 {
        p.push(format!("{h} h"));
    }
    if m > 0 {
        p.push(format!("{m} min"));
    }
    if s > 0 || p.is_empty() {
        p.push(format!("{s} s"));
    }
    p.join(" ")
}

/// Hours, minutes and seconds typed in the three fields; empty counts as 0. None when something is not a number or when the total is 0.
pub fn from_fields(h: &str, m: &str, s: &str) -> Option<u32> {
    let n = |t: &str| -> Option<u32> {
        let t = t.trim();
        if t.is_empty() {
            Some(0)
        } else {
            t.parse::<u32>().ok().filter(|v| *v < 100_000)
        }
    };
    let total = n(h)?
        .checked_mul(3600)?
        .checked_add(n(m)?.checked_mul(60)?)?
        .checked_add(n(s)?)?;
    (total > 0 && total <= 99 * 3600 + 59 * 60 + 59).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_text() {
        assert_eq!(countdown(0), "0:00");
        assert_eq!(countdown(1), "0:01");
        assert_eq!(countdown(59_000), "0:59");
        assert_eq!(countdown(300_000), "5:00");
        assert_eq!(countdown(299_001), "5:00");
        assert_eq!(countdown(3_723_000), "1:02:03");
        assert_eq!(words(60), "1 min");
        assert_eq!(words(5400), "1 h 30 min");
        assert_eq!(words(45), "45 s");
        assert_eq!(words(0), "0 s");
        assert_eq!(words(3661), "1 h 1 min 1 s");
    }

    #[test]
    fn typed_fields() {
        assert_eq!(from_fields("", "5", ""), Some(300));
        assert_eq!(from_fields("1", "30", "15"), Some(5415));
        assert_eq!(from_fields(" 0 ", "0", "10"), Some(10));
        assert_eq!(from_fields("0", "0", "0"), None);
        assert_eq!(from_fields("", "", ""), None);
        assert_eq!(from_fields("x", "1", ""), None);
        assert_eq!(from_fields("-1", "1", ""), None);
        assert_eq!(from_fields("100", "0", "0"), None);
        assert_eq!(from_fields("0", "90", "0"), Some(5400)); // 90 minutes is fine
        assert_eq!(from_fields("99999", "99999", "99999"), None);
    }

    #[test]
    fn runs_pauses_resumes_and_finishes() {
        let mut t = Timers::default();
        let id = t.start(10, " Tea ", 1000).unwrap();
        assert_eq!(t.list[0].label, "Tea");
        assert_eq!(t.list[0].remaining(4000), 7000);
        assert!((t.list[0].fraction(6000) - 0.5).abs() < 1e-6);
        t.pause(id, 6000);
        assert_eq!(t.list[0].remaining(999_999), 5000);
        assert!(!t.any_running());
        t.resume(id, 20_000);
        assert!(t.any_running());
        assert!(t.tick(24_999).is_empty());
        let done = t.tick(25_000);
        assert_eq!(done.len(), 1);
        assert_eq!(t.list[0].state, State::Done);
        assert!(t.tick(99_999).is_empty()); // reported once
        t.restart(id, 30_000);
        assert_eq!(t.list[0].remaining(30_000), 10_000);
        t.remove(id);
        assert!(t.list.is_empty());
    }

    #[test]
    fn limits() {
        let mut t = Timers::default();
        assert!(t.start(0, "", 0).is_none());
        for _ in 0..MAX_TIMERS {
            assert!(t.start(5, "", 0).is_some());
        }
        assert!(t.start(5, "", 0).is_none());
        let ids: Vec<u32> = t.list.iter().map(|x| x.id).collect();
        let mut sorted = ids.clone();
        sorted.dedup();
        assert_eq!(ids, sorted);
    }

    #[test]
    fn the_file_round_trips_and_carries_on() {
        let mut t = Timers::default();
        let a = t.start(600, "Pasta | the good one", 1_000_000).unwrap();
        let b = t.start(60, "", 1_000_000).unwrap();
        t.pause(b, 1_020_000);
        let c = t.start(5, "x", 1_000_000).unwrap();
        t.tick(2_000_000);
        let again = Timers::parse(&t.format());
        assert_eq!(again, t);
        assert_eq!(again.list[0].label, "Pasta | the good one");
        assert!(matches!(
            again.list[1].state,
            State::Paused { remaining: 40_000 }
        ));
        assert_eq!(again.list[2].state, State::Done);
        let _ = (a, c);
    }

    #[test]
    fn a_timer_that_ended_while_closed_rings_when_the_program_comes_back() {
        let mut t = Timers::default();
        t.start(30, "Eggs", 1_000_000);
        let saved = t.format();
        let mut back = Timers::parse(&saved);
        let rang = back.tick(1_000_000 + 45_000);
        assert_eq!(rang.len(), 1);
        assert_eq!(rang[0].label, "Eggs");
    }

    #[test]
    fn a_damaged_file_is_skipped_line_by_line() {
        let t = Timers::parse("# c\nnonsense\n1|a|60|running|99\n1|dup|60|running|99\n2|b|0|running|1\n3|c|60|sleeping|1\nx|d|60|done|0\n4|e|30|done|0\n");
        assert_eq!(t.list.iter().map(|x| x.id).collect::<Vec<_>>(), [1, 4]);
    }
}
