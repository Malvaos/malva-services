//! The real `malva-btd` on a real (private) D-Bus, against the fake BlueZ, with the panel played by a datagram socket.

use std::os::unix::net::UnixDatagram;
use std::time::{Duration, Instant};

use malva_core::ctl::{Client, CtlError, Watch};
use malva_core::notify::Notification;
use malva_core::paths::Dirs;
use malva_fakes::bluez::{dev_path, DevData, FakeBluez, Pairing};
use malva_testkit::{eventually, tree, Bus, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-btd");
const T: Duration = Duration::from_secs(8);
const BUDS: &str = "AA:BB:CC:00:00:01";
const MOUSE: &str = "AA:BB:CC:00:00:02";
const NOISE: &str = "AA:BB:CC:00:00:03";
const PHONE: &str = "AA:BB:CC:00:00:04";

struct World {
    rig: Rig,
    dirs: Dirs,
    bt: Option<FakeBluez>,
    bus: Bus,
    panel: UnixDatagram,
}

fn populated(address: &str) -> FakeBluez {
    let bt = FakeBluez::start(address);
    let mut buds = DevData::new(BUDS, "Buds", "audio-headset");
    buds.paired = true;
    buds.trusted = true;
    buds.connected = true;
    buds.battery = Some(70);
    buds.rssi = -50;
    bt.add_device(buds);
    let mut mouse = DevData::new(MOUSE, "Mouse", "input-mouse");
    mouse.paired = true;
    mouse.rssi = -70;
    bt.add_device(mouse);
    // a device that never told its name: BlueZ shows its address
    bt.add_device(DevData::new(NOISE, &NOISE.replace(':', "-"), ""));
    bt
}

fn start(with_bt: bool, conf: &str) -> Option<World> {
    let bus = Bus::start()?;
    let bt = with_bt.then(|| populated(&bus.address));
    let (root, dirs) = tree();
    std::fs::create_dir_all(dirs.config_file("btd.conf").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("btd.conf"), format!("bus-address = {}\npoll-seconds = 1\nrefresh-gap-ms = 50\n{conf}", bus.address)).unwrap();
    let panel_path = dirs.panel_socket();
    std::fs::create_dir_all(panel_path.parent().unwrap()).unwrap();
    let panel = UnixDatagram::bind(&panel_path).unwrap();
    panel.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    Some(World { rig, dirs, bt, bus, panel })
}

macro_rules! world {
    ($bt:expr, $conf:expr) => {
        match start($bt, $conf) {
            Some(w) => w,
            None => {
                eprintln!("SKIPPED: dbus-daemon is not installed");
                return;
            }
        }
    };
}

fn ctl(d: &Dirs) -> Client {
    Client::at(d, "btd").with_timeout(Duration::from_secs(25))
}

fn status(d: &Dirs, key: &str) -> String {
    ctl(d).call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
}

fn wait_status(d: &Dirs, key: &str, want: &str) {
    assert!(eventually(T, || (status(d, key) == want).then_some(())).is_some(), "status {key} stayed {:?}, wanted {want}", status(d, key));
}

fn refused(r: Result<Vec<Vec<String>>, CtlError>) -> String {
    match r {
        Err(e) => e.to_string(),
        Ok(rows) => panic!("expected a refusal, got {rows:?}"),
    }
}

fn bt(w: &World) -> &FakeBluez {
    w.bt.as_ref().unwrap()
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

fn drain_snapshot(watch: &mut Watch) {
    // available, powered, discovering, discoverable, devices, and one `connected` per connected device
    let _ = event_where(watch, T, |e| e[0] == "connected");
}

/// Runs `pair ADDR` on a thread; the result comes back through the handle.
fn pair_in_thread(dirs: &Dirs, addr: &'static str) -> std::thread::JoinHandle<Result<String, String>> {
    let dirs = dirs.clone();
    std::thread::spawn(move || ctl(&dirs).call_one("pair", &[addr]).map_err(|e| e.to_string()))
}

#[test]
fn status_devices_and_the_watch_stream_follow_bluez() {
    let mut w = world!(true, "");
    wait_status(&w.dirs, "available", "yes");
    assert_eq!(status(&w.dirs, "powered"), "yes");
    assert_eq!(status(&w.dirs, "name"), "malva-laptop");
    assert_eq!(status(&w.dirs, "paired"), "2");
    assert_eq!(status(&w.dirs, "connected"), "1");
    wait_status(&w.dirs, "agent", "yes");
    assert_eq!(bt(&w).agent().map(|a| a.1), Some(true), "registered and asked to be the default agent");

    let list = ctl(&w.dirs).call("devices", &[]).unwrap();
    let names: Vec<_> = list.iter().map(|r| r[1].as_str()).collect();
    assert_eq!(names, ["Buds", "Mouse"], "connected first; the unnamed device is hidden by default: {list:?}");
    assert_eq!(list[0][2..], ["headphones", "headphones", "yes", "yes", "yes", "-50", "70"]);
    assert_eq!(list[1][2..], ["mouse", "mouse", "yes", "no", "no", "-70", "-"]);
    let all = ctl(&w.dirs).call("devices", &["all"]).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(ctl(&w.dirs).call("devices", &["connected"]).unwrap().len(), 1);
    assert_eq!(ctl(&w.dirs).call("devices", &["paired"]).unwrap().len(), 2);
    assert!(refused(ctl(&w.dirs).call("devices", &["x"])).contains("not all, paired or connected"));
    let info = ctl(&w.dirs).call("info", &[BUDS]).unwrap();
    assert!(info.iter().any(|r| r[0] == "glyph" && r[1] == "headphones") && info.iter().any(|r| r[0] == "battery" && r[1] == "70"));

    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    let mut first = Vec::new();
    for _ in 0..6 {
        first.push(watch.next_event(Some(T)).unwrap().unwrap());
    }
    let names: Vec<_> = first.iter().map(|e| e[0].as_str()).collect();
    assert_eq!(names, ["available", "powered", "discovering", "discoverable", "devices", "connected"]);
    assert_eq!(first[4], ["devices", "2", "1"]);
    assert_eq!(first[5], ["connected", BUDS, "Buds"]);

    // changes made by others are heard
    bt(&w).set_battery(BUDS, 55);
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["battery", BUDS, "55"]).is_some(), "no battery event");
    bt(&w).set_connected(BUDS, false);
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["disconnected", BUDS, "Buds"]).is_some());
    let st = w.rig.terminate(Duration::from_secs(5));
    assert!(st.success(), "{st}");
    assert!(bt(&w).log.contains("UnregisterAgent"), "it gives the agent back on the way out: {:?}", bt(&w).log.all());
}

#[test]
fn power_name_and_visibility_are_set_through_bluez() {
    let w = world!(true, "");
    wait_status(&w.dirs, "powered", "yes");
    assert_eq!(ctl(&w.dirs).call_one("rename", &["Work laptop"]).unwrap(), "Work laptop");
    assert_eq!(bt(&w).adapter_alias(), "Work laptop");
    assert_eq!(status(&w.dirs, "name"), "Work laptop");
    assert!(refused(ctl(&w.dirs).call("rename", &["  "])).contains("1 to 248"));

    assert_eq!(ctl(&w.dirs).call_one("discoverable", &["on", "90"]).unwrap(), "on");
    assert_eq!(bt(&w).adapter_discoverable(), (true, 90));
    assert_eq!(status(&w.dirs, "discoverable"), "yes");
    assert_eq!(ctl(&w.dirs).call_one("discoverable", &["off"]).unwrap(), "off");
    assert!(refused(ctl(&w.dirs).call("discoverable", &["on", "soon"])).contains("not a number"));

    assert_eq!(ctl(&w.dirs).call_one("power", &["off"]).unwrap(), "off");
    assert!(!bt(&w).adapter_powered());
    wait_status(&w.dirs, "powered", "no");
    assert_eq!(status(&w.dirs, "connected"), "0", "powering off disconnects everything");
    assert!(refused(ctl(&w.dirs).call("scan", &["on"])).contains("Bluetooth is off"));
    assert!(refused(ctl(&w.dirs).call("pair", &[MOUSE])).contains("Bluetooth is off"));
    assert!(refused(ctl(&w.dirs).call("discoverable", &["on"])).contains("Bluetooth is off"));
    assert_eq!(ctl(&w.dirs).call_one("power", &["on"]).unwrap(), "on");
    wait_status(&w.dirs, "powered", "yes");
    assert!(refused(ctl(&w.dirs).call("power", &["maybe"])).contains("not on or off"));
}

#[test]
fn scanning_finds_devices_and_stops_by_itself() {
    let w = world!(true, "scan-timeout-seconds = 2\n");
    wait_status(&w.dirs, "powered", "yes");
    bt(&w).add_nearby(DevData::new(PHONE, "Pixel", "phone"));
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    assert_eq!(ctl(&w.dirs).call_one("scan", &["on"]).unwrap(), "scanning");
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["discovering", "on"]).is_some());
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["device-added", PHONE, "Pixel"]).is_some(), "the nearby phone shows up");
    let list = ctl(&w.dirs).call("devices", &[]).unwrap();
    assert!(list.iter().any(|r| r[1] == "Pixel" && r[2] == "phone" && r[3] == "smartphone" && r[4] == "no"), "{list:?}");

    // nobody says `scan off`: the time limit stops it
    assert!(event_where(&mut watch, Duration::from_secs(8), |e| e == ["discovering", "off"]).is_some(), "scanning never stopped");
    assert!(!bt(&w).adapter_discovering());

    // scanning twice, and `scan off` when it is off already, are fine
    ctl(&w.dirs).call("scan", &["on"]).unwrap();
    assert_eq!(ctl(&w.dirs).call_one("scan", &["off"]).unwrap(), "stopped");
    assert_eq!(ctl(&w.dirs).call_one("scan", &["off"]).unwrap(), "stopped");
}

#[test]
fn a_just_works_device_pairs_is_trusted_and_connects() {
    let w = world!(true, "");
    bt(&w).add_device(DevData::new(PHONE, "Pixel", "phone"));
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    assert_eq!(ctl(&w.dirs).call_one("pair", &[PHONE]).unwrap(), "paired with Pixel");
    let d = bt(&w).device(PHONE).unwrap();
    assert!(d.paired && d.trusted && d.connected, "{d:?}");
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["paired", PHONE, "Pixel"]).is_some());
    let list = ctl(&w.dirs).call("devices", &["paired"]).unwrap();
    assert!(list.iter().any(|r| r[1] == "Pixel" && r[6] == "yes"));
    assert!(refused(ctl(&w.dirs).call("pair", &[PHONE])).contains("already paired"));
    assert!(refused(ctl(&w.dirs).call("pair", &["00:00:00:00:00:99"])).contains("no device with the address"));
    assert!(refused(ctl(&w.dirs).call("pair", &[])).contains("needs a device address"));
}

#[test]
fn a_code_to_confirm_is_a_prompt_that_a_person_answers() {
    let w = world!(true, "");
    let mut phone = DevData::new(PHONE, "Pixel", "phone");
    phone.pairing = Pairing::Confirm(123456);
    bt(&w).add_device(phone);
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    let pairing = pair_in_thread(&w.dirs, PHONE);
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").expect("no prompt event");
    assert_eq!(p[2..], ["confirm", PHONE, "Pixel", "123456"], "{p:?}");
    let id = p[1].clone();
    let pending = ctl(&w.dirs).call("prompts", &[]).unwrap();
    assert_eq!(pending, vec![vec![id.clone(), "confirm".into(), PHONE.into(), "Pixel".into(), "123456".into()]]);
    // a question that is not a yes or no is refused and stays open
    assert!(refused(ctl(&w.dirs).call("answer", &[&id, "maybe"])).contains("yes or no"));
    // we asked for this pairing ourselves, so no notification is sent
    assert!(w.panel.recv(&mut [0u8; 16]).is_err(), "a pairing the person started is not announced");

    assert_eq!(ctl(&w.dirs).call_one("answer", &[&id, "yes"]).unwrap(), "ok");
    assert_eq!(pairing.join().unwrap().unwrap(), "paired with Pixel");
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["prompt-done", &id, "answered"]).is_some());
    assert!(ctl(&w.dirs).call("prompts", &[]).unwrap().is_empty());
    assert!(refused(ctl(&w.dirs).call("answer", &[&id, "yes"])).contains("no question with the number"));
}

#[test]
fn turning_a_code_down_fails_the_pairing_in_words() {
    let w = world!(true, "");
    let mut phone = DevData::new(PHONE, "Pixel", "phone");
    phone.pairing = Pairing::Confirm(654321);
    bt(&w).add_device(phone);
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    let pairing = pair_in_thread(&w.dirs, PHONE);
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    ctl(&w.dirs).call("reject", &[&p[1]]).unwrap();
    let why = pairing.join().unwrap().unwrap_err();
    assert!(why.contains("turned pairing down"), "{why}");
    assert!(!bt(&w).device(PHONE).unwrap().paired);
    let f = event_where(&mut watch, Duration::from_secs(4), |e| e[0] == "pair-failed").unwrap();
    assert_eq!(f[1], PHONE);
    assert!(f[2].contains("turned pairing down"));
    // and a second try is possible
    let again = pair_in_thread(&w.dirs, PHONE);
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    ctl(&w.dirs).call("answer", &[&p[1], "yes"]).unwrap();
    assert!(again.join().unwrap().is_ok());
}

#[test]
fn a_pin_and_a_passkey_are_typed_and_checked() {
    let w = world!(true, "");
    let mut kb = DevData::new(PHONE, "Keyboard", "input-keyboard");
    kb.pairing = Pairing::Pin("0000".into());
    bt(&w).add_device(kb);
    let mut pad = DevData::new("AA:BB:CC:00:00:05", "Pad", "input-gaming");
    pad.pairing = Pairing::Passkey(4711);
    bt(&w).add_device(pad);
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    // a wrong PIN fails, the right one pairs
    let t = pair_in_thread(&w.dirs, PHONE);
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    assert_eq!(p[2], "pin");
    assert!(refused(ctl(&w.dirs).call("answer", &[&p[1], ""])).contains("1 to 16"));
    ctl(&w.dirs).call("answer", &[&p[1], "1111"]).unwrap();
    let why = t.join().unwrap().unwrap_err();
    assert!(why.contains("wrong PIN"), "{why}");
    let t = pair_in_thread(&w.dirs, PHONE);
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    ctl(&w.dirs).call("answer", &[&p[1], "0000"]).unwrap();
    assert_eq!(t.join().unwrap().unwrap(), "paired with Keyboard");

    // a passkey is digits
    let t = std::thread::spawn({
        let d = w.dirs.clone();
        move || ctl(&d).call_one("pair", &["AA:BB:CC:00:00:05"]).map_err(|e| e.to_string())
    });
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    assert_eq!(p[2], "passkey");
    assert!(refused(ctl(&w.dirs).call("answer", &[&p[1], "12ab"])).contains("up to 6 digits"));
    ctl(&w.dirs).call("answer", &[&p[1], "004711"]).unwrap();
    assert_eq!(t.join().unwrap().unwrap(), "paired with Pad");
}

#[test]
fn a_pairing_can_be_cancelled_and_an_unanswered_one_times_out() {
    let w = world!(true, "prompt-timeout-seconds = 2\n");
    let mut phone = DevData::new(PHONE, "Pixel", "phone");
    phone.pairing = Pairing::Confirm(111111);
    bt(&w).add_device(phone);
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    // cancelled from outside
    let t = pair_in_thread(&w.dirs, PHONE);
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    ctl(&w.dirs).call("cancel", &[PHONE]).unwrap();
    assert!(event_where(&mut watch, T, |e| e == ["prompt-done", &p[1], "cancelled"]).is_some(), "the prompt is withdrawn");
    let why = t.join().unwrap().unwrap_err();
    assert!(why.contains("cancelled"), "{why}");

    // nobody answers
    let began = Instant::now();
    let t = pair_in_thread(&w.dirs, PHONE);
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    assert!(event_where(&mut watch, Duration::from_secs(8), |e| e == ["prompt-done", &p[1], "timeout"]).is_some());
    assert!(began.elapsed() >= Duration::from_secs(2) && began.elapsed() < Duration::from_secs(8), "{:?}", began.elapsed());
    assert!(t.join().unwrap().is_err());
    assert!(ctl(&w.dirs).call("prompts", &[]).unwrap().is_empty());
}

#[test]
fn a_request_from_the_other_device_is_announced_and_answered() {
    let mut w = world!(true, "");
    bt(&w).add_device(DevData::new(PHONE, "Pixel", "phone"));
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    wait_status(&w.dirs, "agent", "yes");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    // the phone asks to pair: nobody pressed anything here
    let (tx, rx) = std::sync::mpsc::channel();
    let fake = bt(&w).clone();
    let h = std::thread::spawn(move || tx.send(fake.request_authorization(PHONE)).unwrap());
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    assert_eq!(p[2..5], ["authorize", PHONE, "Pixel"]);
    let mut buf = vec![0u8; 70_000];
    let n = w.panel.recv(&mut buf).expect("the panel was not told");
    let note = Notification::from_wire(std::str::from_utf8(&buf[..n]).unwrap()).unwrap();
    assert!(note.body.contains("Pixel") && note.body.contains("wants to pair"), "{note:?}");
    ctl(&w.dirs).call("answer", &[&p[1], "allow"]).unwrap();
    assert!(rx.recv_timeout(T).unwrap().is_ok());
    h.join().unwrap();

    // and turned down
    let (tx, rx) = std::sync::mpsc::channel();
    let fake = bt(&w).clone();
    let h = std::thread::spawn(move || tx.send(fake.request_authorization(PHONE)).unwrap());
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    ctl(&w.dirs).call("reject", &[&p[1]]).unwrap();
    let r = rx.recv_timeout(T).unwrap();
    assert!(r.is_err() && r.unwrap_err().contains("Rejected"));
    h.join().unwrap();
    let _ = w.rig.terminate(Duration::from_secs(5));
}

#[test]
fn a_paired_and_trusted_device_may_use_its_services_any_other_is_asked() {
    let w = world!(true, "");
    bt(&w).add_device(DevData::new(PHONE, "Pixel", "phone"));
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    wait_status(&w.dirs, "agent", "yes");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    // Buds are paired and trusted: allowed at once, no question
    assert!(bt(&w).authorize_service(BUDS, "0000110b-0000-1000-8000-00805f9b34fb").is_ok());
    assert!(ctl(&w.dirs).call("prompts", &[]).unwrap().is_empty());

    // the phone is neither: a person is asked
    let fake = bt(&w).clone();
    let h = std::thread::spawn(move || fake.authorize_service(PHONE, "0000110b-0000-1000-8000-00805f9b34fb"));
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    assert_eq!(p[2..5], ["authorize-service", PHONE, "Pixel"]);
    assert_eq!(p[5], "0000110b-0000-1000-8000-00805f9b34fb");
    ctl(&w.dirs).call("answer", &[&p[1], "no"]).unwrap();
    assert!(h.join().unwrap().is_err());
}

#[test]
fn a_code_that_is_only_shown_is_listed_until_the_pairing_ends() {
    let w = world!(true, "");
    bt(&w).add_device(DevData::new(PHONE, "Pixel", "phone"));
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    wait_status(&w.dirs, "agent", "yes");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    bt(&w).display_passkey(PHONE, 42).unwrap();
    bt(&w).display_passkey(PHONE, 42).unwrap(); // BlueZ repeats it while the other person types
    let p = event_where(&mut watch, T, |e| e[0] == "prompt").unwrap();
    assert_eq!(p[2..6], ["display-passkey", PHONE, "Pixel", "000042"]);
    assert_eq!(ctl(&w.dirs).call("prompts", &[]).unwrap().len(), 1, "shown once");
    assert!(refused(ctl(&w.dirs).call("answer", &[&p[1], "1"])).contains("only shown"));
    bt(&w).cancel_agent().unwrap();
    assert!(event_where(&mut watch, T, |e| e == ["prompt-done", &p[1], "cancelled"]).is_some());
    assert!(ctl(&w.dirs).call("prompts", &[]).unwrap().is_empty());
}

#[test]
fn connect_disconnect_trust_and_remove() {
    let w = world!(true, "");
    wait_status(&w.dirs, "powered", "yes");
    let mut flaky = DevData::new(PHONE, "Flaky", "phone");
    flaky.paired = true;
    flaky.connect_fails = true;
    bt(&w).add_device(flaky);
    bt(&w).add_device(DevData::new("AA:BB:CC:00:00:06", "Stranger", "phone"));
    ctl(&w.dirs).call("refresh", &[]).unwrap();
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    drain_snapshot(&mut watch);

    assert_eq!(ctl(&w.dirs).call_one("connect", &[MOUSE]).unwrap(), "connected to Mouse");
    assert!(bt(&w).device(MOUSE).unwrap().connected);
    assert!(event_where(&mut watch, T, |e| e == ["connected", MOUSE, "Mouse"]).is_some());
    assert_eq!(ctl(&w.dirs).call_one("disconnect", &[MOUSE]).unwrap(), "disconnected from Mouse");
    assert!(event_where(&mut watch, T, |e| e == ["disconnected", MOUSE, "Mouse"]).is_some());
    assert!(refused(ctl(&w.dirs).call("connect", &[PHONE])).contains("could not reach the device"));
    assert!(refused(ctl(&w.dirs).call("connect", &["AA:BB:CC:00:00:06"])).contains("pair the device first"));
    assert!(refused(ctl(&w.dirs).call("connect", &["not-an-address"])).contains("no device with the address"));
    // addresses are not case sensitive
    assert!(ctl(&w.dirs).call_one("connect", &[&MOUSE.to_lowercase()]).is_ok());

    assert_eq!(ctl(&w.dirs).call_one("trust", &[MOUSE, "on"]).unwrap(), "Mouse is trusted");
    assert!(bt(&w).device(MOUSE).unwrap().trusted);
    assert_eq!(ctl(&w.dirs).call_one("trust", &[MOUSE, "off"]).unwrap(), "Mouse is not trusted");
    assert!(!bt(&w).device(MOUSE).unwrap().trusted);
    assert!(refused(ctl(&w.dirs).call("trust", &[MOUSE])).contains("needs on or off"));

    assert_eq!(ctl(&w.dirs).call_one("remove", &[MOUSE]).unwrap(), "removed Mouse");
    assert!(bt(&w).device(MOUSE).is_none());
    assert!(event_where(&mut watch, T, |e| e == ["device-removed", MOUSE]).is_some());
    assert!(ctl(&w.dirs).call("devices", &["all"]).unwrap().iter().all(|r| r[0] != MOUSE));
    assert!(bt(&w).log.contains(&format!("RemoveDevice({})", dev_path(MOUSE))));
    assert!(refused(ctl(&w.dirs).call("remove", &[MOUSE])).contains("no device with the address"));
}

#[test]
fn bluez_letting_the_agent_go_while_it_is_being_registered_does_not_freeze_the_daemon() {
    // BlueZ calls Release on the agent before it has answered RegisterAgent. The daemon has to answer that call while it is still
    // waiting for BlueZ, and try again afterwards.
    let w = world!(false, "");
    let fake = FakeBluez::start_releasing_the_first_agent(&w.bus.address);
    wait_status(&w.dirs, "available", "yes");
    wait_status(&w.dirs, "agent", "yes");
    assert!(eventually(T, || fake.agent().map(|_| ())).is_some(), "the second try gave BlueZ an agent: {:?}", fake.log.all());
    assert_eq!(fake.log.count("RegisterAgent("), 2, "{:?}", fake.log.all());
    assert!(fake.log.contains("Release() sent"), "{:?}", fake.log.all());
    assert_eq!(status(&w.dirs, "available"), "yes", "it still answers");
}

#[test]
fn it_waits_for_bluez_says_so_and_takes_the_agent_job_when_it_comes() {
    let w = world!(false, "");
    assert_eq!(status(&w.dirs, "available"), "no");
    assert_eq!(status(&w.dirs, "agent"), "no");
    for verb in ["scan", "power"] {
        assert!(refused(ctl(&w.dirs).call(verb, &["on"])).contains("BlueZ is not running"), "{verb}");
    }
    assert!(refused(ctl(&w.dirs).call("pair", &[BUDS])).contains("BlueZ is not running"));
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    assert_eq!(watch.next_event(Some(T)).unwrap().unwrap(), ["available", "no"]);

    let fake = populated(&w.bus.address);
    wait_status(&w.dirs, "available", "yes");
    wait_status(&w.dirs, "agent", "yes");
    assert!(eventually(T, || fake.agent().map(|_| ())).is_some(), "BlueZ was given an agent when it came");
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["available", "yes"]).is_some());

    // BlueZ restarts: the agent has to be given again
    fake.stop();
    wait_status(&w.dirs, "available", "no");
    wait_status(&w.dirs, "agent", "no");
    let again = populated(&w.bus.address);
    wait_status(&w.dirs, "agent", "yes");
    assert!(eventually(T, || again.agent().map(|_| ())).is_some());
}
