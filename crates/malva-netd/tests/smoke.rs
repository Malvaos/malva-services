//! The real `malva-netd` on a real (private) D-Bus, against the fake NetworkManager.

use std::time::Duration;

use malva_core::ctl::{Client, CtlError};
use malva_core::paths::Dirs;
use malva_fakes::nm::FakeNm;
use malva_testkit::{eventually, tree, Bus, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-netd");
const T: Duration = Duration::from_secs(8);
const GOOD: &str = "hunter22secret";

struct World {
    rig: Rig,
    dirs: Dirs,
    nm: Option<FakeNm>,
    bus: Bus,
}

fn start(with_nm: bool, conf: &str) -> Option<World> {
    let bus = Bus::start()?;
    let nm = with_nm.then(|| populated(&bus.address));
    let (root, dirs) = tree();
    std::fs::create_dir_all(dirs.config_file("netd.conf").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("netd.conf"), format!("bus-address = {}\npoll-seconds = 1\nrefresh-gap-ms = 100\n{conf}", bus.address)).unwrap();
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    Some(World { rig, dirs, nm, bus })
}

fn populated(address: &str) -> FakeNm {
    let nm = FakeNm::start(address);
    nm.add_ap("Home", 80, Some(GOOD));
    nm.add_ap("Cafe", 55, None);
    nm.add_ap("", 99, None); // a hidden network
    nm.add_enterprise_ap("Corp", 40);
    nm
}

macro_rules! world {
    ($nm:expr, $conf:expr) => {
        match start($nm, $conf) {
            Some(w) => w,
            None => {
                eprintln!("SKIPPED: dbus-daemon is not installed");
                return;
            }
        }
    };
}

fn ctl(d: &Dirs) -> Client {
    Client::at(d, "netd").with_timeout(Duration::from_secs(20))
}

fn status(d: &Dirs, key: &str) -> String {
    ctl(d).call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
}

fn wait_status(d: &Dirs, key: &str, want: &str) {
    assert!(eventually(T, || (status(d, key) == want).then_some(())).is_some(), "status {key} stayed {:?}, wanted {want}", status(d, key));
}

/// The text of a refused request.
fn refused(r: Result<Vec<Vec<String>>, CtlError>) -> String {
    match r {
        Err(e) => e.to_string(),
        Ok(rows) => panic!("expected a refusal, got {rows:?}"),
    }
}

fn nm(w: &World) -> &FakeNm {
    w.nm.as_ref().unwrap()
}

#[test]
fn status_networks_and_the_watch_stream_follow_networkmanager() {
    let mut w = world!(true, "");
    wait_status(&w.dirs, "available", "yes");
    wait_status(&w.dirs, "wifi", "yes");
    assert_eq!(status(&w.dirs, "state"), "disconnected");
    assert_eq!(status(&w.dirs, "ssid"), "-");
    assert_eq!(status(&w.dirs, "wifi-device"), "wlan0");
    assert_eq!(status(&w.dirs, "ethernet"), "down");
    assert_eq!(status(&w.dirs, "airplane"), "no");

    let list = ctl(&w.dirs).call("wifi", &["list"]).unwrap();
    let names: Vec<_> = list.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(names, ["Home", "Cafe", "Corp"], "strongest first, the hidden network left out: {list:?}");
    assert_eq!(list[0][2], "wpa2");
    assert_eq!(list[1][2], "open");
    assert_eq!(list[2][2], "enterprise");
    assert!(list.iter().all(|r| r[3] == "no" && r[4] == "no"), "nothing is connected or saved yet: {list:?}");

    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    let mut first = Vec::new();
    for _ in 0..7 {
        first.push(watch.next_event(Some(T)).unwrap().unwrap());
    }
    let names: Vec<_> = first.iter().map(|e| e[0].as_str()).collect();
    assert_eq!(names, ["available", "state", "wifi", "ssid", "signal", "ethernet", "networks"]);
    assert_eq!(first[6], ["networks", "3"]);

    // a network appears: the list changes, a watcher hears of it
    nm(&w).add_ap("Library", 30, None);
    let mut heard = false;
    while let Some(e) = watch.next_event(Some(Duration::from_secs(4))).unwrap() {
        if e == ["networks", "4"] {
            heard = true;
            break;
        }
    }
    assert!(heard, "no `networks 4` event");
    let st = w.rig.terminate(Duration::from_secs(5));
    assert!(st.success(), "{st}");
}

#[test]
fn the_right_password_joins_waits_for_the_connection_and_saves_the_network() {
    let w = world!(true, "");
    wait_status(&w.dirs, "wifi", "yes");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    for _ in 0..7 {
        watch.next_event(Some(T)).unwrap().unwrap();
    }

    let out = ctl(&w.dirs).call_one("wifi", &["connect", "Home", GOOD]).unwrap();
    assert_eq!(out, "connected to Home");
    // the answer is not early: the state is already true when the verb returns
    assert_eq!(status(&w.dirs, "ssid"), "Home");
    assert_eq!(status(&w.dirs, "state"), "connected");
    assert_eq!(status(&w.dirs, "connectivity"), "full");
    assert_eq!(status(&w.dirs, "security"), "wpa2");
    assert_eq!(status(&w.dirs, "bars"), "4");
    assert!(nm(&w).log.contains("AddAndActivateConnection"), "{:?}", nm(&w).log.all());
    assert_eq!(nm(&w).saved_names(), ["Home"]);

    let list = ctl(&w.dirs).call("wifi", &["list"]).unwrap();
    assert_eq!(list[0][0], "Home");
    assert_eq!((list[0][3].as_str(), list[0][4].as_str()), ("yes", "yes"), "connected and saved: {list:?}");

    let mut seen = Vec::new();
    while let Some(e) = watch.next_event(Some(Duration::from_secs(3))).unwrap() {
        seen.push(e.join(" "));
        if seen.iter().any(|s| s == "connected Home") {
            break;
        }
    }
    assert!(seen.iter().any(|s| s == "ssid Home"), "{seen:?}");
    assert!(seen.iter().any(|s| s.starts_with("state connected")), "{seen:?}");
    assert!(seen.iter().any(|s| s == "connected Home"), "{seen:?}");

    // the profile NetworkManager got carries the password and the name, as the settings dictionary
    let ip = ctl(&w.dirs).call("info", &["wlan0"]).unwrap();
    let get = |k: &str| ip.iter().find(|r| r[0] == k).map(|r| r[1].clone()).unwrap();
    assert_eq!(get("ip"), "192.168.1.23/24");
    assert_eq!(get("gateway"), "192.168.1.1");
    assert_eq!(get("dns"), "1.1.1.1");
    assert_eq!(get("connection"), "Home");
}

#[test]
fn a_wrong_password_fails_in_words_and_leaves_no_profile_behind() {
    let w = world!(true, "");
    wait_status(&w.dirs, "wifi", "yes");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    for _ in 0..7 {
        watch.next_event(Some(T)).unwrap().unwrap();
    }

    let why = refused(ctl(&w.dirs).call("wifi", &["connect", "Home", "not-the-password"]));
    assert!(why.contains("wrong password"), "{why}");
    assert_eq!(status(&w.dirs, "ssid"), "-");
    // the profile netd made for the failed join is deleted again
    assert!(eventually(T, || nm(&w).saved_names().is_empty().then_some(())).is_some(), "{:?}", nm(&w).saved_names());
    assert!(nm(&w).log.contains("Delete("), "{:?}", nm(&w).log.all());

    let mut failed = None;
    while let Some(e) = watch.next_event(Some(Duration::from_secs(3))).unwrap() {
        if e[0] == "connect-failed" {
            failed = Some(e);
            break;
        }
    }
    let failed = failed.expect("no connect-failed event");
    assert_eq!(failed[1], "Home");
    assert!(failed[2].contains("wrong password"), "{failed:?}");

    // and a try with the right one works afterwards
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["connect", "Home", GOOD]).unwrap(), "connected to Home");
}

#[test]
fn a_saved_network_joins_without_a_password_and_a_new_password_replaces_a_stale_profile() {
    let w = world!(true, "");
    wait_status(&w.dirs, "wifi", "yes");
    nm(&w).add_saved_wifi("Home", Some("stale-password-1"));
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    let list = ctl(&w.dirs).call("wifi", &["list"]).unwrap();
    assert_eq!(list[0][4], "yes", "{list:?}");

    // without a password the saved profile is used, and its old key is wrong
    let why = refused(ctl(&w.dirs).call("wifi", &["connect", "Home"]));
    assert_eq!(why, "the saved password no longer works");
    assert!(nm(&w).log.contains("ActivateConnection"), "{:?}", nm(&w).log.all());
    assert!(!nm(&w).log.contains("AddAndActivateConnection"));
    assert_eq!(nm(&w).saved_names(), ["Home"], "a profile that was there before is not deleted by a failed join");

    // with the right password the stale profile goes and a new one comes
    nm(&w).log.clear();
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["connect", "Home", GOOD]).unwrap(), "connected to Home");
    assert!(nm(&w).log.contains("Delete("), "{:?}", nm(&w).log.all());
    assert!(nm(&w).log.contains("AddAndActivateConnection"));
    assert_eq!(nm(&w).saved_names(), ["Home"]);

    // now it works from the profile alone, after a disconnect
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["disconnect"]).unwrap(), "disconnected");
    wait_status(&w.dirs, "ssid", "-");
    nm(&w).log.clear();
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["connect", "Home"]).unwrap(), "connected to Home");
    assert!(nm(&w).log.contains("ActivateConnection") && !nm(&w).log.contains("AddAndActivateConnection"), "{:?}", nm(&w).log.all());
    // joining a network that is joined already says so and does nothing
    nm(&w).log.clear();
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["connect", "Home"]).unwrap(), "already connected to Home");
    assert!(nm(&w).log.all().is_empty(), "{:?}", nm(&w).log.all());
}

#[test]
fn open_networks_need_no_password_and_bad_requests_are_refused_in_words() {
    let w = world!(true, "");
    wait_status(&w.dirs, "wifi", "yes");

    let why = refused(ctl(&w.dirs).call("wifi", &["connect", "Home"]));
    assert!(why.contains("needs a password"), "{why}");
    let why = refused(ctl(&w.dirs).call("wifi", &["connect", "Home", "short"]));
    assert!(why.contains("8 to 63"), "{why}");
    let why = refused(ctl(&w.dirs).call("wifi", &["connect", "Corp", "whatever12"]));
    assert!(why.contains("802.1X"), "{why}");
    let why = refused(ctl(&w.dirs).call("wifi", &["connect", "Nowhere"]));
    assert!(why.contains("not in range"), "{why}");
    let why = refused(ctl(&w.dirs).call("wifi", &["connect"]));
    assert!(why.contains("needs a network name"), "{why}");
    assert!(nm(&w).log.all().is_empty(), "nothing reached NetworkManager: {:?}", nm(&w).log.all());

    assert_eq!(ctl(&w.dirs).call_one("wifi", &["connect", "Cafe"]).unwrap(), "connected to Cafe");
    assert_eq!(status(&w.dirs, "security"), "open");
    assert_eq!(status(&w.dirs, "bars"), "3");
}

#[test]
fn a_join_that_never_ends_times_out_cleans_up_and_leaves_the_card_free() {
    let w = world!(true, "connect-timeout-seconds = 3\n");
    wait_status(&w.dirs, "wifi", "yes");
    nm(&w).stall_joins(true);
    let began = std::time::Instant::now();
    let why = refused(ctl(&w.dirs).call("wifi", &["connect", "Home", GOOD]));
    assert!(why.contains("timed out after 3 seconds"), "{why}");
    assert!(began.elapsed() >= Duration::from_secs(3) && began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
    assert!(nm(&w).log.contains("Disconnect("), "{:?}", nm(&w).log.all());
    assert!(eventually(T, || nm(&w).saved_names().is_empty().then_some(())).is_some(), "{:?}", nm(&w).saved_names());

    // the join is over: a new one is not refused as "already connecting"
    nm(&w).stall_joins(false);
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["connect", "Cafe"]).unwrap(), "connected to Cafe");
}

#[test]
fn a_join_still_succeeds_when_the_state_signal_is_missed() {
    let w = world!(true, "");
    wait_status(&w.dirs, "wifi", "yes");
    nm(&w).quiet_state_signals(true);
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["connect", "Cafe"]).unwrap(), "connected to Cafe");
    assert_eq!(status(&w.dirs, "ssid"), "Cafe");
}

#[test]
fn two_joins_at_once_the_second_is_refused() {
    let w = world!(true, "connect-timeout-seconds = 4\n");
    wait_status(&w.dirs, "wifi", "yes");
    nm(&w).stall_joins(true);
    let dirs = w.dirs.clone();
    let first = std::thread::spawn(move || ctl(&dirs).call("wifi", &["connect", "Home", GOOD]).map_err(|e| e.to_string()));
    assert!(eventually(T, || nm(&w).log.contains("AddAndActivateConnection").then_some(())).is_some());
    let why = refused(ctl(&w.dirs).call("wifi", &["connect", "Cafe"]));
    assert!(why.contains("already connecting to `Home`"), "{why}");
    assert!(first.join().unwrap().is_err());
}

#[test]
fn wifi_off_on_scan_forget_and_airplane_mode() {
    let w = world!(true, "");
    wait_status(&w.dirs, "wifi", "yes");

    assert_eq!(ctl(&w.dirs).call_one("wifi", &["scan"]).unwrap(), "scanning");
    assert_eq!(nm(&w).scans(), 1);

    assert_eq!(ctl(&w.dirs).call_one("wifi", &["connect", "Cafe"]).unwrap(), "connected to Cafe");
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["off"]).unwrap(), "off");
    assert!(!nm(&w).wifi_enabled());
    wait_status(&w.dirs, "wifi", "no");
    assert_eq!(status(&w.dirs, "ssid"), "-");
    assert!(ctl(&w.dirs).call("wifi", &["list"]).unwrap().is_empty());
    assert!(refused(ctl(&w.dirs).call("wifi", &["scan"])).contains("Wi-Fi is off"));
    assert!(refused(ctl(&w.dirs).call("wifi", &["connect", "Cafe"])).contains("Wi-Fi is off"));
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["on"]).unwrap(), "on");
    wait_status(&w.dirs, "wifi", "yes");

    // airplane mode puts Wi-Fi off and brings it back
    assert_eq!(ctl(&w.dirs).call_one("airplane", &[]).unwrap(), "off");
    assert_eq!(ctl(&w.dirs).call_one("airplane", &["on"]).unwrap(), "on");
    wait_status(&w.dirs, "wifi", "no");
    assert_eq!(status(&w.dirs, "airplane"), "yes");
    assert_eq!(ctl(&w.dirs).call_one("airplane", &["off"]).unwrap(), "off");
    wait_status(&w.dirs, "wifi", "yes");
    assert_eq!(status(&w.dirs, "airplane"), "no");

    // ...but if Wi-Fi was off before, airplane mode off leaves it off
    ctl(&w.dirs).call("wifi", &["off"]).unwrap();
    ctl(&w.dirs).call("airplane", &["on"]).unwrap();
    ctl(&w.dirs).call("airplane", &["off"]).unwrap();
    assert!(!nm(&w).wifi_enabled(), "Wi-Fi was off before airplane mode and stays off");
    ctl(&w.dirs).call("wifi", &["on"]).unwrap();

    // switching Wi-Fi on by hand while airplane mode is on ends airplane mode
    ctl(&w.dirs).call("airplane", &["on"]).unwrap();
    ctl(&w.dirs).call("wifi", &["on"]).unwrap();
    wait_status(&w.dirs, "airplane", "no");

    // forgetting
    assert!(refused(ctl(&w.dirs).call("wifi", &["forget", "Nope"])).contains("no saved network"));
    assert_eq!(ctl(&w.dirs).call_one("wifi", &["forget", "Cafe"]).unwrap(), "forgot Cafe");
    assert!(nm(&w).saved_names().is_empty());
}

#[test]
fn the_cable_the_generic_verbs_and_unknown_commands() {
    let w = world!(true, "");
    wait_status(&w.dirs, "wifi", "yes");
    assert_eq!(status(&w.dirs, "ethernet"), "down");
    nm(&w).plug_cable(true);
    wait_status(&w.dirs, "ethernet", "up");
    wait_status(&w.dirs, "state", "connected");

    let devs = ctl(&w.dirs).call("devices", &[]).unwrap();
    let eth = devs.iter().find(|r| r[0] == "eth0").unwrap();
    assert_eq!((eth[1].as_str(), eth[2].as_str(), eth[4].as_str()), ("ethernet", "connected", "Wired connection 1"), "{devs:?}");
    let info = ctl(&w.dirs).call("info", &["eth0"]).unwrap();
    assert!(info.iter().any(|r| r[0] == "speed" && r[1] == "1000 Mb/s"), "{info:?}");
    assert!(refused(ctl(&w.dirs).call("info", &["eth9"])).contains("no network device called `eth9`"));

    let saved = ctl(&w.dirs).call("saved", &[]).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!((saved[0][0].as_str(), saved[0][2].as_str()), ("Wired connection 1", "ethernet"));

    // down, then up by name
    assert_eq!(ctl(&w.dirs).call_one("down", &["eth0"]).unwrap(), "disconnected");
    wait_status(&w.dirs, "ethernet", "down");
    assert_eq!(ctl(&w.dirs).call_one("up", &["Wired connection 1"]).unwrap(), "connecting");
    wait_status(&w.dirs, "ethernet", "up");
    assert!(refused(ctl(&w.dirs).call("up", &["Nope"])).contains("no saved connection called `Nope`"));
    assert_eq!(ctl(&w.dirs).call_one("forget", &["Wired connection 1"]).unwrap(), "forgot Wired connection 1");
    // deleting the profile took the connection down, so there is nothing left to take down
    wait_status(&w.dirs, "ethernet", "down");
    assert!(refused(ctl(&w.dirs).call("down", &[])).contains("nothing is connected"));
    assert!(refused(ctl(&w.dirs).call("frobnicate", &[])).contains("unknown command"));
    assert!(refused(ctl(&w.dirs).call("airplane", &["maybe"])).contains("not on or off"));
}

#[test]
fn it_waits_for_networkmanager_and_says_so_until_it_comes() {
    let w = world!(false, "");
    assert_eq!(status(&w.dirs, "available"), "no");
    assert_eq!(status(&w.dirs, "wifi"), "no");
    assert!(refused(ctl(&w.dirs).call("wifi", &["scan"])).contains("NetworkManager is not running"));
    assert!(refused(ctl(&w.dirs).call("wifi", &["connect", "Home", GOOD])).contains("NetworkManager is not running"));
    assert!(refused(ctl(&w.dirs).call("saved", &[])).contains("NetworkManager is not running"));
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    assert_eq!(watch.next_event(Some(T)).unwrap().unwrap(), ["available", "no"]);

    let fake = populated(&w.bus.address);
    wait_status(&w.dirs, "available", "yes");
    wait_status(&w.dirs, "wifi", "yes");
    let mut heard = false;
    while let Some(e) = watch.next_event(Some(Duration::from_secs(4))).unwrap() {
        if e == ["available", "yes"] {
            heard = true;
            break;
        }
    }
    assert!(heard);
    drop(fake);
}

#[test]
fn the_signal_bars_follow_the_connected_network() {
    let w = world!(true, "");
    wait_status(&w.dirs, "wifi", "yes");
    let id = nm(&w).add_ap("Strong", 90, None);
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    ctl(&w.dirs).call_one("wifi", &["connect", "Strong"]).unwrap();
    assert_eq!(status(&w.dirs, "bars"), "4");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    for _ in 0..7 {
        watch.next_event(Some(T)).unwrap().unwrap();
    }
    nm(&w).set_strength(id, 30);
    let mut heard = false;
    while let Some(e) = watch.next_event(Some(Duration::from_secs(4))).unwrap() {
        if e == ["signal", "2"] {
            heard = true;
            break;
        }
    }
    assert!(heard, "no `signal 2` event");
    assert_eq!(status(&w.dirs, "signal"), "30");
}
