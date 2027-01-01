//! The real `malva-settingsd` binary: start, answer, tell a watcher about a hand edit, stop on SIGTERM.

use std::time::Duration;

use malva_core::settings::{settings_file, Settings};
use malva_testkit::{eventually, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-settingsd");
const T: Duration = Duration::from_secs(5);

#[test]
fn starts_answers_notices_a_hand_edit_and_stops_on_sigterm() {
    let mut rig = Rig::spawn(BIN, &[], &[]);
    let status = rig.wait_ready(T);
    assert!(status.starts_with("0 choices"), "{status}");

    let s = Settings::connect(&rig.dirs);
    assert_eq!(s.get("appearance.theme").unwrap(), "system");
    assert_eq!(s.set("a11y.reduce-motion", "yes").unwrap(), "true");
    assert!(s.get_bool("a11y.reduce-motion").unwrap());
    assert!(s.set("a11y.text-scale", "7").is_err());
    let listed = s.list("a11y.").unwrap();
    assert!(listed.contains(&("a11y.reduce-motion".to_string(), "true".to_string())));

    // a watcher gets the snapshot first, then a change made by another client
    let mut w = s.watch("locale.").unwrap();
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(w.next_event(Some(T)).unwrap().unwrap());
    }
    assert!(seen.contains(&vec!["locale.clock-24h".to_string(), "true".to_string()]));
    Settings::connect(&rig.dirs).set("locale.first-weekday", "sun").unwrap();
    assert_eq!(w.next_event(Some(T)).unwrap().unwrap(), vec!["locale.first-weekday".to_string(), "sun".to_string()]);

    // somebody edits the file by hand: the watcher hears about it within a couple of seconds
    let file = settings_file(&rig.dirs);
    let text = std::fs::read_to_string(&file).unwrap();
    std::thread::sleep(Duration::from_millis(30));
    std::fs::write(&file, text + "locale.temperature-unit = f\n").unwrap();
    assert_eq!(w.next_event(Some(Duration::from_secs(6))).unwrap().unwrap(), vec!["locale.temperature-unit".to_string(), "f".to_string()]);

    // the choices were really saved, privately
    use std::os::unix::fs::PermissionsExt;
    assert!(std::fs::read_to_string(&file).unwrap().contains("a11y.reduce-motion = true"));
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

    // SIGHUP re-reads the file
    std::fs::write(&file, "session.lock-on-suspend = no\n").unwrap();
    rig.hup();
    assert!(eventually(T, || (!s.get_bool("session.lock-on-suspend").unwrap()).then_some(())).is_some());
    assert!(!s.get_bool("a11y.reduce-motion").unwrap());

    drop(w);
    let sock = rig.dirs.socket("settingsd");
    assert!(sock.exists());
    let st = rig.terminate(T);
    assert!(st.success(), "{st}; log:\n{}", rig.log());
    assert!(!sock.exists(), "the socket file is removed on a clean stop");
}

#[test]
fn a_second_copy_refuses_to_start() {
    let mut first = Rig::spawn(BIN, &[], &[]);
    first.wait_ready(T);
    // same folders, second process
    let mut cmd = std::process::Command::new(BIN);
    malva_testkit::apply_env(&mut cmd, &first.dirs);
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("already listening"), "{err}");
    // and the first one is unharmed
    Settings::connect(&first.dirs).get("appearance.theme").unwrap();
}

#[test]
fn help_and_version_and_bad_options() {
    let out = std::process::Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("malva-settingsd {}\n", malva_core::VERSION));
    let out = std::process::Command::new(BIN).arg("--help").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("--config FILE"));
    let out = std::process::Command::new(BIN).arg("--bogus").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}
