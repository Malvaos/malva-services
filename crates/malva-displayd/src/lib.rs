//! `malva-displayd`: the screen's brightness, dimming and blanking, the night light, the layout of the screens, and the pointer
//! and keyboard settings of the compositor.
//!
//! What it does:
//!
//! * **Brightness.** It reads the backlights in `/sys/class/backlight` (firmware before platform before raw, as systemd does)
//!   and the keyboard light, and changes them through logind's `Session.SetBrightness`, which a person without root may call.
//!   With no logind (or when it refuses) it writes the `brightness` file itself. The `brightness` verb never goes below
//!   1 percent.
//! * **Dim and blank.** The idle service asks for `dim` (a share of the current level, `display.idle-dim-level`), `blank` (off)
//!   and `restore`. The level before is kept in memory and in `<state>/malva/displayd-dim`, so a restarted daemon puts it
//!   back; if the person changed the brightness while it was dim, `restore` leaves their choice alone.
//! * **Night light.** It makes the compositor's night light what `display.night-light`, `display.night-light-warmth` and
//!   `display.night-light-from/to` say (the compositor does the colour and the clock). It compares and sends only what differs,
//!   on every change of the settings and every few seconds, so a compositor that restarted gets it again.
//! * **Pointer and keyboard.** `input.natural-scrolling`, `tap-to-click`, `left-handed` and `pointer-speed` go into
//!   `<config>/malva/compositor.d/50-malva-settings.toml`, and the compositor is asked to reload its files (it watches only the
//!   `compositor.d` folders that existed when it started). `input.keyboard-layout` is
//!   sent with the compositor's `keymap` command when it differs from the layout the compositor reports.
//! * **Screens.** `outputs`, `output-mode`, `output-scale`, `output-move` and `output-arrange` go to the compositor. What was
//!   set is remembered per screen name (`<state>/malva/displayd-outputs`) and put back when that screen appears again.
//!
//! `malva-ctl` verbs: `status`, `backlights`, `brightness [N|+N|-N]`, `kbd [N|+N|-N]`, `dim`, `blank`, `restore`,
//! `night-light`, `outputs`, `output-mode NAME WxH [SCALE [HZ]]`, `output-scale NAME SCALE`, `output-move NAME X Y`,
//! `output-arrange`, `refresh`, and `watch` (events: `brightness PERCENT|none`, `dimmed no|dim|blank`, `kbd PERCENT|none`,
//! `compositor yes|no`, `layout NAME`, `night-light on|off KELVIN`, `outputs N`, `output-added|output-changed|output-removed
//! NAME`; a new watcher first gets the first seven as they stand).
//!
//! Configuration (`<config>/malva/displayd.conf`): `sysfs-root` (`/sys`), `compositor-socket` (default
//! `<runtime>/malva/compositor.ctl`), `bus-address` (a bus other than the system bus, for tests), `poll-seconds` (3),
//! `refresh-gap-ms` (200), `command-timeout-seconds` (2), `compositor-ipc` (default `<runtime>/malva/compositor.ipc`).
//!
//! Not done: screens switched off (the compositor has no DPMS: `blank` turns the backlight to 0, which does nothing on a
//! monitor without one), automatic brightness from a light sensor, colour profiles, mirroring and rotation, a night light that
//! is on all night regardless of the hours, and sunrise-to-sunset hours (nothing sets the location).
//!
//! Tested against a fake `/sys`, a fake logind and a stand-in for the compositor's control socket whose replies were captured
//! from the real compositor; the pointer file was also checked with the real compositor's `--check-config`. Not tested on a
//! real display or backlight.

pub mod model;
pub mod sys;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use malva_bus::{call, connect, run_loop_with, BusKind, Hub, Target, Tick};
use malva_comp::{Comp, CompError};
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::fsutil::write_atomic;
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::{log_info, log_warn};

use model::*;

pub static SPEC: Spec = Spec {
    name: "displayd",
    about: "The Malva display service: brightness, dimming, night light, screen layout, pointer and keyboard settings.",
    options: &[],
    flags: &[],
};

const LOGIN: &str = "org.freedesktop.login1";
const SESSION: &str = "/org/freedesktop/login1/session/auto";
const SESSION_IFACE: &str = "org.freedesktop.login1.Session";
const DROPIN: &str = "malva/compositor.d/50-malva-settings.toml";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn yn(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

#[derive(Clone)]
struct Cfg {
    sysfs: PathBuf,
    compositor: Option<PathBuf>,
    compositor_ipc: Option<PathBuf>,
    bus_address: Option<String>,
    poll: Duration,
    gap: Duration,
    timeout: Duration,
}

impl Cfg {
    fn from_conf(c: &malva_core::conf::Conf) -> Cfg {
        Cfg {
            sysfs: PathBuf::from(c.string("sysfs-root", "/sys")),
            compositor: c.get("compositor-socket").map(PathBuf::from),
            compositor_ipc: c.get("compositor-ipc").map(PathBuf::from),
            bus_address: c.get("bus-address").map(str::to_string),
            poll: Duration::from_secs(c.u64("poll-seconds", 3).clamp(1, 3600)),
            gap: Duration::from_millis(c.u64("refresh-gap-ms", 200).clamp(0, 10_000)),
            timeout: Duration::from_secs(c.u64("command-timeout-seconds", 2).clamp(1, 30)),
        }
    }
}

struct Core {
    cfg: Mutex<Cfg>,
    dirs: Dirs,
    hub: Arc<Hub<DisplayState>>,
    prev: Mutex<DisplayState>,
    bus: Mutex<Option<malva_bus::zbus::blocking::Connection>>,
    saved_dim: Mutex<Option<Saved>>,
    /// Problems already written to the log (so a standing problem is said once, not every few seconds).
    reported: Mutex<HashSet<String>>,
    /// The layout name the compositor refused, so it is not sent again until the setting changes.
    layout_refused: Mutex<Option<String>>,
    /// Held while a change is made and the state read again, so two clients' changes do not interleave.
    op: Mutex<()>,
}

impl Core {
    fn cfg(&self) -> Cfg {
        lock(&self.cfg).clone()
    }

    fn comp(&self) -> Comp {
        let cfg = self.cfg();
        Comp::new(cfg.compositor.clone().unwrap_or_else(|| self.dirs.compositor_socket())).with_timeout(cfg.timeout)
    }

    fn dim_file(&self) -> PathBuf {
        self.dirs.state_file("displayd-dim")
    }

    fn outputs_file(&self) -> PathBuf {
        self.dirs.state_file("displayd-outputs")
    }

    fn dropin_file(&self) -> PathBuf {
        self.dirs.config.join(DROPIN)
    }

    /// Says `msg` once for `key` until `ok(key)` is called.
    fn report(&self, key: &str, msg: &str) {
        if lock(&self.reported).insert(key.to_string()) {
            log_warn!("{msg}");
        }
    }

    fn ok(&self, key: &str) {
        lock(&self.reported).remove(key);
    }

    // ------------------------------------------------------------------------------------------------- backlight access

    fn lights(&self) -> (Option<Light>, Option<Light>) {
        let root = self.cfg().sysfs;
        (pick_backlight(&sys::backlights(&root)).cloned(), sys::kbd_lights(&root).into_iter().next())
    }

    fn logind_set(&self, l: &Light, raw: u32) -> Result<(), String> {
        let cfg = self.cfg();
        let mut slot = lock(&self.bus);
        if slot.is_none() {
            *slot = Some(connect(BusKind::System, cfg.bus_address.as_deref())?);
        }
        let conn = slot.as_ref().expect("connected above");
        let t = Target::new(LOGIN, SESSION, SESSION_IFACE);
        match call(conn, &t, "SetBrightness", &(l.subsystem.as_str(), l.name.as_str(), raw)) {
            Ok(_) => Ok(()),
            Err(e) => {
                if matches!(e, malva_bus::Error::Local(_)) {
                    *slot = None;
                }
                Err(e.to_string())
            }
        }
    }

    fn write_light(&self, l: &Light, raw: u32) -> Result<(), String> {
        let raw = raw.min(l.max);
        let logind = match self.logind_set(l, raw) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        sys::write_direct(&self.cfg().sysfs, l, raw).map_err(|io| explain_write_failure(&l.name, &logind, &io.to_string()))
    }

    // ---------------------------------------------------------------------------------------------------- dim bookkeeping

    fn set_dim(&self, s: Option<Saved>) {
        match &s {
            Some(v) => {
                if let Err(e) = write_atomic(&self.dim_file(), v.render().as_bytes(), 0o600) {
                    self.report("dim-file", &format!("cannot remember the brightness before dimming ({e}): a restart while dim would not restore it"));
                }
            }
            None => {
                let _ = std::fs::remove_file(self.dim_file());
            }
        }
        *lock(&self.saved_dim) = s;
    }

    /// After a crash or restart while the screen was dim or blank: put the level back if nobody changed it since.
    fn recover_dim(&self) {
        let Ok(text) = std::fs::read_to_string(self.dim_file()) else { return };
        let _ = std::fs::remove_file(self.dim_file());
        let Some(saved) = Saved::parse(&text) else { return };
        let (bl, _) = self.lights();
        if let Some(l) = bl.filter(|l| l.name == saved.device) {
            if let Some(raw) = restore_to(&saved, l.raw) {
                match self.write_light(&l, raw) {
                    Ok(()) => log_info!("put the brightness of {} back to {raw} (the service had stopped while the screen was dim)", l.name),
                    Err(e) => log_warn!("{e}"),
                }
            }
        }
    }

    // ------------------------------------------------------------------------------------------------------ state reading

    fn read(&self) -> DisplayState {
        let (bl, kbd) = self.lights();
        // a screen that is no longer at the level the daemon set was changed by someone else: the dim is over
        {
            let saved = lock(&self.saved_dim).clone();
            if let Some(sv) = saved {
                if bl.as_ref().map(|l| (l.name.as_str(), l.raw)) != Some((sv.device.as_str(), sv.set)) {
                    self.set_dim(None);
                }
            }
        }
        let dimmed = lock(&self.saved_dim).as_ref().map(Saved::dimmed).unwrap_or_default();
        let mut s = DisplayState { backlight: bl, dimmed, kbd, ..DisplayState::default() };
        let comp = self.comp();
        match comp.info() {
            Ok(info) => {
                s.comp = true;
                s.outputs = info.outputs;
                s.layout = info.layout;
                s.night = comp.night().ok();
                self.ok("compositor");
            }
            Err(e) if e.is_away() => {}
            Err(e) => self.report("compositor", &format!("the compositor's answer was not understood: {e}")),
        }
        s
    }

    fn send(&self, command: &str) -> Result<(), CompError> {
        self.comp().call(command).map(|_| ())
    }

    fn load_saved_outputs(&self) -> Vec<SavedOutput> {
        std::fs::read_to_string(self.outputs_file()).map(|t| parse_saved_outputs(&t)).unwrap_or_default()
    }

    fn remember_outputs(&self, names: &[String]) {
        let now = self.read();
        let mut saved = self.load_saved_outputs();
        for o in now.outputs.iter().filter(|o| names.contains(&o.name)) {
            remember(&mut saved, o);
        }
        if let Err(e) = write_atomic(&self.outputs_file(), render_saved_outputs(&saved).as_bytes(), 0o600) {
            self.report("outputs-file", &format!("cannot remember the screen settings: {e}"));
        }
    }

    // ----------------------------------------------------------------------------------------------- applying the settings

    fn write_dropin(&self, snap: &Snapshot) {
        let want = input_dropin(snap);
        let path = self.dropin_file();
        if std::fs::read_to_string(&path).map(|t| t == want).unwrap_or(false) {
            return;
        }
        match write_atomic(&path, want.as_bytes(), 0o644) {
            Ok(()) => {
                self.ok("dropin");
                log_info!("wrote the pointer settings to {}", path.display());
                self.nudge_compositor();
            }
            Err(e) => self.report("dropin", &format!("cannot write {}: {e}", path.display())),
        }
    }

    /// The compositor watches only the `compositor.d` folders that existed when it started, so after a write it is asked to read
    /// its files again. When it is not running (or has no JSON socket) it reads the file at its next start.
    fn nudge_compositor(&self) {
        let cfg = self.cfg();
        let ipc = cfg.compositor_ipc.unwrap_or_else(|| self.dirs.compositor_ipc());
        match malva_comp::reload_config(&ipc, cfg.timeout) {
            Ok(_) => self.ok("reload"),
            Err(e) if e.is_away() => {}
            Err(e) => self.report("reload", &format!("the compositor did not accept the pointer settings: {e}")),
        }
    }

    /// Makes the compositor match the settings; true when it was told something (so the state is read again).
    fn reconcile(&self, s: &DisplayState) -> bool {
        let snap = Snapshot::from_dirs(&self.dirs);
        self.write_dropin(&snap);
        if !s.comp {
            return false;
        }
        let told = std::cell::Cell::new(false);
        let run = |what: &str, cmd: &str| {
            told.set(true);
            match self.send(cmd) {
                Ok(()) => self.ok(what),
                Err(e) => self.report(what, &format!("the compositor refused `{cmd}`: {e}")),
            }
        };
        if let Some(have) = &s.night {
            for cmd in night_commands(&night_want(&snap), have) {
                run("night-light", &cmd);
            }
        }
        let want = snap.get("input.keyboard-layout").unwrap_or("us").to_string();
        if want != s.layout {
            let refused = lock(&self.layout_refused).clone();
            if refused.as_deref() != Some(want.as_str()) {
                if !valid_layout(&want) {
                    self.report("layout", &format!("`{want}` is not a keyboard layout name"));
                    *lock(&self.layout_refused) = Some(want);
                } else {
                    match self.send(&format!("keymap {want}")) {
                        Ok(()) => {
                            self.ok("layout");
                            told.set(true);
                        }
                        Err(e) => {
                            self.report("layout", &format!("the compositor does not know the keyboard layout `{want}`: {e}"));
                            *lock(&self.layout_refused) = Some(want);
                        }
                    }
                }
            }
        } else {
            *lock(&self.layout_refused) = None;
            self.ok("layout");
        }
        let plan = restore_plan(&self.load_saved_outputs(), &lock(&self.prev).outputs, &s.outputs);
        for cmd in plan {
            run("outputs", &cmd);
        }
        told.get()
    }

    /// Read, apply the settings, read again if anything was sent, publish what changed.
    fn tick_locked(&self) -> DisplayState {
        let mut s = self.read();
        if self.reconcile(&s) {
            s = self.read();
        }
        let mut prev = lock(&self.prev);
        let events = diff(&prev, &s);
        self.hub.publish(s.clone(), events);
        *prev = s.clone();
        s
    }

    fn tick(&self) -> DisplayState {
        let _g = lock(&self.op);
        self.tick_locked()
    }
}

fn light_row(l: &Light, chosen: bool) -> Vec<String> {
    vec![l.name.clone(), l.kind.name().to_string(), l.percent().to_string(), l.raw.to_string(), l.max.to_string(), yn(chosen).to_string()]
}

fn dash(s: &str) -> String {
    if s.is_empty() {
        "-".into()
    } else {
        s.to_string()
    }
}

struct Ctl {
    core: Arc<Core>,
}

impl Ctl {
    /// `brightness` and `kbd`: read the level, or change it and say the new percent.
    fn level(&self, req: &Request, kbd: bool) -> Result<String, String> {
        let core = &self.core;
        let _g = lock(&core.op);
        let (bl, kb) = core.lights();
        let light = if kbd { kb } else { bl }.ok_or(if kbd { "this computer has no keyboard backlight" } else { "this computer has no screen backlight" })?;
        let Some(arg) = req.arg(0) else { return Ok(light.percent().to_string()) };
        let raw = target_raw(&light, parse_change(arg)?, if kbd { 0 } else { MIN_PERCENT })?;
        if raw != light.raw {
            core.write_light(&light, raw)?;
        }
        if !kbd {
            // what the person chose now is what counts; a later `restore` has nothing to put back
            core.set_dim(None);
        }
        core.tick_locked();
        Ok(percent_of(raw, light.max).to_string())
    }

    fn dim_verb(&self, blank: bool) -> Result<String, String> {
        let core = &self.core;
        let _g = lock(&core.op);
        let (bl, _) = core.lights();
        let light = bl.ok_or("this computer has no screen backlight to dim")?;
        let saved = lock(&core.saved_dim).clone();
        let word = if blank { "blank" } else { "dim" };
        match (&saved, blank) {
            (Some(s), true) if s.blank => return Ok("already blank".into()),
            (Some(_), false) => return Ok("already dim".into()),
            _ => {}
        }
        let before = saved.as_ref().map(|s| s.raw).unwrap_or(light.raw);
        let target = if blank {
            0
        } else {
            let level = Snapshot::from_dirs(&core.dirs).int("display.idle-dim-level").clamp(0, 100) as u32;
            let t = dim_raw(light.raw, level);
            if t >= light.raw {
                // already as dim as asked for: nothing to change and nothing to restore
                return Ok("already dim".into());
            }
            t
        };
        if light.raw == target {
            return Ok(format!("already {word}"));
        }
        core.write_light(&light, target)?;
        core.set_dim(Some(Saved { device: light.name.clone(), raw: before, set: target, blank }));
        core.tick_locked();
        Ok(word.into())
    }

    fn restore_verb(&self) -> Result<String, String> {
        let core = &self.core;
        let _g = lock(&core.op);
        let Some(saved) = lock(&core.saved_dim).clone() else { return Ok("not dimmed".into()) };
        let (bl, _) = core.lights();
        let verdict = match bl.filter(|l| l.name == saved.device) {
            None => "gone",
            Some(l) => match restore_to(&saved, l.raw) {
                Some(raw) => {
                    core.write_light(&l, raw)?;
                    "restored"
                }
                None => "changed meanwhile",
            },
        };
        core.set_dim(None);
        core.tick_locked();
        Ok(verdict.into())
    }

    fn need_comp(&self) -> Result<DisplayState, String> {
        let s = self.core.read();
        if s.comp {
            Ok(s)
        } else {
            Err("the compositor is not running, so there are no screens to change".into())
        }
    }

    fn find<'a>(&self, s: &'a DisplayState, key: &str) -> Result<&'a Output, String> {
        s.outputs.iter().find(|o| o.name == key).ok_or_else(|| format!("no screen called `{key}` (see `outputs`)"))
    }

    fn send(&self, cmd: &str) -> Result<(), String> {
        self.core.send(cmd).map_err(|e| e.to_string())
    }

    fn output_change(&self, req: &Request) -> Result<String, String> {
        let core = &self.core;
        let _g = lock(&core.op);
        let s = self.need_comp()?;
        let name = req.need(0, "a screen name (see `outputs`)")?;
        let o = self.find(&s, name)?.clone();
        match req.verb.as_str() {
            "output-mode" => {
                let (w, h) = parse_size(req.need(1, "a size like 1920x1080")?)?;
                let scale = req.arg(2).map(parse_scale).transpose()?.unwrap_or(o.scale);
                let mhz = req.arg(3).map(parse_refresh).transpose()?.unwrap_or(o.refresh_mhz);
                self.send(&format!("output-mode {} {w} {h} {scale} {mhz}", o.name))?;
            }
            "output-scale" => {
                let scale = parse_scale(req.need(1, "a scale like 1, 1.25 or 2")?)?;
                self.send(&format!("output-mode {} {} {} {scale} {}", o.name, o.w, o.h, o.refresh_mhz))?;
            }
            _ => {
                let pos = |i: usize, what: &str| -> Result<i32, String> {
                    let a = req.need(i, what)?;
                    a.parse::<i32>().ok().filter(|v| v.abs() <= 100_000).ok_or_else(|| format!("`{a}` is not a position (a whole number)"))
                };
                let (x, y) = (pos(1, "an x position")?, pos(2, "a y position")?);
                self.send(&format!("output-move {} {x} {y}", o.name))?;
            }
        }
        core.remember_outputs(std::slice::from_ref(&o.name));
        let s = core.tick_locked();
        let o = s.outputs.iter().find(|p| p.name == o.name).ok_or("the screen went away")?;
        Ok(format!("{}x{} {} {}Hz at {},{}", o.w, o.h, o.scale, o.hz(), o.x, o.y))
    }
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let core = &self.core;
        match req.verb.as_str() {
            "status" => {
                let s = core.hub.get();
                let bl = s.backlight.as_ref();
                reply.row(&["backlight".to_string(), bl.map(|l| l.name.clone()).unwrap_or_else(|| "-".into())]);
                reply.row(&["brightness".to_string(), bl.map(|l| l.percent().to_string()).unwrap_or_else(|| "-".into())]);
                reply.row(&["raw".to_string(), bl.map(|l| format!("{}/{}", l.raw, l.max)).unwrap_or_else(|| "-".into())]);
                reply.row(&["dimmed", s.dimmed.name()]);
                reply.row(&["kbd-backlight".to_string(), s.kbd.as_ref().map(|l| l.percent().to_string()).unwrap_or_else(|| "-".into())]);
                reply.row(&["compositor", yn(s.comp)]);
                reply.row(&["layout".to_string(), dash(&s.layout)]);
                if let Some(bad) = lock(&core.layout_refused).as_ref() {
                    reply.row(&["layout-refused", bad.as_str()]);
                }
                match &s.night {
                    Some(n) => {
                        reply.row(&["night-light", if n.mode == "off" { "off" } else { "on" }]);
                        reply.row(&["night-light-kelvin".to_string(), n.kelvin.to_string()]);
                        reply.row(&["night-light-hours".to_string(), format!("{}-{}", n.start, n.end)]);
                        reply.row(&["night-light-now".to_string(), n.active_kelvin.map(|k| k.to_string()).unwrap_or_else(|| "-".into())]);
                    }
                    None => reply.row(&["night-light", "-"]),
                }
                reply.row(&["outputs".to_string(), s.outputs.len().to_string()]);
                Ok(())
            }
            "backlights" => {
                let root = core.cfg().sysfs;
                let all = sys::backlights(&root);
                let chosen = pick_backlight(&all).map(|l| l.name.clone());
                for l in &all {
                    reply.row(&light_row(l, chosen.as_deref() == Some(l.name.as_str())));
                }
                Ok(())
            }
            "brightness" => self.level(req, false).map(|v| reply.one(v)),
            "kbd" => self.level(req, true).map(|v| reply.one(v)),
            "dim" => self.dim_verb(false).map(|v| reply.one(v)),
            "blank" => self.dim_verb(true).map(|v| reply.one(v)),
            "restore" => self.restore_verb().map(|v| reply.one(v)),
            "night-light" => {
                let s = core.hub.get();
                let snap = Snapshot::from_dirs(&core.dirs);
                let want = night_want(&snap);
                reply.row(&["setting", yn(want.on)]);
                reply.row(&["warmth-kelvin".to_string(), want.kelvin.to_string()]);
                reply.row(&["hours".to_string(), format!("{}-{}", want.from, want.to)]);
                match &s.night {
                    Some(n) => {
                        reply.row(&["compositor-mode".to_string(), n.mode.clone()]);
                        reply.row(&["now-kelvin".to_string(), n.active_kelvin.map(|k| k.to_string()).unwrap_or_else(|| "-".into())]);
                    }
                    None => reply.row(&["compositor-mode", "-"]),
                }
                Ok(())
            }
            "outputs" => {
                let s = core.hub.get();
                for o in &s.outputs {
                    reply.row(&[
                        o.name.clone(),
                        format!("{} {}", o.make, o.model).trim().to_string(),
                        format!("{}x{}", o.w, o.h),
                        o.scale.to_string(),
                        o.hz(),
                        o.x.to_string(),
                        o.y.to_string(),
                        yn(o.primary).to_string(),
                    ]);
                }
                Ok(())
            }
            "output-mode" | "output-scale" | "output-move" => self.output_change(req).map(|v| reply.one(v)),
            "output-arrange" => {
                let _g = lock(&core.op);
                let s = self.need_comp()?;
                self.send("pack-outputs")?;
                core.remember_outputs(&s.outputs.iter().map(|o| o.name.clone()).collect::<Vec<_>>());
                core.tick_locked();
                reply.one("ok");
                Ok(())
            }
            "refresh" => {
                core.tick();
                reply.one("ok");
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<std::sync::mpsc::Receiver<Vec<String>>, String>> {
        (req.verb == "watch").then(|| Ok(self.core.hub.subscribe(|s| s.snapshot_events())))
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let cfg = Cfg::from_conf(&ctx.conf);
    let (hub, rx) = Hub::new(DisplayState::default());
    let core = Arc::new(Core {
        cfg: Mutex::new(cfg.clone()),
        dirs: ctx.dirs.clone(),
        hub: hub.clone(),
        prev: Mutex::new(DisplayState::default()),
        bus: Mutex::new(None),
        saved_dim: Mutex::new(None),
        reported: Mutex::new(HashSet::new()),
        layout_refused: Mutex::new(None),
        op: Mutex::new(()),
    });
    core.recover_dim();
    malva_core::settings::follow(&ctx.dirs, &["display.", "input."], hub.trigger()).map_err(|e| e.to_string())?;

    // the first reading (and the first application of the settings) comes before the first client can ask
    core.tick();

    let handler = Arc::new(Ctl { core: core.clone() });
    let server = ctx.serve(handler).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready("watching the backlight and the compositor");

    run_loop_with(&ctx.waker, &rx, cfg.poll, cfg.gap, |tick| {
        if tick == Tick::Reload {
            *lock(&core.cfg) = Cfg::from_conf(&ctx.load_conf());
            log_info!("configuration reloaded");
        }
        core.tick();
    });
    drop(server);
    Ok(())
}
