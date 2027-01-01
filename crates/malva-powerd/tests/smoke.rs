//! The real `malva-powerd` on a real (private) D-Bus, against fake UPower, logind and power-profiles-daemon, with the real
//! `malva-settingsd` and a panel played by a datagram socket.

use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use malva_core::ctl::{Client, Handler, Reply, Request};
use malva_core::notify::{Notification, Urgency};
use malva_core::paths::Dirs;
use malva_fakes::{logind::FakeLogind, ppd::FakePpd, upower::FakeUpower};
use malva_testkit::{eventually, tree, Bus, InProc, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-powerd");
const T: Duration = Duration::from_secs(8);

struct World {
    rig: Rig,
    dirs: Dirs,
    up: FakeUpower,
    lg: FakeLogind,
    ppd: FakePpd,
    panel: UnixDatagram,
    _settingsd: InProc,
    _bus: Bus,
}

fn start(settings: &str, new_ppd: bool) -> Option<World> {
    let bus = Bus::start()?;
    let up = FakeUpower::start(&bus.address);
    let lg = FakeLogind::start(&bus.address);
    let ppd = FakePpd::start(&bus.address, new_ppd);
    let (root, dirs) = tree();
    std::fs::write(dirs.config_file("settings.conf"), settings).unwrap_or_else(|_| {
        std::fs::create_dir_all(dirs.config_file("settings.conf").parent().unwrap()).unwrap();
        std::fs::write(dirs.config_file("settings.conf"), settings).unwrap();
    });
    let panel_path = dirs.panel_socket();
    std::fs::create_dir_all(panel_path.parent().unwrap()).unwrap();
    let panel = UnixDatagram::bind(&panel_path).unwrap();
    panel.set_read_timeout(Some(T)).unwrap();
    let sd = InProc::start("settingsd", &dirs, "", malva_settingsd::run);
    std::fs::write(dirs.config_file("powerd.conf"), format!("bus-address = {}\npoll-seconds = 1\n", bus.address)).unwrap();
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    Some(World { rig, dirs, up, lg, ppd, panel, _settingsd: sd, _bus: bus })
}

fn status(d: &Dirs, key: &str) -> String {
    Client::at(d, "powerd").call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
}

fn wait_status(d: &Dirs, key: &str, want: &str) {
    assert!(eventually(T, || (status(d, key) == want).then_some(())).is_some(), "status {key} stayed {:?}, wanted {want}", status(d, key));
}

fn next_note(w: &World) -> Notification {
    let mut buf = vec![0u8; 70_000];
    let n = w.panel.recv(&mut buf).expect("the panel received nothing");
    Notification::from_wire(std::str::from_utf8(&buf[..n]).unwrap()).unwrap()
}

macro_rules! world {
    ($settings:expr, $new:expr) => {
        match start($settings, $new) {
            Some(w) => w,
            None => {
                eprintln!("SKIPPED: dbus-daemon is not installed");
                return;
            }
        }
    };
}

#[test]
fn status_devices_and_the_watch_stream_follow_upower() {
    let mut w = world!("", false);
    wait_status(&w.dirs, "battery-percent", "80");
    assert_eq!(status(&w.dirs, "on-battery"), "yes");
    assert_eq!(status(&w.dirs, "battery-state"), "discharging");
    assert_eq!(status(&w.dirs, "lid"), "open");
    assert_eq!(status(&w.dirs, "profile"), "balanced");
    assert_eq!(status(&w.dirs, "can-suspend"), "yes");

    let c = Client::at(&w.dirs, "powerd");
    let devs = c.call("devices", &[]).unwrap();
    assert_eq!(devs.len(), 1, "the mains adapter is not a device: {devs:?}");
    assert_eq!(devs[0][1], "battery");
    assert_eq!(devs[0][4], "80");

    let mut watch = c.watch("watch", &[]).unwrap();
    let mut first = Vec::new();
    for _ in 0..7 {
        first.push(watch.next_event(Some(T)).unwrap().unwrap()[0].clone());
    }
    assert_eq!(first, ["available", "available", "mains", "lid", "battery", "warning", "profile"]);

    w.up.set_mains(true);
    let mut seen = Vec::new();
    while let Some(e) = watch.next_event(Some(Duration::from_secs(3))).unwrap() {
        seen.push(e.join(" "));
        if seen.iter().any(|s| s.starts_with("battery") && s.contains("charging")) {
            break;
        }
    }
    assert!(seen.iter().any(|s| s == "mains on"), "{seen:?}");
    assert!(seen.iter().any(|s| s.starts_with("battery 80 charging")), "{seen:?}");
    assert_eq!(status(&w.dirs, "on-battery"), "no");
    let st = w.rig.terminate(Duration::from_secs(5));
    assert!(st.success(), "{st}");
}

#[test]
fn it_holds_the_lid_and_sleep_inhibitors_and_takes_the_sleep_one_back_after_a_resume() {
    let w = world!("session.lock-on-suspend = false\n", false);
    let held = |lg: &FakeLogind| {
        let mut v = lg.inhibitors();
        v.sort();
        v
    };
    assert_eq!(held(&w.lg), [("handle-lid-switch".to_string(), "block".to_string()), ("sleep".to_string(), "delay".to_string())]);
    assert_eq!(status(&w.dirs, "lid-handled"), "yes");

    // going to sleep: the delay inhibitor is let go so the sleep can proceed; after the resume it is taken again
    w.lg.prepare_for_sleep(true);
    assert!(eventually(T, || (!held(&w.lg).iter().any(|(what, _)| what == "sleep")).then_some(())).is_some(), "{:?}", held(&w.lg));
    w.lg.prepare_for_sleep(false);
    assert!(eventually(T, || held(&w.lg).iter().any(|(what, _)| what == "sleep").then_some(())).is_some(), "{:?}", held(&w.lg));
}

struct FakeIdled {
    locks: Arc<AtomicUsize>,
}

impl Handler for FakeIdled {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        match req.verb.as_str() {
            "lock" => {
                self.locks.fetch_add(1, Ordering::SeqCst);
                reply.one("locked");
                Ok(())
            }
            _ => Err(malva_core::ctl::unknown(req)),
        }
    }
}

fn serve_fake_idled(dirs: &Dirs) -> (malva_core::ctl::Server, Arc<AtomicUsize>, Arc<malva_core::signals::Waker>) {
    let locks = Arc::new(AtomicUsize::new(0));
    let waker = malva_core::signals::Waker::new();
    let info = malva_core::ctl::ServerInfo { name: "idled".into(), version: "test".into() };
    let s = malva_core::ctl::serve(&dirs.socket("idled"), info, Arc::new(FakeIdled { locks: locks.clone() }), waker.clone()).unwrap();
    (s, locks, waker)
}

#[test]
fn sleep_locks_the_screen_first_through_idled_and_without_idled_through_logind() {
    let w = world!("", false);
    // no idled running: logind is asked to lock the sessions
    w.lg.prepare_for_sleep(true);
    assert!(eventually(T, || w.lg.log.contains("LockSessions").then_some(())).is_some(), "{:?}", w.lg.log.all());
    w.lg.prepare_for_sleep(false);

    // with idled: its `lock` verb is used, logind is not bothered
    let (server, locks, waker) = serve_fake_idled(&w.dirs);
    w.lg.log.clear();
    w.lg.prepare_for_sleep(true);
    assert!(eventually(T, || (locks.load(Ordering::SeqCst) == 1).then_some(())).is_some());
    assert!(!w.lg.log.contains("LockSessions"));
    waker.shutdown();
    server.join();
}

#[test]
fn closing_the_lid_does_what_the_setting_says_and_only_once() {
    let w = world!("power.lid-close-action = suspend\npower.lid-close-action-ac = lock\n", false);
    wait_status(&w.dirs, "battery-percent", "80");
    w.up.set_lid_closed(true);
    wait_status(&w.dirs, "lid", "closed");
    assert!(eventually(T, || w.lg.log.contains("Suspend(true)").then_some(())).is_some(), "{:?}", w.lg.log.all());
    std::thread::sleep(Duration::from_millis(1500)); // two more polls
    assert_eq!(w.lg.log.count("Suspend(true)"), 1, "{:?}", w.lg.log.all());

    // on mains the lid locks instead
    w.up.set_lid_closed(false);
    wait_status(&w.dirs, "lid", "open");
    w.up.set_mains(true);
    wait_status(&w.dirs, "on-battery", "no");
    w.lg.log.clear();
    w.up.set_lid_closed(true);
    assert!(eventually(T, || w.lg.log.contains("LockSessions").then_some(())).is_some(), "{:?}", w.lg.log.all());
    assert!(!w.lg.log.contains("Suspend"));
}

#[test]
fn a_low_battery_is_announced_once_and_a_critical_one_hibernates() {
    let w = world!("power.critical-action = hibernate\n", false);
    wait_status(&w.dirs, "battery-percent", "80");
    w.up.set_percentage(14.0);
    let n = next_note(&w);
    assert_eq!(n.title, "Battery low");
    assert_eq!(n.urgency, Urgency::Normal);
    assert!(n.body.contains("14%"), "{}", n.body);
    w.up.set_percentage(13.0);
    std::thread::sleep(Duration::from_millis(600));
    w.panel.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let mut b = vec![0u8; 70_000];
    assert!(w.panel.recv(&mut b).is_err(), "a second warning for the same discharge");
    w.panel.set_read_timeout(Some(T)).unwrap();

    w.up.set_percentage(4.0);
    let n = next_note(&w);
    assert_eq!(n.title, "Battery critically low");
    assert_eq!(n.urgency, Urgency::Critical);
    assert!(eventually(T, || w.lg.log.contains("Hibernate(true)").then_some(())).is_some(), "{:?}", w.lg.log.all());
}

#[test]
fn hibernate_becomes_power_off_when_the_machine_cannot_hibernate() {
    let w = world!("power.critical-action = hibernate\n", false);
    w.lg.set_can("hibernate", "no");
    w.up.set_percentage(10.0);
    let _ = next_note(&w); // low (also refreshes the CanHibernate answer)
    w.up.set_percentage(3.0);
    let _ = next_note(&w);
    assert!(eventually(T, || w.lg.log.contains("PowerOff(true)").then_some(())).is_some(), "{:?}", w.lg.log.all());
    assert!(!w.lg.log.contains("Hibernate"));
}

#[test]
fn verbs_refuse_what_the_machine_cannot_do_and_ask_logind_otherwise() {
    let w = world!("", true); // the newer power-profiles-daemon name
    wait_status(&w.dirs, "battery-percent", "80");
    w.lg.set_can("hibernate", "no");
    let c = Client::at(&w.dirs, "powerd");
    c.call("refresh", &[]).unwrap();
    wait_status(&w.dirs, "can-hibernate", "no");
    let e = c.call("hibernate", &[]).unwrap_err().to_string();
    assert!(e.contains("cannot hibernate"), "{e}");
    assert_eq!(c.call_one("suspend", &[]).unwrap(), "requested");
    assert!(eventually(T, || w.lg.log.contains("Suspend(true)").then_some(())).is_some());
    assert_eq!(c.call_one("can", &["suspend"]).unwrap(), "yes");
    assert!(c.call("can", &["fly"]).is_err());
    assert!(c.call("frobnicate", &[]).is_err());
}

#[test]
fn the_power_mode_follows_the_setting_and_the_setting_follows_the_mode() {
    let w = world!("power.profile = performance\n", false);
    // at start the saved setting is applied
    assert!(eventually(T, || (w.ppd.current() == "performance").then_some(())).is_some(), "{}", w.ppd.current());
    wait_status(&w.dirs, "profile", "performance");

    // somebody else (the panel's menu, powerprofilesctl) changes it: the setting follows
    w.ppd.set_from_outside("power-saver", false);
    let s = malva_core::settings::Settings::connect(&w.dirs);
    assert!(eventually(T, || (s.get("power.profile").ok().as_deref() == Some("power-saver")).then_some(())).is_some(), "{:?}", s.get("power.profile"));
    // ... and powerd does not undo it
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(w.ppd.current(), "power-saver");

    // the Settings app changes the setting: the mode follows
    s.set("power.profile", "balanced").unwrap();
    assert!(eventually(T, || (w.ppd.current() == "balanced").then_some(())).is_some(), "{}", w.ppd.current());

    // the verb sets the mode and rejects an unknown one
    let c = Client::at(&w.dirs, "powerd");
    assert!(c.call("profile", &["turbo"]).unwrap_err().to_string().contains("not one of"));
    assert_eq!(c.call_one("profile", &["performance"]).unwrap(), "performance");
    assert!(eventually(T, || (s.get("power.profile").ok().as_deref() == Some("performance")).then_some(())).is_some());
    assert_eq!(c.call("profiles", &[]).unwrap().len(), 3);
}

#[test]
fn without_upower_or_a_profile_daemon_it_still_answers_and_says_so() {
    let Some(bus) = Bus::start() else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let lg = FakeLogind::start(&bus.address); // logind only
    let (root, dirs) = tree();
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("powerd.conf"), format!("bus-address = {}\npoll-seconds = 1\n", bus.address)).unwrap();
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    assert_eq!(status(&dirs, "upower"), "no");
    assert_eq!(status(&dirs, "battery-percent"), "-");
    assert_eq!(status(&dirs, "profiles-available"), "no");
    let c = Client::at(&dirs, "powerd");
    assert!(c.call("profile", &[]).unwrap_err().to_string().contains("not running"));
    assert!(c.call("devices", &[]).unwrap().is_empty());
    // UPower appears later: it is picked up without a restart
    let up = FakeUpower::start(&bus.address);
    wait_status(&dirs, "upower", "yes");
    wait_status(&dirs, "battery-percent", "80");
    drop((up, lg));
}
