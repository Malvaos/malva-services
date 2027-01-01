//! `malva-displayd` against the real `malva-compositor` (headless backend), when `MALVA_COMPOSITOR` names its binary:
//!
//! ```text
//! MALVA_COMPOSITOR=/path/to/malva-compositor cargo test -p malva-displayd --test real_compositor
//! ```
//!
//! Without the variable the test is skipped (the compositor is a separate project, built separately). This is the check that the
//! commands the service sends, and the replies it understands, are the real ones and not only what the fakes were written to
//! expect.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use malva_comp::Comp;
use malva_core::ctl::Client;
use malva_core::paths::Dirs;
use malva_testkit::{apply_env, eventually, tree, InProc, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-displayd");
const T: Duration = Duration::from_secs(10);

struct Compositor(Child);

impl Drop for Compositor {
    fn drop(&mut self) {
        // only the process this test started
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn ipc(dirs: &Dirs, request: &str) -> String {
    let mut s = UnixStream::connect(dirs.compositor_ipc()).expect("no ipc socket");
    s.set_read_timeout(Some(T)).unwrap();
    s.write_all(request.as_bytes()).unwrap();
    s.write_all(b"\n").unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    line
}

#[test]
fn the_real_compositor_takes_what_displayd_sends() {
    let Some(compositor) = std::env::var_os("MALVA_COMPOSITOR") else {
        eprintln!("SKIPPED: MALVA_COMPOSITOR is not set");
        return;
    };
    let (root, dirs) = tree();
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::write(
        dirs.config_file("settings.conf"),
        "input.keyboard-layout = de\ninput.natural-scrolling = true\ninput.left-handed = true\ndisplay.night-light = true\ndisplay.night-light-warmth = 40\n",
    )
    .unwrap();
    std::fs::create_dir_all(dirs.compositor_socket().parent().unwrap()).unwrap();
    // the compositor insists on a private runtime folder, as a login session has
    std::fs::set_permissions(&dirs.runtime, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let comp_log = root.path().join("compositor.log");

    // The compositor starts first, with no compositor.d folder yet: the drop-in folder is made later by displayd, which must
    // therefore ask for a reload.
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
    assert!(!dirs.config.join("malva/compositor.d").exists());

    let _settingsd = InProc::start("settingsd", &dirs, "", malva_settingsd::run);
    let sys = root.path().join("sys");
    std::fs::create_dir_all(&sys).unwrap();
    std::fs::write(dirs.config_file("displayd.conf"), format!("sysfs-root = {}\npoll-seconds = 1\nbus-address = unix:path={}/nobus\n", sys.display(), root.path().display())).unwrap();
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);

    // layout and night light: through the real `keymap` and `night-light` commands
    assert!(eventually(T, || (comp.info().ok()?.layout == "de").then_some(())).is_some(), "the layout was not applied:\n{}", rig.log());
    let night = eventually(T, || comp.night().ok().filter(|n| n.mode == "scheduled")).unwrap_or_else(|| panic!("night light was not turned on:\n{}", rig.log()));
    assert_eq!((night.kelvin, night.start.as_str(), night.end.as_str()), (4380, "21:00", "07:00"));

    // the pointer file reaches the running compositor, although its folder did not exist when the compositor started
    let cfg = eventually(T, || {
        let r = ipc(&dirs, r#"{"id":1,"cmd":"get-config","args":{}}"#);
        r.contains("\"input.natural_scroll\":true").then_some(r)
    })
    .unwrap_or_else(|| panic!("the compositor never loaded the pointer settings: {}\n{}", ipc(&dirs, r#"{"id":1,"cmd":"get-config","args":{}}"#), rig.log()));
    assert!(cfg.contains("\"input.left_handed\":true"), "{cfg}");

    // outputs: listed in the compositor's own words, changed with its own command
    let ctl = Client::at(&dirs, "displayd");
    let rows = ctl.call("outputs", &[]).unwrap();
    assert_eq!(rows[0][0], "HEADLESS-1");
    assert_eq!(rows[0][2], "1280x720");
    comp.call("output-add DP-1 1920x1080").unwrap();
    assert!(eventually(T, || (ctl.call("outputs", &[]).unwrap().len() == 2).then_some(())).is_some());
    ctl.call("refresh", &[]).unwrap();
    let said = ctl.call_one("output-scale", &["DP-1", "1.5"]).unwrap();
    assert!(said.starts_with("1920x1080 1.5 60Hz at "), "{said}");
    let info = comp.info().unwrap();
    let dp = info.outputs.iter().find(|o| o.name == "DP-1").unwrap();
    assert_eq!((dp.w, dp.h, dp.scale), (1920, 1080, 1.5));
    ctl.call_one("output-move", &["DP-1", "2000", "10"]).unwrap();
    let dp = comp.info().unwrap().outputs.into_iter().find(|o| o.name == "DP-1").unwrap();
    assert_eq!((dp.x, dp.y), (2000, 10));
    assert!(ctl.call("output-scale", &["DP-1", "12"]).is_err());

    // turning the settings off again turns the real night light off
    malva_core::settings::Settings::connect(&dirs).set("display.night-light", "false").unwrap();
    assert!(eventually(T, || (comp.night().ok()?.mode == "off").then_some(())).is_some());
    // a layout the real keymap compiler does not know is refused by it and reported, not retried
    malva_core::settings::Settings::connect(&dirs).set("input.keyboard-layout", "qq").unwrap();
    assert!(eventually(T, || ctl.call("status", &[]).ok()?.iter().any(|r| r[0] == "layout-refused" && r[1] == "qq").then_some(())).is_some(), "{}", rig.log());
    assert_eq!(comp.info().unwrap().layout, "de");
}
