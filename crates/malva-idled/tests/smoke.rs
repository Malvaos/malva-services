//! The real `malva-idled` against a stand-in compositor (replies captured from the real one), a fake logind on a private
//! "system" bus, a private "session" bus, stand-ins for `malva-displayd` and `malva-powerd`, a fake lock screen program, and the
//! real `malva-settingsd`.
//!
//! The idle times in the settings are real seconds, so the stage tests wait a few seconds; the suspend time is in minutes and is
//! tested through the idle time the compositor is given (what the compositor reports as already idle counts).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use malva_bus::{call_ret, connect, BusKind, Target};
use malva_core::ctl::{Client, CtlError};
use malva_core::paths::Dirs;
use malva_core::settings::Settings;
use malva_fakes::compositor::FakeCompositor;
use malva_fakes::logind::{FakeLogind, Held};
use malva_testkit::{eventually, Bus, InProc, Rig, Stub};

const BIN: &str = env!("CARGO_BIN_EXE_malva-idled");
const T: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq)]
enum Lock {
    /// Stays until released, and the compositor is told the session is locked a moment after it started.
    Locks,
    /// Stays, but the session never gets locked.
    Hangs,
    /// Ends at once with status 3.
    Quits,
    /// There is no such program.
    Missing,
}

struct Opts {
    /// `session.idle-*` / `power.*` settings text.
    settings: String,
    /// Fake logind on the system bus; `false` with `system_bus` is a bus nobody serves login1 on.
    logind: bool,
    system_bus: bool,
    session_bus: bool,
    comp: bool,
    displayd: bool,
    powerd: bool,
    lock: Lock,
    lock_wait: u32,
    poll: u32,
    /// A lock screen that idled did not start is already running (it holds the lock file) and the session is locked.
    orphan: bool,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { settings: conf(0, 0, 0, 0, 0), logind: true, system_bus: true, session_bus: true, comp: true, displayd: true, powerd: true, lock: Lock::Locks, lock_wait: 5, poll: 1, orphan: false }
    }
}

/// Settings text: seconds for dim, blank and lock, minutes for suspend on battery and on mains.
fn conf(dim: u32, blank: u32, lock: u32, bat: u32, ac: u32) -> String {
    format!(
        "session.idle-dim-seconds = {dim}\nsession.idle-blank-seconds = {blank}\nsession.idle-lock-seconds = {lock}\npower.sleep-on-battery-minutes = {bat}\npower.sleep-on-ac-minutes = {ac}\n"
    )
}

struct World {
    rig: Rig,
    dirs: Dirs,
    comp: Arc<Mutex<Option<FakeCompositor>>>,
    lg: Option<FakeLogind>,
    disp: Option<Stub>,
    power: Option<Stub>,
    sys_bus: Option<Bus>,
    session_bus: Option<Bus>,
    _settingsd: InProc,
    scratch: PathBuf,
    stop: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
    orphan: Option<std::fs::File>,
    root: tempfile::TempDir,
}

fn start(o: Opts) -> Option<World> {
    let root = tempfile::Builder::new().prefix("mi").tempdir_in("/tmp").unwrap();
    let dirs = Dirs::under(root.path());
    for d in [&dirs.home, &dirs.runtime, &dirs.config, &dirs.data, &dirs.state, &dirs.cache] {
        std::fs::create_dir_all(d).unwrap();
    }
    let sys_bus = if o.system_bus { Some(Bus::start()?) } else { None };
    let session_bus = if o.session_bus { Some(Bus::start()?) } else { None };
    let lg = match (&sys_bus, o.logind) {
        (Some(b), true) => Some(FakeLogind::start(&b.address)),
        _ => None,
    };
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("settings.conf"), &o.settings).unwrap();
    let settingsd = InProc::start("settingsd", &dirs, "", malva_settingsd::run);
    let comp = Arc::new(Mutex::new(o.comp.then(|| FakeCompositor::start(&dirs.compositor_socket()))));
    let disp = o.displayd.then(|| Stub::start(&dirs, "displayd"));
    let power = o.powerd.then(|| {
        let s = Stub::start(&dirs, "powerd");
        s.set_status(&[&["on-battery", "no"]]);
        s
    });

    // the fake lock screen: notes that it ran, then stays until it is released (or ends at once)
    let scratch = root.path().join("fake-lock");
    std::fs::create_dir_all(&scratch).unwrap();
    let script = scratch.join("lock.sh");
    std::fs::write(&script, "echo started >> \"$1/lock-ran\"\n[ \"$2\" = quit ] && exit 3\nwhile [ ! -e \"$1/lock-release\" ]; do sleep 0.1; done\necho ended >> \"$1/lock-ended\"\n").unwrap();
    let lock_command = match o.lock {
        Lock::Missing => "/nonexistent/malva-lock".to_string(),
        Lock::Quits => format!("sh {} {} quit", script.display(), scratch.display()),
        _ => format!("sh {} {} stay", script.display(), scratch.display()),
    };

    let nobus = format!("unix:path={}/nobus", root.path().display());
    let sys_addr = sys_bus.as_ref().map(|b| b.address.clone()).unwrap_or_else(|| nobus.clone());
    let ses_addr = session_bus.as_ref().map(|b| b.address.clone()).unwrap_or(nobus);
    std::fs::write(
        dirs.config_file("idled.conf"),
        format!(
            "bus-address = {sys_addr}\nsession-bus-address = {ses_addr}\nlock-command = {lock_command}\nlock-wait-seconds = {}\npoll-seconds = {}\nrefresh-gap-ms = 50\n",
            o.lock_wait, o.poll
        ),
    )
    .unwrap();

    // what a real lock screen does: tell the compositor the session is locked
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = (o.lock == Lock::Locks).then(|| {
        let (comp, stop, ran) = (comp.clone(), stop.clone(), scratch.join("lock-ran"));
        std::thread::spawn(move || {
            let mut seen = 0;
            while !stop.load(Ordering::SeqCst) {
                let n = std::fs::read_to_string(&ran).map(|t| t.lines().count()).unwrap_or(0);
                if n > seen {
                    std::thread::sleep(Duration::from_millis(150));
                    if let Some(c) = comp.lock().unwrap().as_ref() {
                        c.set_locked(true);
                    }
                    seen = n;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        })
    });

    let orphan = o.orphan.then(|| {
        use std::os::fd::AsRawFd;
        std::fs::create_dir_all(dirs.socket_dir()).unwrap();
        let f = std::fs::File::create(dirs.lock_screen_lock()).unwrap();
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        comp.lock().unwrap().as_ref().unwrap().set_locked(true);
        f
    });

    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    Some(World { rig, dirs, comp, lg, disp, power, sys_bus, session_bus, _settingsd: settingsd, scratch, stop, watcher, orphan, root })
}

macro_rules! world {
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

impl Drop for World {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::write(self.scratch.join("lock-release"), "");
        if let Some(t) = self.watcher.take() {
            let _ = t.join();
        }
    }
}

impl World {
    fn ctl(&self) -> Client {
        Client::at(&self.dirs, "idled")
    }

    fn call(&self, verb: &str, args: &[&str]) -> Result<Vec<Vec<String>>, CtlError> {
        self.ctl().call(verb, args)
    }

    fn status(&self, key: &str) -> String {
        self.call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
    }

    fn wait_status(&self, key: &str, want: &str) {
        assert!(
            eventually(T, || (self.status(key) == want).then_some(())).is_some(),
            "status {key} stayed {:?}, wanted {want}\nlog:\n{}",
            self.status(key),
            self.rig.log()
        );
    }

    fn with_comp<R>(&self, f: impl FnOnce(&FakeCompositor) -> R) -> R {
        f(self.comp.lock().unwrap().as_ref().expect("the compositor is stopped"))
    }

    fn idle(&self, idle: bool) {
        self.with_comp(|c| c.set_idled(idle));
    }

    /// Input, and then idleness again: waits until the daemon has seen the input in between, as it would with a real gap.
    fn input_then_idle_again(&self) {
        self.idle(false);
        self.wait_status("idle", "no");
        self.idle(true);
    }

    fn timeout(&self) -> Option<u64> {
        self.with_comp(|c| c.idle_timeout())
    }

    fn disp(&self) -> &Stub {
        self.disp.as_ref().unwrap()
    }

    fn power(&self) -> &Stub {
        self.power.as_ref().unwrap()
    }

    fn lg(&self) -> &FakeLogind {
        self.lg.as_ref().unwrap()
    }

    /// How many times the lock screen program was started.
    fn lock_ran(&self) -> usize {
        std::fs::read_to_string(self.scratch.join("lock-ran")).map(|t| t.lines().count()).unwrap_or(0)
    }

    fn wait_lock_ran(&self, n: usize) {
        assert!(eventually(T, || (self.lock_ran() >= n).then_some(())).is_some(), "the lock screen was started {} times, wanted {n}\nlog:\n{}", self.lock_ran(), self.rig.log());
    }

    /// The user unlocks: the compositor says so and the lock screen program ends.
    fn unlock(&self) {
        self.with_comp(|c| c.set_locked(false));
        std::fs::write(self.scratch.join("lock-release"), "").unwrap();
        self.wait_status("lock-screen-running", "no");
        let _ = std::fs::remove_file(self.scratch.join("lock-release"));
        // one look at it all, so that what the daemon makes of the lock screen having ended is in the log now
        self.call("refresh", &[]).unwrap();
    }

    /// The lock screen program dies without the user having unlocked: the compositor stays locked.
    fn crash_lock(&self) {
        let ended = |w: &World| std::fs::read_to_string(w.scratch.join("lock-ended")).map(|t| t.lines().count()).unwrap_or(0);
        let before = ended(self);
        std::fs::write(self.scratch.join("lock-release"), "").unwrap();
        assert!(eventually(T, || (ended(self) > before).then_some(())).is_some(), "the fake lock screen did not end");
        let _ = std::fs::remove_file(self.scratch.join("lock-release"));
    }

    fn settings(&self) -> Settings {
        Settings::connect(&self.dirs)
    }

    /// Waits `ms`, so that "nothing else happened" means something.
    fn settle(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    fn stop_comp(&self) {
        self.comp.lock().unwrap().take().expect("already stopped");
    }

    fn start_comp(&self) {
        *self.comp.lock().unwrap() = Some(FakeCompositor::start(&self.dirs.compositor_socket()));
    }

    fn rows(&self, verb: &str) -> Vec<Vec<String>> {
        self.call(verb, &[]).unwrap()
    }

    /// A program on the session bus, as a video player would be.
    fn session_client(&self) -> zbus::blocking::Connection {
        connect(BusKind::Session, Some(&self.session_bus.as_ref().unwrap().address)).unwrap()
    }
}

fn saver_at(path: &str) -> Target {
    Target::new("org.freedesktop.ScreenSaver", path, "org.freedesktop.ScreenSaver")
}

fn saver() -> Target {
    saver_at("/org/freedesktop/ScreenSaver")
}

fn verbs(stub: &Stub) -> Vec<String> {
    stub.calls().iter().map(|c| c.split(' ').next().unwrap().to_string()).collect()
}

// ---- what the compositor is told ------------------------------------------------------------------------------------------

#[test]
fn the_compositor_gets_the_smallest_stage_time_once_and_off_when_nothing_is_on() {
    let w = world!(Opts { settings: conf(7, 0, 30, 0, 0), ..Opts::default() });
    assert_eq!(w.timeout(), Some(7000));
    w.settle(2500);
    let sent = w.with_comp(|c| c.commands()).iter().filter(|c| c.starts_with("idle-timeout")).count();
    assert_eq!(sent, 1, "told again on every look: {:?}", w.with_comp(|c| c.commands()));
    assert_eq!(w.status("timeout-seconds"), "7");
    assert_eq!((w.status("dim-seconds"), w.status("blank-seconds"), w.status("lock-seconds"), w.status("suspend-seconds")), ("7".into(), "-".into(), "30".into(), "-".into()));

    // 0 everywhere: the compositor is told to stop measuring, and idleness does nothing
    let w = world!(Opts::default());
    assert!(w.with_comp(|c| c.commands()).iter().any(|c| c == "idle-timeout off"), "{:?}", w.with_comp(|c| c.commands()));
    assert_eq!(w.timeout(), None);
    w.idle(true);
    w.settle(2500);
    assert!(w.disp().calls().is_empty() && w.power().calls().is_empty(), "something happened: {:?} {:?}", w.disp().calls(), w.power().calls());
    assert_eq!(w.lock_ran(), 0);
}

#[test]
fn a_change_in_the_settings_is_followed_and_starts_the_count_again() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), ..Opts::default() });
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some(), "no dim\n{}", w.rig.log());
    w.settings().set("session.idle-dim-seconds", "2").unwrap();
    assert!(eventually(T, || (w.timeout() == Some(2000)).then_some(())).is_some(), "the new time did not reach the compositor\n{}", w.rig.log());
    // what was dimmed is given back, and the new count dims again
    assert!(eventually(T, || (w.disp().count("restore") >= 1).then_some(())).is_some());
    assert!(eventually(T, || (w.disp().count("dim") == 2).then_some(())).is_some(), "{:?}\n{}", w.disp().calls(), w.rig.log());
}

// ---- the chain --------------------------------------------------------------------------------------------------------------

#[test]
fn the_stages_fire_in_order_once_each_and_input_gives_the_screen_back() {
    let w = world!(Opts { settings: conf(1, 2, 3, 0, 0), ..Opts::default() });
    assert_eq!(w.timeout(), Some(1000));
    w.idle(true);
    w.wait_lock_ran(1);
    w.wait_status("locked", "yes");
    assert_eq!(verbs(w.disp()), ["dim", "blank"], "{}", w.rig.log());
    assert_eq!(w.status("stage"), "lock");
    // each only once, however long it stays idle
    w.settle(2500);
    assert_eq!(verbs(w.disp()), ["dim", "blank"]);
    assert_eq!(w.lock_ran(), 1);

    // input: dim and blank are taken back; the lock stays (only the password unlocks)
    w.idle(false);
    assert!(eventually(T, || (w.disp().count("restore") == 1).then_some(())).is_some(), "{:?}", w.disp().calls());
    w.wait_status("stage", "none");
    assert_eq!(w.status("locked"), "yes");
    w.settle(1500);
    assert_eq!(w.disp().count("restore"), 1, "given back once");

    // the next idle period starts from the beginning
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 2).then_some(())).is_some(), "{:?}", w.disp().calls());
}

#[test]
fn input_brings_the_screen_back_at_once_and_not_at_the_next_poll() {
    // the ordinary look is every 30 seconds here; only the fast look while idle can notice the input in time
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), poll: 30, ..Opts::default() });
    // the daemon looks again a moment after it starts (the settings service says what the settings are): let that be over, so
    // that nothing else is going to look until the poll, 30 seconds away
    w.settle(1200);
    w.idle(true);
    w.call("refresh", &[]).unwrap();
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some(), "{}", w.rig.log());
    w.settle(600);
    assert_eq!(w.disp().count("restore"), 0, "the screen came back while nobody did anything");
    let started = std::time::Instant::now();
    w.idle(false);
    assert!(eventually(Duration::from_secs(3), || (w.disp().count("restore") == 1).then_some(())).is_some(), "the screen stayed dim: {:?}\n{}", w.disp().calls(), w.rig.log());
    assert!(started.elapsed() < Duration::from_millis(1500), "{:?}", started.elapsed());
}

#[test]
fn stages_with_the_same_time_fire_dim_then_blank_then_lock() {
    let w = world!(Opts { settings: conf(2, 2, 2, 0, 0), ..Opts::default() });
    w.idle(true);
    w.wait_lock_ran(1);
    assert!(eventually(T, || (w.disp().count("blank") == 1).then_some(())).is_some());
    assert_eq!(verbs(w.disp()), ["dim", "blank"]);
}

#[test]
fn suspend_uses_the_minutes_for_the_power_source_and_asks_powerd_once() {
    let w = world!(Opts { settings: conf(0, 0, 0, 1, 2), ..Opts::default() });
    // on mains: 2 minutes
    assert!(eventually(T, || (w.timeout() == Some(120_000)).then_some(())).is_some(), "{:?}", w.timeout());
    // unplugged: 1 minute, found out by asking powerd
    w.power().set_status(&[&["on-battery", "yes"]]);
    w.call("refresh", &[]).unwrap();
    assert_eq!(w.timeout(), Some(60_000), "{}", w.rig.log());
    assert_eq!(w.status("suspend-seconds"), "60");

    w.idle(true);
    assert!(eventually(T, || (w.power().count("suspend") == 1).then_some(())).is_some(), "{:?}\n{}", w.power().calls(), w.rig.log());
    w.settle(2500);
    assert_eq!(w.power().count("suspend"), 1);
    assert_eq!(w.status("stage"), "suspend");
}

#[test]
fn powerd_is_only_asked_about_the_power_source_when_it_matters() {
    let w = world!(Opts { settings: conf(0, 0, 0, 5, 5), ..Opts::default() });
    assert_eq!(w.timeout(), Some(300_000));
    w.settle(2200);
    assert_eq!(w.power().count("status"), 0, "{:?}", w.power().calls());
}

#[test]
fn a_tie_between_lock_and_suspend_locks_first() {
    let w = world!(Opts { settings: conf(0, 0, 60, 1, 1), ..Opts::default() });
    assert_eq!(w.timeout(), Some(60_000));
    w.idle(true);
    w.wait_lock_ran(1);
    assert!(eventually(T, || (w.power().count("suspend") == 1).then_some(())).is_some());
    // the lock was started in the same look, before suspend was asked: nothing here suspends an unlocked screen
    assert_eq!(w.lock_ran(), 1);
}

#[test]
fn a_service_that_refuses_is_said_once_and_the_chain_goes_on() {
    let w = world!(Opts { settings: conf(1, 0, 2, 0, 0), ..Opts::default() });
    w.disp().refuse("dim", "no backlight on this machine");
    w.idle(true);
    w.wait_lock_ran(1);
    w.input_then_idle_again();
    assert!(eventually(T, || (w.disp().count("dim") == 2).then_some(())).is_some(), "{:?}\n{}", w.disp().calls(), w.rig.log());
    let log = w.rig.log();
    assert_eq!(log.matches("displayd refused to dim").count(), 1, "{log}");
    assert!(log.contains("no backlight on this machine"), "{log}");
}

#[test]
fn without_displayd_and_powerd_the_rest_still_works_and_it_says_so_once() {
    let w = world!(Opts { settings: conf(1, 0, 2, 0, 0), displayd: false, powerd: false, ..Opts::default() });
    w.idle(true);
    w.wait_lock_ran(1);
    w.wait_status("stage", "lock");
    w.input_then_idle_again();
    w.wait_status("stage", "lock");
    w.settle(1500);
    let log = w.rig.log();
    // dim was due twice and the missing service is mentioned once
    assert_eq!(log.matches("displayd is not running").count(), 1, "{log}");
    assert!(log.contains("cannot dim"), "{log}");
}

// ---- staying awake ----------------------------------------------------------------------------------------------------------

#[test]
fn a_window_that_asks_for_the_screen_to_stay_on_stops_the_chain_until_it_stops_asking() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), ..Opts::default() });
    w.with_comp(|c| c.set_inhibited(true));
    w.idle(true);
    w.wait_status("inhibited", "yes");
    w.settle(2500);
    assert!(w.disp().calls().is_empty(), "{:?}", w.disp().calls());
    assert_eq!(w.rows("inhibitors"), [["wayland", "a window", "asked for the screen to stay on"]]);

    w.with_comp(|c| c.set_inhibited(false));
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some(), "{}", w.rig.log());
    assert!(w.rows("inhibitors").is_empty());
}

#[test]
fn something_that_starts_asking_while_the_screen_is_dimmed_brings_it_back() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), ..Opts::default() });
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some());
    w.with_comp(|c| c.set_inhibited(true));
    assert!(eventually(T, || (w.disp().count("restore") == 1).then_some(())).is_some(), "{:?}\n{}", w.disp().calls(), w.rig.log());
}

#[test]
fn a_logind_idle_inhibitor_of_this_user_stops_the_chain_and_others_do_not() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), ..Opts::default() });
    let me = malva_core::paths::uid();
    // not the idle kind, only delaying, or somebody else's: none of them keep the screen awake
    let _sleep = w.lg().hold("sleep", "backup", "copying", "block", None);
    let _delay = w.lg().hold("idle", "indexer", "working", "delay", None);
    let _other = w.lg().hold("idle", "their player", "playing", "block", Some(me + 1));
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some(), "{}", w.rig.log());
    assert!(w.rows("inhibitors").is_empty(), "{:?}", w.rows("inhibitors"));
    w.idle(false);
    assert!(eventually(T, || (w.disp().count("restore") == 1).then_some(())).is_some());

    // this user's `systemd-inhibit --what=idle`, also in a list of things
    let held: Held = w.lg().hold("idle:sleep", "Firefox", "Playing a video", "block", None);
    w.idle(true);
    w.wait_status("inhibited", "yes");
    assert_eq!(w.rows("inhibitors"), [["logind", "Firefox", "Playing a video"]]);
    w.settle(2500);
    assert_eq!(w.disp().count("dim"), 1, "dimmed although a video plays");
    drop(held);
    assert!(eventually(T, || (w.disp().count("dim") == 2).then_some(())).is_some(), "{}", w.rig.log());
    assert_eq!(w.status("inhibited"), "no");
}

#[test]
fn a_program_using_the_screensaver_interface_keeps_the_screen_awake_until_it_lets_go_or_dies() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), ..Opts::default() });
    let player = w.session_client();
    let cookie: u32 = call_ret(&player, &saver(), "Inhibit", &("mpv", "Playing a video")).unwrap();
    assert_ne!(cookie, 0);
    w.idle(true);
    w.wait_status("inhibited", "yes");
    assert_eq!(w.rows("inhibitors"), [["screensaver", "mpv", "Playing a video"]]);
    w.settle(2500);
    assert!(w.disp().calls().is_empty(), "{:?}", w.disp().calls());

    // only the one that asked can take it back
    let other = w.session_client();
    let e = call_ret::<_, ()>(&other, &saver(), "UnInhibit", &(cookie,)).unwrap_err().to_string();
    assert!(e.contains("another program"), "{e}");
    assert_eq!(w.status("inhibited"), "yes");
    call_ret::<_, ()>(&player, &saver(), "UnInhibit", &(cookie,)).unwrap();
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some(), "{}", w.rig.log());

    // the same through the old path some programs use, and a program that dies without taking it back
    w.idle(false);
    let doomed = w.session_client();
    let c2: u32 = call_ret(&doomed, &saver_at("/ScreenSaver"), "Inhibit", &("vlc", "Playing")).unwrap();
    assert_ne!(c2, 0);
    w.wait_status("inhibited", "yes");
    drop(doomed);
    w.wait_status("inhibited", "no");
    assert!(w.rows("inhibitors").is_empty());
}

#[test]
fn programs_asking_and_letting_go_all_the_time_cannot_freeze_the_daemon() {
    // Every request pokes the daemon, which then looks at who is still there. That look must not hold the list while it waits for
    // the bus, or a request that arrives at the same moment waits for the list and the answer never gets through.
    let w = Arc::new(world!(Opts::default()));
    let threads: Vec<_> = (0..4)
        .map(|n| {
            let w = w.clone();
            std::thread::spawn(move || {
                let c = w.session_client();
                for i in 0..150 {
                    let cookie: u32 = call_ret(&c, &saver(), "Inhibit", &(format!("app{n}"), format!("round {i}"))).unwrap();
                    call_ret::<_, ()>(&c, &saver(), "UnInhibit", &(cookie,)).unwrap();
                }
            })
        })
        .collect();
    let start = Instant::now();
    for t in threads {
        t.join().expect("a client call failed or timed out");
    }
    assert!(start.elapsed() < Duration::from_secs(20), "took {:?}", start.elapsed());
    w.wait_status("inhibited", "no");
    assert!(w.rows("inhibitors").is_empty());
}

#[test]
fn text_from_a_program_cannot_break_the_control_protocol() {
    let w = world!(Opts::default());
    let p = w.session_client();
    let _: u32 = call_ret(&p, &saver(), "Inhibit", &("evil\nok done\r\nstatus", "x".repeat(400))).unwrap();
    w.wait_status("inhibited", "yes");
    let rows = w.rows("inhibitors");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0], "screensaver");
    assert!(!rows[0][1].contains('\n') && !rows[0][1].contains('\r'), "{rows:?}");
    assert_eq!(rows[0][2].chars().count(), 120);
}

#[test]
fn one_program_cannot_fill_the_list_with_requests() {
    let w = world!(Opts::default());
    let p = w.session_client();
    for _ in 0..64 {
        let _: u32 = call_ret(&p, &saver(), "Inhibit", &("spam", "x")).unwrap();
    }
    let e = call_ret::<_, u32>(&p, &saver(), "Inhibit", &("spam", "x")).unwrap_err().to_string();
    assert!(e.contains("too many") || e.contains("Limits") || e.contains("limit"), "{e}");
    let q = w.session_client();
    let _: u32 = call_ret(&q, &saver(), "Inhibit", &("polite", "x")).unwrap();
    w.wait_status("inhibitors", "65");
}

#[test]
fn another_program_already_providing_the_screensaver_name_is_not_fatal() {
    // someone else owns org.freedesktop.ScreenSaver before the daemon starts
    let Some(session) = Bus::start() else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let squatter = connect(BusKind::Session, Some(&session.address)).unwrap();
    squatter.request_name("org.freedesktop.ScreenSaver").unwrap();
    // the usual setup makes its own session bus, so this one is started by hand
    let (tmp, dirs) = malva_testkit::tree();
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("settings.conf"), conf(0, 0, 0, 0, 0)).unwrap();
    let nobus = format!("unix:path={}/nobus", tmp.path().display());
    std::fs::write(dirs.config_file("idled.conf"), format!("bus-address = {nobus}\nsession-bus-address = {}\npoll-seconds = 1\n", session.address)).unwrap();
    let _comp = FakeCompositor::start(&dirs.compositor_socket());
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    let ctl = Client::at(&dirs, "idled");
    assert!(ctl.call("status", &[]).is_ok());
    let log = rig.log();
    assert!(log.contains("already provides org.freedesktop.ScreenSaver"), "{log}");
}

// ---- locking ----------------------------------------------------------------------------------------------------------------

#[test]
fn the_lock_verb_answers_when_the_session_is_locked_and_not_before() {
    let w = world!(Opts::default());
    assert_eq!(w.status("locked"), "no");
    assert_eq!(w.ctl().call_one("lock", &[]).unwrap(), "locked");
    assert_eq!(w.lock_ran(), 1);
    assert!(w.with_comp(|c| c.commands()).iter().any(|c| c == "info"));
    // already locked: nothing more is started
    assert_eq!(w.ctl().call_one("lock", &[]).unwrap(), "already locked");
    assert_eq!(w.lock_ran(), 1);
    w.wait_status("locked", "yes");

    // after the user unlocked, the next lock starts a new lock screen, and the old one ending was not a failure
    w.unlock();
    assert_eq!(w.ctl().call_one("lock", &[]).unwrap(), "locked");
    assert_eq!(w.lock_ran(), 2);
    assert!(!w.rig.log().contains("without locking"), "{}", w.rig.log());
}

#[test]
fn the_lock_verb_says_what_went_wrong() {
    // the lock screen quits at once
    let w = world!(Opts { lock: Lock::Quits, ..Opts::default() });
    let e = w.ctl().call_one("lock", &[]).unwrap_err().to_string();
    assert!(e.contains("ended") && e.contains('3') && e.contains("before the session was locked"), "{e}");

    // it stays but never locks
    let w = world!(Opts { lock: Lock::Hangs, lock_wait: 1, ..Opts::default() });
    let started = std::time::Instant::now();
    let e = w.ctl().call_one("lock", &[]).unwrap_err().to_string();
    assert!(e.contains("did not lock") && e.contains("1 second"), "{e}");
    assert!(started.elapsed() >= Duration::from_secs(1) && started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    // asking again does not start a second one while the first is still there
    let _ = w.ctl().call_one("lock", &[]);
    assert_eq!(w.lock_ran(), 1);

    // there is no such program
    let w = world!(Opts { lock: Lock::Missing, ..Opts::default() });
    let e = w.ctl().call_one("lock", &[]).unwrap_err().to_string();
    assert!(e.contains("cannot start") && e.contains("installed"), "{e}");

    // there is no compositor
    let w = world!(Opts { comp: false, ..Opts::default() });
    let e = w.ctl().call_one("lock", &[]).unwrap_err().to_string();
    assert!(e.contains("cannot lock the screen"), "{e}");
    assert_eq!(w.lock_ran(), 0, "a lock screen cannot work without the compositor");
}

#[test]
fn a_lock_screen_that_ended_without_locking_is_reported_once() {
    let w = world!(Opts { settings: conf(0, 0, 1, 0, 0), lock: Lock::Quits, ..Opts::default() });
    w.idle(true);
    w.wait_lock_ran(1);
    assert!(eventually(T, || w.rig.log().contains("without locking the session").then_some(())).is_some(), "{}", w.rig.log());
    w.input_then_idle_again();
    w.wait_lock_ran(2);
    w.settle(1500);
    assert_eq!(w.rig.log().matches("without locking the session").count(), 1, "{}", w.rig.log());
}

#[test]
fn a_lock_screen_that_dies_while_the_session_is_locked_is_started_again() {
    let w = world!(Opts::default());
    assert_eq!(w.ctl().call_one("lock", &[]).unwrap(), "locked");
    assert_eq!(w.lock_ran(), 1);
    w.crash_lock();
    // the screen is still locked, and nothing on it can take a password: another lock screen comes up
    w.wait_lock_ran(2);
    assert_eq!(w.status("locked"), "yes");
    assert!(eventually(T, || w.rig.log().contains("no lock screen is running: starting it again").then_some(())).is_some(), "{}", w.rig.log());
    w.wait_status("lock-screen-running", "yes");
}

#[test]
fn a_lock_screen_that_keeps_dying_is_not_started_in_a_tight_loop() {
    let w = world!(Opts { lock: Lock::Quits, ..Opts::default() });
    // locked by something that is not a program of ours; the lock screen we start quits at once
    w.with_comp(|c| c.set_locked(true));
    w.wait_lock_ran(1);
    w.settle(5500);
    // one restart every few seconds at most: 1 at the start, then about one more in 5.5 s (RECOVER_GAP is 3 s)
    assert!(w.lock_ran() <= 4, "started {} times in 5.5 s", w.lock_ran());
    assert!(w.lock_ran() >= 2, "never started again: {}", w.lock_ran());
}

#[test]
fn a_lock_screen_idled_did_not_start_counts_and_is_not_started_over() {
    let mut w = world!(Opts { orphan: true, ..Opts::default() });
    // idled was restarted while the screen was locked: the lock screen of before is still there
    assert_eq!(w.status("locked"), "yes");
    assert_eq!(w.status("lock-screen-running"), "yes");
    w.settle(4500);
    assert_eq!(w.lock_ran(), 0, "a second lock screen was started over the first");
    assert_eq!(w.ctl().call_one("lock", &[]).unwrap(), "already locked");
    w.lg().emit_lock();
    w.settle(1500);
    assert_eq!(w.lock_ran(), 0);

    // it goes away without unlocking (killed): now there is none, so one is started
    drop(w.orphan.take());
    w.wait_lock_ran(1);
    w.wait_status("lock-screen-running", "yes");
}

#[test]
fn loginctl_lock_session_starts_one_lock_screen() {
    let w = world!(Opts::default());
    w.lg().emit_lock();
    w.lg().emit_lock();
    w.wait_lock_ran(1);
    w.wait_status("locked", "yes");
    w.lg().emit_lock();
    w.settle(2000);
    assert_eq!(w.lock_ran(), 1, "locked again while locked");

    // after unlocking, the next request locks again
    w.unlock();
    w.lg().emit_lock();
    w.wait_lock_ran(2);
}

#[test]
fn a_lock_request_while_the_lock_screen_is_still_coming_up_does_not_start_another() {
    let w = world!(Opts { lock: Lock::Hangs, ..Opts::default() });
    w.lg().emit_lock();
    w.wait_lock_ran(1);
    w.lg().emit_lock();
    w.call("refresh", &[]).unwrap();
    w.settle(1500);
    assert_eq!(w.lock_ran(), 1);
    assert_eq!(w.status("lock-screen-running"), "yes");
}

#[test]
fn the_screensaver_lock_methods_lock_too() {
    let w = world!(Opts::default());
    let p = w.session_client();
    assert!(!call_ret::<_, bool>(&p, &saver(), "GetActive", &()).unwrap());
    call_ret::<_, ()>(&p, &saver(), "Lock", &()).unwrap();
    w.wait_lock_ran(1);
    w.wait_status("locked", "yes");
    assert!(call_ret::<_, bool>(&p, &saver(), "GetActive", &()).unwrap());
    // SetActive(false) cannot unlock: only the password does
    assert!(!call_ret::<_, bool>(&p, &saver(), "SetActive", &(false,)).unwrap());
    assert_eq!(w.status("locked"), "yes");
    let _: () = call_ret(&p, &saver_at("/ScreenSaver"), "SimulateUserActivity", &()).unwrap();
}

#[test]
fn locking_by_the_chain_does_not_start_a_second_while_one_is_locked() {
    let w = world!(Opts { settings: conf(0, 0, 1, 0, 0), ..Opts::default() });
    w.idle(true);
    w.wait_lock_ran(1);
    w.wait_status("locked", "yes");
    // the user comes back and goes idle again without unlocking
    w.idle(false);
    w.idle(true);
    w.settle(2500);
    assert_eq!(w.lock_ran(), 1);
}

// ---- things going away -----------------------------------------------------------------------------------------------------

#[test]
fn a_compositor_that_goes_away_gives_the_screen_back_and_is_told_again_when_it_returns() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), ..Opts::default() });
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some());
    w.stop_comp();
    w.wait_status("compositor", "no");
    assert!(eventually(T, || (w.disp().count("restore") == 1).then_some(())).is_some(), "{:?}\n{}", w.disp().calls(), w.rig.log());
    assert_eq!(w.status("stage"), "none");

    w.start_comp();
    w.wait_status("compositor", "yes");
    assert!(eventually(T, || (w.timeout() == Some(1000)).then_some(())).is_some(), "the new compositor was not given the idle time\n{}", w.rig.log());
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 2).then_some(())).is_some());
}

#[test]
fn a_daemon_that_is_stopped_while_the_screen_is_dimmed_gives_it_back() {
    let mut w = world!(Opts { settings: conf(1, 0, 0, 0, 0), ..Opts::default() });
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some());
    let st = w.rig.terminate(T);
    assert!(st.success(), "{st:?}\n{}", w.rig.log());
    assert_eq!(w.disp().count("restore"), 1, "{:?}", w.disp().calls());
}

#[test]
fn it_works_without_any_bus_and_says_what_it_cannot_hear() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), system_bus: false, session_bus: false, logind: false, ..Opts::default() });
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some(), "{}", w.rig.log());
    let log = w.rig.log();
    assert!(log.contains("idle inhibitors are not heard"), "{log}");
    assert!(log.contains("org.freedesktop.ScreenSaver"), "{log}");
    assert_eq!(log.matches("idle inhibitors are not heard").count(), 1, "said again on every look: {log}");
}

#[test]
fn a_bus_without_logind_is_said_once_and_the_rest_works() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), logind: false, ..Opts::default() });
    w.idle(true);
    assert!(eventually(T, || (w.disp().count("dim") == 1).then_some(())).is_some(), "{}", w.rig.log());
    w.settle(2200);
    let log = w.rig.log();
    assert_eq!(log.matches("cannot find this login session").count(), 1, "{log}");
    assert_eq!(log.matches("cannot ask logind for idle inhibitors").count(), 1, "{log}");
}

#[test]
fn without_a_compositor_it_waits_and_says_so() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), comp: false, ..Opts::default() });
    assert_eq!(w.status("compositor"), "no");
    w.start_comp();
    w.wait_status("compositor", "yes");
    assert!(eventually(T, || (w.timeout() == Some(1000)).then_some(())).is_some());
}

// ---- watching ---------------------------------------------------------------------------------------------------------------

#[test]
fn watchers_get_the_state_first_and_then_what_changes() {
    let w = world!(Opts { settings: conf(1, 0, 0, 0, 0), ..Opts::default() });
    let mut watch = w.ctl().watch("watch", &[]).unwrap();
    let mut first = Vec::new();
    for _ in 0..5 {
        first.push(watch.next_event(Some(T)).unwrap().expect("the first events"));
    }
    assert_eq!(first, [["compositor", "yes"], ["idle", "no"], ["stage", "none"], ["locked", "no"], ["inhibited", "no"]]);

    w.idle(true);
    let mut got = Vec::new();
    while let Ok(Some(e)) = watch.next_event(Some(Duration::from_secs(4))) {
        got.push(e.join(" "));
        if got.contains(&"stage dim".to_string()) {
            break;
        }
    }
    assert!(got.contains(&"idle yes".to_string()) && got.contains(&"stage dim".to_string()), "{got:?}");

    w.idle(false);
    let mut got = Vec::new();
    while let Ok(Some(e)) = watch.next_event(Some(Duration::from_secs(4))) {
        got.push(e.join(" "));
        if got.contains(&"stage none".to_string()) {
            break;
        }
    }
    assert!(got.contains(&"idle no".to_string()) && got.contains(&"stage none".to_string()), "{got:?}");
}

#[test]
fn unknown_verbs_are_refused_and_status_is_complete() {
    let w = world!(Opts::default());
    let e = w.call("frobnicate", &[]).unwrap_err().to_string();
    assert!(e.contains("unknown command"), "{e}");
    let keys: Vec<String> = w.rows("status").into_iter().map(|r| r[0].clone()).collect();
    for k in [
        "compositor", "idle", "stage", "locked", "lock-screen-running", "inhibited", "inhibitors", "timeout-seconds", "dim-seconds", "blank-seconds", "lock-seconds", "suspend-seconds",
    ] {
        assert!(keys.iter().any(|x| x == k), "status has no {k}: {keys:?}");
    }
    let _ = &w.root;
    let _ = &w.sys_bus;
}
