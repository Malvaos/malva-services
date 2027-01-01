//! `malva-powerd`: battery and mains state, power modes, the lid, low-battery handling, and suspend / hibernate / reboot /
//! power off, on top of UPower, power-profiles-daemon and logind (all on the **system** bus).
//!
//! What it does by itself:
//!
//! * It holds a logind `handle-lid-switch` inhibitor, so logind leaves the lid to this daemon, and does what
//!   `power.lid-close-action` (on battery) or `power.lid-close-action-ac` says when the lid closes: nothing, lock, suspend or
//!   hibernate.
//! * It holds a logind `sleep` delay inhibitor. When the computer is about to sleep (`PrepareForSleep`), it first asks
//!   `malva-idled` to lock the screen (if `session.lock-on-suspend`), waits until that is done (at most `lock-wait-ms`), and then
//!   lets the sleep go on. After the resume it takes the inhibitor again.
//! * It warns once when the battery reaches `power.low-battery-percent` and takes `power.critical-action` at
//!   `power.critical-percent` (hibernate becomes power off when the computer cannot hibernate), each once per discharge.
//! * It keeps `power.profile` and power-profiles-daemon in step: the setting is applied when it changes (and at start), and a
//!   change made elsewhere (the panel's power mode menu) is written back to the setting.
//!
//! `malva-ctl` verbs: `status`, `devices`, `profiles`, `profile [NAME]`, `can ACTION`, `suspend`, `hibernate`, `hybrid-sleep`,
//! `reboot`, `poweroff`, `inhibitors`, `refresh`, and `watch` (events: `available`, `mains`, `lid`, `battery`, `warning`,
//! `profile`; a new watcher first gets one of each).
//!
//! Configuration (`<config>/malva/powerd.conf`): `bus-address` (a bus other than the system bus, for tests), `panel-socket`,
//! `poll-seconds` (30), `handle-lid` (true), `lock-wait-ms` (3000). SIGHUP re-reads them.
//!
//! Not done: the power button (logind handles it), docking logic (an external monitor does not keep the lid-close action from
//! running), and a grace period before the critical action.

pub mod model;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use malva_bus::zbus::blocking::Connection;
use malva_bus::zbus::zvariant::{OwnedFd, OwnedObjectPath, Value};
use malva_bus::{call, call_ret, connect, get_all, has_owner, pump, run_loop, set_prop, signal_rule, v_array, v_str, BusKind, Hub, Props, Target, Tick};
use malva_core::ctl::{unknown, Client, Handler, Reply, Request};
use malva_core::notify::{send_to, Notification, Urgency};
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::settings::{Settings, Snapshot};
use malva_core::{log_info, log_warn};

use model::*;

pub static SPEC: Spec = Spec {
    name: "powerd",
    about: "The Malva power service: battery, power modes, lid and low-battery actions, suspend and shutdown (UPower, power-profiles-daemon, logind).",
    options: &[],
    flags: &[],
};

const UPOWER: &str = "org.freedesktop.UPower";
const LOGIN: &str = "org.freedesktop.login1";
/// (bus name, object path, interface) of power-profiles-daemon, newest first.
const PPD: [(&str, &str, &str); 2] = [
    ("org.freedesktop.UPower.PowerProfiles", "/org/freedesktop/UPower/PowerProfiles", "org.freedesktop.UPower.PowerProfiles"),
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles", "net.hadess.PowerProfiles"),
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn upower(path: &str, iface: &str) -> Target {
    Target::new(UPOWER, path, iface)
}

fn manager() -> Target {
    Target::new(LOGIN, "/org/freedesktop/login1", "org.freedesktop.login1.Manager")
}

#[derive(Clone)]
struct Cfg {
    panel_socket: Option<String>,
    poll: Duration,
    handle_lid: bool,
    lock_wait: Duration,
}

impl Cfg {
    fn from_conf(c: &malva_core::conf::Conf) -> Cfg {
        Cfg {
            panel_socket: c.get("panel-socket").map(str::to_string),
            poll: Duration::from_secs(c.u64("poll-seconds", 30).clamp(1, 3600)),
            handle_lid: c.bool("handle-lid", true),
            lock_wait: Duration::from_millis(c.u64("lock-wait-ms", 3000).clamp(0, 30_000)),
        }
    }
}

// --------------------------------------------------------------------------------------------------------- reading state

fn read_dev(conn: &Connection, path: &str) -> Option<Dev> {
    let p = get_all(conn, &upower(path, "org.freedesktop.UPower.Device")).ok()?;
    Some(Dev {
        path: path.to_string(),
        kind: p.u32("Type").unwrap_or(0),
        state: p.u32("State").unwrap_or(0),
        percent: p.f64("Percentage").unwrap_or(0.0),
        time_to_empty: p.i64("TimeToEmpty").unwrap_or(0),
        time_to_full: p.i64("TimeToFull").unwrap_or(0),
        present: p.bool("IsPresent").unwrap_or(false),
        model: p.str("Model").unwrap_or_default(),
        warning: p.u32("WarningLevel").unwrap_or(1),
    })
}

fn profile_names(p: &Props) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(v) = p.raw("Profiles") {
        for item in v_array(v) {
            if let Value::Dict(d) = malva_bus::unwrap_value(item) {
                for (k, val) in d.iter() {
                    if v_str(k).as_deref() == Some("Profile") {
                        if let Some(n) = v_str(val) {
                            out.push(n);
                        }
                    }
                }
            }
        }
    }
    out
}

fn can(conn: &Connection, method: &str) -> String {
    call_ret::<_, String>(conn, &manager(), method, &()).unwrap_or_else(|_| "na".into())
}

fn read_state(conn: &Connection) -> PowerState {
    let mut s = PowerState { upower: has_owner(conn, UPOWER), ..PowerState::default() };
    if s.upower {
        let root = upower("/org/freedesktop/UPower", "org.freedesktop.UPower");
        if let Ok(p) = get_all(conn, &root) {
            s.on_battery = p.bool("OnBattery").unwrap_or(false);
            s.lid_present = p.bool("LidIsPresent").unwrap_or(false);
            s.lid_closed = p.bool("LidIsClosed").unwrap_or(false);
        }
        if let Ok(paths) = call_ret::<_, Vec<OwnedObjectPath>>(conn, &root, "EnumerateDevices", &()) {
            for p in paths {
                if let Some(d) = read_dev(conn, p.as_str()) {
                    if d.kind != 1 {
                        s.devices.push(d);
                    }
                }
            }
        }
        if let Ok(p) = call_ret::<_, OwnedObjectPath>(conn, &root, "GetDisplayDevice", &()) {
            s.display = read_dev(conn, p.as_str());
        }
    }
    for (name, path, iface) in PPD {
        if has_owner(conn, name) {
            if let Ok(p) = get_all(conn, &Target::new(name, path, iface)) {
                s.ppd = true;
                s.profile = p.str("ActiveProfile").unwrap_or_default();
                s.profiles = profile_names(&p);
                break;
            }
        }
    }
    s.can = Cans {
        suspend: can(conn, "CanSuspend"),
        hibernate: can(conn, "CanHibernate"),
        reboot: can(conn, "CanReboot"),
        poweroff: can(conn, "CanPowerOff"),
    };
    if let Ok(list) = call_ret::<_, Vec<(String, String, String, String, u32, u32)>>(conn, &manager(), "ListInhibitors", &()) {
        s.inhibitors = list.into_iter().map(|(what, who, why, mode, uid, pid)| Inhibitor { what, who, why, mode, uid, pid }).collect();
    }
    s
}

// --------------------------------------------------------------------------------------------------------------- acting

fn set_ppd_profile(conn: &Connection, name: &str) -> Result<(), String> {
    for (bus, path, iface) in PPD {
        if has_owner(conn, bus) {
            return set_prop(conn, &Target::new(bus, path, iface), "ActiveProfile", Value::new(name)).map_err(|e| format!("cannot set the power mode: {e}"));
        }
    }
    Err("power-profiles-daemon is not running".into())
}

fn logind_action(conn: &Connection, method: &str) -> Result<(), String> {
    call(conn, &manager(), method, &(true,)).map(|_| ()).map_err(|e| format!("{method} failed: {e}"))
}

fn do_act(conn: &Connection, dirs: &Dirs, cfg: &Cfg, act: &Act) {
    let r = match act {
        Act::Nothing => return,
        Act::Lock => {
            request_lock(dirs, conn, cfg.lock_wait);
            return;
        }
        Act::Suspend => logind_action(conn, "Suspend"),
        Act::Hibernate => logind_action(conn, "Hibernate"),
        Act::PowerOff => logind_action(conn, "PowerOff"),
    };
    if let Err(e) = r {
        log_warn!("{e}");
    }
}

/// Asks `malva-idled` to lock and waits for it; without it, asks logind to tell the session to lock. `true` when somebody
/// said yes.
fn request_lock(dirs: &Dirs, conn: &Connection, wait: Duration) -> bool {
    if Client::at(dirs, "idled").with_timeout(wait.max(Duration::from_millis(200))).call("lock", &[]).is_ok() {
        return true;
    }
    call(conn, &manager(), "LockSessions", &()).is_ok()
}

fn notify(dirs: &Dirs, cfg: &Cfg, id: &str, title: &str, body: &str, icon: &str, urgency: Urgency) {
    let mut n = Notification::new("Power", title, body);
    n.icon = icon.to_string();
    n.urgency = urgency;
    n.id = Some(id.to_string());
    let sock = cfg.panel_socket.as_ref().map(std::path::PathBuf::from).unwrap_or_else(|| dirs.panel_socket());
    if let Err(e) = send_to(&sock, &n) {
        log_warn!("cannot hand a notification to the panel ({}): {e}", sock.display());
    }
}

/// logind inhibitor locks we hold; dropping the descriptor releases the lock.
#[derive(Default)]
struct Held {
    lid: Mutex<Option<OwnedFd>>,
    sleep: Mutex<Option<OwnedFd>>,
}

fn inhibit(conn: &Connection, what: &str, why: &str, mode: &str) -> Option<OwnedFd> {
    match call_ret::<_, OwnedFd>(conn, &manager(), "Inhibit", &(what, "Malva power", why, mode)) {
        Ok(fd) => Some(fd),
        Err(e) => {
            log_warn!("cannot take the {what} inhibitor: {e}");
            None
        }
    }
}

// ----------------------------------------------------------------------------------------------------------- the service

struct Ctl {
    hub: Arc<Hub<PowerState>>,
    conn: Connection,
    held: Arc<Held>,
}

impl Ctl {
    fn power_verb(&self, method: &str, can_of: impl Fn(&Cans) -> &str, what: &str) -> Result<(), String> {
        let state = self.hub.get();
        let c = can_of(&state.can);
        if c == "no" || c == "na" {
            return Err(format!("this computer cannot {what}"));
        }
        logind_action(&self.conn, method)
    }
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let s = self.hub.get();
        match req.verb.as_str() {
            "status" => {
                let yn = |b: bool| if b { "yes" } else { "no" };
                reply.row(&["upower", yn(s.upower)]);
                reply.row(&["on-battery", yn(s.on_battery)]);
                reply.row(&["lid", s.lid_name()]);
                match s.battery() {
                    Some(b) => {
                        reply.row(&["battery-percent".to_string(), pct(b.percent)]);
                        reply.row(&["battery-state", state_name(b.state)]);
                        reply.row(&["time-to-empty".to_string(), secs(b.time_to_empty)]);
                        reply.row(&["time-to-full".to_string(), secs(b.time_to_full)]);
                        reply.row(&["warning", warning_name(b.warning)]);
                    }
                    None => reply.row(&["battery-percent", "-"]),
                }
                reply.row(&["profiles-available", yn(s.ppd)]);
                reply.row(&["profile", if s.ppd { s.profile.as_str() } else { "-" }]);
                reply.row(&["can-suspend", s.can.suspend.as_str()]);
                reply.row(&["can-hibernate", s.can.hibernate.as_str()]);
                reply.row(&["can-reboot", s.can.reboot.as_str()]);
                reply.row(&["can-poweroff", s.can.poweroff.as_str()]);
                reply.row(&["lid-handled", yn(lock(&self.held.lid).is_some())]);
                reply.row(&["sleep-delay-held", yn(lock(&self.held.sleep).is_some())]);
                reply.row(&["inhibitors".to_string(), s.inhibitors.iter().filter(|i| i.mode == "block").count().to_string()]);
                Ok(())
            }
            "devices" => {
                for d in &s.devices {
                    reply.row(&[
                        d.path.clone(),
                        kind_name(d.kind).to_string(),
                        if d.model.is_empty() { "-".into() } else { d.model.clone() },
                        state_name(d.state).to_string(),
                        pct(d.percent),
                        secs(d.time_to_empty),
                        secs(d.time_to_full),
                        if d.present { "yes" } else { "no" }.to_string(),
                    ]);
                }
                Ok(())
            }
            "profiles" => {
                for p in &s.profiles {
                    reply.row(&[p.as_str(), if *p == s.profile { "active" } else { "-" }]);
                }
                Ok(())
            }
            "profile" => match req.arg(0) {
                None => {
                    if !s.ppd {
                        return Err("power-profiles-daemon is not running".into());
                    }
                    reply.one(s.profile.clone());
                    Ok(())
                }
                Some(name) => {
                    if s.ppd && !s.profiles.iter().any(|p| p == name) {
                        return Err(format!("`{name}` is not one of {}", s.profiles.join(", ")));
                    }
                    set_ppd_profile(&self.conn, name)?;
                    self.hub.poke();
                    reply.one(name.to_string());
                    Ok(())
                }
            },
            "can" => {
                let what = req.need(0, "an action (suspend, hibernate, reboot, poweroff)")?;
                let v = match what {
                    "suspend" => &s.can.suspend,
                    "hibernate" => &s.can.hibernate,
                    "reboot" => &s.can.reboot,
                    "poweroff" => &s.can.poweroff,
                    _ => return Err(format!("`{what}` is not suspend, hibernate, reboot or poweroff")),
                };
                reply.one(v.clone());
                Ok(())
            }
            "suspend" => self.power_verb("Suspend", |c| &c.suspend, "suspend").map(|()| reply.one("requested")),
            "hibernate" => self.power_verb("Hibernate", |c| &c.hibernate, "hibernate").map(|()| reply.one("requested")),
            "hybrid-sleep" => logind_action(&self.conn, "HybridSleep").map(|()| reply.one("requested")),
            "reboot" => self.power_verb("Reboot", |c| &c.reboot, "restart").map(|()| reply.one("requested")),
            "poweroff" => self.power_verb("PowerOff", |c| &c.poweroff, "power off").map(|()| reply.one("requested")),
            "inhibitors" => {
                for i in &s.inhibitors {
                    reply.row(&[i.what.clone(), i.who.clone(), i.why.clone(), i.mode.clone(), i.uid.to_string(), i.pid.to_string()]);
                }
                Ok(())
            }
            "refresh" => {
                self.hub.poke();
                reply.one("ok");
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<std::sync::mpsc::Receiver<Vec<String>>, String>> {
        (req.verb == "watch").then(|| Ok(self.hub.subscribe(|s| s.snapshot_events())))
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let mut cfg = Cfg::from_conf(&ctx.conf);
    let conn = connect(BusKind::System, ctx.conf.get("bus-address"))?;
    let (hub, rx) = Hub::new(PowerState::default());
    let held = Arc::new(Held::default());

    // Signals only say "look again": UPower (battery, lid, mains), power-profiles-daemon, logind, and names appearing.
    for (sender, iface) in [
        (UPOWER, None),
        (PPD[0].0, None),
        (PPD[1].0, None),
        (LOGIN, Some("org.freedesktop.login1.Manager")),
        ("org.freedesktop.DBus", Some("org.freedesktop.DBus")),
    ] {
        malva_bus::poke_on(&conn, sender, iface, hub.trigger())?;
    }
    // follow `power.*` settings changes as they are made
    {
        let trigger = hub.trigger();
        let dirs = ctx.dirs.clone();
        std::thread::Builder::new()
            .name("settings-watch".into())
            .spawn(move || loop {
                if let Ok(mut w) = Settings::connect(&dirs).watch("power.") {
                    while let Ok(Some(_)) = w.next_event(None) {
                        if trigger.send(()).is_err() {
                            return;
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(3));
            })
            .map_err(|e| e.to_string())?;
    }

    // before the machine sleeps: lock first, then let it go
    {
        let (c2, dirs, held2, cfg2) = (conn.clone(), ctx.dirs.clone(), held.clone(), cfg.clone());
        let rule = signal_rule(Some(LOGIN), None, Some("org.freedesktop.login1.Manager"), Some("PrepareForSleep"))?;
        pump(&conn, rule, move |m| {
            let start: bool = m.body().deserialize().unwrap_or(false);
            if start {
                if Snapshot::from_dirs(&dirs).bool("session.lock-on-suspend") {
                    request_lock(&dirs, &c2, cfg2.lock_wait);
                }
                lock(&held2.sleep).take();
            } else {
                let fd = inhibit(&c2, "sleep", "Lock the screen before the computer sleeps", "delay");
                *lock(&held2.sleep) = fd;
            }
            true
        })?;
    }

    *lock(&held.lid) = if cfg.handle_lid { inhibit(&conn, "handle-lid-switch", "Malva decides what closing the lid does (power.lid-close-action)", "block") } else { None };
    *lock(&held.sleep) = inhibit(&conn, "sleep", "Lock the screen before the computer sleeps", "delay");

    let handler = Arc::new(Ctl { hub: hub.clone(), conn: conn.clone(), held: held.clone() });
    let server = ctx.serve(handler).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;

    let mut prev = PowerState::default();
    let mut warned = Warned::default();
    let mut last_setting: Option<String> = None;
    let poll = cfg.poll;
    run_loop(&ctx.waker, &rx, poll, |tick| {
        if tick == Tick::Reload {
            cfg = Cfg::from_conf(&ctx.load_conf());
            log_info!("configuration reloaded");
        }
        let snap = Snapshot::from_dirs(&ctx.dirs);
        let new = read_state(&conn);
        let first = tick == Tick::Start;

        // --- the power mode and its setting
        let desired = snap.get("power.profile").unwrap_or("balanced").to_string();
        if new.ppd {
            let external = !first && prev.ppd && new.profile != prev.profile && new.profile != desired;
            if external {
                if let Err(e) = Settings::connect(&ctx.dirs).set("power.profile", &new.profile) {
                    log_warn!("cannot keep the new power mode in the settings: {e}");
                }
                last_setting = Some(new.profile.clone());
            } else if (first || last_setting.as_deref() != Some(desired.as_str())) && desired != new.profile && new.profiles.contains(&desired) {
                if let Err(e) = set_ppd_profile(&conn, &desired) {
                    log_warn!("{e}");
                }
                last_setting = Some(desired.clone());
            } else {
                last_setting = Some(desired.clone());
            }
        }

        // --- the lid
        if !first {
            if let Some(act) = lid_policy(&prev, &new, snap.get("power.lid-close-action").unwrap_or("suspend"), snap.get("power.lid-close-action-ac").unwrap_or("suspend")) {
                log_info!("the lid was closed: {act:?}");
                do_act(&conn, &ctx.dirs, &cfg, &act);
            }
        }

        // --- the battery
        let low = snap.int("power.low-battery-percent").clamp(5, 50) as u32;
        let critical = snap.int("power.critical-percent").clamp(1, 20) as u32;
        for note in battery_policy(&mut warned, &new, low, critical, snap.get("power.critical-action").unwrap_or("hibernate")) {
            let pc = new.battery().map(|b| pct(b.percent)).unwrap_or_default();
            match note {
                BatteryNote::Low => notify(&ctx.dirs, &cfg, "power.low", "Battery low", &format!("{pc}% left. Plug in the charger soon."), "battery-low", Urgency::Normal),
                BatteryNote::Critical(act) => {
                    let what = match act {
                        Act::Nothing => "Plug in the charger now.",
                        Act::Lock => "Plug in the charger now.",
                        Act::Suspend => "The computer is going to sleep.",
                        Act::Hibernate => "The computer is hibernating.",
                        Act::PowerOff => "The computer is shutting down.",
                    };
                    notify(&ctx.dirs, &cfg, "power.critical", "Battery critically low", &format!("{pc}% left. {what}"), "battery-empty", Urgency::Critical);
                    do_act(&conn, &ctx.dirs, &cfg, &act);
                }
            }
        }

        let events = diff(&prev, &new);
        hub.publish(new.clone(), events);
        prev = new;
        if first {
            // "ready" means the first reading is in and the baseline for the lid and battery rules is set: a lid that was
            // already closed at start is not a lid that just closed
            ctx.ready("watching UPower, power-profiles-daemon and logind");
        }
    });
    drop(server);
    Ok(())
}
