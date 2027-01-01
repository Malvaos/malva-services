//! The real `malva-searchd` binary: scan, ranked search over `malva-ctl`, a refresh that notices changes, the saved index
//! used at the next start, and the privacy switch.

use std::fs;
use std::path::Path;
use std::time::Duration;

use malva_core::ctl::Client;
use malva_core::paths::Dirs;
use malva_testkit::{eventually, tree, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-searchd");
const T: Duration = Duration::from_secs(10);

fn put(p: &Path, text: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn conf(d: &Dirs, text: &str) {
    let p = d.config_file("searchd.conf");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn settings(d: &Dirs, text: &str) {
    let p = d.config_file("settings.conf");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn status(d: &Dirs, key: &str) -> String {
    Client::at(d, "searchd").call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
}

fn search(d: &Dirs, words: &[&str]) -> Vec<String> {
    Client::at(d, "searchd").call("search", words).unwrap().into_iter().map(|r| r[0].clone()).collect()
}

/// A daemon started by hand (not through `Rig`), killed when the test ends, even by a panic.
struct Guard(std::process::Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_by_hand(d: &Dirs) -> Guard {
    let mut cmd = std::process::Command::new(BIN);
    malva_testkit::apply_env(&mut cmd, d);
    Guard(cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap())
}

fn try_status(d: &Dirs, key: &str) -> Option<String> {
    Client::at(d, "searchd").call("status", &[]).ok()?.iter().find(|r| r[0] == key).map(|r| r[1].clone())
}

/// The daemon is up and has finished a full scan.
fn indexed(d: &Dirs) -> bool {
    try_status(d, "scanning").as_deref() == Some("false") && try_status(d, "last-full-scan").is_some_and(|v| v != "never")
}

#[test]
fn scan_search_refresh_and_stop() {
    let (root, dirs) = tree();
    let home = dirs.home.clone();
    put(&home.join("docs/report.pdf"), "1234");
    put(&home.join("docs/old/annual-report-2020.pdf"), "x");
    put(&home.join(".secret/report-hidden.txt"), "x");
    put(&home.join("photos/beach.jpg"), "x");
    conf(&dirs, "refresh-seconds = 2\n");
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    assert!(eventually(T, || indexed(&dirs).then_some(())).is_some(), "log:\n{}", rig.log());

    let rows = Client::at(&dirs, "searchd").call("search", &["report"]).unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0][0], home.join("docs/report.pdf").to_str().unwrap(), "the exact name first");
    assert_eq!((rows[0][1].as_str(), rows[0][2].as_str()), ("file", "4"));
    assert!(rows[0][3].ends_with('Z') && rows[0][4].parse::<i32>().is_ok());
    assert_eq!(search(&dirs, &["ext:jpg"]).len(), 1);
    assert_eq!(search(&dirs, &["report", "limit:1"]).len(), 1);
    assert_eq!(search(&dirs, &["type:dir", "photos"]), [home.join("photos").to_str().unwrap().to_string()]);
    assert!(!search(&dirs, &["hidden"]).iter().any(|p| p.contains(".secret")), "hidden folders are not indexed");
    assert!(Client::at(&dirs, "searchd").call("search", &[]).is_err());
    assert!(Client::at(&dirs, "searchd").call("search", &["type:bad"]).is_err());
    assert!(Client::at(&dirs, "searchd").call("search", &["x", "limit:abc"]).is_err());
    assert!(status(&dirs, "queries").parse::<u32>().unwrap() >= 4);
    let roots: Vec<_> = Client::at(&dirs, "searchd").call("status", &[]).unwrap().into_iter().filter(|r| r[0] == "root").collect();
    assert_eq!(roots.len(), 1);

    // a new file shows up by itself (the refresh looks at changed folders every 2 s)
    std::thread::sleep(Duration::from_millis(50));
    put(&home.join("docs/brand-new-thing.md"), "x");
    assert!(eventually(T, || (!search(&dirs, &["brand-new"]).is_empty()).then_some(())).is_some(), "log:\n{}", rig.log());
    fs::remove_file(home.join("docs/report.pdf")).unwrap();
    assert!(eventually(T, || (search(&dirs, &["report"]).len() == 1).then_some(())).is_some());

    assert!(!Client::at(&dirs, "searchd").call("rescan", &[]).unwrap()[0][0].is_empty());
    let sock = dirs.socket("searchd");
    let st = rig.terminate(T);
    assert!(st.success(), "{st}; log:\n{}", rig.log());
    assert!(!sock.exists());
    // the index was saved privately for the next start
    let file = dirs.cache.join("malva/searchd.index");
    let saved = fs::read_to_string(&file).unwrap();
    assert!(saved.starts_with("malva-searchd-index/1\n") && saved.contains("brand-new-thing.md"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn the_next_start_uses_the_saved_index_and_catches_up() {
    let (root, dirs) = tree();
    let home = dirs.home.clone();
    put(&home.join("a/one.txt"), "x");
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    assert!(eventually(T, || indexed(&dirs).then_some(())).is_some(), "log:\n{}", rig.log());
    rig.terminate(T);

    // while it was not running
    std::thread::sleep(Duration::from_millis(50));
    put(&home.join("a/two.txt"), "x");
    let _child = start_by_hand(&dirs);
    assert!(eventually(T, || Client::at(&dirs, "searchd").ping().ok()).is_some());
    // it answers from the saved index at once, and the refresh adds what changed
    assert!(eventually(T, || (!search(&dirs, &["two"]).is_empty()).then_some(())).is_some());
    assert_eq!(status(&dirs, "last-full-scan"), "never", "it did not need a full scan");
}

#[test]
fn the_privacy_setting_switches_indexing_off_deletes_the_index_and_on_again() {
    let (root, dirs) = tree();
    let home = dirs.home.clone();
    put(&home.join("private/diary.txt"), "x");
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    assert!(eventually(T, || indexed(&dirs).then_some(())).is_some(), "log:\n{}", rig.log());
    assert_eq!(search(&dirs, &["diary"]).len(), 1);

    settings(&dirs, "privacy.search-index = false\n");
    rig.hup();
    assert!(eventually(T, || (try_status(&dirs, "indexing").as_deref() == Some("off")).then_some(())).is_some(), "log:\n{}", rig.log());
    assert_eq!(status(&dirs, "items"), "0", "forgotten at once");
    let err = Client::at(&dirs, "searchd").call("search", &["diary"]).unwrap_err().to_string();
    assert!(err.contains("privacy"), "{err}");
    assert!(Client::at(&dirs, "searchd").call("rescan", &[]).is_err());
    assert!(!dirs.cache.join("malva/searchd.index").exists());
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(status(&dirs, "items"), "0", "nothing is indexed behind its back");
    let st = rig.terminate(T);
    assert!(st.success());
    assert!(!dirs.cache.join("malva/searchd.index").exists(), "and nothing is saved at exit either");

    settings(&dirs, "privacy.search-index = true\n");
    let _again = start_by_hand(&dirs);
    assert!(eventually(T, || (indexed(&dirs) && !search(&dirs, &["diary"]).is_empty()).then_some(())).is_some());
}

#[test]
fn it_starts_with_indexing_off_when_the_setting_says_so() {
    let (root, dirs) = tree();
    put(&dirs.home.join("x/file.txt"), "x");
    settings(&dirs, "privacy.search-index = false\n");
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        (status(&dirs, "indexing").as_str(), status(&dirs, "items").as_str(), status(&dirs, "last-full-scan").as_str()),
        ("off", "0", "never")
    );
}

#[test]
fn roots_and_excludes_come_from_the_conf() {
    let (root, dirs) = tree();
    let work = dirs.home.join("work");
    put(&work.join("keep/a.txt"), "x");
    put(&work.join("skipme/b.txt"), "x");
    put(&work.join("c.log"), "x");
    put(&dirs.home.join("elsewhere/d.txt"), "x");
    conf(&dirs, &format!("root = {}\nexclude = *.log\nexclude = {}\n", work.display(), work.join("skipme").display()));
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    assert!(eventually(T, || indexed(&dirs).then_some(())).is_some(), "log:\n{}", rig.log());
    assert_eq!(search(&dirs, &["txt"]), [work.join("keep/a.txt").to_str().unwrap()]);
    assert!(search(&dirs, &["log"]).is_empty() && search(&dirs, &["d.txt"]).is_empty());
}
