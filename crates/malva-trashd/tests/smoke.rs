//! The real `malva-trashd` binary: trash, list, restore and empty over `malva-ctl`, automatic purge by age and by size, the
//! `watch` stream, and a trash that another program (the Files app) wrote.

use std::fs;
use std::path::Path;
use std::time::Duration;

use malva_core::ctl::Client;
use malva_core::paths::Dirs;
use malva_testkit::{eventually, tree, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-trashd");
const T: Duration = Duration::from_secs(8);

fn trash_dir(d: &Dirs) -> std::path::PathBuf {
    d.data.join("Trash")
}

fn settings(d: &Dirs, text: &str) {
    let p = d.config_file("settings.conf");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn put(p: &Path, text: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn status(d: &Dirs, key: &str) -> String {
    Client::at(d, "trashd").call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
}

fn names(d: &Dirs) -> Vec<String> {
    Client::at(d, "trashd").call("list", &[]).unwrap().into_iter().map(|r| r[0].clone()).collect()
}

#[test]
fn trash_list_restore_delete_empty_and_watch() {
    let (root, dirs) = tree();
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[("TZ", "UTC")]);
    rig.wait_ready(T);
    let c = Client::at(&dirs, "trashd");
    assert_eq!(status(&dirs, "items"), "0");

    let home = dirs.home.clone();
    put(&home.join("docs/a b.txt"), "hello");
    put(&home.join("docs/sub/c.txt"), "12345");
    let mut w = c.watch("watch", &[]).unwrap();
    assert_eq!(w.next_event(Some(T)).unwrap().unwrap(), ["changed", "0", "0"]);

    let rows = c
        .call(
            "trash",
            &[
                home.join("docs/a b.txt").to_str().unwrap(),
                home.join("docs/sub").to_str().unwrap(),
                home.join("nope").to_str().unwrap(),
                "relative",
            ],
        )
        .unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0][..2], ["trashed", "a b.txt"]);
    assert_eq!(rows[1][..2], ["trashed", "sub"]);
    assert_eq!((rows[2][0].as_str(), rows[3][0].as_str()), ("failed", "failed"));
    assert!(rows[3][2].contains("absolute"), "{:?}", rows[3]);
    assert!(!home.join("docs/a b.txt").exists());
    assert_eq!(w.next_event(Some(T)).unwrap().unwrap(), ["changed", "2", "10"]);

    let list = c.call("list", &[]).unwrap();
    assert_eq!(list.len(), 2);
    let sub = list.iter().find(|r| r[0] == "sub").unwrap();
    assert_eq!((sub[1].as_str(), sub[3].as_str(), sub[4].as_str()), (home.join("docs/sub").to_str().unwrap(), "5", "dir"));
    assert_eq!(c.call("list", &["1"]).unwrap().len(), 1);

    // the info file is what the freedesktop spec says (and the Files app reads)
    let info = fs::read_to_string(trash_dir(&dirs).join("info/a b.txt.trashinfo")).unwrap();
    assert!(info.contains("Path=") && info.contains("a%20b.txt") && info.contains("DeletionDate="), "{info}");

    let back = c.call("restore", &["a b.txt"]).unwrap();
    assert_eq!(back[0][1], home.join("docs/a b.txt").to_str().unwrap());
    assert_eq!(fs::read_to_string(home.join("docs/a b.txt")).unwrap(), "hello");
    assert!(c.call("restore", &["a b.txt"]).is_err());
    assert!(c.call("restore", &["../x"]).is_err());
    assert!(c.call("restore", &[]).is_err());

    let d = c.call("delete", &["sub", "ghost"]).unwrap();
    assert_eq!((d[0][0].as_str(), d[0][2].as_str(), d[1][0].as_str()), ("deleted", "5", "failed"));
    assert!(names(&dirs).is_empty());
    put(&home.join("x"), "1");
    put(&home.join("y"), "22");
    c.call("trash", &[home.join("x").to_str().unwrap(), home.join("y").to_str().unwrap()]).unwrap();
    assert_eq!(c.call("empty", &[]).unwrap()[0], ["emptied", "2", "3"]);
    assert_eq!(status(&dirs, "items"), "0");
    // the stream followed along
    let mut last = Vec::new();
    while let Ok(Some(ev)) = w.next_event(Some(Duration::from_millis(800))) {
        last = ev;
    }
    assert_eq!(last, ["changed", "0", "0"]);

    let sock = dirs.socket("trashd");
    drop(w);
    let st = rig.terminate(T);
    assert!(st.success(), "{st}; log:\n{}", rig.log());
    assert!(!sock.exists());
}

#[test]
fn old_items_are_purged_at_start_and_the_files_app_layout_is_understood() {
    let (root, dirs) = tree();
    settings(&dirs, "files.trash-retention-days = 30\n");
    let t = trash_dir(&dirs);
    // written exactly as the Files app (or any freedesktop tool) writes them
    put(&t.join("files/ancient.txt"), "x");
    put(&t.join("info/ancient.txt.trashinfo"), "[Trash Info]\nPath=/home/u/ancient.txt\nDeletionDate=2020-01-02T03:04:05\n");
    put(&t.join("files/recent.txt"), "yy");
    let recent = malva_core::timefmt::format_iso(malva_core::timefmt::unix_now() - 3600);
    put(&t.join("info/recent.txt.trashinfo"), &format!("[Trash Info]\nPath=/home/u/my%20docs/recent.txt\nDeletionDate={recent}\n"));
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[("TZ", "UTC")]);
    rig.wait_ready(T);
    // the daemon says it is ready first and purges right after, so wait for the purge
    let purged = eventually(T, || (names(&dirs) == ["recent.txt"] && status(&dirs, "purged-items") == "1").then_some(()));
    assert!(purged.is_some(), "{:?}; log:\n{}", names(&dirs), rig.log());
    assert!(!t.join("files/ancient.txt").exists());
    let list = Client::at(&dirs, "trashd").call("list", &[]).unwrap();
    assert_eq!(list[0][1], "/home/u/my docs/recent.txt");
    assert_ne!(status(&dirs, "last-purge"), "never");
}

#[test]
fn sighup_applies_a_new_size_limit_and_drops_the_oldest_first() {
    let (root, dirs) = tree();
    let t = trash_dir(&dirs);
    let now = malva_core::timefmt::unix_now();
    for (i, n) in ["first", "second", "third"].into_iter().enumerate() {
        put(&t.join(format!("files/{n}")), &"x".repeat(700 * 1024));
        let when = malva_core::timefmt::format_iso(now - 3000 + i as i64 * 1000);
        put(&t.join(format!("info/{n}.trashinfo")), &format!("[Trash Info]\nPath=/h/{n}\nDeletionDate={when}\n"));
    }
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[("TZ", "UTC")]);
    rig.wait_ready(T);
    assert_eq!(names(&dirs).len(), 3, "no limit yet");
    settings(&dirs, "files.trash-max-mb = 1\n");
    rig.hup();
    assert!(eventually(T, || (names(&dirs) == ["third"]).then_some(())).is_some(), "{:?}; log:\n{}", names(&dirs), rig.log());
    assert_eq!(status(&dirs, "purged-items"), "2");
    assert_eq!(status(&dirs, "max-bytes"), (1024 * 1024).to_string());
}

#[test]
fn a_second_copy_refuses_to_start_and_an_unusable_trash_is_reported() {
    let (root, dirs) = tree();
    let mut first = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    first.wait_ready(T);
    let mut cmd = std::process::Command::new(BIN);
    malva_testkit::apply_env(&mut cmd, &dirs);
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already listening"), "{}", String::from_utf8_lossy(&out.stderr));

    // the trash folder cannot be made: a file is in the way
    let (_r2, d2) = tree();
    put(&d2.data.join("Trash"), "I am a file");
    let mut cmd = std::process::Command::new(BIN);
    malva_testkit::apply_env(&mut cmd, &d2);
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot use"), "{}", String::from_utf8_lossy(&out.stderr));
}
