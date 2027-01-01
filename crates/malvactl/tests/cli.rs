//! `malvactl` against fake services in this process (a real `malva-ctl/1` server on a real socket, answering from a script), a
//! fake panel socket for `notify`, and the real binary for the exit codes.

use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use malva_core::ctl::{serve, Handler, Reply, Request, ServerInfo};
use malva_core::notify::{Notification, Urgency};
use malva_core::paths::Dirs;
use malva_core::signals::Waker;
use malva_testkit::{apply_env, tree};
use malvactl::{run, Env};

type Calls = Arc<Mutex<Vec<(String, Vec<String>)>>>;

struct Fake {
    calls: Calls,
}

impl Handler for Fake {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        self.calls.lock().unwrap().push((req.verb.clone(), req.args.clone()));
        match req.verb.as_str() {
            "weird" => {
                reply.row(&["a\tb", "line1\nline2", "back\\slash"]);
                Ok(())
            }
            "boom" => Err("it broke".into()),
            "trash" => {
                for a in &req.args {
                    if a.contains("bad") {
                        reply.row(&["failed", a, "no such file"]);
                    } else {
                        reply.row(&["trashed", a]);
                    }
                }
                Ok(())
            }
            "wide" => {
                reply.row(&["settingsd", "running", "0.1.0"]);
                reply.row(&["a", "restarting", "-"]);
                Ok(())
            }
            _ => {
                let mut row = vec![req.verb.clone()];
                row.extend(req.args.iter().cloned());
                reply.row(&row);
                Ok(())
            }
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<std::sync::mpsc::Receiver<Vec<String>>, String>> {
        (req.verb == "watch").then(|| {
            let (tx, rx) = channel();
            for i in 1..=3 {
                tx.send(vec!["tick".to_string(), i.to_string()]).unwrap();
            }
            Ok(rx)
        })
    }
}

struct Svc {
    waker: Arc<Waker>,
    calls: Calls,
}

impl Drop for Svc {
    fn drop(&mut self) {
        self.waker.shutdown();
    }
}

fn start(dirs: &Dirs, name: &str) -> Svc {
    let calls: Calls = Arc::default();
    let waker = Waker::new();
    let info = ServerInfo { name: name.to_string(), version: "9.9.9".to_string() };
    let server = serve(&dirs.socket(name), info, Arc::new(Fake { calls: calls.clone() }), waker.clone()).unwrap();
    std::mem::forget(server); // the accept loop ends with the waker; the socket file goes with the temp folder
    Svc { waker, calls }
}

struct T {
    _root: tempfile::TempDir,
    dirs: Dirs,
    cwd: PathBuf,
}

fn t() -> T {
    let (root, dirs) = tree();
    T { _root: root, dirs, cwd: PathBuf::from("/home/me/docs") }
}

impl T {
    fn ctl(&self, args: &[&str]) -> (u8, String, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&args, &Env { dirs: &self.dirs, cwd: self.cwd.clone() }, &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }
}

#[test]
fn status_says_what_runs() {
    let t = t();
    let _a = start(&t.dirs, "settingsd");
    let _b = start(&t.dirs, "clipd");
    let (code, out, _) = t.ctl(&["status"]);
    assert_eq!(code, 0, "just a listing");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 16);
    assert_eq!(lines[0], "settingsd\trunning\t9.9.9");
    assert_eq!(lines[1], "notifyd\tnot running\t-");
    assert_eq!(lines[5], "clipd\trunning\t9.9.9");
    assert_eq!(lines[14], "portald\tnot running\t-");
    assert_eq!(lines[15], "sessiond\tnot running\t-", "the supervisor is last");
    assert_eq!(t.ctl(&["status", "clipd", "settingsd"]).0, 0);
    let (code, out, _) = t.ctl(&["status", "clipd", "alarmd"]);
    assert_eq!((code, out.lines().last().unwrap()), (3, "alarmd\tnot running\t-"), "a named service that is not running is exit 3");
    let (code, _, err) = t.ctl(&["status", "bogus"]);
    assert_eq!(code, 2);
    assert!(err.contains("settingsd, notifyd"), "{err}");
}

#[test]
fn every_command_sends_the_request_it_should() {
    let t = t();
    let svcs: Vec<(&str, Svc)> =
        ["settingsd", "clipd", "searchd", "alarmd", "trashd", "sessiond", "thumbd"].iter().map(|n| (*n, start(&t.dirs, n))).collect();
    let calls = |n: &str| svcs.iter().find(|(m, _)| *m == n).unwrap().1.calls.lock().unwrap().clone();
    let s = |v: &str, a: &[&str]| (v.to_string(), a.iter().map(|x| x.to_string()).collect::<Vec<_>>());

    assert_eq!(t.ctl(&["settings"]).1, "list\n");
    assert_eq!(t.ctl(&["settings", "get", "appearance.theme"]).1, "get\tappearance.theme\n");
    assert_eq!(t.ctl(&["settings", "set", "appearance.theme", "dark"]).0, 0);
    assert_eq!(calls("settingsd"), [s("list", &[]), s("get", &["appearance.theme"]), s("set", &["appearance.theme", "dark"])]);

    assert_eq!(t.ctl(&["clip"]).1, "list\n");
    assert_eq!(t.ctl(&["clip", "search", "two", "words"]).1, "search\ttwo\twords\n");
    assert_eq!(t.ctl(&["clip", "clear", "all"]).0, 0);
    assert_eq!(calls("clipd"), [s("list", &[]), s("search", &["two", "words"]), s("clear", &["all"])]);

    assert_eq!(t.ctl(&["find", "report", "ext:pdf"]).1, "search\treport\text:pdf\n");
    assert_eq!(t.ctl(&["index"]).1, "status\n");
    assert_eq!(t.ctl(&["index", "rescan"]).0, 0);
    assert_eq!(calls("searchd"), [s("search", &["report", "ext:pdf"]), s("status", &[]), s("rescan", &[])]);

    assert_eq!(t.ctl(&["alarms"]).1, "next\n");
    assert_eq!(t.ctl(&["alarms", "next", "3"]).1, "next\t3\n");
    assert_eq!(calls("alarmd"), [s("next", &[]), s("next", &["3"])]);

    assert_eq!(t.ctl(&["session"]).1, "status\n");
    assert_eq!(t.ctl(&["session", "restart", "clipd"]).0, 0);
    assert_eq!(calls("sessiond"), [s("status", &[]), s("restart", &["clipd"])]);

    assert_eq!(t.ctl(&["thumb"]).1, "status\n");

    // the hardware services: the first word is the service, the rest is its verb (the default is `status`, or `list` for disks)
    let hw = [("power", "powerd"), ("net", "netd"), ("bt", "btd"), ("sound", "audiod"), ("display", "displayd"), ("idle", "idled"), ("disks", "mountd"), ("portal", "portald")];
    let live: Vec<(&str, Svc)> = hw.iter().map(|(_, n)| (*n, start(&t.dirs, n))).collect();
    let got = |n: &str| live.iter().find(|(m, _)| *m == n).unwrap().1.calls.lock().unwrap().clone();
    for (cmd, svc) in hw {
        let default = if cmd == "disks" { "list" } else { "status" };
        assert_eq!(t.ctl(&[cmd]).1, format!("{default}\n"), "{cmd}");
        assert_eq!(t.ctl(&[cmd, "somewhere", "a b"]).1, "somewhere\ta b\n", "{cmd} passes its verb and arguments on");
        assert_eq!(got(svc), [s(default, &[]), s("somewhere", &["a b"])], "{cmd} goes to {svc}");
    }
    assert_eq!(t.ctl(&["net", "wifi", "connect", "Home", "pass word"]).1, "wifi\tconnect\tHome\tpass word\n");
    assert_eq!(got("netd").last().unwrap(), &s("wifi", &["connect", "Home", "pass word"]), "a password with a space stays one argument");
    assert_eq!(t.ctl(&["lock"]).1, "lock\n");
    assert_eq!(got("idled").last().unwrap(), &s("lock", &[]), "`lock` is `idle lock`");
    let (code, _, err) = t.ctl(&["lock", "now"]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(t.ctl(&["sound", "watch", "-n", "2"]).1, "tick\t1\ntick\t2\n", "a hardware service can be watched");

    assert_eq!(t.ctl(&["call", "clipd", "frobnicate", "x y"]).1, "frobnicate\tx y\n");
    assert_eq!(calls("clipd").last().unwrap(), &s("frobnicate", &["x y"]));
}

#[test]
fn output_is_tab_separated_with_the_awkward_characters_escaped() {
    let t = t();
    let _s = start(&t.dirs, "clipd");
    let (code, out, _) = t.ctl(&["call", "clipd", "weird"]);
    assert_eq!((code, out.as_str()), (0, "a\\tb\tline1\\nline2\tback\\\\slash\n"));
}

#[test]
fn the_table_flag_lines_the_columns_up() {
    let t = t();
    let _s = start(&t.dirs, "sessiond");
    let (code, out, _) = t.ctl(&["--table", "call", "sessiond", "wide"]);
    assert_eq!(code, 0);
    assert_eq!(out, "settingsd  running     0.1.0\na          restarting  -\n");
    assert_eq!(t.ctl(&["-t", "call", "sessiond", "wide"]).1, out);
}

#[test]
fn errors_become_messages_and_exit_codes() {
    let t = t();
    let _s = start(&t.dirs, "clipd");
    let (code, out, err) = t.ctl(&["call", "clipd", "boom"]);
    assert_eq!((code, out.as_str(), err.as_str()), (1, "", "malvactl: clipd: it broke\n"));
    let (code, _, err) = t.ctl(&["clip", "list"]);
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = t.ctl(&["trash", "list"]);
    assert_eq!((code, out.as_str()), (3, ""));
    assert!(err.starts_with("malvactl: trashd is not running (") && err.contains("trashd.sock"), "{err}");
    let (code, _, err) = t.ctl(&["watch", "trashd", "watch"]);
    assert_eq!(code, 3);
    assert!(err.contains("not running"), "{err}");
}

#[test]
fn wrong_usage_is_exit_2_and_says_how() {
    let t = t();
    for args in [
        &[][..],
        &["frobnicate"],
        &["--wat"],
        &["call"],
        &["call", "clipd"],
        &["call", "../etc", "x"],
        &["watch", "clipd"],
        &["find"],
        &["notify"],
        &["notify", "a", "b", "c"],
        &["watch", "clipd", "watch", "-n", "x"],
    ] {
        let (code, _, err) = t.ctl(args);
        assert_eq!(code, 2, "{args:?}: {err}");
        assert!(!err.is_empty(), "{args:?}");
    }
    let (code, out, _) = t.ctl(&["--help"]);
    assert_eq!(code, 0);
    assert!(out.contains("malvactl status") || out.contains("status [SERVICE...]"), "{out}");
    assert!(t.ctl(&["help"]).1.contains("Exit status"));
    for cmd in ["power", "net", "bt", "sound", "display", "idle", "lock", "disks", "portal"] {
        assert!(out.contains(&format!("\n  {cmd} ")), "the help does not mention `{cmd}`");
    }
    let (code, out, _) = t.ctl(&["--version"]);
    assert_eq!((code, out.as_str()), (0, concat!("malvactl ", env!("CARGO_PKG_VERSION"), "\n")));
}

#[test]
fn trash_put_makes_paths_absolute_and_a_failed_row_is_exit_1() {
    let t = t();
    let s = start(&t.dirs, "trashd");
    let (code, out, _) = t.ctl(&["trash", "put", "a.txt", "/abs/b.txt", "sub/c"]);
    assert_eq!(code, 0);
    assert_eq!(out, "trashed\t/home/me/docs/a.txt\ntrashed\t/abs/b.txt\ntrashed\t/home/me/docs/sub/c\n");
    let (code, out, _) = t.ctl(&["trash", "put", "good", "bad"]);
    assert_eq!(code, 1, "every item is attempted, the exit status tells you something failed");
    assert!(out.contains("failed\t/home/me/docs/bad\tno such file"), "{out}");
    assert_eq!(t.ctl(&["trash", "restore", "x.txt", "out/"]).0, 0);
    assert_eq!(
        s.calls.lock().unwrap().last().unwrap(),
        &("restore".to_string(), vec!["x.txt".to_string(), "/home/me/docs/out/".to_string()])
    );
}

#[test]
fn watch_prints_events_and_stops_after_n() {
    let t = t();
    let _s = start(&t.dirs, "clipd");
    let (code, out, _) = t.ctl(&["watch", "clipd", "watch"]);
    assert_eq!((code, out.as_str()), (0, "tick\t1\ntick\t2\ntick\t3\n"), "the stream ended, so it did too");
    let (code, out, _) = t.ctl(&["watch", "clipd", "watch", "-n", "2"]);
    assert_eq!((code, out.as_str()), (0, "tick\t1\ntick\t2\n"));
    let (code, out, _) = t.ctl(&["clip", "watch", "-n", "1"]);
    assert_eq!((code, out.as_str()), (0, "tick\t1\n"));
}

#[test]
fn notify_sends_one_datagram_to_the_panel() {
    let t = t();
    std::fs::create_dir_all(t.dirs.socket_dir()).unwrap();
    let panel = UnixDatagram::bind(t.dirs.panel_socket()).unwrap();
    panel.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buf = vec![0u8; 65536];
    let recv = |panel: &UnixDatagram, buf: &mut Vec<u8>| {
        let n = panel.recv(buf).unwrap();
        Notification::from_wire(std::str::from_utf8(&buf[..n]).unwrap()).unwrap()
    };

    assert_eq!(t.ctl(&["notify", "Backup finished"]).0, 0);
    let n = recv(&panel, &mut buf);
    assert_eq!(
        (n.app.as_str(), n.title.as_str(), n.body.as_str(), n.urgency, n.id.clone()),
        ("malvactl", "Backup finished", "", Urgency::Normal, None)
    );

    let (code, _, err) = t.ctl(&[
        "notify",
        "Disk almost full",
        "12% left\non /home",
        "--app",
        "Storage",
        "--icon",
        "drive",
        "--urgency",
        "critical",
        "--id",
        "disk",
    ]);
    assert_eq!(code, 0, "{err}");
    let n = recv(&panel, &mut buf);
    assert_eq!(
        (n.app.as_str(), n.title.as_str(), n.body.as_str(), n.icon.as_str(), n.urgency, n.id.as_deref()),
        ("Storage", "Disk almost full", "12% left\non /home", "drive", Urgency::Critical, Some("disk"))
    );

    // options may come first
    assert_eq!(t.ctl(&["notify", "--urgency", "low", "Hi"]).0, 0);
    assert_eq!(recv(&panel, &mut buf).urgency, Urgency::Low);

    for bad in [&["notify", "x", "--urgency", "loud"][..], &["notify", "x", "--urgency"], &["notify", "x", "--nope"]] {
        let (code, _, err) = t.ctl(bad);
        assert_eq!(code, 2, "{bad:?} {err}");
    }
    drop(panel);
    std::fs::remove_file(t.dirs.panel_socket()).unwrap();
    let (code, _, err) = t.ctl(&["notify", "nobody home"]);
    assert_eq!(code, 3);
    assert!(err.contains("the panel is not listening"), "{err}");
}

#[test]
fn the_real_binary_exits_with_the_right_codes() {
    let t = t();
    let _s = start(&t.dirs, "clipd");
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_malvactl"));
        c.args(args);
        apply_env(&mut c, &t.dirs);
        c.output().unwrap()
    };
    let o = run(&["call", "clipd", "echo", "hi"]);
    assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).as_ref()), (Some(0), "echo\thi\n"));
    let o = run(&["call", "clipd", "boom"]);
    assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stderr).as_ref()), (Some(1), "malvactl: clipd: it broke\n"));
    assert_eq!(run(&["session"]).status.code(), Some(3));
    assert_eq!(run(&["nonsense"]).status.code(), Some(2));
    assert_eq!(run(&[]).status.code(), Some(2));
    let o = run(&["--version"]);
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("malvactl 0."));
    // relative paths mean the folder malvactl is run in
    let mut c = Command::new(env!("CARGO_BIN_EXE_malvactl"));
    c.args(["call", "clipd", "echo"]).current_dir("/tmp");
    apply_env(&mut c, &t.dirs);
    assert_eq!(c.output().unwrap().status.code(), Some(0));
}
