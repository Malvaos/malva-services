//! The real `malva-portald` against a private session bus, a fake logind on a private "system" bus, a stand-in compositor
//! (replies captured from the real one), the real `malva-settingsd` and either a recording fake of
//! `org.freedesktop.Notifications` or the real `malva-notifyd`. The test plays the portal frontend: it calls the backend's
//! methods by name, the way `xdg-desktop-portal` does.
//!
//! Nothing here runs the real frontend (it is not installed in the test environment): the method names, argument types and
//! return types follow the portal documentation.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use malva_bus::{call, connect, pump, signal_rule, BusKind, Error as BusError, Target};
use malva_core::notify::{Notification, Urgency};
use malva_core::paths::Dirs;
use malva_core::settings::Settings;
use malva_fakes::compositor::FakeCompositor;
use malva_fakes::logind::FakeLogind;
use malva_testkit::{eventually, Bus, InProc, Rig};
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const BIN: &str = env!("CARGO_BIN_EXE_malva-portald");
const T: Duration = Duration::from_secs(10);
const NAME: &str = "org.freedesktop.impl.portal.desktop.malva";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS: &str = "org.freedesktop.impl.portal.Settings";
const INHIBIT: &str = "org.freedesktop.impl.portal.Inhibit";
const NOTIFICATION: &str = "org.freedesktop.impl.portal.Notification";
const SCREENSHOT: &str = "org.freedesktop.impl.portal.Screenshot";
const REQUEST: &str = "org.freedesktop.impl.portal.Request";
const SESSION: &str = "org.freedesktop.impl.portal.Session";

type Dict = HashMap<String, OwnedValue>;

// ---------------------------------------------------------------------------------------------- a fake notification service

#[derive(Clone, Debug, PartialEq)]
struct Notify {
    app: String,
    replaces: u32,
    icon: String,
    summary: String,
    body: String,
    actions: Vec<String>,
    urgency: Option<u8>,
    desktop_entry: Option<String>,
    timeout: i32,
}

#[derive(Default)]
struct Recorded {
    notifies: Vec<Notify>,
    closed: Vec<u32>,
    next: u32,
}

struct FakeNotifications(Arc<Mutex<Recorded>>);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeNotifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(&self, app_name: String, replaces_id: u32, app_icon: String, summary: String, body: String, actions: Vec<String>, hints: Dict, expire_timeout: i32) -> u32 {
        let mut r = self.0.lock().unwrap();
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            r.next += 1;
            100 + r.next
        };
        let urgency = hints.get("urgency").and_then(|v| u8::try_from(v.try_clone().unwrap()).ok());
        let desktop_entry = hints.get("desktop-entry").and_then(|v| String::try_from(v.try_clone().unwrap()).ok());
        r.notifies.push(Notify { app: app_name, replaces: replaces_id, icon: app_icon, summary, body, actions, urgency, desktop_entry, timeout: expire_timeout });
        id
    }

    fn close_notification(&self, id: u32) {
        self.0.lock().unwrap().closed.push(id);
    }
}

// ---------------------------------------------------------------------------------------------------------------- the world

#[derive(Clone, Copy, PartialEq)]
enum Notifications {
    None,
    Fake,
    Real,
}

struct Opts {
    settings: String,
    logind: bool,
    comp: bool,
    notifications: Notifications,
    /// Extra lines for `portald.conf`.
    conf: String,
    /// The body of the consent program (`$D` is its scratch directory), if there is one.
    consent: Option<String>,
    /// The whole tree (and so the runtime directory) has a space in its name.
    spaced: bool,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { settings: String::new(), logind: true, comp: true, notifications: Notifications::None, conf: String::new(), consent: None, spaced: false }
    }
}

/// The fields are dropped in this order: everything that talks to a bus goes before the buses do.
struct World {
    rig: Rig,
    fe: Connection,
    sysc: Connection,
    comp: Option<FakeComponent>,
    lg: Option<FakeLogind>,
    _notifyd: Option<InProc>,
    _notes_conn: Option<Connection>,
    _settingsd: InProc,
    rec: Arc<Mutex<Recorded>>,
    panel: UnixDatagram,
    dirs: Dirs,
    scratch: PathBuf,
    pictures: PathBuf,
    ses: Bus,
    sys: Bus,
    root: tempfile::TempDir,
}

type FakeComponent = FakeCompositor;

fn start(o: Opts) -> Option<World> {
    let root = tempfile::Builder::new().prefix(if o.spaced { "m p" } else { "mp" }).tempdir_in("/tmp").unwrap();
    let dirs = Dirs::under(root.path());
    for d in [&dirs.home, &dirs.runtime, &dirs.config, &dirs.data, &dirs.state, &dirs.cache] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    let sys = Bus::start()?;
    let ses = Bus::start()?;
    let lg = o.logind.then(|| FakeLogind::start(&sys.address));
    std::fs::write(dirs.config_file("settings.conf"), &o.settings).unwrap();
    let settingsd = InProc::start("settingsd", &dirs, "", malva_settingsd::run);
    let comp = o.comp.then(|| FakeCompositor::start(&dirs.compositor_socket()));

    let panel_path = root.path().join("panel.sock");
    let panel = UnixDatagram::bind(&panel_path).unwrap();
    let rec = Arc::new(Mutex::new(Recorded::default()));
    let (mut notifyd, mut notes_conn) = (None, None);
    match o.notifications {
        Notifications::None => {}
        Notifications::Fake => {
            let c = connect(BusKind::Session, Some(&ses.address)).unwrap();
            c.object_server().at("/org/freedesktop/Notifications", FakeNotifications(rec.clone())).unwrap();
            c.request_name("org.freedesktop.Notifications").unwrap();
            notes_conn = Some(c);
        }
        Notifications::Real => {
            let conf = format!("bus-address = {}\npanel-socket = {}\n", ses.address, panel_path.display());
            notifyd = Some(InProc::start("notifyd", &dirs, &conf, malva_notifyd::run));
        }
    }

    let scratch = root.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let pictures = root.path().join("pictures");
    let mut conf = format!("bus-address = {}\nsession-bus-address = {}\nscreenshot-dir = {}\nmonitor-poll-ms = 100\n", sys.address, ses.address, pictures.display());
    if let Some(body) = &o.consent {
        let script = root.path().join("consent.sh");
        std::fs::write(&script, format!("#!/bin/sh\nD={}\necho \"$@\" >> \"$D/consent-args\"\n{body}\n", scratch.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        conf.push_str(&format!("consent-command = {}\n", script.display()));
    }
    conf.push_str(&o.conf);
    std::fs::write(dirs.config_file("portald.conf"), conf).unwrap();

    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    let fe = connect(BusKind::Session, Some(&ses.address)).unwrap();
    let sysc = connect(BusKind::System, Some(&sys.address)).unwrap();
    Some(World { rig, dirs, root, ses, sys, fe, sysc, comp, lg, rec, panel, _settingsd: settingsd, _notifyd: notifyd, _notes_conn: notes_conn, scratch, pictures })
}

macro_rules! world {
    () => {
        world!(Opts::default())
    };
    ($opts:expr) => {
        match start($opts) {
            Some(w) => w,
            None => {
                eprintln!("SKIPPED: dbus-daemon is not installed");
                return;
            }
        }
    };
}

fn handle(n: u32) -> String {
    format!("/org/freedesktop/portal/desktop/request/1_99/t{n}")
}

fn session_handle(n: u32) -> String {
    format!("/org/freedesktop/portal/desktop/session/1_99/s{n}")
}

fn path(p: &str) -> ObjectPath<'_> {
    ObjectPath::try_from(p).unwrap()
}

fn dict(entries: Vec<(&str, Value<'_>)>) -> Dict {
    entries.into_iter().map(|(k, v)| (k.to_string(), OwnedValue::try_from(v).unwrap())).collect()
}

fn text(v: &OwnedValue) -> String {
    String::try_from(v.try_clone().unwrap()).unwrap()
}

impl World {
    fn backend(&self, iface: &str) -> Target {
        Target::new(NAME, PATH, iface)
    }

    fn call<B>(&self, iface: &str, method: &str, body: &B) -> Result<zbus::Message, BusError>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        call(&self.fe, &self.backend(iface), method, body)
    }

    fn ctl(&self, verb: &str) -> Vec<Vec<String>> {
        malva_core::ctl::Client::at(&self.dirs, "portald").call(verb, &[]).unwrap()
    }

    fn read_all(&self, patterns: &[&str]) -> HashMap<String, Dict> {
        let p: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
        self.call(SETTINGS, "ReadAll", &(p,)).unwrap().body().deserialize().unwrap()
    }

    fn inhibit(&self, h: &str, app: &str, flags: u32, reason: Option<&str>) -> Result<(), BusError> {
        let mut o: HashMap<&str, Value<'_>> = HashMap::new();
        if let Some(r) = reason {
            o.insert("reason", Value::from(r.to_string()));
        }
        self.call(INHIBIT, "Inhibit", &(path(h), app, "", flags, o)).map(|_| ())
    }

    fn close(&self, h: &str) {
        call(&self.fe, &Target::new(NAME, h, REQUEST), "Close", &()).unwrap();
    }

    /// `(what, who, why, mode)` of every inhibitor logind holds.
    fn logind(&self) -> Vec<(String, String, String, String)> {
        let t = Target::new("org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager");
        let rows: Vec<(String, String, String, String, u32, u32)> = call(&self.sysc, &t, "ListInhibitors", &()).unwrap().body().deserialize().unwrap();
        rows.into_iter().map(|r| (r.0, r.1, r.2, r.3)).collect()
    }

    /// How many times the portal asked logind for an inhibitor (whether or not it still holds it).
    fn logind_inhibit_calls(&self) -> usize {
        self.lg.as_ref().expect("a fake logind").log.count("Inhibit(")
    }

    fn wait_logind(&self, n: usize) {
        assert!(eventually(T, || (self.logind().len() == n).then_some(())).is_some(), "logind has {:?}\n{}", self.logind(), self.rig.log());
    }

    /// `true` while an object answers at `p`.
    fn exported(&self, p: &str) -> bool {
        call(&self.fe, &Target::new(NAME, p, "org.freedesktop.DBus.Introspectable"), "Introspect", &()).is_ok()
    }

    fn wait_gone(&self, p: &str) {
        assert!(eventually(T, || (!self.exported(p)).then_some(())).is_some(), "{p} is still there\n{}", self.rig.log());
    }

    fn screenshot(&self, h: &str, app: &str) -> (u32, Dict) {
        let r = self.call(SCREENSHOT, "Screenshot", &(path(h), app, "", HashMap::<&str, Value<'_>>::new())).unwrap_or_else(|e| panic!("Screenshot: {e}\n{}", self.rig.log()));
        r.body().deserialize().unwrap()
    }

    fn comp(&self) -> &FakeCompositor {
        self.comp.as_ref().expect("a compositor")
    }

    fn shots_asked(&self) -> usize {
        self.comp().commands().iter().filter(|c| c.starts_with("shot ")).count()
    }

    fn pictures(&self) -> Vec<PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(&self.pictures).map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect()).unwrap_or_default();
        v.sort();
        v
    }

    fn work_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.dirs.socket_dir().join("portald")).map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect()).unwrap_or_default()
    }

    fn consent_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.scratch.join("consent-args")).map(|t| t.lines().map(str::to_string).collect()).unwrap_or_default()
    }

    fn note_within(&self, ms: u64) -> Option<Notification> {
        self.panel.set_read_timeout(Some(Duration::from_millis(ms))).unwrap();
        let mut buf = vec![0u8; 70_000];
        let n = self.panel.recv(&mut buf).ok()?;
        Notification::from_wire(std::str::from_utf8(&buf[..n]).unwrap())
    }

    fn notifies(&self) -> Vec<Notify> {
        self.rec.lock().unwrap().notifies.clone()
    }

    fn signals(&self, iface: &'static str, member: &'static str) -> Receiver<zbus::Message> {
        let (tx, rx) = channel();
        let rule = signal_rule(Some(NAME), None, Some(iface), Some(member)).unwrap();
        pump(&self.fe, rule, move |m| tx.send(m.clone()).is_ok()).unwrap();
        rx
    }
}

// ----------------------------------------------------------------------------------------------------------------- settings

#[test]
fn the_appearance_settings_are_read_in_the_types_the_portal_documents() {
    let w = world!(Opts { settings: "appearance.theme = dark\nappearance.accent = #336699\na11y.high-contrast = true\n".into(), ..Opts::default() });
    let all = w.read_all(&[]);
    let app = &all["org.freedesktop.appearance"];
    assert_eq!(u32::try_from(app["color-scheme"].try_clone().unwrap()).unwrap(), 1);
    assert_eq!(u32::try_from(app["contrast"].try_clone().unwrap()).unwrap(), 1);
    assert_eq!(u32::try_from(app["reduced-motion"].try_clone().unwrap()).unwrap(), 0);
    assert_eq!(app["accent-color"].value_signature().to_string(), "(ddd)");
    let Value::Structure(s) = &*app["accent-color"] else { panic!("not a struct") };
    let f: Vec<f64> = s.fields().iter().map(|v| f64::try_from(v.try_clone().unwrap()).unwrap()).collect();
    assert!((f[0] - 0x33 as f64 / 255.0).abs() < 1e-9 && (f[1] - 0x66 as f64 / 255.0).abs() < 1e-9 && (f[2] - 0x99 as f64 / 255.0).abs() < 1e-9, "{f:?}");
    let gnome = &all["org.gnome.desktop.interface"];
    assert_eq!(text(&gnome["color-scheme"]), "prefer-dark");
    assert_eq!(text(&gnome["clock-format"]), "24h");
    assert_eq!(f64::try_from(gnome["text-scaling-factor"].try_clone().unwrap()).unwrap(), 1.0);
    assert!(bool::try_from(gnome["enable-animations"].try_clone().unwrap()).unwrap());
}

#[test]
fn read_and_read_one_answer_one_value_and_say_when_there_is_none() {
    let w = world!(Opts { settings: "appearance.theme = light\n".into(), ..Opts::default() });
    for method in ["Read", "ReadOne"] {
        let v: OwnedValue = w.call(SETTINGS, method, &("org.freedesktop.appearance", "color-scheme")).unwrap().body().deserialize().unwrap();
        assert_eq!(u32::try_from(v).unwrap(), 2, "{method}");
        for (ns, key) in [("org.freedesktop.appearance", "nope"), ("org.nope", "color-scheme")] {
            match w.call(SETTINGS, method, &(ns, key)) {
                Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.NotFound"), "{e}"),
                other => panic!("{method} {ns} {key}: {:?}", other.map(|_| ())),
            }
        }
    }
}

#[test]
fn read_all_filters_by_namespace() {
    let w = world!();
    let a = w.read_all(&["org.freedesktop.*"]);
    assert_eq!(a.keys().collect::<Vec<_>>(), ["org.freedesktop.appearance"]);
    let b = w.read_all(&["org.gnome.desktop.interface"]);
    assert_eq!(b.keys().collect::<Vec<_>>(), ["org.gnome.desktop.interface"]);
    assert!(w.read_all(&["org.example.nothing"]).is_empty());
    assert_eq!(w.read_all(&[""]).len(), 2);
    assert_eq!(w.read_all(&["org.freedesktop.appearance", "org.gnome.*"]).len(), 2);
}

#[test]
fn a_change_in_the_settings_is_announced_once_and_only_for_what_changed() {
    let w = world!(Opts { settings: "appearance.theme = light\n".into(), ..Opts::default() });
    let rx = w.signals(SETTINGS, "SettingChanged");
    // let the daemon's own start-up refresh pass, so only the change below is counted
    std::thread::sleep(Duration::from_millis(600));
    while rx.try_recv().is_ok() {}
    Settings::connect(&w.dirs).set("appearance.theme", "dark").unwrap();
    let mut seen: Vec<(String, String, OwnedValue)> = Vec::new();
    while let Ok(m) = rx.recv_timeout(Duration::from_millis(1500)) {
        seen.push(m.body().deserialize().unwrap());
    }
    let keys: Vec<String> = seen.iter().map(|s| format!("{} {}", s.0, s.1)).collect();
    assert_eq!(keys, ["org.freedesktop.appearance color-scheme", "org.freedesktop.appearance accent-color", "org.gnome.desktop.interface color-scheme"], "{}", w.rig.log());
    assert_eq!(u32::try_from(seen[0].2.try_clone().unwrap()).unwrap(), 1);
    assert_eq!(text(&seen[2].2), "prefer-dark");
    // the value read afterwards is the new one
    let v: OwnedValue = w.call(SETTINGS, "ReadOne", &("org.freedesktop.appearance", "color-scheme")).unwrap().body().deserialize().unwrap();
    assert_eq!(u32::try_from(v).unwrap(), 1);
    // a change of something that is not shown makes no signal
    while rx.try_recv().is_ok() {}
    Settings::connect(&w.dirs).set("power.profile", "performance").ok();
    assert!(rx.recv_timeout(Duration::from_millis(800)).is_err());
    // and so does setting the same value again
    Settings::connect(&w.dirs).set("appearance.theme", "dark").unwrap();
    assert!(rx.recv_timeout(Duration::from_millis(800)).is_err());
}

#[test]
fn every_interface_says_its_version() {
    let w = world!();
    for (iface, want) in [(SETTINGS, 2u32), (INHIBIT, 3), (NOTIFICATION, 2), (SCREENSHOT, 2)] {
        let v: OwnedValue = call(&w.fe, &Target::new(NAME, PATH, "org.freedesktop.DBus.Properties"), "Get", &(iface, "version")).unwrap().body().deserialize().unwrap();
        let inner = match &*v {
            Value::Value(i) => u32::try_from((**i).try_clone().unwrap()).unwrap(),
            _ => u32::try_from(v.try_clone().unwrap()).unwrap(),
        };
        assert_eq!(inner, want, "{iface}");
    }
}

// ------------------------------------------------------------------------------------------------------------------ inhibit

#[test]
fn an_app_that_wants_the_computer_awake_gets_a_logind_inhibitor_until_its_request_is_closed() {
    let w = world!();
    let h = handle(1);
    w.inhibit(&h, "org.mpv.Mpv", 4 | 8, Some("Playing a video")).unwrap();
    assert_eq!(w.logind(), [("sleep:idle".to_string(), "org.mpv.Mpv".to_string(), "Playing a video".to_string(), "block".to_string())]);
    assert_eq!(w.ctl("inhibitors"), [["org.mpv.Mpv", "sleep,idle", "Playing a video"]]);
    assert!(w.exported(&h));
    let st = w.ctl("status");
    assert_eq!(st[0], ["inhibitors", "1"]);
    w.close(&h);
    w.wait_logind(0);
    w.wait_gone(&h);
    assert!(w.ctl("inhibitors").is_empty());
}

#[test]
fn idle_alone_and_sleep_alone_hold_back_only_that() {
    let w = world!();
    w.inhibit(&handle(1), "a", 8, None).unwrap();
    w.inhibit(&handle(2), "b", 4, None).unwrap();
    let mut got: Vec<(String, String)> = w.logind().into_iter().map(|r| (r.0, r.2)).collect();
    got.sort();
    assert_eq!(got, [("idle".to_string(), "asked to keep the computer awake".to_string()), ("sleep".to_string(), "asked to keep the computer awake".to_string())]);
}

#[test]
fn logging_out_cannot_be_held_back_and_the_app_is_not_made_to_fail_for_it() {
    let w = world!();
    let h = handle(1);
    w.inhibit(&h, "org.example.Editor", 1 | 2, Some("Unsaved work")).unwrap();
    assert!(w.logind().is_empty(), "logind has no logout inhibitor to give");
    assert!(w.exported(&h), "the request object still exists, so closing it works");
    w.inhibit(&handle(2), "org.example.Editor", 1, None).unwrap();
    w.close(&h);
    w.wait_gone(&h);
    let said = w.rig.log().matches("only sleeping and going idle can be held back").count();
    assert_eq!(said, 1, "said once, not per request\n{}", w.rig.log());
}

#[test]
fn a_handle_must_be_a_request_path_and_may_be_used_once() {
    let w = world!();
    for bad in ["/org/freedesktop/DBus", "/org/freedesktop/portal/desktop", "/org/freedesktop/portal/desktop/other/x", "/"] {
        match w.inhibit(bad, "a", 8, None) {
            Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.InvalidArgument"), "{bad}: {e}"),
            other => panic!("{bad}: {:?}", other),
        }
    }
    assert!(w.logind().is_empty(), "nothing was taken for a refused handle");
    assert_eq!(w.logind_inhibit_calls(), 0, "logind was not even asked for a refused handle");
    let h = handle(1);
    w.inhibit(&h, "a", 8, None).unwrap();
    match w.inhibit(&h, "b", 8, None) {
        Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.Exists"), "{e}"),
        other => panic!("{:?}", other),
    }
    assert_eq!(w.logind().len(), 1, "the second request's inhibitor was given back");
    assert_eq!(w.ctl("inhibitors"), [["a", "idle", "asked to keep the computer awake"]]);
    // the portal's own objects cannot be replaced by a handle either
    assert!(w.exported(PATH));
}

#[test]
fn one_app_cannot_take_every_inhibitor() {
    let w = world!(Opts { conf: "max-inhibits-per-app = 2\nmax-inhibits = 3\n".into(), ..Opts::default() });
    w.inhibit(&handle(1), "greedy", 8, None).unwrap();
    w.inhibit(&handle(2), "greedy", 8, None).unwrap();
    assert!(matches!(w.inhibit(&handle(3), "greedy", 8, None), Err(BusError::Remote(e)) if e.starts_with("org.freedesktop.portal.Error.Failed")));
    w.inhibit(&handle(4), "polite", 8, None).unwrap();
    assert!(matches!(w.inhibit(&handle(5), "other", 8, None), Err(BusError::Remote(_))), "the total is limited too");
    assert_eq!(w.logind().len(), 3);
    w.close(&handle(1));
    w.wait_logind(2);
    w.inhibit(&handle(6), "greedy", 8, None).unwrap();
    assert_eq!(w.logind().len(), 3);
}

#[test]
fn without_logind_the_request_fails_and_leaves_nothing_behind() {
    let w = world!(Opts { logind: false, ..Opts::default() });
    let h = handle(1);
    match w.inhibit(&h, "a", 8, None) {
        Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.Failed"), "{e}"),
        other => panic!("{:?}", other),
    }
    assert!(!w.exported(&h));
    assert_eq!(w.ctl("status")[0], ["inhibitors", "0"]);
    // asking only for something logind cannot hold back needs no logind
    w.inhibit(&handle(2), "a", 1, None).unwrap();
}

#[test]
fn names_and_reasons_from_apps_are_cleaned_before_logind_shows_them() {
    let w = world!();
    w.inhibit(&handle(1), &format!("evil\u{1b}[31m{}", "x".repeat(400)), 8, Some("line\nbreak \u{7}bell")).unwrap();
    let r = &w.logind()[0];
    assert!(r.1.starts_with("evil[31mxxx") && r.1.chars().count() == 120, "{:?}", r.1);
    assert_eq!(r.2, "linebreak bell");
    w.inhibit(&handle(2), "", 8, None).unwrap();
    assert!(w.logind().iter().any(|r| r.1 == "an application"));
}

#[test]
fn when_the_daemon_stops_every_inhibitor_ends() {
    let mut w = world!();
    w.inhibit(&handle(1), "a", 4, None).unwrap();
    w.inhibit(&handle(2), "b", 8, None).unwrap();
    assert_eq!(w.logind().len(), 2);
    let status = w.rig.terminate(T);
    assert!(status.success(), "{status:?}\n{}", w.rig.log());
    w.wait_logind(0);
}

// ----------------------------------------------------------------------------------------------------------------- monitor

#[test]
fn a_monitor_session_is_told_whether_the_screen_is_locked() {
    let w = world!();
    let rx = w.signals(INHIBIT, "StateChanged");
    let (h, s) = (handle(1), session_handle(1));
    let code: u32 = w.call(INHIBIT, "CreateMonitor", &(path(&h), path(&s), "org.example.Chat", "")).unwrap().body().deserialize().unwrap();
    assert_eq!(code, 0);
    let next = |rx: &Receiver<zbus::Message>| -> (String, HashMap<String, OwnedValue>) {
        let m = rx.recv_timeout(T).unwrap_or_else(|_| panic!("no StateChanged\n{}", w.rig.log()));
        let (p, st): (zbus::zvariant::OwnedObjectPath, HashMap<String, OwnedValue>) = m.body().deserialize().unwrap();
        (p.to_string(), st)
    };
    let (p, st) = next(&rx);
    assert_eq!(p, s);
    assert!(!bool::try_from(st["screensaver-active"].try_clone().unwrap()).unwrap());
    assert_eq!(u32::try_from(st["session-state"].try_clone().unwrap()).unwrap(), 1);
    w.comp().set_locked(true);
    let (_, st) = next(&rx);
    assert!(bool::try_from(st["screensaver-active"].try_clone().unwrap()).unwrap());
    w.comp().set_locked(false);
    let (_, st) = next(&rx);
    assert!(!bool::try_from(st["screensaver-active"].try_clone().unwrap()).unwrap());
    // no change, no signal
    assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    // QueryEndResponse is accepted
    w.call(INHIBIT, "QueryEndResponse", &(path(&s),)).unwrap();
    // closing the session ends the messages and removes the object
    call(&w.fe, &Target::new(NAME, &s, SESSION), "Close", &()).unwrap();
    w.wait_gone(&s);
    w.comp().set_locked(true);
    assert!(rx.recv_timeout(Duration::from_millis(600)).is_err(), "a closed session hears nothing");
    assert_eq!(w.ctl("status").iter().find(|r| r[0] == "sessions").unwrap()[1], "0");
}

#[test]
fn a_session_needs_a_session_path_that_is_free() {
    let w = world!();
    let h = handle(1);
    match w.call(INHIBIT, "CreateMonitor", &(path(&h), path("/org/freedesktop/DBus"), "a", "")) {
        Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.InvalidArgument"), "{e}"),
        other => panic!("{:?}", other.map(|_| ())),
    }
    // a request path is not a session path
    match w.call(INHIBIT, "CreateMonitor", &(path(&h), path(&handle(2)), "a", "")) {
        Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.InvalidArgument"), "{e}"),
        other => panic!("{:?}", other.map(|_| ())),
    }
    let s = session_handle(1);
    w.call(INHIBIT, "CreateMonitor", &(path(&h), path(&s), "a", "")).unwrap();
    match w.call(INHIBIT, "CreateMonitor", &(path(&h), path(&s), "a", "")) {
        Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.Exists"), "{e}"),
        other => panic!("{:?}", other.map(|_| ())),
    }
}

#[test]
fn the_session_limit_holds() {
    let w = world!(Opts { conf: "max-monitors = 2\n".into(), ..Opts::default() });
    for i in 1..=2 {
        w.call(INHIBIT, "CreateMonitor", &(path(&handle(i)), path(&session_handle(i)), "a", "")).unwrap();
    }
    assert!(w.call(INHIBIT, "CreateMonitor", &(path(&handle(3)), path(&session_handle(3)), "a", "")).is_err());
    call(&w.fe, &Target::new(NAME, &session_handle(1), SESSION), "Close", &()).unwrap();
    w.wait_gone(&session_handle(1));
    w.call(INHIBIT, "CreateMonitor", &(path(&handle(4)), path(&session_handle(4)), "a", "")).unwrap();
}

// ------------------------------------------------------------------------------------------------------------ notifications

fn note_dict(entries: Vec<(&str, Value<'_>)>) -> Dict {
    dict(entries)
}

fn add(w: &World, app: &str, id: &str, n: Dict) -> Result<(), BusError> {
    w.call(NOTIFICATION, "AddNotification", &(app, id, n)).map(|_| ())
}

#[test]
fn a_notification_reaches_the_notification_service_with_what_the_app_gave() {
    let w = world!(Opts { notifications: Notifications::Fake, ..Opts::default() });
    add(&w, "org.example.Mail", "inbox-1", note_dict(vec![("title", "New mail".to_string().into()), ("body", "From Ana".to_string().into()), ("priority", "high".to_string().into())])).unwrap();
    assert_eq!(
        w.notifies(),
        [Notify { app: "org.example.Mail".into(), replaces: 0, icon: String::new(), summary: "New mail".into(), body: "From Ana".into(), actions: vec![], urgency: Some(1), desktop_entry: Some("org.example.Mail".into()), timeout: -1 }]
    );
    assert_eq!(w.ctl("status").iter().find(|r| r[0] == "notifications").unwrap()[1], "1");
}

#[test]
fn urgent_is_critical_and_low_is_low() {
    let w = world!(Opts { notifications: Notifications::Fake, ..Opts::default() });
    add(&w, "a", "1", note_dict(vec![("title", "Call".to_string().into()), ("priority", "urgent".to_string().into())])).unwrap();
    add(&w, "a", "2", note_dict(vec![("title", "Tip".to_string().into()), ("priority", "low".to_string().into())])).unwrap();
    add(&w, "a", "3", note_dict(vec![("title", "Plain".to_string().into())])).unwrap();
    let u: Vec<_> = w.notifies().iter().map(|n| n.urgency).collect();
    assert_eq!(u, [Some(2), Some(0), Some(1)]);
}

#[test]
fn the_same_id_replaces_the_notification_and_a_different_app_does_not() {
    let w = world!(Opts { notifications: Notifications::Fake, ..Opts::default() });
    let n = |t: &str| note_dict(vec![("title", t.to_string().into())]);
    add(&w, "a", "x", n("one")).unwrap();
    add(&w, "a", "x", n("two")).unwrap();
    add(&w, "b", "x", n("other app")).unwrap();
    add(&w, "a", "y", n("three")).unwrap();
    let got = w.notifies();
    assert_eq!(got.iter().map(|n| n.replaces).collect::<Vec<_>>(), [0, 101, 0, 0]);
    assert_eq!(got[1].summary, "two");
}

#[test]
fn removing_a_notification_closes_it_and_forgets_it() {
    let w = world!(Opts { notifications: Notifications::Fake, ..Opts::default() });
    add(&w, "a", "x", note_dict(vec![("title", "one".to_string().into())])).unwrap();
    w.call(NOTIFICATION, "RemoveNotification", &("a", "x")).unwrap();
    assert_eq!(w.rec.lock().unwrap().closed, [101]);
    // removing it again, or something unknown, is not an error and closes nothing
    w.call(NOTIFICATION, "RemoveNotification", &("a", "x")).unwrap();
    w.call(NOTIFICATION, "RemoveNotification", &("a", "nope")).unwrap();
    assert_eq!(w.rec.lock().unwrap().closed, [101]);
    // a notification with that id is new again
    add(&w, "a", "x", note_dict(vec![("title", "again".to_string().into())])).unwrap();
    assert_eq!(w.notifies().last().unwrap().replaces, 0);
    // another app's notification with the same id is not touched
    add(&w, "b", "x", note_dict(vec![("title", "b".to_string().into())])).unwrap();
    w.call(NOTIFICATION, "RemoveNotification", &("a", "x")).unwrap();
    assert_eq!(w.rec.lock().unwrap().closed.len(), 2);
    assert_eq!(w.ctl("status").iter().find(|r| r[0] == "notifications").unwrap()[1], "1");
}

#[test]
fn text_icons_and_buttons_from_apps_are_dealt_with() {
    let w = world!(Opts { notifications: Notifications::Fake, ..Opts::default() });
    let icon = {
        let arr = vec!["mail-unread".to_string()];
        Value::Structure(zbus::zvariant::StructureBuilder::new().add_field("themed".to_string()).add_field(Value::from(arr)).build().unwrap())
    };
    let buttons = Value::from(vec![HashMap::<String, Value<'_>>::from([("label".to_string(), Value::from("Reply".to_string()))])]);
    let n = note_dict(vec![
        ("title", format!("T\u{1b}[31m{}", "t".repeat(500)).into()),
        ("body", format!("line\nbreak{}", "b".repeat(5000)).into()),
        ("icon", icon),
        ("buttons", buttons),
        ("default-action", "open".to_string().into()),
    ]);
    add(&w, "App\u{7}Name", "i", n).unwrap();
    let got = &w.notifies()[0];
    assert_eq!(got.app, "AppName");
    assert!(got.summary.starts_with("T[31mttt") && got.summary.chars().count() == 200, "{}", got.summary.len());
    assert!(got.body.starts_with("linebreakbbb") && got.body.chars().count() == 1000);
    assert_eq!(got.icon, "mail-unread");
    assert!(got.actions.is_empty(), "buttons are not offered, nothing could bring a click back");
}

#[test]
fn a_notification_needs_an_id_and_something_to_say() {
    let w = world!(Opts { notifications: Notifications::Fake, ..Opts::default() });
    let bad = |r: Result<(), BusError>| match r {
        Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.InvalidArgument"), "{e}"),
        other => panic!("{:?}", other),
    };
    bad(add(&w, "a", "", note_dict(vec![("title", "x".to_string().into())])));
    bad(add(&w, "a", "i", note_dict(vec![])));
    bad(add(&w, "a", "i", note_dict(vec![("title", "\u{1b}  ".to_string().into())])));
    assert!(w.notifies().is_empty());
    // a body alone is enough
    add(&w, "a", "i", note_dict(vec![("body", "only a body".to_string().into())])).unwrap();
    assert_eq!(w.notifies().len(), 1);
}

#[test]
fn without_the_notification_service_the_call_fails_in_words() {
    let w = world!(Opts { notifications: Notifications::None, ..Opts::default() });
    match add(&w, "a", "i", note_dict(vec![("title", "x".to_string().into())])) {
        Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.Failed") && e.contains("notification service is not running"), "{e}"),
        other => panic!("{:?}", other),
    }
    // and it is nothing the daemon cannot recover from: the service comes, and the next call works
    let c = connect(BusKind::Session, Some(&w.ses.address)).unwrap();
    let rec = Arc::new(Mutex::new(Recorded::default()));
    c.object_server().at("/org/freedesktop/Notifications", FakeNotifications(rec.clone())).unwrap();
    c.request_name("org.freedesktop.Notifications").unwrap();
    add(&w, "a", "i", note_dict(vec![("title", "x".to_string().into())])).unwrap();
    assert_eq!(rec.lock().unwrap().notifies.len(), 1);
}

#[test]
fn through_the_real_notification_service_the_panel_gets_it() {
    let w = world!(Opts { notifications: Notifications::Real, ..Opts::default() });
    add(&w, "org.example.Mail", "inbox-1", note_dict(vec![("title", "New mail".to_string().into()), ("body", "From Ana".to_string().into()), ("priority", "urgent".to_string().into())])).unwrap();
    let n = w.note_within(10_000).unwrap_or_else(|| panic!("the panel got nothing\n{}", w.rig.log()));
    assert_eq!((n.title.as_str(), n.body.as_str(), n.app.as_str()), ("New mail", "From Ana", "org.example.Mail"));
    assert_eq!(n.urgency, Urgency::Critical);
}

// ------------------------------------------------------------------------------------------------------------- screenshots

fn uri_path(uri: &str) -> PathBuf {
    PathBuf::from(uri.strip_prefix("file://").unwrap_or_else(|| panic!("not a file uri: {uri}")))
}

#[test]
fn a_program_outside_a_sandbox_gets_a_screenshot_without_being_asked() {
    let w = world!();
    let (code, mut r) = w.screenshot(&handle(1), "");
    assert_eq!(code, 0, "{}", w.rig.log());
    let p = uri_path(&text(&r.remove("uri").unwrap()));
    assert!(p.starts_with(&w.pictures) && p.file_name().unwrap().to_str().unwrap().starts_with("Screenshot-"), "{p:?}");
    assert!(std::fs::read(&p).unwrap().starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(w.pictures(), std::slice::from_ref(&p), "no half-written file next to it");
    assert!(w.work_files().is_empty(), "the compositor's temporary file is removed");
    let cmd = w.comp().commands().into_iter().find(|c| c.starts_with("shot ")).unwrap();
    assert!(cmd[5..].starts_with(&w.dirs.socket_dir().join("portald").display().to_string()), "{cmd}");
    w.wait_gone(&handle(1));
}

#[test]
fn a_sandboxed_app_is_refused_when_nothing_can_ask_the_person() {
    let w = world!();
    let (code, r) = w.screenshot(&handle(1), "org.example.Sandboxed");
    assert_eq!(code, 2);
    assert!(r.is_empty());
    assert_eq!(w.shots_asked(), 0);
    assert!(w.pictures().is_empty());
    assert!(w.rig.log().contains("needs the person's consent and no consent-command is set"), "{}", w.rig.log());
}

#[test]
fn a_sandboxed_app_is_given_the_picture_when_the_person_says_yes_and_not_when_they_say_no() {
    let w = world!(Opts { consent: Some("[ -e \"$D/no\" ] && exit 1\nexit 0".into()), ..Opts::default() });
    let (code, r) = w.screenshot(&handle(1), "org.example.Sandboxed");
    assert_eq!(code, 0, "{}", w.rig.log());
    assert!(r.contains_key("uri"));
    assert_eq!(w.consent_calls(), ["screenshot org.example.Sandboxed"]);
    std::fs::write(w.scratch.join("no"), "").unwrap();
    let (code, r) = w.screenshot(&handle(2), "org.example.Sandboxed");
    assert_eq!(code, 1, "the person said no: cancelled");
    assert!(r.is_empty());
    assert_eq!(w.shots_asked(), 1);
    assert_eq!(w.pictures().len(), 1);
    // a program that is not sandboxed is not asked at all
    let (code, _) = w.screenshot(&handle(3), "");
    assert_eq!(code, 0);
    assert_eq!(w.consent_calls().len(), 2);
}

#[test]
fn a_consent_program_that_breaks_is_not_consent() {
    let w = world!(Opts { consent: Some("exit 7".into()), ..Opts::default() });
    let (code, _) = w.screenshot(&handle(1), "org.example.Sandboxed");
    assert_eq!(code, 2);
    assert_eq!(w.shots_asked(), 0);
}

#[test]
fn a_person_who_does_not_answer_in_time_has_said_no() {
    let w = world!(Opts { consent: Some("exec sleep 30".into()), conf: "consent-timeout-seconds = 1\n".into(), ..Opts::default() });
    let t = std::time::Instant::now();
    let (code, _) = w.screenshot(&handle(1), "org.example.Sandboxed");
    assert_eq!(code, 2);
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    assert_eq!(w.shots_asked(), 0);
}

#[test]
fn the_settings_can_allow_everyone_or_nobody() {
    let w = world!(Opts { conf: "screenshot-host-apps = deny\nscreenshot-sandboxed-apps = allow\n".into(), ..Opts::default() });
    assert_eq!(w.screenshot(&handle(1), "").0, 2);
    assert_eq!(w.screenshot(&handle(2), "org.example.Sandboxed").0, 0);
    assert_eq!(w.consent_calls().len(), 0);
}

#[test]
fn nothing_is_photographed_while_the_screen_is_locked() {
    let w = world!(Opts { consent: Some("exit 0".into()), ..Opts::default() });
    w.comp().set_locked(true);
    for app in ["", "org.example.Sandboxed"] {
        let (code, r) = w.screenshot(&handle(if app.is_empty() { 1 } else { 2 }), app);
        assert_eq!(code, 2, "{app:?}");
        assert!(r.is_empty());
    }
    assert_eq!(w.shots_asked(), 0);
    assert_eq!(w.consent_calls().len(), 0, "the person is not asked about a picture that cannot be taken");
    assert!(w.pictures().is_empty());
    w.comp().set_locked(false);
    assert_eq!(w.screenshot(&handle(3), "").0, 0);
}

#[test]
fn a_lock_that_comes_while_the_person_is_being_asked_still_stops_the_picture() {
    let w = Arc::new(world!(Opts { consent: Some("while [ ! -e \"$D/release\" ]; do sleep 0.1; done\nexit 0".into()), ..Opts::default() }));
    let w2 = w.clone();
    let t = std::thread::spawn(move || w2.screenshot(&handle(1), "org.example.Sandboxed").0);
    assert!(eventually(T, || (!w.consent_calls().is_empty()).then_some(())).is_some(), "the person was never asked\n{}", w.rig.log());
    w.comp().set_locked(true);
    std::fs::write(w.scratch.join("release"), "").unwrap();
    assert_eq!(t.join().unwrap(), 2);
    assert_eq!(w.shots_asked(), 0);
    assert!(w.pictures().is_empty());
}

#[test]
fn a_compositor_that_cannot_be_asked_means_no_picture() {
    let w = world!(Opts { comp: false, ..Opts::default() });
    let (code, _) = w.screenshot(&handle(1), "");
    assert_eq!(code, 2);
    assert!(w.pictures().is_empty());
    assert!(w.rig.log().contains("cannot ask the compositor whether the screen is locked"), "{}", w.rig.log());
}

#[test]
fn a_failed_or_bad_picture_leaves_no_file_anywhere() {
    let w = world!();
    w.comp().set_shot(None);
    assert_eq!(w.screenshot(&handle(1), "").0, 2);
    assert!(w.rig.log().contains("the compositor could not take the picture"), "the reason is logged\n{}", w.rig.log());
    w.comp().set_shot(Some(b"this is not a png at all".to_vec()));
    assert_eq!(w.screenshot(&handle(2), "").0, 2);
    w.comp().set_shot(Some(vec![0x89]));
    assert_eq!(w.screenshot(&handle(3), "").0, 2);
    assert!(w.pictures().is_empty());
    assert!(w.work_files().is_empty());
    w.comp().set_shot(Some([&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A][..], b"ok again"].concat()));
    assert_eq!(w.screenshot(&handle(4), "").0, 0, "the daemon goes on after a failure");
    assert_eq!(w.pictures().len(), 1);
}

#[test]
fn two_screenshots_in_the_same_second_do_not_overwrite_each_other() {
    let w = world!();
    let mut uris = Vec::new();
    for i in 1..=4 {
        let (code, mut r) = w.screenshot(&handle(i), "");
        assert_eq!(code, 0);
        uris.push(text(&r.remove("uri").unwrap()));
    }
    uris.sort();
    uris.dedup();
    assert_eq!(uris.len(), 4);
    assert_eq!(w.pictures().len(), 4);
}

#[test]
fn closing_the_request_while_the_person_is_asked_stops_the_question() {
    let w = Arc::new(world!(Opts { consent: Some("echo $$ > \"$D/pid\"\nexec sleep 30".into()), ..Opts::default() }));
    let w2 = w.clone();
    let t = std::thread::spawn(move || w2.screenshot(&handle(1), "org.example.Sandboxed").0);
    let pid: i32 = eventually(T, || std::fs::read_to_string(w.scratch.join("pid")).ok().and_then(|s| s.trim().parse().ok())).expect("the question was never asked");
    w.close(&handle(1));
    assert_eq!(t.join().unwrap(), 1);
    assert!(eventually(Duration::from_secs(3), || (unsafe { libc::kill(pid, 0) } != 0).then_some(())).is_some(), "the consent program still runs");
    assert_eq!(w.shots_asked(), 0);
}

#[test]
fn other_calls_are_answered_while_a_person_is_being_asked() {
    let w = Arc::new(world!(Opts { consent: Some("while [ ! -e \"$D/release\" ]; do sleep 0.1; done\nexit 0".into()), ..Opts::default() }));
    let w2 = w.clone();
    let t = std::thread::spawn(move || w2.screenshot(&handle(1), "org.example.Sandboxed").0);
    assert!(eventually(T, || (!w.consent_calls().is_empty()).then_some(())).is_some());
    let start = std::time::Instant::now();
    assert_eq!(w.read_all(&[]).len(), 2);
    w.inhibit(&handle(2), "other", 8, None).unwrap();
    assert!(start.elapsed() < Duration::from_secs(2), "calls waited for the question: {:?}", start.elapsed());
    std::fs::write(w.scratch.join("release"), "").unwrap();
    assert_eq!(t.join().unwrap(), 0);
}

#[test]
fn a_screenshot_needs_a_request_path_too() {
    let w = world!();
    for bad in ["/org/freedesktop/DBus", "/org/freedesktop/portal/desktop", "/org/freedesktop/portal/desktop/session/x/y", "/"] {
        let r = w.call(SCREENSHOT, "Screenshot", &(path(bad), "", "", HashMap::<&str, Value<'_>>::new()));
        match r {
            Err(BusError::Remote(e)) => assert!(e.starts_with("org.freedesktop.portal.Error.InvalidArgument"), "{bad}: {e}"),
            other => panic!("{bad}: {:?}", other.map(|_| ())),
        }
    }
    assert_eq!(w.shots_asked(), 0, "no picture for a refused handle");
    assert!(w.pictures().is_empty());
    assert!(w.exported(PATH), "the portal's own object is still its own");
    assert_eq!(w.screenshot(&handle(1), "").0, 0);
}

#[test]
fn only_one_person_is_asked_at_a_time() {
    let w = Arc::new(world!(Opts { consent: Some("while [ ! -e \"$D/release\" ]; do sleep 0.1; done\nexit 0".into()), ..Opts::default() }));
    let threads: Vec<_> = (1..=2)
        .map(|i| {
            let w = w.clone();
            std::thread::spawn(move || w.screenshot(&handle(i), "org.example.Sandboxed").0)
        })
        .collect();
    assert!(eventually(T, || (!w.consent_calls().is_empty()).then_some(())).is_some(), "the person was never asked\n{}", w.rig.log());
    // the second question waits for the first answer
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(w.consent_calls().len(), 1, "two questions at once: {:?}", w.consent_calls());
    std::fs::write(w.scratch.join("release"), "").unwrap();
    for t in threads {
        assert_eq!(t.join().unwrap(), 0);
    }
    assert_eq!(w.consent_calls().len(), 2);
    assert_eq!(w.pictures().len(), 2);
}

#[test]
fn a_screenshot_handle_cannot_be_used_twice_at_once() {
    let w = Arc::new(world!(Opts { consent: Some("while [ ! -e \"$D/release\" ]; do sleep 0.1; done\nexit 0".into()), ..Opts::default() }));
    let w2 = w.clone();
    let t = std::thread::spawn(move || w2.screenshot(&handle(1), "org.example.Sandboxed").0);
    assert!(eventually(T, || (!w.consent_calls().is_empty()).then_some(())).is_some());
    let r = w.call(SCREENSHOT, "Screenshot", &(path(&handle(1)), "x", "", HashMap::<&str, Value<'_>>::new()));
    assert!(matches!(r, Err(BusError::Remote(e)) if e.starts_with("org.freedesktop.portal.Error.Exists")));
    std::fs::write(w.scratch.join("release"), "").unwrap();
    assert_eq!(t.join().unwrap(), 0);
}

#[test]
fn screenshots_asked_for_at_the_same_moment_each_get_their_own_file() {
    let w = Arc::new(world!());
    let threads: Vec<_> = (1..=6)
        .map(|i| {
            let w = w.clone();
            std::thread::spawn(move || {
                let (code, mut r) = w.screenshot(&handle(i), "");
                (code, text(&r.remove("uri").unwrap_or_else(|| OwnedValue::try_from(Value::from(String::new())).unwrap())))
            })
        })
        .collect();
    let mut uris: Vec<String> = threads.into_iter().map(|t| t.join().unwrap()).map(|(c, u)| {
        assert_eq!(c, 0);
        u
    }).collect();
    uris.sort();
    uris.dedup();
    assert_eq!(uris.len(), 6);
    assert_eq!(w.pictures().len(), 6, "{:?}", w.pictures());
    assert_eq!(w.shots_asked(), 6);
}

#[test]
fn a_request_that_is_closed_while_it_waits_its_turn_takes_no_picture() {
    let w = Arc::new(world!(Opts { consent: Some("while [ ! -e \"$D/release\" ]; do sleep 0.1; done\nexit 0".into()), ..Opts::default() }));
    let w1 = w.clone();
    let first = std::thread::spawn(move || w1.screenshot(&handle(1), "org.example.Sandboxed").0);
    assert!(eventually(T, || (!w.consent_calls().is_empty()).then_some(())).is_some());
    let w2 = w.clone();
    let second = std::thread::spawn(move || w2.screenshot(&handle(2), "").0);
    assert!(eventually(T, || w.exported(&handle(2)).then_some(())).is_some(), "the second request never arrived");
    std::thread::sleep(Duration::from_millis(300));
    w.close(&handle(2));
    std::fs::write(w.scratch.join("release"), "").unwrap();
    assert_eq!(first.join().unwrap(), 0);
    assert_eq!(second.join().unwrap(), 1, "the closed request is cancelled when its turn comes");
    assert_eq!(w.shots_asked(), 1);
    assert_eq!(w.pictures().len(), 1);
}

#[test]
fn a_runtime_directory_with_white_space_cannot_carry_the_compositors_command() {
    // the compositor (here the fake) is reachable at its socket, whose path has a space too: asking it works, naming a file for it does not
    let w = world!(Opts { spaced: true, ..Opts::default() });
    assert!(w.dirs.socket_dir().display().to_string().contains(' '));
    assert_eq!(w.screenshot(&handle(1), "").0, 2);
    assert_eq!(w.shots_asked(), 0, "the command was never sent");
    assert!(w.pictures().is_empty());
    assert!(w.rig.log().contains("white space in its name"), "{}", w.rig.log());
}

#[test]
fn a_planted_link_where_the_compositor_would_write_is_not_followed() {
    let w = world!();
    let work = w.dirs.socket_dir().join("portald");
    std::fs::create_dir_all(&work).unwrap();
    let victim = w.root.path().join("victim");
    std::fs::write(&victim, "keep me").unwrap();
    std::os::unix::fs::symlink(&victim, work.join(format!("shot-{}-0.png", w.rig.pid()))).unwrap();
    let (code, _) = w.screenshot(&handle(1), "");
    assert_eq!(code, 2, "{}", w.rig.log());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
    assert_eq!(w.shots_asked(), 0);
    // the next name is free, and the daemon goes on
    assert_eq!(w.screenshot(&handle(2), "").0, 0);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
}

#[test]
fn picking_a_colour_is_not_offered() {
    let w = world!();
    let (code, r): (u32, Dict) = w.call(SCREENSHOT, "PickColor", &(path(&handle(1)), "org.example.App", "", HashMap::<&str, Value<'_>>::new())).unwrap().body().deserialize().unwrap();
    assert_eq!(code, 2);
    assert!(r.is_empty());
}

// ------------------------------------------------------------------------------------------------------------------- daemon

#[test]
fn a_second_backend_does_not_take_over_and_says_why() {
    let w = world!();
    let mut second = Rig::spawn_in(tempfile::tempdir().unwrap(), w.dirs.clone(), BIN, &[], &[]);
    assert!(eventually(T, || second.log().contains("already provides").then_some(())).is_some(), "{}", second.log());
    assert!(eventually(T, || (!second.is_running()).then_some(())).is_some());
    assert_eq!(w.read_all(&[]).len(), 2, "the first one is untouched");
}

#[test]
fn without_a_session_bus_the_daemon_ends_with_a_clear_message() {
    let root = tempfile::Builder::new().prefix("mp").tempdir_in("/tmp").unwrap();
    let dirs = Dirs::under(root.path());
    for d in [&dirs.home, &dirs.runtime, &dirs.config, &dirs.data, &dirs.state, &dirs.cache] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("portald.conf"), format!("session-bus-address = unix:path={}/nobus\n", root.path().display())).unwrap();
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), dirs, BIN, &[], &[]);
    assert!(eventually(T, || rig.log().contains("no session bus").then_some(())).is_some(), "{}", rig.log());
    assert!(eventually(T, || (!rig.is_running()).then_some(())).is_some());
}

#[test]
fn status_and_unknown_verbs() {
    let w = world!();
    let st = w.ctl("status");
    let keys: Vec<&str> = st.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(keys, ["inhibitors", "requests", "sessions", "notifications", "settings"]);
    assert_eq!(st[4][1], "8");
    let e = malva_core::ctl::Client::at(&w.dirs, "portald").call("frobnicate", &[]).unwrap_err();
    assert!(e.to_string().contains("frobnicate"), "{e}");
    let _ = (&w.root, &w.sys, &w.lg);
    let _: &Path = &w.pictures;
}
