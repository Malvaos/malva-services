//! The real `malva-displayd` against a fake `/sys` (backlights), a fake logind on a private D-Bus, and a stand-in for the
//! compositor's control socket whose replies were captured from the real one; the real `malva-settingsd` holds the settings.

use std::path::Path;
use std::time::{Duration, Instant};

use malva_core::ctl::{Client, CtlError, Watch};
use malva_core::paths::Dirs;
use malva_core::settings::Settings;
use malva_fakes::compositor::{FakeCompositor, FakeIpc};
use malva_fakes::{logind::FakeLogind, sysfs::Sysfs};
use malva_testkit::{eventually, Bus, InProc, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-displayd");
const T: Duration = Duration::from_secs(8);
const BL: &str = "intel_backlight";

#[derive(Clone, Copy, PartialEq)]
enum Login {
    Fake,
    /// The bus is there, nobody owns `org.freedesktop.login1`.
    NotRunning,
    /// logind answers "access denied".
    Refusing,
    /// There is no bus at all.
    NoBus,
}

struct Opts {
    settings: &'static str,
    login: Login,
    comp: bool,
    ipc: bool,
    settingsd: bool,
    /// Which backlights to make: (name, type, max, current).
    lights: Vec<(&'static str, &'static str, u32, u32)>,
    kbd: bool,
    /// `poll-seconds` (the poll is what notices things nobody told the daemon about).
    poll: u32,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { settings: "", login: Login::Fake, comp: true, ipc: false, settingsd: true, lights: vec![(BL, "raw", 1000, 500)], kbd: true, poll: 1 }
    }
}

struct World {
    rig: Rig,
    dirs: Dirs,
    sys: Sysfs,
    comp: Option<FakeCompositor>,
    ipc: Option<FakeIpc>,
    lg: Option<FakeLogind>,
    _settingsd: Option<InProc>,
    _bus: Option<Bus>,
    _root: tempfile::TempDir,
}

fn start(o: Opts) -> Option<World> {
    let root = tempfile::Builder::new().prefix("mv").tempdir_in("/tmp").unwrap();
    let dirs = Dirs::under(root.path());
    for d in [&dirs.home, &dirs.runtime, &dirs.config, &dirs.data, &dirs.state, &dirs.cache] {
        std::fs::create_dir_all(d).unwrap();
    }
    let bus = if matches!(o.login, Login::NoBus) { None } else { Some(Bus::start()?) };
    let lg = match (&bus, o.login) {
        (Some(b), Login::Fake | Login::Refusing) => Some(FakeLogind::start(&b.address)),
        _ => None,
    };
    let sys = Sysfs::new(&root.path().join("sys"));
    for (name, kind, max, cur) in &o.lights {
        sys.add_backlight(name, kind, *max, *cur);
    }
    if o.kbd {
        sys.add_kbd("tpacpi::kbd_backlight", 2, 1);
    }
    sys.add_led("input3::capslock", 1, 0);
    if let Some(l) = &lg {
        l.sysfs_root(sys.root());
        l.refuse_brightness(o.login == Login::Refusing);
    }
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("settings.conf"), o.settings).unwrap();
    let settingsd = o.settingsd.then(|| InProc::start("settingsd", &dirs, "", malva_settingsd::run));
    let comp = o.comp.then(|| FakeCompositor::start(&dirs.compositor_socket()));
    let ipc = o.ipc.then(|| FakeIpc::start(&dirs.compositor_ipc()));
    let bus_line = match (&bus, o.login) {
        (Some(b), _) => format!("bus-address = {}\n", b.address),
        _ => format!("bus-address = unix:path={}/nobus\n", root.path().display()),
    };
    std::fs::write(dirs.config_file("displayd.conf"), format!("{bus_line}sysfs-root = {}\npoll-seconds = {}\nrefresh-gap-ms = 50\n", sys.root().display(), o.poll)).unwrap();
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    Some(World { rig, dirs, sys, comp, ipc, lg, _settingsd: settingsd, _bus: bus, _root: root })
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

impl World {
    fn ctl(&self) -> Client {
        Client::at(&self.dirs, "displayd")
    }

    fn call(&self, verb: &str, args: &[&str]) -> Result<Vec<Vec<String>>, CtlError> {
        self.ctl().call(verb, args)
    }

    fn one(&self, verb: &str, args: &[&str]) -> String {
        self.ctl().call_one(verb, args).unwrap_or_else(|e| panic!("{verb} {args:?} failed: {e}"))
    }

    fn fails(&self, verb: &str, args: &[&str]) -> String {
        match self.call(verb, args) {
            Err(e) => e.to_string(),
            Ok(rows) => panic!("{verb} {args:?} should have been refused, got {rows:?}"),
        }
    }

    fn status(&self, key: &str) -> String {
        self.call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
    }

    fn wait_status(&self, key: &str, want: &str) {
        assert!(eventually(T, || (self.status(key) == want).then_some(())).is_some(), "status {key} stayed {:?}, wanted {want}\nlog:\n{}", self.status(key), self.rig.log());
    }

    fn raw(&self) -> u32 {
        self.sys.raw("backlight", BL)
    }

    fn set(&self, key: &str, value: &str) {
        match &self._settingsd {
            Some(_) => {
                Settings::connect(&self.dirs).set(key, value).unwrap();
            }
            None => {
                let f = self.dirs.config_file("settings.conf");
                let mut t = std::fs::read_to_string(&f).unwrap_or_default();
                t.push_str(&format!("{key} = {value}\n"));
                std::fs::write(f, t).unwrap();
            }
        }
    }

    fn comp(&self) -> &FakeCompositor {
        self.comp.as_ref().unwrap()
    }

    fn lg(&self) -> &FakeLogind {
        self.lg.as_ref().unwrap()
    }
}

/// Reads events until `want` says yes (or `within` passes); returns it.
fn event_where(watch: &mut Watch, within: Duration, mut want: impl FnMut(&[String]) -> bool) -> Option<Vec<String>> {
    let end = Instant::now() + within;
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match watch.next_event(Some(left)) {
            Ok(Some(e)) => {
                if want(&e) {
                    return Some(e);
                }
            }
            _ => return None,
        }
    }
    None
}

/// Everything that arrives in `ms` milliseconds.
fn events_for(watch: &mut Watch, ms: u64) -> Vec<Vec<String>> {
    let end = Instant::now() + Duration::from_millis(ms);
    let mut v = Vec::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match watch.next_event(Some(left)) {
            Ok(Some(e)) => v.push(e),
            _ => break,
        }
    }
    v
}

fn settle() {
    std::thread::sleep(Duration::from_millis(2500));
}

#[test]
fn status_lists_what_is_there_and_a_new_watcher_is_told_first() {
    let w = world!(Opts::default());
    assert_eq!(w.status("backlight"), BL);
    assert_eq!(w.status("brightness"), "50");
    assert_eq!(w.status("raw"), "500/1000");
    assert_eq!(w.status("dimmed"), "no");
    assert_eq!(w.status("kbd-backlight"), "50");
    assert_eq!(w.status("compositor"), "yes");
    assert_eq!(w.status("layout"), "us");
    assert_eq!(w.status("night-light"), "off");
    assert_eq!(w.status("outputs"), "1");
    let rows = w.call("backlights", &[]).unwrap();
    assert_eq!(rows, vec![vec![BL, "raw", "50", "500", "1000", "yes"]]);
    let mut watch = w.ctl().watch("watch", &[]).unwrap();
    let first: Vec<Vec<String>> = (0..7).map(|_| watch.next_event(Some(T)).unwrap().unwrap()).collect();
    assert_eq!(first, vec![vec!["brightness", "50"], vec!["dimmed", "no"], vec!["kbd", "50"], vec!["compositor", "yes"], vec!["layout", "us"], vec!["night-light", "off", "4000"], vec!["outputs", "1"]]);
}

#[test]
fn the_firmware_backlight_is_the_one_used_and_the_caps_lock_led_is_left_alone() {
    let w = world!(Opts { lights: vec![(BL, "raw", 1000, 500), ("acpi_video0", "firmware", 10, 5)], ..Opts::default() });
    assert_eq!(w.status("backlight"), "acpi_video0");
    let rows = w.call("backlights", &[]).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().find(|r| r[0] == "acpi_video0").unwrap()[5], "yes");
    assert_eq!(rows.iter().find(|r| r[0] == BL).unwrap()[5], "no");
    assert_eq!(w.one("brightness", &["+20"]), "70");
    assert_eq!(w.sys.raw("backlight", "acpi_video0"), 7, "the firmware device took the change");
    assert_eq!(w.sys.raw("backlight", BL), 500, "the raw one did not");
    assert_eq!(w.sys.raw("leds", "input3::capslock"), 0);
}

#[test]
fn brightness_sets_steps_and_clamps_through_logind_and_the_watch_hears_it() {
    let w = world!(Opts::default());
    let mut watch = w.ctl().watch("watch", &[]).unwrap();
    events_for(&mut watch, 300);
    assert_eq!(w.one("brightness", &[]), "50");
    assert_eq!(w.one("brightness", &["40"]), "40");
    assert_eq!(w.raw(), 400);
    assert!(w.lg().log.contains("SetBrightness(backlight,intel_backlight,400)"), "{:?}", w.lg().log.all());
    assert_eq!(w.one("brightness", &["+10"]), "50");
    assert_eq!(w.one("brightness", &["-45"]), "5");
    assert_eq!(w.raw(), 50);
    assert_eq!(w.one("brightness", &["-100"]), "1", "stepping down stops at 1 percent");
    assert_eq!(w.raw(), 10);
    assert_eq!(w.one("brightness", &["+500"]), "100");
    assert_eq!(w.raw(), 1000);
    assert!(w.fails("brightness", &["0"]).contains("never turned black"));
    assert!(w.fails("brightness", &["101"]).contains("100 percent"));
    assert!(w.fails("brightness", &["bright"]).contains("not a percent"));
    assert_eq!(w.raw(), 1000, "refused changes changed nothing");
    let e = event_where(&mut watch, T, |e| e == ["brightness", "100"]);
    assert!(e.is_some(), "the watch never heard brightness 100");
    assert_eq!(w.status("brightness"), "100");
}

#[test]
fn brightness_keys_pressed_elsewhere_are_noticed() {
    let w = world!(Opts::default());
    let mut watch = w.ctl().watch("watch", &[]).unwrap();
    events_for(&mut watch, 300);
    w.sys.press_key("backlight", BL, 800);
    assert!(event_where(&mut watch, T, |e| e == ["brightness", "80"]).is_some(), "the hardware key was not noticed");
    assert_eq!(w.status("brightness"), "80");
}

#[test]
fn without_logind_or_when_it_refuses_the_level_is_written_directly() {
    for login in [Login::NotRunning, Login::Refusing, Login::NoBus] {
        let w = world!(Opts { login, ..Opts::default() });
        assert_eq!(w.one("brightness", &["25"]), "25");
        assert_eq!(w.raw(), 250, "the direct write did not happen");
        if login == Login::Refusing {
            assert!(w.lg().log.contains("SetBrightness"), "logind should have been asked first");
        }
        assert_eq!(w.one("brightness", &["+5"]), "30");
        assert_eq!(w.raw(), 300);
    }
}

#[test]
fn the_keyboard_light_steps_by_levels_and_can_go_off() {
    let w = world!(Opts::default());
    assert_eq!(w.one("kbd", &[]), "50");
    assert_eq!(w.one("kbd", &["+5"]), "100", "two levels: a step goes to the next one");
    assert_eq!(w.sys.raw("leds", "tpacpi::kbd_backlight"), 2);
    assert_eq!(w.one("kbd", &["-5"]), "50");
    assert_eq!(w.one("kbd", &["0"]), "0");
    assert_eq!(w.sys.raw("leds", "tpacpi::kbd_backlight"), 0);
    assert!(w.lg().log.contains("SetBrightness(leds,tpacpi::kbd_backlight,0)"));
    assert!(w.fails("kbd", &["101"]).contains("100 percent"));
    let none = world!(Opts { kbd: false, ..Opts::default() });
    assert!(none.fails("kbd", &[]).contains("no keyboard backlight"));
    assert_eq!(none.status("kbd-backlight"), "-");
}

#[test]
fn a_computer_without_a_backlight_says_so_and_everything_else_works() {
    let w = world!(Opts { lights: vec![], kbd: false, ..Opts::default() });
    assert_eq!(w.status("backlight"), "-");
    assert_eq!(w.status("brightness"), "-");
    assert!(w.fails("brightness", &[]).contains("no screen backlight"));
    assert!(w.fails("dim", &[]).contains("no screen backlight"));
    assert!(w.fails("blank", &[]).contains("no screen backlight"));
    assert_eq!(w.one("restore", &[]), "not dimmed");
    assert_eq!(w.call("backlights", &[]).unwrap().len(), 0);
    assert_eq!(w.status("compositor"), "yes", "the rest of the service is unaffected");
    let mut watch = w.ctl().watch("watch", &[]).unwrap();
    assert_eq!(watch.next_event(Some(T)).unwrap().unwrap(), ["brightness", "none"]);
}

#[test]
fn dim_takes_a_share_of_the_level_and_restore_gives_it_back() {
    let w = world!(Opts { settings: "display.idle-dim-level = 20\n", ..Opts::default() });
    let mut watch = w.ctl().watch("watch", &[]).unwrap();
    events_for(&mut watch, 300);
    assert_eq!(w.one("dim", &[]), "dim");
    assert_eq!(w.raw(), 100, "20 percent of 500");
    assert_eq!(w.status("dimmed"), "dim");
    assert!(event_where(&mut watch, T, |e| e == ["dimmed", "dim"]).is_some());
    assert_eq!(w.one("dim", &[]), "already dim", "asking twice does not dim the dim screen");
    assert_eq!(w.raw(), 100);
    assert_eq!(w.one("restore", &[]), "restored");
    assert_eq!(w.raw(), 500);
    assert_eq!(w.status("dimmed"), "no");
    assert!(event_where(&mut watch, T, |e| e == ["dimmed", "no"]).is_some());
    assert_eq!(w.one("restore", &[]), "not dimmed");
    assert_eq!(w.raw(), 500);
}

#[test]
fn blank_turns_the_light_off_and_restore_remembers_the_level_from_before_the_dim() {
    let w = world!(Opts::default());
    assert_eq!(w.one("dim", &[]), "dim");
    assert_eq!(w.raw(), 150, "the default level is 30 percent");
    assert_eq!(w.one("blank", &[]), "blank");
    assert_eq!(w.raw(), 0);
    assert_eq!(w.status("dimmed"), "blank");
    assert_eq!(w.one("blank", &[]), "already blank");
    assert_eq!(w.one("dim", &[]), "already dim", "a blank screen is not dimmed up");
    assert_eq!(w.raw(), 0);
    assert_eq!(w.one("restore", &[]), "restored");
    assert_eq!(w.raw(), 500, "back to the level before the dim, not before the blank");
    // blank straight from bright
    assert_eq!(w.one("blank", &[]), "blank");
    assert_eq!(w.one("restore", &[]), "restored");
    assert_eq!(w.raw(), 500);
}

#[test]
fn a_person_who_changes_the_brightness_while_it_is_dim_keeps_their_choice() {
    let w = world!(Opts::default());
    // by the brightness verb
    w.one("dim", &[]);
    assert_eq!(w.one("brightness", &["70"]), "70");
    assert_eq!(w.status("dimmed"), "no");
    assert_eq!(w.one("restore", &[]), "not dimmed");
    assert_eq!(w.raw(), 700);
    // by a brightness key (the daemon was not asked)
    w.one("dim", &[]);
    assert_eq!(w.raw(), 210);
    w.sys.press_key("backlight", BL, 900);
    w.wait_status("dimmed", "no");
    assert_eq!(w.one("restore", &[]), "not dimmed");
    assert_eq!(w.raw(), 900, "the key press won");
}

#[test]
fn restore_checks_the_level_itself_so_a_key_pressed_just_before_it_is_not_undone() {
    // the poll is a long way off: only `restore` can notice the key press
    let w = world!(Opts { poll: 600, ..Opts::default() });
    assert_eq!(w.one("dim", &[]), "dim");
    w.sys.press_key("backlight", BL, 900);
    assert_eq!(w.status("dimmed"), "dim", "nothing has looked yet");
    assert_eq!(w.one("restore", &[]), "changed meanwhile");
    assert_eq!(w.raw(), 900, "the person's level was overwritten");
    assert_eq!(w.status("dimmed"), "no");
}

#[test]
fn a_screen_that_is_already_at_its_lowest_lit_level_has_nothing_to_dim() {
    let w = world!(Opts { lights: vec![(BL, "raw", 1000, 1)], ..Opts::default() });
    assert_eq!(w.one("dim", &[]), "already dim");
    assert_eq!(w.raw(), 1);
    assert_eq!(w.status("dimmed"), "no", "nothing was changed, so there is nothing to restore");
    assert!(!w.dirs.state_file("displayd-dim").exists());
    assert_eq!(w.one("restore", &[]), "not dimmed");
    // blank still works from there, and restore brings the level back
    assert_eq!(w.one("blank", &[]), "blank");
    assert_eq!(w.raw(), 0);
    assert_eq!(w.one("restore", &[]), "restored");
    assert_eq!(w.raw(), 1);
}

#[test]
fn a_dim_level_of_zero_still_leaves_the_screen_lit() {
    let w = world!(Opts { settings: "display.idle-dim-level = 0\n", lights: vec![(BL, "raw", 1000, 500)], ..Opts::default() });
    assert_eq!(w.one("dim", &[]), "dim");
    assert_eq!(w.raw(), 1, "dim is never dark: that is what blank is for");
}

#[test]
fn a_restart_while_dim_puts_the_level_back() {
    let mut w = world!(Opts::default());
    w.one("dim", &[]);
    assert_eq!(w.raw(), 150);
    assert!(w.dirs.state_file("displayd-dim").exists(), "the level before was not written down");
    w.rig.terminate(T);
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), w.dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    assert_eq!(w.raw(), 500, "the new daemon did not put the level back");
    assert!(!w.dirs.state_file("displayd-dim").exists());
    let c = Client::at(&w.dirs, "displayd");
    assert_eq!(c.call_one("restore", &[]).unwrap(), "not dimmed");
    drop(rig);
}

#[test]
fn a_restart_does_not_overwrite_a_level_somebody_set_while_the_daemon_was_down() {
    let mut w = world!(Opts::default());
    w.one("dim", &[]);
    w.rig.terminate(T);
    w.sys.press_key("backlight", BL, 640);
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), w.dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    assert_eq!(w.raw(), 640);
    drop(rig);
}

#[test]
fn night_light_follows_the_settings_and_is_only_told_what_differs() {
    let w = world!(Opts { settings: "display.night-light = true\ndisplay.night-light-warmth = 40\ndisplay.night-light-from = 20:00\ndisplay.night-light-to = 06:30\n", ..Opts::default() });
    assert!(eventually(T, || (w.comp().night().mode == "scheduled").then_some(())).is_some(), "night light never came on: {:?}\n{}", w.comp().changes(), w.rig.log());
    let n = w.comp().night();
    assert_eq!((n.kelvin, n.start.as_str(), n.end.as_str()), (4380, "20:00", "06:30"));
    assert_eq!(w.status("night-light"), "on");
    assert_eq!(w.status("night-light-kelvin"), "4380");
    assert_eq!(w.status("night-light-hours"), "20:00-06:30");
    // the mode is set last, after the values
    let ch = w.comp().changes();
    let mode_at = ch.iter().position(|c| c == "night-light mode scheduled").unwrap();
    assert!(ch.iter().position(|c| c.starts_with("night-light kelvin")).unwrap() < mode_at && ch.iter().position(|c| c.starts_with("night-light schedule")).unwrap() < mode_at, "{ch:?}");
    // nothing more is sent while nothing differs
    let before = w.comp().changes().len();
    settle();
    assert_eq!(w.comp().changes().len(), before, "it keeps repeating itself: {:?}", w.comp().changes());

    // a change of the settings is applied
    w.set("display.night-light-warmth", "100");
    assert!(eventually(T, || (w.comp().night().kelvin == 2700).then_some(())).is_some());
    w.set("display.night-light", "false");
    assert!(eventually(T, || (w.comp().night().mode == "off").then_some(())).is_some());
    assert_eq!(w.status("night-light"), "off");
    let rows = w.call("night-light", &[]).unwrap();
    assert!(rows.contains(&vec!["setting".to_string(), "no".to_string()]) && rows.contains(&vec!["compositor-mode".to_string(), "off".to_string()]), "{rows:?}");
}

#[test]
fn a_restarted_compositor_gets_the_night_light_and_the_layout_again() {
    let mut w = world!(Opts { settings: "display.night-light = true\ninput.keyboard-layout = de\n", ..Opts::default() });
    assert!(eventually(T, || (w.comp().night().mode == "scheduled" && w.comp().layout() == "de").then_some(())).is_some());
    let mut watch = w.ctl().watch("watch", &[]).unwrap();
    events_for(&mut watch, 300);
    // the compositor crashes
    w.comp.as_mut().unwrap().stop();
    w.wait_status("compositor", "no");
    let ev = events_for(&mut watch, 1500);
    assert_eq!(ev.iter().filter(|e| e[0] == "compositor").count(), 1, "{ev:?}");
    assert!(!ev.iter().any(|e| e[0].starts_with("output")), "outputs did not leave one by one: {ev:?}");
    assert!(w.fails("output-scale", &["HEADLESS-1", "1.5"]).contains("compositor is not running"));
    assert_eq!(w.one("brightness", &["30"]), "30", "the backlight does not need the compositor");
    // and starts again, fresh (us layout, night light off)
    w.comp = Some(FakeCompositor::start(&w.dirs.compositor_socket()));
    assert!(eventually(T, || (w.comp().night().mode == "scheduled" && w.comp().layout() == "de").then_some(())).is_some(), "not applied again: {:?}", w.comp().changes());
    assert!(event_where(&mut watch, T, |e| e == ["compositor", "yes"]).is_some());
    assert_eq!(w.status("compositor"), "yes");
}

#[test]
fn the_keyboard_layout_is_applied_once_and_a_refused_one_is_not_retried() {
    let w = world!(Opts::default());
    assert!(w.comp().changes().iter().all(|c| !c.starts_with("keymap")), "us is already the layout");
    w.set("input.keyboard-layout", "de");
    assert!(eventually(T, || (w.comp().layout() == "de").then_some(())).is_some());
    assert_eq!(w.status("layout"), "de");
    settle();
    assert_eq!(w.comp().changes().iter().filter(|c| c.starts_with("keymap")).count(), 1, "{:?}", w.comp().changes());

    // the compositor does not know this one: said once, not retried every few seconds
    w.set("input.keyboard-layout", "zz");
    w.wait_status("layout-refused", "zz");
    settle();
    assert_eq!(w.comp().changes().iter().filter(|c| *c == "keymap zz").count(), 1, "{:?}", w.comp().changes());
    assert_eq!(w.comp().layout(), "de", "the old layout stays");
    assert_eq!(w.rig.log().matches("does not know the keyboard layout").count(), 1, "{}", w.rig.log());
    // a good one afterwards works and clears the refusal
    w.set("input.keyboard-layout", "fr");
    assert!(eventually(T, || (w.comp().layout() == "fr").then_some(())).is_some());
    w.wait_status("layout-refused", "");
}

#[test]
fn a_layout_name_that_could_be_a_second_command_is_never_sent() {
    let w = world!(Opts::default());
    w.set("input.keyboard-layout", "us quit");
    settle();
    assert!(w.comp().commands().iter().all(|c| !c.contains("quit")), "{:?}", w.comp().commands());
    assert_eq!(w.status("layout-refused"), "us quit");
}

#[test]
fn the_pointer_settings_go_into_the_compositors_drop_in_and_it_is_asked_to_reload() {
    let w = world!(Opts { settings: "input.natural-scrolling = true\ninput.pointer-speed = 0.5\n", ipc: true, ..Opts::default() });
    let f = w.dirs.config.join("malva/compositor.d/50-malva-settings.toml");
    assert!(eventually(T, || f.exists().then_some(())).is_some(), "no drop-in file");
    let t = std::fs::read_to_string(&f).unwrap();
    assert!(t.contains("natural_scroll = true\n") && t.contains("pointer_speed = 0.50\n") && t.contains("tap = true\n") && t.contains("left_handed = false\n"), "{t}");
    assert!(eventually(T, || (w.ipc.as_ref().unwrap().reloads() >= 1).then_some(())).is_some(), "the compositor was not asked to reload");

    // a change is written and the compositor asked again; an unchanged file is neither rewritten nor reloaded
    let reloads = w.ipc.as_ref().unwrap().reloads();
    w.set("input.tap-to-click", "false");
    assert!(eventually(T, || std::fs::read_to_string(&f).ok().filter(|t| t.contains("tap = false")).map(|_| ())).is_some());
    assert!(eventually(T, || (w.ipc.as_ref().unwrap().reloads() > reloads).then_some(())).is_some());
    let (mtime, reloads) = (std::fs::metadata(&f).unwrap().modified().unwrap(), w.ipc.as_ref().unwrap().reloads());
    settle();
    assert_eq!(std::fs::metadata(&f).unwrap().modified().unwrap(), mtime, "rewritten with the same content");
    assert_eq!(w.ipc.as_ref().unwrap().reloads(), reloads);
    // nobody else can write the file
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o022, 0, "the compositor refuses a file others can write");
}

#[test]
fn a_compositor_that_dislikes_the_pointer_file_is_reported_once() {
    let w = world!(Opts { ipc: true, ..Opts::default() });
    w.ipc.as_ref().unwrap().fail_with(&["50-malva-settings.toml:3:1: bad value"]);
    w.set("input.left-handed", "true");
    assert!(eventually(T, || w.rig.log().contains("did not accept the pointer settings").then_some(())).is_some(), "{}", w.rig.log());
    w.set("input.left-handed", "false");
    settle();
    assert_eq!(w.rig.log().matches("did not accept the pointer settings").count(), 1, "said again and again:\n{}", w.rig.log());
}

#[test]
fn the_service_works_without_settingsd_by_reading_the_file() {
    let w = world!(Opts { settings: "input.keyboard-layout = fr\ndisplay.night-light = true\n", settingsd: false, ..Opts::default() });
    assert!(eventually(T, || (w.comp().layout() == "fr" && w.comp().night().mode == "scheduled").then_some(())).is_some());
    // and a later edit of the file is noticed by the poll
    w.set("input.keyboard-layout", "es");
    assert!(eventually(T, || (w.comp().layout() == "es").then_some(())).is_some());
}

#[test]
fn screens_are_listed_changed_and_the_changes_are_checked_first() {
    let w = world!(Opts::default());
    let rows = w.call("outputs", &[]).unwrap();
    assert_eq!(rows, vec![vec!["HEADLESS-1", "Malva Virtual output", "1280x720", "1", "60", "0", "0", "yes"]]);
    assert_eq!(w.one("output-scale", &["HEADLESS-1", "1.5"]), "1280x720 1.5 60Hz at 0,0");
    assert_eq!(w.comp().output("HEADLESS-1").unwrap().scale, 1.5);
    assert_eq!(w.one("output-mode", &["HEADLESS-1", "1920x1080", "2", "75"]), "1920x1080 2 75Hz at 0,0");
    let o = w.comp().output("HEADLESS-1").unwrap();
    assert_eq!((o.w, o.h, o.scale, o.refresh_mhz), (1920, 1080, 2.0, 75_000));
    assert_eq!(w.one("output-mode", &["HEADLESS-1", "1280x720"]), "1280x720 2 75Hz at 0,0", "a mode without scale or rate keeps them");
    assert_eq!(w.one("output-move", &["HEADLESS-1", "100", "-20"]), "1280x720 2 75Hz at 100,-20");
    w.comp().plug("DP-1", 1920, 1080);
    assert!(eventually(T, || (w.status("outputs") == "2").then_some(())).is_some());
    assert_eq!(w.one("output-arrange", &[]), "ok");
    assert_eq!(w.comp().output("HEADLESS-1").unwrap().x, 0);
    assert_eq!(w.comp().output("DP-1").unwrap().x, 1280);

    assert!(w.fails("output-scale", &["Nope", "1"]).contains("no screen called `Nope`"));
    assert!(w.fails("output-scale", &["DP-1", "9"]).contains("between 0.5 and 8"));
    assert!(w.fails("output-mode", &["DP-1", "big"]).contains("not a size"));
    assert!(w.fails("output-mode", &["DP-1", "10x10", "1", "fast"]).contains("not a refresh rate"));
    assert!(w.fails("output-move", &["DP-1", "left", "0"]).contains("not a position"));
    assert!(w.fails("output-move", &["DP-1", "999999", "0"]).contains("not a position"));
    assert!(w.fails("output-scale", &["DP-1"]).contains("needs"));
}

#[test]
fn a_screen_name_can_never_carry_a_second_command_to_the_compositor() {
    let w = world!(Opts::default());
    let before = w.comp().commands().len();
    for evil in ["HEADLESS-1\nquit", "HEADLESS-1 quit", "x; quit"] {
        let e = w.fails("output-scale", &[evil, "1"]);
        assert!(e.contains("no screen called"), "{e}");
    }
    assert!(w.comp().commands()[before..].iter().all(|c| !c.contains("quit") && !c.starts_with("output-mode")), "{:?}", &w.comp().commands()[before..]);
}

#[test]
fn a_screen_that_is_plugged_in_again_gets_its_settings_back_and_a_present_one_is_not_fought() {
    let w = world!(Opts::default());
    w.comp().plug("DP-1", 2560, 1440);
    assert!(eventually(T, || (w.status("outputs") == "2").then_some(())).is_some());
    w.one("output-mode", &["DP-1", "2560x1440", "1.5", "144"]);
    w.one("output-move", &["DP-1", "1280", "40"]);
    assert!(w.dirs.state_file("displayd-outputs").exists());
    // unplugged and plugged in again: it comes back as 2560x1440 at scale 1, 60 Hz, next to the other
    w.comp().unplug("DP-1");
    assert!(eventually(T, || (w.status("outputs") == "1").then_some(())).is_some());
    w.comp().plug("DP-1", 2560, 1440);
    assert!(
        eventually(T, || {
            let o = w.comp().output("DP-1")?;
            (o.scale == 1.5 && o.refresh_mhz == 144_000 && o.y == 40).then_some(())
        })
        .is_some(),
        "the saved settings were not put back: {:?}\n{:?}",
        w.comp().output("DP-1"),
        w.comp().changes()
    );
    // a person's later change is not undone by a poll
    w.comp().clear_log();
    w.one("output-scale", &["DP-1", "2"]);
    settle();
    assert_eq!(w.comp().output("DP-1").unwrap().scale, 2.0);
    let after: Vec<String> = w.comp().changes().into_iter().filter(|c| c.starts_with("output-")).collect();
    assert_eq!(after.len(), 1, "{after:?}");
    // a display nobody ever set up is left as it is
    w.comp().plug("HDMI-1", 1024, 768);
    settle();
    assert_eq!(w.comp().output("HDMI-1").unwrap().scale, 1.0);
}

#[test]
fn a_screen_changed_by_another_tool_is_not_put_back_by_the_poll() {
    let w = world!(Opts::default());
    w.comp().plug("DP-1", 2560, 1440);
    assert!(eventually(T, || (w.status("outputs") == "2").then_some(())).is_some());
    w.one("output-scale", &["DP-1", "1.5"]);
    // somebody else (a display tool, the compositor's own control socket) changes it; the service did not
    malva_comp::Comp::new(w.dirs.compositor_socket()).call("output-mode DP-1 2560 1440 2 60000").unwrap();
    settle();
    assert_eq!(w.comp().output("DP-1").unwrap().scale, 2.0, "the service fought the change: {:?}", w.comp().changes());
}

#[test]
fn the_settings_survive_a_restart_of_the_service_itself() {
    let mut w = world!(Opts::default());
    w.comp().plug("DP-1", 1920, 1080);
    assert!(eventually(T, || (w.status("outputs") == "2").then_some(())).is_some());
    w.one("output-scale", &["DP-1", "1.25"]);
    w.rig.terminate(T);
    // the compositor comes back as a new one while the service is down
    w.comp.as_mut().unwrap().stop();
    w.comp = Some(FakeCompositor::start(&w.dirs.compositor_socket()));
    w.comp().plug("DP-1", 1920, 1080);
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), w.dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    assert!(eventually(T, || (w.comp().output("DP-1")?.scale == 1.25).then_some(())).is_some(), "{:?}", w.comp().changes());
    drop(rig);
}

#[test]
fn unknown_verbs_and_the_help_are_answered_not_swallowed() {
    let w = world!(Opts::default());
    assert!(w.fails("frobnicate", &[]).contains("frobnicate"));
    assert_eq!(w.one("refresh", &[]), "ok");
    let (name, _) = Path::new(BIN).file_name().map(|n| (n.to_string_lossy().to_string(), ())).unwrap();
    assert_eq!(name, "malva-displayd");
}
