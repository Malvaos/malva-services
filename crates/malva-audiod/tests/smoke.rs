//! The real `malva-audiod` against a fake `pactl` (a script, `tests/fake-pactl.py`, that keeps a sound server in a file).
//! The tests need `python3`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use malva_core::ctl::{Client, CtlError, Watch};
use malva_core::paths::Dirs;
use malva_testkit::{eventually, tree, Rig};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_malva-audiod");
const FAKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-pactl.py");
const T: Duration = Duration::from_secs(8);

struct World {
    rig: Rig,
    dirs: Dirs,
    state: PathBuf,
    _tmp: tempfile::TempDir,
}

fn initial_state() -> Value {
    json!({
        "server": "PulseAudio (on PipeWire 1.0.0)",
        "default_sink": "speakers", "default_source": "mic",
        "sinks": [
            {"index": 50, "name": "speakers", "description": "Built-in Audio", "volume": 60, "mute": false, "form_factor": "internal", "bus": "pci",
             "active_port": "spk", "ports": [
                {"name": "spk", "description": "Speakers", "type": "Speaker", "availability": "availability unknown"},
                {"name": "hp", "description": "Headphones", "type": "Headphones", "availability": "not available"}]},
            {"index": 51, "name": "hdmi", "description": "HDMI / DisplayPort", "volume": 100, "mute": false, "form_factor": "", "bus": "pci", "active_port": "", "ports": []}
        ],
        "sources": [{"index": 61, "name": "mic", "description": "Built-in Microphone", "volume": 90, "mute": false, "form_factor": "internal", "bus": "pci", "active_port": "m",
                     "ports": [{"name": "m", "description": "Microphone", "type": "Mic", "availability": "available"}]}],
        "inputs": [{"index": 57, "app": "Firefox", "binary": "firefox", "icon": "firefox", "sink": 50, "volume": 100, "mute": false}]
    })
}

fn python_ok() -> bool {
    std::process::Command::new("python3").arg("--version").output().is_ok()
}

fn start(settings: &str, conf: &str) -> Option<World> {
    if !python_ok() {
        return None;
    }
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state.json");
    std::fs::write(&state, initial_state().to_string()).unwrap();
    let (root, dirs) = tree();
    std::fs::create_dir_all(dirs.config_file("audiod.conf").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("settings.conf"), settings).unwrap();
    std::fs::write(dirs.config_file("audiod.conf"), format!("pactl = {FAKE}\npoll-seconds = 1\nrefresh-gap-ms = 20\n{conf}")).unwrap();
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[("FAKE_PACTL_STATE", state.to_str().unwrap())]);
    rig.wait_ready(T);
    Some(World { rig, dirs, state, _tmp: tmp })
}

macro_rules! world {
    ($settings:expr, $conf:expr) => {
        match start($settings, $conf) {
            Some(w) => w,
            None => {
                eprintln!("SKIPPED: python3 is not installed");
                return;
            }
        }
    };
}

/// Changes the fake sound server from outside (a hardware key, a plugged cable, an app starting) and says so the way a real one does.
fn outside(w: &World, kind: &str, idx: u32, f: impl FnOnce(&mut Value)) {
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&w.state).unwrap()).unwrap();
    f(&mut v);
    let tmp = w.state.with_extension("tmp2");
    std::fs::write(&tmp, v.to_string()).unwrap();
    std::fs::rename(&tmp, &w.state).unwrap();
    use std::io::Write;
    let mut ev = std::fs::OpenOptions::new().create(true).append(true).open(format!("{}.events", w.state.display())).unwrap();
    writeln!(ev, "Event 'change' on {kind} #{idx}").unwrap();
}

fn calls(state: &Path) -> Vec<Vec<String>> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    v["calls"].as_array().map(|a| a.iter().map(|c| c.as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()).collect()).unwrap_or_default()
}

fn ctl(d: &Dirs) -> Client {
    Client::at(d, "audiod").with_timeout(Duration::from_secs(15))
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

#[test]
fn status_devices_apps_and_ports_come_from_the_sound_server() {
    let mut w = world!("", "");
    wait_status(&w.dirs, "available", "yes");
    assert_eq!(status(&w.dirs, "server"), "PulseAudio (on PipeWire 1.0.0)");
    assert_eq!(status(&w.dirs, "sink"), "speakers");
    assert_eq!(status(&w.dirs, "volume"), "60");
    assert_eq!(status(&w.dirs, "muted"), "no");
    assert_eq!(status(&w.dirs, "port"), "Speakers");
    assert_eq!(status(&w.dirs, "kind"), "speaker");
    assert_eq!(status(&w.dirs, "glyph"), "speaker");
    assert_eq!(status(&w.dirs, "mic-volume"), "90");
    assert_eq!(status(&w.dirs, "max-volume"), "100");
    assert_eq!(status(&w.dirs, "streams"), "1");

    let sinks = ctl(&w.dirs).call("sinks", &[]).unwrap();
    assert_eq!(sinks.len(), 2);
    assert_eq!(sinks[0][..2], ["speakers", "Built-in Audio"]);
    assert_eq!(sinks[0][6], "yes");
    assert_eq!(sinks[1][2..4], ["hdmi", "tv"]);
    let sources = ctl(&w.dirs).call("sources", &[]).unwrap();
    assert_eq!(sources.len(), 1, "the monitor of the speakers is not a microphone: {sources:?}");
    assert_eq!(sources[0][3], "mic");
    let streams = ctl(&w.dirs).call("streams", &[]).unwrap();
    assert_eq!(streams[0][..3], ["57", "Firefox", "firefox"]);
    assert_eq!(streams[0][5], "speakers");
    let ports = ctl(&w.dirs).call("ports", &[]).unwrap();
    assert_eq!(ports[0], ["spk", "Speakers", "yes", "unknown"]);
    assert_eq!(ports[1], ["hp", "Headphones", "no", "no"]);

    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    let mut first = Vec::new();
    for _ in 0..6 {
        first.push(watch.next_event(Some(T)).unwrap().unwrap());
    }
    let names: Vec<_> = first.iter().map(|e| e[0].as_str()).collect();
    assert_eq!(names, ["available", "default-sink", "volume", "port", "default-source", "mic"]);
    assert_eq!(first[2], ["volume", "60", "no"]);
    assert_eq!(first[3], ["port", "spk", "Speakers"]);
    assert_eq!(first[5], ["mic", "90", "no"]);
    let st = w.rig.terminate(Duration::from_secs(5));
    assert!(st.success(), "{st}");
}

#[test]
fn volume_is_set_stepped_clamped_and_raising_it_unmutes() {
    let w = world!("", "");
    wait_status(&w.dirs, "available", "yes");
    assert_eq!(ctl(&w.dirs).call_one("volume", &[]).unwrap(), "60");
    assert_eq!(ctl(&w.dirs).call_one("volume", &["40"]).unwrap(), "40");
    assert_eq!(status(&w.dirs, "volume"), "40", "the state is true when the verb returns");
    assert_eq!(ctl(&w.dirs).call_one("volume", &["+5"]).unwrap(), "45");
    assert_eq!(ctl(&w.dirs).call_one("volume", &["-50"]).unwrap(), "0");
    assert_eq!(ctl(&w.dirs).call_one("volume", &["98"]).unwrap(), "98");
    assert_eq!(ctl(&w.dirs).call_one("volume", &["+10"]).unwrap(), "100", "a step stops at the top");
    assert!(refused(ctl(&w.dirs).call("volume", &["101"])).contains("up to 100"));
    assert!(refused(ctl(&w.dirs).call("volume", &["loud"])).contains("not a volume"));
    let last = calls(&w.state).last().cloned().unwrap();
    assert_eq!(last, ["set-sink-volume", "speakers", "100%"]);

    assert_eq!(ctl(&w.dirs).call_one("mute", &["on"]).unwrap(), "on");
    assert_eq!(status(&w.dirs, "muted"), "yes");
    // a quieter volume leaves it muted, a louder one unmutes
    ctl(&w.dirs).call("volume", &["-10"]).unwrap();
    assert_eq!(status(&w.dirs, "muted"), "yes");
    ctl(&w.dirs).call("volume", &["+10"]).unwrap();
    assert_eq!(status(&w.dirs, "muted"), "no");
    assert_eq!(ctl(&w.dirs).call_one("mute", &[]).unwrap(), "on", "no argument toggles");
    assert_eq!(ctl(&w.dirs).call_one("mute", &["toggle"]).unwrap(), "off");
    assert!(refused(ctl(&w.dirs).call("mute", &["maybe"])).contains("not on, off or toggle"));
}

#[test]
fn over_amplification_is_a_setting() {
    let w = world!("sound.overamplification = true\n", "");
    wait_status(&w.dirs, "available", "yes");
    assert_eq!(status(&w.dirs, "max-volume"), "150");
    assert_eq!(ctl(&w.dirs).call_one("volume", &["130"]).unwrap(), "130");
    assert_eq!(ctl(&w.dirs).call_one("volume", &["+40"]).unwrap(), "150");
    assert!(refused(ctl(&w.dirs).call("volume", &["151"])).contains("up to 150"));
    // a microphone never goes past 100
    assert!(refused(ctl(&w.dirs).call("mic-volume", &["120"])).contains("up to 100"));
}

#[test]
fn the_microphone_has_its_own_volume_and_mute() {
    let w = world!("", "");
    wait_status(&w.dirs, "available", "yes");
    assert_eq!(ctl(&w.dirs).call_one("mic-volume", &["35"]).unwrap(), "35");
    assert_eq!(status(&w.dirs, "mic-volume"), "35");
    assert_eq!(ctl(&w.dirs).call_one("mic-mute", &["on"]).unwrap(), "on");
    assert_eq!(status(&w.dirs, "mic-muted"), "yes");
    assert_eq!(status(&w.dirs, "muted"), "no", "the speakers are not touched");
    assert!(calls(&w.state).iter().any(|c| c == &["set-source-volume", "mic", "35%"]), "{:?}", calls(&w.state));
}

#[test]
fn changes_made_by_others_are_heard() {
    let w = world!("", "");
    wait_status(&w.dirs, "available", "yes");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    let _ = event_where(&mut watch, T, |e| e[0] == "mic");

    // a hardware key turns it down and mutes
    outside(&w, "sink", 50, |v| {
        v["sinks"][0]["volume"] = json!(25);
        v["sinks"][0]["mute"] = json!(true);
    });
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["volume", "25", "yes"]).is_some(), "no volume event");
    assert_eq!(status(&w.dirs, "volume"), "25");

    // headphones are plugged in
    outside(&w, "sink", 50, |v| v["sinks"][0]["active_port"] = json!("hp"));
    let p = event_where(&mut watch, Duration::from_secs(4), |e| e[0] == "port").expect("no port event");
    assert_eq!(p[1..], ["hp", "Headphones"]);
    assert_eq!(status(&w.dirs, "kind"), "headphones");
    assert_eq!(status(&w.dirs, "glyph"), "headphones");

    // an app starts and stops playing
    outside(&w, "sink-input", 70, |v| v["inputs"].as_array_mut().unwrap().push(json!({"index": 70, "app": "mpv", "binary": "mpv", "sink": 50, "volume": 100, "mute": false})));
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["stream-added", "70", "mpv"]).is_some());
    outside(&w, "sink-input", 70, |v| v["inputs"].as_array_mut().unwrap().retain(|x| x["index"] != 70));
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["stream-removed", "70"]).is_some());

    // a device appears (a USB headset)
    outside(&w, "sink", 52, |v| {
        v["sinks"].as_array_mut().unwrap().push(json!({"index": 52, "name": "usb", "description": "USB Headset", "volume": 70, "mute": false, "form_factor": "headset", "bus": "usb", "active_port": "", "ports": []}))
    });
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["sink-added", "usb", "USB Headset"]).is_some());
}

#[test]
fn default_device_port_and_per_app_volume() {
    let w = world!("", "");
    wait_status(&w.dirs, "available", "yes");
    assert_eq!(ctl(&w.dirs).call_one("default", &["sink", "HDMI / DisplayPort"]).unwrap(), "HDMI / DisplayPort");
    wait_status(&w.dirs, "sink", "hdmi");
    assert_eq!(status(&w.dirs, "volume"), "100");
    assert_eq!(ctl(&w.dirs).call_one("default", &["sink", "50"]).unwrap(), "Built-in Audio", "by index");
    assert!(refused(ctl(&w.dirs).call("default", &["sink", "nope"])).contains("no sound output called `nope`"));
    assert!(refused(ctl(&w.dirs).call("default", &["speaker", "x"])).contains("not sink or source"));
    assert_eq!(ctl(&w.dirs).call_one("default", &["source", "mic"]).unwrap(), "Built-in Microphone");

    assert_eq!(ctl(&w.dirs).call_one("port", &["speakers", "Headphones"]).unwrap(), "Headphones");
    wait_status(&w.dirs, "port", "Headphones");
    assert!(refused(ctl(&w.dirs).call("port", &["speakers", "nope"])).contains("has no port called `nope`"));

    assert_eq!(ctl(&w.dirs).call_one("stream-volume", &["57", "30"]).unwrap(), "30");
    assert_eq!(ctl(&w.dirs).call("streams", &[]).unwrap()[0][6], "30");
    assert_eq!(ctl(&w.dirs).call_one("stream-mute", &["57", "on"]).unwrap(), "on");
    assert_eq!(ctl(&w.dirs).call("streams", &[]).unwrap()[0][7], "yes");
    assert_eq!(ctl(&w.dirs).call_one("stream-move", &["57", "hdmi"]).unwrap(), "HDMI / DisplayPort");
    assert_eq!(ctl(&w.dirs).call("streams", &[]).unwrap()[0][5], "hdmi");
    assert!(refused(ctl(&w.dirs).call("stream-volume", &["99", "30"])).contains("no app is playing sound number 99"));
    assert!(refused(ctl(&w.dirs).call("stream-volume", &["x", "30"])).contains("must be a number"));
    assert!(refused(ctl(&w.dirs).call("stream-move", &["57", "nowhere"])).contains("no sound output called"));
}

#[test]
fn the_sound_server_going_away_and_coming_back() {
    let w = world!("", "");
    wait_status(&w.dirs, "available", "yes");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    let _ = event_where(&mut watch, T, |e| e[0] == "mic");

    outside(&w, "server", 0, |v| v["down"] = json!(true));
    assert!(event_where(&mut watch, Duration::from_secs(5), |e| e == ["available", "no"]).is_some());
    assert_eq!(status(&w.dirs, "available"), "no");
    assert!(status(&w.dirs, "error").contains("Connection"), "{}", status(&w.dirs, "error"));
    assert!(refused(ctl(&w.dirs).call("volume", &["10"])).contains("Connection"));
    // the devices did not "leave" one by one: only one event for the outage
    let mut extra = Vec::new();
    while let Some(e) = event_where(&mut watch, Duration::from_millis(500), |_| true) {
        extra.push(e);
    }
    assert!(extra.iter().all(|e| !e[0].ends_with("-removed")), "{extra:?}");

    outside(&w, "server", 0, |v| v["down"] = json!(false));
    assert!(event_where(&mut watch, Duration::from_secs(6), |e| e == ["available", "yes"]).is_some(), "no `available yes`");
    wait_status(&w.dirs, "volume", "60");
    // and the listener works again after the restart
    outside(&w, "sink", 50, |v| v["sinks"][0]["volume"] = json!(33));
    assert!(event_where(&mut watch, Duration::from_secs(6), |e| e == ["volume", "33", "no"]).is_some());
}

#[test]
fn a_pactl_that_is_missing_or_too_old_says_so() {
    let w = world!("", "pactl = /nonexistent/pactl\n");
    wait_status(&w.dirs, "available", "no");
    assert!(status(&w.dirs, "error").contains("is not installed"), "{}", status(&w.dirs, "error"));
    assert!(refused(ctl(&w.dirs).call("mute", &["on"])).contains("is not installed"));

    let w = world!("", "");
    wait_status(&w.dirs, "available", "yes");
    outside(&w, "server", 0, |v| v["too_old"] = json!(true));
    wait_status(&w.dirs, "available", "no");
    assert!(status(&w.dirs, "error").contains("too old"), "{}", status(&w.dirs, "error"));
}

#[test]
fn the_pactl_subscribe_listener_is_what_notices_changes_not_the_poll() {
    // polling is as good as off, so only `pactl subscribe` can tell the daemon that something changed
    let w = world!("", "poll-seconds = 600\n");
    wait_status(&w.dirs, "available", "yes");
    let mut watch = ctl(&w.dirs).watch("watch", &[]).unwrap();
    let _ = event_where(&mut watch, T, |e| e[0] == "mic");
    outside(&w, "sink", 50, |v| v["sinks"][0]["volume"] = json!(12));
    assert!(event_where(&mut watch, Duration::from_secs(4), |e| e == ["volume", "12", "no"]).is_some(), "the listener did not wake the daemon");
}
