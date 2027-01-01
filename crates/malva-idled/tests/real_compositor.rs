//! `malva-idled` against the real `malva-compositor` (headless backend), when `MALVA_COMPOSITOR` names its binary:
//!
//! ```text
//! MALVA_COMPOSITOR=/path/to/malva-compositor cargo test -p malva-idled --test real_compositor
//! ```
//!
//! Without the variable the test is skipped. This is the check that `idle-timeout` is understood by the real compositor and that
//! its `info` really reports `idled` flipping on and off (the documented `idle_changed` event is not sent, which is why this
//! daemon looks at `info`).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use malva_comp::Comp;
use malva_core::ctl::Client;
use malva_testkit::{apply_env, eventually, tree, Rig, Stub};

const BIN: &str = env!("CARGO_BIN_EXE_malva-idled");
const T: Duration = Duration::from_secs(10);

struct Compositor(Child);

impl Drop for Compositor {
    fn drop(&mut self) {
        // only the process this test started
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send(path: &std::path::Path, line: &str) -> String {
    let mut s = UnixStream::connect(path).expect("no control socket");
    s.set_read_timeout(Some(T)).unwrap();
    s.write_all(line.as_bytes()).unwrap();
    s.write_all(b"\n").unwrap();
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).unwrap();
    reply
}

#[test]
fn the_real_compositor_reports_idleness_and_input_the_way_idled_expects() {
    let Some(compositor) = std::env::var_os("MALVA_COMPOSITOR") else {
        eprintln!("SKIPPED: MALVA_COMPOSITOR is not set");
        return;
    };
    let (root, dirs) = tree();
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("settings.conf"), "session.idle-dim-seconds = 2\nsession.idle-lock-seconds = 0\npower.sleep-on-battery-minutes = 0\npower.sleep-on-ac-minutes = 0\n").unwrap();
    std::fs::create_dir_all(dirs.compositor_socket().parent().unwrap()).unwrap();
    // the compositor insists on a private runtime folder, as a login session has
    std::fs::set_permissions(&dirs.runtime, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let comp_log = root.path().join("compositor.log");
    let mut cmd = Command::new(&compositor);
    cmd.args(["--backend", "headless", "--size", "1280x720", "--control-socket"])
        .arg(dirs.compositor_socket())
        .arg("--ipc-socket")
        .arg(dirs.compositor_ipc())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&comp_log).unwrap());
    apply_env(&mut cmd, &dirs);
    let _comp = Compositor(cmd.spawn().expect("cannot start the compositor"));
    let comp = Comp::new(dirs.compositor_socket());
    assert!(eventually(T, || comp.call("ping").ok()).is_some(), "the compositor did not start:\n{}", std::fs::read_to_string(&comp_log).unwrap_or_default());

    let disp = Stub::start(&dirs, "displayd");
    let _power = Stub::start(&dirs, "powerd");
    let nobus = format!("unix:path={}/nobus", root.path().display());
    std::fs::write(dirs.config_file("idled.conf"), format!("bus-address = {nobus}\nsession-bus-address = {nobus}\npoll-seconds = 1\nrefresh-gap-ms = 50\n")).unwrap();
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    let ctl = Client::at(&dirs, "idled");
    let status = |k: &str| ctl.call("status", &[]).unwrap().iter().find(|r| r[0] == k).map(|r| r[1].clone()).unwrap_or_default();

    // the compositor took the time, and reports idleness after it
    assert_eq!(status("compositor"), "yes", "{}", rig.log());
    assert_eq!(status("timeout-seconds"), "2");
    assert!(eventually(T, || (status("idle") == "yes").then_some(())).is_some(), "never idle\n{}\n{}", rig.log(), std::fs::read_to_string(&comp_log).unwrap_or_default());
    assert!(eventually(T, || (disp.count("dim") == 1).then_some(())).is_some(), "{:?}\n{}", disp.calls(), rig.log());
    assert_eq!(status("stage"), "dim");

    // real input (a pointer move through the control socket) ends it, and the screen is given back
    assert!(send(&dirs.compositor_socket(), "move 5 5").starts_with("ok"));
    assert!(eventually(T, || (status("idle") == "no").then_some(())).is_some(), "{}", rig.log());
    assert!(eventually(T, || (disp.count("restore") == 1).then_some(())).is_some(), "{:?}\n{}", disp.calls(), rig.log());

    // and the compositor starts counting again
    assert!(eventually(T, || (status("idle") == "yes").then_some(())).is_some(), "not idle again\n{}", rig.log());
    assert!(eventually(T, || (disp.count("dim") == 2).then_some(())).is_some(), "{:?}", disp.calls());

    // turning every stage off turns the compositor's idle detection off
    std::fs::write(dirs.config_file("settings.conf"), "session.idle-dim-seconds = 0\nsession.idle-lock-seconds = 0\npower.sleep-on-battery-minutes = 0\npower.sleep-on-ac-minutes = 0\n").unwrap();
    ctl.call("refresh", &[]).unwrap();
    assert_eq!(status("timeout-seconds"), "-");
    assert!(eventually(T, || (status("idle") == "no").then_some(())).is_some());
    let info = comp.info().unwrap();
    assert!(!info.idled);
}
