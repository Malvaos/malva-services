//! The timing of the idle chain, as plain functions of the settings, the compositor's report and the clock (passed in, so the
//! tests do not wait).
//!
//! The compositor knows one idle time: after `idle-timeout MS` without input its `info` says `idled: true`, and the first input
//! sets it back to `false`. The chain is made from that one flag. The compositor is given the *smallest* of the stages'
//! times; when it reports idle, that much idleness has already passed, and each later stage fires when its time (counted from
//! the last input) is reached, measured with the daemon's own clock from the moment the flag was seen.

use std::time::{Duration, Instant};

use malva_core::settings::Snapshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    Dim,
    Blank,
    Lock,
    Suspend,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Dim => "dim",
            Stage::Blank => "blank",
            Stage::Lock => "lock",
            Stage::Suspend => "suspend",
        }
    }
}

/// Seconds of idleness for each stage; 0 is never.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub dim: u64,
    pub blank: u64,
    pub lock: u64,
    pub suspend: u64,
}

impl Plan {
    /// `suspend_minutes` is the one for the power source the computer is on right now.
    pub fn from_settings(s: &Snapshot, suspend_minutes: u64) -> Plan {
        let secs = |k: &str| s.int(k).max(0) as u64;
        Plan { dim: secs("session.idle-dim-seconds"), blank: secs("session.idle-blank-seconds"), lock: secs("session.idle-lock-seconds"), suspend: suspend_minutes * 60 }
    }

    fn at(&self, st: Stage) -> u64 {
        match st {
            Stage::Dim => self.dim,
            Stage::Blank => self.blank,
            Stage::Lock => self.lock,
            Stage::Suspend => self.suspend,
        }
    }

    /// The stages that are on, earliest first (the same time: dim before blank before lock before suspend).
    pub fn stages(&self) -> Vec<(u64, Stage)> {
        let mut v: Vec<(u64, Stage)> = [Stage::Dim, Stage::Blank, Stage::Lock, Stage::Suspend].into_iter().filter(|s| self.at(*s) > 0).map(|s| (self.at(s), s)).collect();
        v.sort();
        v
    }

    /// What the compositor is told: the smallest time, in milliseconds (`None`: nothing is on, so `idle-timeout off`).
    pub fn compositor_timeout_ms(&self) -> Option<u64> {
        self.stages().first().map(|(s, _)| s * 1000)
    }
}

/// The minutes of idleness before suspending, for the power source in use. The two settings are only told apart when they
/// differ; when the power source is not known, mains is assumed (the less eager of the two defaults).
pub fn suspend_minutes(s: &Snapshot, on_battery: Option<bool>) -> u64 {
    let (bat, ac) = (s.int("power.sleep-on-battery-minutes").max(0) as u64, s.int("power.sleep-on-ac-minutes").max(0) as u64);
    if on_battery == Some(true) {
        bat
    } else {
        ac
    }
}

/// True when the two suspend times differ, so it matters which power source is in use.
pub fn suspend_depends_on_power(s: &Snapshot) -> bool {
    s.int("power.sleep-on-battery-minutes") != s.int("power.sleep-on-ac-minutes")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    Fire(Stage),
    /// Input came (or something asked the screen to stay awake): bring back what dim and blank took.
    Wake,
}

/// Which stages have fired during the idle period that is going on.
#[derive(Debug, Default)]
pub struct Chain {
    idle_since: Option<Instant>,
    fired: Vec<Stage>,
}

impl Chain {
    pub fn fired(&self) -> &[Stage] {
        &self.fired
    }

    /// The deepest stage that has fired.
    pub fn stage(&self) -> Option<Stage> {
        self.fired.iter().max().copied()
    }

    pub fn active(&self) -> bool {
        self.idle_since.is_some()
    }

    /// Back to "not idle". A `Wake` is returned when anything had happened, so what was dimmed is brought back.
    pub fn reset(&mut self) -> Vec<Act> {
        let was = self.idle_since.take().is_some();
        self.fired.clear();
        if was {
            vec![Act::Wake]
        } else {
            Vec::new()
        }
    }

    /// One look at the compositor. `timeout_ms` is the idle time the compositor was given (what was already idle when it said
    /// so); `idled` is its report; `inhibited` is true while anything asks for the screen to stay awake.
    pub fn step(&mut self, now: Instant, plan: &Plan, timeout_ms: u64, idled: bool, inhibited: bool) -> Vec<Act> {
        if !idled || inhibited {
            return self.reset();
        }
        let since = *self.idle_since.get_or_insert(now);
        let idle_for = Duration::from_millis(timeout_ms) + now.saturating_duration_since(since);
        let mut acts = Vec::new();
        for (secs, st) in plan.stages() {
            if Duration::from_secs(secs) <= idle_for && !self.fired.contains(&st) {
                self.fired.push(st);
                acts.push(Act::Fire(st));
            }
        }
        acts
    }
}

/// The logind inhibitors (`what, who, why, mode, uid, pid`) that keep the screen awake: a `block` on `idle` (what
/// `systemd-inhibit --what=idle` and many players take) by this user, other than this daemon's own. Returns `who: why`.
pub fn idle_blockers(list: &[(String, String, String, String, u32, u32)], uid: u32, own_pid: u32) -> Vec<(String, String)> {
    list.iter()
        .filter(|(what, _, _, mode, u, pid)| what.split(':').any(|w| w == "idle") && mode == "block" && *u == uid && *pid != own_pid)
        .map(|(_, who, why, ..)| (who.clone(), why.clone()))
        .collect()
}

/// The lock program's command line: split at spaces (no shell), the first word is the program.
pub fn parse_command(s: &str) -> Result<Vec<String>, String> {
    let v: Vec<String> = s.split_whitespace().map(str::to_string).collect();
    if v.is_empty() {
        Err("the lock command is empty".into())
    } else {
        Ok(v)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdleState {
    /// The compositor answers.
    pub comp: bool,
    /// The compositor says there was no input for the idle time.
    pub idle: bool,
    pub locked: bool,
    pub inhibited: bool,
    pub stage: Option<Stage>,
    /// What the compositor was told (`None`: off).
    pub timeout_ms: Option<u64>,
}

fn yn(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

fn stage_name(s: Option<Stage>) -> &'static str {
    s.map(Stage::name).unwrap_or("none")
}

impl IdleState {
    pub fn snapshot_events(&self) -> Vec<Vec<String>> {
        use malva_bus::event;
        vec![
            event("compositor", &[yn(self.comp)]),
            event("idle", &[yn(self.idle)]),
            event("stage", &[stage_name(self.stage)]),
            event("locked", &[yn(self.locked)]),
            event("inhibited", &[yn(self.inhibited)]),
        ]
    }
}

pub fn diff(old: &IdleState, new: &IdleState) -> Vec<Vec<String>> {
    use malva_bus::event;
    let mut v = Vec::new();
    if old.comp != new.comp {
        v.push(event("compositor", &[yn(new.comp)]));
    }
    if old.idle != new.idle {
        v.push(event("idle", &[yn(new.idle)]));
    }
    if old.stage != new.stage {
        v.push(event("stage", &[stage_name(new.stage)]));
    }
    if old.locked != new.locked {
        v.push(event("locked", &[yn(new.locked)]));
    }
    if old.inhibited != new.inhibited {
        v.push(event("inhibited", &[yn(new.inhibited)]));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(pairs: &[(&str, &str)]) -> Snapshot {
        Snapshot::parse(&pairs.iter().map(|(k, v)| format!("{k} = {v}\n")).collect::<String>())
    }

    fn plan(dim: u64, blank: u64, lock: u64, suspend: u64) -> Plan {
        Plan { dim, blank, lock, suspend }
    }

    #[test]
    fn the_plan_comes_from_the_settings_and_the_compositor_gets_the_smallest_time() {
        let p = Plan::from_settings(&snap(&[]), 15);
        assert_eq!(p, plan(300, 0, 600, 900), "the defaults: dim 5 minutes, never blank, lock 10 minutes");
        assert_eq!(p.compositor_timeout_ms(), Some(300_000));
        let p = Plan::from_settings(&snap(&[("session.idle-dim-seconds", "0"), ("session.idle-blank-seconds", "45"), ("session.idle-lock-seconds", "90")]), 0);
        assert_eq!(p.compositor_timeout_ms(), Some(45_000), "dim is off, blank is the first stage");
        assert_eq!(Plan::from_settings(&snap(&[("session.idle-dim-seconds", "0"), ("session.idle-lock-seconds", "0")]), 0).compositor_timeout_ms(), None);
    }

    #[test]
    fn stages_are_ordered_by_time_and_a_tie_goes_dim_blank_lock_suspend() {
        assert_eq!(plan(60, 30, 0, 0).stages(), vec![(30, Stage::Blank), (60, Stage::Dim)], "whatever order they were configured in");
        assert_eq!(plan(60, 60, 60, 60).stages().iter().map(|s| s.1).collect::<Vec<_>>(), vec![Stage::Dim, Stage::Blank, Stage::Lock, Stage::Suspend]);
        assert!(plan(0, 0, 0, 0).stages().is_empty());
    }

    #[test]
    fn the_suspend_time_is_the_one_for_the_power_source() {
        let s = snap(&[("power.sleep-on-battery-minutes", "10"), ("power.sleep-on-ac-minutes", "30")]);
        assert_eq!(suspend_minutes(&s, Some(true)), 10);
        assert_eq!(suspend_minutes(&s, Some(false)), 30);
        assert_eq!(suspend_minutes(&s, None), 30, "unknown counts as mains");
        assert_eq!(suspend_minutes(&snap(&[]), Some(false)), 0, "mains: never, by default");
        assert_eq!(suspend_minutes(&snap(&[]), Some(true)), 15);
    }

    #[test]
    fn each_stage_fires_once_at_its_time_counted_from_the_last_input() {
        let t0 = Instant::now();
        let p = plan(60, 120, 300, 0);
        let mut c = Chain::default();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // not idle: nothing
        assert!(c.step(at(0), &p, 60_000, false, false).is_empty());
        // the compositor says idle (60 s have passed): dim fires now
        assert_eq!(c.step(at(100), &p, 60_000, true, false), vec![Act::Fire(Stage::Dim)]);
        assert_eq!(c.stage(), Some(Stage::Dim));
        // later looks do not repeat it
        assert!(c.step(at(130), &p, 60_000, true, false).is_empty());
        // blank is at 120 s of idleness: 60 s after the flag was seen
        assert!(c.step(at(100 + 59), &p, 60_000, true, false).is_empty());
        assert_eq!(c.step(at(100 + 60), &p, 60_000, true, false), vec![Act::Fire(Stage::Blank)]);
        // a long gap between looks fires everything that is due, in order
        assert_eq!(c.step(at(100 + 400), &p, 60_000, true, false), vec![Act::Fire(Stage::Lock)]);
        assert_eq!(c.stage(), Some(Stage::Lock));
        assert_eq!(c.fired(), [Stage::Dim, Stage::Blank, Stage::Lock]);
        // input: wake once, then quiet
        assert_eq!(c.step(at(600), &p, 60_000, false, false), vec![Act::Wake]);
        assert!(c.step(at(601), &p, 60_000, false, false).is_empty());
        assert_eq!(c.stage(), None);
        // and the next idle period starts afresh
        assert_eq!(c.step(at(900), &p, 60_000, true, false), vec![Act::Fire(Stage::Dim)]);
    }

    #[test]
    fn several_stages_due_at_the_first_look_all_fire_in_order() {
        let t0 = Instant::now();
        let mut c = Chain::default();
        // dim and blank both at 60 s, lock at 61 s: the compositor timeout is 60 s
        let p = plan(60, 60, 61, 0);
        assert_eq!(c.step(t0, &p, 60_000, true, false), vec![Act::Fire(Stage::Dim), Act::Fire(Stage::Blank)]);
        assert_eq!(c.step(t0 + Duration::from_secs(1), &p, 60_000, true, false), vec![Act::Fire(Stage::Lock)]);
    }

    #[test]
    fn something_that_asks_for_the_screen_to_stay_awake_wakes_it_and_stops_the_chain() {
        let t0 = Instant::now();
        let p = plan(60, 0, 300, 0);
        let mut c = Chain::default();
        assert_eq!(c.step(t0, &p, 60_000, true, false), vec![Act::Fire(Stage::Dim)]);
        // a video starts: the dim is undone and nothing else fires, however long it plays
        assert_eq!(c.step(t0 + Duration::from_secs(5), &p, 60_000, true, true), vec![Act::Wake]);
        assert!(c.step(t0 + Duration::from_secs(5000), &p, 60_000, true, true).is_empty());
        // it stops while nobody touched the computer: the compositor still says idle, so the chain starts again from there
        assert_eq!(c.step(t0 + Duration::from_secs(5001), &p, 60_000, true, false), vec![Act::Fire(Stage::Dim)]);
    }

    #[test]
    fn a_new_plan_while_idle_starts_over_and_gives_the_screen_back() {
        let t0 = Instant::now();
        let mut c = Chain::default();
        c.step(t0, &plan(60, 0, 0, 0), 60_000, true, false);
        assert_eq!(c.reset(), vec![Act::Wake]);
        assert!(c.reset().is_empty(), "nothing to give back the second time");
        assert!(!c.active());
    }

    #[test]
    fn only_a_blocking_idle_inhibitor_of_this_user_keeps_the_screen_awake() {
        let i = |what: &str, mode: &str, uid: u32, pid: u32| (what.to_string(), "player".to_string(), "playing".to_string(), mode.to_string(), uid, pid);
        let list = vec![
            i("idle", "block", 1000, 10),
            i("sleep", "block", 1000, 11),
            i("idle", "delay", 1000, 12),
            i("shutdown:idle:sleep", "block", 1000, 13),
            i("idle", "block", 1001, 14),
            i("idle", "block", 1000, 99),
        ];
        let b = idle_blockers(&list, 1000, 99);
        let one = ("player".to_string(), "playing".to_string());
        assert_eq!(b, vec![one.clone(), one], "the first and the fourth only");
        assert!(idle_blockers(&[], 1000, 1).is_empty());
    }

    #[test]
    fn the_lock_command_is_split_without_a_shell() {
        assert_eq!(parse_command("malva-lock --fast"), Ok(vec!["malva-lock".into(), "--fast".into()]));
        assert_eq!(parse_command("  malva-lock  "), Ok(vec!["malva-lock".into()]));
        assert!(parse_command("   ").is_err());
        // no quoting, no expansion: `;` is just part of a word
        assert_eq!(parse_command("a;b $HOME").unwrap(), vec!["a;b", "$HOME"]);
    }

    #[test]
    fn events_name_what_changed() {
        let a = IdleState { comp: true, ..IdleState::default() };
        assert!(diff(&a, &a).is_empty());
        let b = IdleState { comp: true, idle: true, stage: Some(Stage::Dim), inhibited: false, locked: true, timeout_ms: Some(1) };
        assert_eq!(diff(&a, &b), vec![vec!["idle", "yes"], vec!["stage", "dim"], vec!["locked", "yes"]]);
        assert_eq!(diff(&b, &a), vec![vec!["idle", "no"], vec!["stage", "none"], vec!["locked", "no"]]);
        let c = IdleState { inhibited: true, ..a.clone() };
        assert_eq!(diff(&a, &c), vec![vec!["inhibited", "yes"]]);
        assert_eq!(a.snapshot_events().len(), 5);
        // the timeout alone is not news
        assert!(diff(&a, &IdleState { timeout_ms: Some(5), ..a.clone() }).is_empty());
    }
}
