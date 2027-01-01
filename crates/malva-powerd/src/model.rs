//! What powerd knows, read from UPower, power-profiles-daemon and logind, and the differences between two readings.
//! Pure data and functions: no D-Bus here, so everything in this file is tested without a bus.

use malva_bus::event;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Dev {
    pub path: String,
    pub kind: u32,
    pub state: u32,
    pub percent: f64,
    pub time_to_empty: i64,
    pub time_to_full: i64,
    pub present: bool,
    pub model: String,
    pub warning: u32,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Cans {
    pub suspend: String,
    pub hibernate: String,
    pub reboot: String,
    pub poweroff: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Inhibitor {
    pub what: String,
    pub who: String,
    pub why: String,
    pub mode: String,
    pub uid: u32,
    pub pid: u32,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct PowerState {
    pub upower: bool,
    pub on_battery: bool,
    pub lid_present: bool,
    pub lid_closed: bool,
    /// Real devices (batteries, UPS, peripherals), not mains adapters.
    pub devices: Vec<Dev>,
    /// UPower's composite "display device": the battery the panel should show.
    pub display: Option<Dev>,
    pub ppd: bool,
    pub profile: String,
    pub profiles: Vec<String>,
    pub can: Cans,
    pub inhibitors: Vec<Inhibitor>,
}

pub fn kind_name(k: u32) -> &'static str {
    match k {
        1 => "line-power",
        2 => "battery",
        3 => "ups",
        4 => "monitor",
        5 => "mouse",
        6 => "keyboard",
        7 => "pda",
        8 => "phone",
        9 => "media-player",
        10 => "tablet",
        11 => "computer",
        12 => "gaming-input",
        13 => "pen",
        14 => "touchpad",
        15 => "modem",
        16 => "network",
        17 => "headset",
        18 => "speakers",
        19 => "headphones",
        _ => "other",
    }
}

pub fn state_name(s: u32) -> &'static str {
    match s {
        1 => "charging",
        2 => "discharging",
        3 => "empty",
        4 => "fully-charged",
        5 => "pending-charge",
        6 => "pending-discharge",
        _ => "unknown",
    }
}

pub fn warning_name(w: u32) -> &'static str {
    match w {
        2 => "discharging",
        3 => "low",
        4 => "critical",
        5 => "action",
        _ => "none",
    }
}

/// Whole seconds, or `-` when the value is 0 (UPower's "do not know").
pub fn secs(n: i64) -> String {
    if n > 0 {
        n.to_string()
    } else {
        "-".into()
    }
}

pub fn pct(p: f64) -> String {
    format!("{:.0}", p.clamp(0.0, 100.0))
}

impl PowerState {
    pub fn battery(&self) -> Option<&Dev> {
        self.display.as_ref().filter(|d| d.present && d.kind == 2)
    }

    pub fn lid_name(&self) -> &'static str {
        if !self.lid_present {
            "none"
        } else if self.lid_closed {
            "closed"
        } else {
            "open"
        }
    }

    /// What is true now, as `watch` events (what a new watcher receives first).
    pub fn snapshot_events(&self) -> Vec<Vec<String>> {
        let mut v = vec![
            event("available", &["upower", yes(self.upower)]),
            event("available", &["profiles", yes(self.ppd)]),
            event("mains", &[if self.on_battery { "off" } else { "on" }]),
            event("lid", &[self.lid_name()]),
        ];
        match self.battery() {
            Some(b) => {
                v.push(event("battery", &[&pct(b.percent), state_name(b.state), &secs(b.time_to_empty), &secs(b.time_to_full)]));
                v.push(event("warning", &[warning_name(b.warning)]));
            }
            None => v.push(event("battery", &["none"])),
        }
        if self.ppd {
            v.push(event("profile", &[&self.profile]));
        }
        v
    }
}

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// The `watch` events that turn `old` into `new`.
pub fn diff(old: &PowerState, new: &PowerState) -> Vec<Vec<String>> {
    let mut v = Vec::new();
    if old.upower != new.upower {
        v.push(event("available", &["upower", yes(new.upower)]));
    }
    if old.ppd != new.ppd {
        v.push(event("available", &["profiles", yes(new.ppd)]));
    }
    if old.on_battery != new.on_battery {
        v.push(event("mains", &[if new.on_battery { "off" } else { "on" }]));
    }
    if old.lid_name() != new.lid_name() {
        v.push(event("lid", &[new.lid_name()]));
    }
    let (ob, nb) = (old.battery(), new.battery());
    let show = |b: &Dev| event("battery", &[&pct(b.percent), state_name(b.state), &secs(b.time_to_empty), &secs(b.time_to_full)]);
    match (ob, nb) {
        (Some(o), Some(n)) => {
            // time estimates wobble every poll; a change of the percent, the state or a 5 minute step is worth an event
            let step = |t: i64| t / 300;
            if pct(o.percent) != pct(n.percent) || o.state != n.state || step(o.time_to_empty) != step(n.time_to_empty) || step(o.time_to_full) != step(n.time_to_full) {
                v.push(show(n));
            }
            if o.warning != n.warning {
                v.push(event("warning", &[warning_name(n.warning)]));
            }
        }
        (None, Some(n)) => {
            v.push(show(n));
            v.push(event("warning", &[warning_name(n.warning)]));
        }
        (Some(_), None) => v.push(event("battery", &["none"])),
        (None, None) => {}
    }
    if new.ppd && (old.profile != new.profile || !old.ppd) {
        v.push(event("profile", &[&new.profile]));
    }
    v
}

/// What a lid or battery policy decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    Nothing,
    Lock,
    Suspend,
    Hibernate,
    PowerOff,
}

pub fn act_named(name: &str) -> Act {
    match name {
        "lock" => Act::Lock,
        "suspend" => Act::Suspend,
        "hibernate" => Act::Hibernate,
        "poweroff" => Act::PowerOff,
        _ => Act::Nothing,
    }
}

/// The battery warnings, each given once per discharge: re-armed when the charger is plugged in or the level climbs back.
#[derive(Clone, Debug, Default)]
pub struct Warned {
    low: bool,
    critical: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatteryNote {
    Low,
    Critical(Act),
}

/// Decides what to say or do about the battery. `critical_action` is the setting; hibernate becomes power off when the
/// machine cannot hibernate.
pub fn battery_policy(w: &mut Warned, s: &PowerState, low: u32, critical: u32, critical_action: &str) -> Vec<BatteryNote> {
    let Some(b) = s.battery() else {
        *w = Warned::default();
        return Vec::new();
    };
    let discharging = s.on_battery && b.state != 1 && b.state != 4;
    let p = b.percent;
    if !discharging || p > f64::from(low) + 5.0 {
        // back on mains, or well above the line: arm again
        if !discharging || p > f64::from(low) + 5.0 {
            *w = Warned::default();
        }
        return Vec::new();
    }
    let mut out = Vec::new();
    if p <= f64::from(critical) && !w.critical {
        w.critical = true;
        w.low = true;
        let act = match act_named(critical_action) {
            Act::Hibernate if s.can.hibernate != "yes" => Act::PowerOff,
            a => a,
        };
        out.push(BatteryNote::Critical(act));
    } else if p <= f64::from(low) && !w.low {
        w.low = true;
        out.push(BatteryNote::Low);
    }
    out
}

/// What closing the lid does. `None` when the lid did not just close.
pub fn lid_policy(old: &PowerState, new: &PowerState, on_battery_action: &str, on_ac_action: &str) -> Option<Act> {
    if !new.lid_present || old.lid_closed || !new.lid_closed {
        return None;
    }
    Some(act_named(if new.on_battery { on_battery_action } else { on_ac_action }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batt(p: f64, state: u32) -> Dev {
        Dev { kind: 2, state, percent: p, present: true, warning: 1, ..Dev::default() }
    }

    fn st(p: f64, state: u32, on_battery: bool) -> PowerState {
        PowerState { upower: true, on_battery, lid_present: true, display: Some(batt(p, state)), can: Cans { hibernate: "yes".into(), ..Cans::default() }, ..PowerState::default() }
    }

    #[test]
    fn diff_names_what_changed_and_nothing_else() {
        let a = st(80.0, 2, true);
        assert!(diff(&a, &a).is_empty());
        let mut b = a.clone();
        b.on_battery = false;
        b.display.as_mut().unwrap().state = 1;
        let d = diff(&a, &b);
        assert_eq!(d[0], ["mains", "on"]);
        assert_eq!(d[1][..3], ["battery", "80", "charging"]);
        let mut c = b.clone();
        c.lid_closed = true;
        assert_eq!(diff(&b, &c), vec![vec!["lid".to_string(), "closed".into()]]);
        let mut d2 = a.clone();
        d2.display.as_mut().unwrap().percent = 80.4;
        assert!(diff(&a, &d2).is_empty(), "80.4 is still 80");
        let mut e = a.clone();
        e.display.as_mut().unwrap().time_to_empty = 20;
        assert!(diff(&a, &e).is_empty(), "a few seconds of estimate noise is not an event");
    }

    #[test]
    fn a_new_watcher_is_told_everything_once() {
        let mut a = st(80.0, 2, true);
        a.ppd = true;
        a.profile = "balanced".into();
        let names: Vec<_> = a.snapshot_events().into_iter().map(|e| e[0].clone()).collect();
        assert_eq!(names, ["available", "available", "mains", "lid", "battery", "warning", "profile"]);
        let none = PowerState::default();
        assert!(none.snapshot_events().iter().any(|e| e == &["battery", "none"]));
    }

    #[test]
    fn battery_warnings_fire_once_per_discharge() {
        let mut w = Warned::default();
        assert!(battery_policy(&mut w, &st(40.0, 2, true), 15, 5, "hibernate").is_empty());
        assert_eq!(battery_policy(&mut w, &st(15.0, 2, true), 15, 5, "hibernate"), [BatteryNote::Low]);
        assert!(battery_policy(&mut w, &st(14.0, 2, true), 15, 5, "hibernate").is_empty(), "not again");
        assert_eq!(battery_policy(&mut w, &st(5.0, 2, true), 15, 5, "hibernate"), [BatteryNote::Critical(Act::Hibernate)]);
        assert!(battery_policy(&mut w, &st(4.0, 2, true), 15, 5, "hibernate").is_empty());
        // plug in: re-armed
        assert!(battery_policy(&mut w, &st(6.0, 1, false), 15, 5, "hibernate").is_empty());
        assert_eq!(battery_policy(&mut w, &st(14.0, 2, true), 15, 5, "hibernate"), [BatteryNote::Low]);
    }

    #[test]
    fn a_battery_that_starts_below_critical_gets_the_critical_action_not_two_notes() {
        let mut w = Warned::default();
        assert_eq!(battery_policy(&mut w, &st(3.0, 2, true), 15, 5, "poweroff"), [BatteryNote::Critical(Act::PowerOff)]);
        assert!(battery_policy(&mut w, &st(3.0, 2, true), 15, 5, "poweroff").is_empty());
    }

    #[test]
    fn critical_never_acts_on_mains_and_hibernate_falls_back_to_power_off() {
        let mut w = Warned::default();
        assert!(battery_policy(&mut w, &st(2.0, 1, false), 15, 5, "poweroff").is_empty());
        let mut s = st(2.0, 2, true);
        s.can.hibernate = "no".into();
        assert_eq!(battery_policy(&mut w, &s, 15, 5, "hibernate"), [BatteryNote::Critical(Act::PowerOff)]);
        let mut w2 = Warned::default();
        assert_eq!(battery_policy(&mut w2, &st(2.0, 2, true), 15, 5, "none"), [BatteryNote::Critical(Act::Nothing)]);
    }

    #[test]
    fn fully_charged_on_battery_is_not_discharging() {
        let mut w = Warned::default();
        assert!(battery_policy(&mut w, &st(100.0, 4, true), 15, 5, "poweroff").is_empty());
    }

    #[test]
    fn the_lid_acts_only_when_it_closes() {
        let open = st(50.0, 2, true);
        let mut closed = open.clone();
        closed.lid_closed = true;
        assert_eq!(lid_policy(&open, &closed, "suspend", "lock"), Some(Act::Suspend));
        assert_eq!(lid_policy(&closed, &closed, "suspend", "lock"), None);
        assert_eq!(lid_policy(&closed, &open, "suspend", "lock"), None);
        let mut ac = closed.clone();
        ac.on_battery = false;
        assert_eq!(lid_policy(&open, &ac, "suspend", "lock"), Some(Act::Lock));
        assert_eq!(lid_policy(&open, &closed, "none", "lock"), Some(Act::Nothing));
        let mut nolid = closed.clone();
        nolid.lid_present = false;
        assert_eq!(lid_policy(&open, &nolid, "suspend", "lock"), None);
    }

    #[test]
    fn no_battery_means_no_battery_events_or_warnings() {
        let mut s = st(50.0, 2, true);
        s.display.as_mut().unwrap().present = false;
        assert!(s.battery().is_none());
        let mut w = Warned::default();
        assert!(battery_policy(&mut w, &s, 15, 5, "poweroff").is_empty());
    }
}
