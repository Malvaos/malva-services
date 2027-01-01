//! The real `malva-clipd` binary with stand-in clipboard tools (small shell scripts that read and write a file): recording,
//! the secret-type check, history verbs over `malva-ctl`, saving, and the privacy switch.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use malva_core::ctl::Client;
use malva_core::paths::Dirs;
use malva_testkit::{eventually, tree, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-clipd");
const T: Duration = Duration::from_secs(8);

/// The stand-in clipboard: `clip.txt` is what is on it, `types.txt` what types it offers.
struct Fake {
    dir: PathBuf,
}

impl Fake {
    fn new(dirs: &Dirs) -> Fake {
        let dir = dirs.home.join("fakeclip");
        fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, body: String| {
            let p = dir.join(name);
            fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        script("paste.sh", format!("cat '{}/clip.txt'", dir.display()));
        script("copy.sh", format!("cat > '{}/clip.tmp' && mv '{}/clip.tmp' '{}/clip.txt'", dir.display(), dir.display(), dir.display()));
        script("types.sh", format!("cat '{}/types.txt' 2>/dev/null || true", dir.display()));
        Fake { dir }
    }

    fn conf(&self, extra: &str) -> String {
        format!(
            "paste-command = {d}/paste.sh\ncopy-command = {d}/copy.sh\ntypes-command = {d}/types.sh\npoll-ms = 100\n{extra}",
            d = self.dir.display()
        )
    }

    fn set(&self, text: &str) {
        let tmp = self.dir.join("clip.new");
        fs::write(&tmp, text).unwrap();
        fs::rename(tmp, self.dir.join("clip.txt")).unwrap();
    }

    fn get(&self) -> String {
        fs::read_to_string(self.dir.join("clip.txt")).unwrap_or_default()
    }

    fn types(&self, t: &str) {
        fs::write(self.dir.join("types.txt"), t).unwrap();
    }
}

fn conf(d: &Dirs, text: &str) {
    let p = d.config_file("clipd.conf");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn settings(d: &Dirs, text: &str) {
    let p = d.config_file("settings.conf");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn client(d: &Dirs) -> Client {
    Client::at(d, "clipd")
}

fn list(d: &Dirs) -> Vec<Vec<String>> {
    client(d).call("list", &[]).unwrap()
}

fn texts(d: &Dirs) -> Vec<String> {
    list(d).into_iter().map(|r| client(d).call_one("get", &[&r[0]]).unwrap()).collect()
}

fn status(d: &Dirs, key: &str) -> String {
    client(d).call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
}

fn wait_for(d: &Dirs, want: &[&str]) -> bool {
    eventually(T, || (texts(d) == want).then_some(())).is_some()
}

fn start(root: tempfile::TempDir, dirs: &Dirs) -> Rig {
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    rig
}

#[test]
fn copies_are_recorded_and_the_verbs_work() {
    let (root, dirs) = tree();
    let fake = Fake::new(&dirs);
    conf(&dirs, &fake.conf(""));
    let mut rig = start(root, &dirs);
    assert_eq!(status(&dirs, "recording"), "on");
    assert_eq!(status(&dirs, "paste-tool"), fake.dir.join("paste.sh").to_str().unwrap());

    let mut w = client(&dirs).watch("watch", &[]).unwrap();
    fake.set("first thing");
    assert!(wait_for(&dirs, &["first thing"]), "log:\n{}", rig.log());
    let ev = w.next_event(Some(T)).unwrap().unwrap();
    assert_eq!((ev[0].as_str(), ev[2].as_str()), ("added", "first thing"));
    fake.set("second\nthing with\ttab");
    assert!(wait_for(&dirs, &["second\nthing with\ttab", "first thing"]));
    let rows = list(&dirs);
    assert_eq!(rows[0][4], "second⏎thing with→tab", "previews are one line");
    assert_eq!(rows[1][3], "11");

    // the same text again moves up instead of duplicating
    fake.set("first thing");
    assert!(wait_for(&dirs, &["first thing", "second\nthing with\ttab"]), "log:\n{}", rig.log());

    // blank copies and a copy that fails (an image, an empty clipboard) leave no trace
    fake.set("   \n");
    std::thread::sleep(Duration::from_millis(400));
    fs::remove_file(fake.dir.join("clip.txt")).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(texts(&dirs).len(), 2);

    let id_second = list(&dirs).iter().find(|r| r[4].starts_with("second")).unwrap()[0].clone();
    let found = client(&dirs).call("search", &["THING", "tab"]).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0][0], id_second);
    assert!(client(&dirs).call("search", &["nothing-like-this"]).unwrap().is_empty());
    assert_eq!(client(&dirs).call("list", &["1"]).unwrap().len(), 1);

    // put an old entry back on the clipboard
    assert_eq!(client(&dirs).call("copy", &[&id_second]).unwrap()[0], ["copied", &id_second]);
    assert_eq!(fake.get(), "second\nthing with\ttab");
    assert!(eventually(T, || (list(&dirs)[0][0] == id_second).then_some(())).is_some(), "it is on top now");
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(texts(&dirs).len(), 2, "the clipboard being set by us is not a new copy");

    // pin, plain clear keeps it, clear all does not
    client(&dirs).call("pin", &[&id_second]).unwrap();
    assert_eq!(client(&dirs).call("list", &[]).unwrap()[0][2], "1");
    assert_eq!(client(&dirs).call("clear", &[]).unwrap()[0], ["cleared", "1"]);
    assert_eq!(texts(&dirs), ["second\nthing with\ttab"]);
    client(&dirs).call("unpin", &[&id_second]).unwrap();
    client(&dirs).call("delete", &[&id_second]).unwrap();
    assert!(texts(&dirs).is_empty());
    for bad in [("get", "999"), ("delete", "999"), ("pin", "x"), ("copy", "999"), ("clear", "some")] {
        assert!(client(&dirs).call(bad.0, &[bad.1]).is_err(), "{bad:?}");
    }
    assert!(client(&dirs).call("get", &[]).is_err());
    assert!(client(&dirs).call("add", &["   "]).is_err());
    assert_eq!(client(&dirs).call("add", &["typed in"]).unwrap()[0][0], "added");

    let st = rig.terminate(T);
    assert!(st.success(), "{st}; log:\n{}", rig.log());
}

#[test]
fn secrets_prefixes_and_oversize_copies_are_never_recorded() {
    let (root, dirs) = tree();
    let fake = Fake::new(&dirs);
    conf(&dirs, &fake.conf("ignore-prefix = sk-live-\nmax-entry-kb = 1\n"));
    let rig = start(root, &dirs);

    fake.types("text/plain\nx-kde-passwordManagerHint\n");
    fake.set("hunter2-from-the-password-manager");
    assert!(eventually(T, || (status(&dirs, "skipped-secret") == "1").then_some(())).is_some(), "log:\n{}", rig.log());
    fake.types("text/plain\n");
    fake.set("sk-live-1234567890");
    fake.set("sk-live-1234567891");
    std::thread::sleep(Duration::from_millis(500));
    fake.set(&"x".repeat(5000));
    std::thread::sleep(Duration::from_millis(500));
    assert!(texts(&dirs).is_empty(), "{:?}", texts(&dirs));

    fake.set("ordinary");
    assert!(wait_for(&dirs, &["ordinary"]));
    assert_eq!(status(&dirs, "secret-check"), "on");
}

#[test]
fn the_history_survives_a_restart_privately() {
    let (root, dirs) = tree();
    let fake = Fake::new(&dirs);
    conf(&dirs, &fake.conf(""));
    let mut rig = start(root, &dirs);
    fake.set("remember me\nacross lines");
    assert!(wait_for(&dirs, &["remember me\nacross lines"]));
    let id = list(&dirs)[0][0].clone();
    client(&dirs).call("pin", &[&id]).unwrap();
    let st = rig.terminate(T);
    assert!(st.success());
    let file = dirs.state.join("malva/clipd.history");
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

    fs::remove_file(fake.dir.join("clip.txt")).unwrap();
    let mut cmd = std::process::Command::new(BIN);
    malva_testkit::apply_env(&mut cmd, &dirs);
    let mut child = Guard(cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap());
    assert!(eventually(T, || (client(&dirs).ping().is_ok() && texts(&dirs) == ["remember me\nacross lines"]).then_some(())).is_some());
    assert_eq!(client(&dirs).call("list", &[]).unwrap()[0][2], "1", "still pinned");
    child.0.kill().unwrap();
    let _ = child.0.wait();
}

struct Guard(std::process::Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn without_persistence_nothing_touches_the_disk() {
    let (root, dirs) = tree();
    let fake = Fake::new(&dirs);
    conf(&dirs, &fake.conf("persist = false\n"));
    let mut rig = start(root, &dirs);
    fake.set("in memory only");
    assert!(wait_for(&dirs, &["in memory only"]));
    std::thread::sleep(Duration::from_millis(3500));
    rig.terminate(T);
    assert!(!dirs.state.join("malva/clipd.history").exists());
}

#[test]
fn the_privacy_setting_stops_recording_deletes_the_history_and_can_be_turned_back_on() {
    let (root, dirs) = tree();
    let fake = Fake::new(&dirs);
    conf(&dirs, &fake.conf(""));
    let mut rig = start(root, &dirs);
    fake.set("private note");
    assert!(wait_for(&dirs, &["private note"]));
    let file = dirs.state.join("malva/clipd.history");
    assert!(eventually(T, || file.exists().then_some(())).is_some(), "saved a few seconds after the change");

    settings(&dirs, "privacy.clipboard-history = false\n");
    rig.hup();
    assert!(eventually(T, || (status(&dirs, "recording") == "off").then_some(())).is_some(), "log:\n{}", rig.log());
    assert_eq!(status(&dirs, "entries"), "0");
    assert!(!file.exists());
    for verb in ["list", "search"] {
        let e = client(&dirs).call(verb, &["x"]).unwrap_err().to_string();
        assert!(e.contains("privacy"), "{e}");
    }
    assert!(client(&dirs).call("add", &["sneaky"]).is_err());
    fake.set("copied while off");
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(status(&dirs, "entries"), "0");

    settings(&dirs, "privacy.clipboard-history = true\n");
    rig.hup();
    assert!(eventually(T, || (status(&dirs, "recording") == "on").then_some(())).is_some());
    fake.set("copied while on again");
    assert!(wait_for(&dirs, &["copied while on again"]), "log:\n{}", rig.log());
    rig.terminate(T);
}

#[test]
fn it_runs_without_any_clipboard_tool_and_says_so() {
    let (root, dirs) = tree();
    conf(&dirs, "paste-command = /nonexistent/tool\ncopy-command =\n");
    let rig = start(root, &dirs);
    assert_eq!(client(&dirs).call("add", &["by hand"]).unwrap()[0][0], "added");
    let id = list(&dirs)[0][0].clone();
    let err = client(&dirs).call("copy", &[&id]).unwrap_err().to_string();
    assert!(err.contains("no clipboard tool"), "{err}");
    assert_eq!(status(&dirs, "copy-tool"), "none");
    let _ = (rig, Path::new(""));
}
