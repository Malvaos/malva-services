//! `malva-portald`'s screenshot against the real `malva-compositor` (headless backend), when `MALVA_COMPOSITOR` names its binary:
//!
//! ```text
//! MALVA_COMPOSITOR=/path/to/malva-compositor cargo test -p malva-portald --test real_compositor
//! ```
//!
//! Without the variable the test is skipped. It checks what the fake compositor can only claim: that `shot PATH` writes a real
//! PNG of the output's size, and that `info` has the `locked` field the daemon relies on.

use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use malva_bus::{call, connect, BusKind, Target};
use malva_comp::Comp;
use malva_testkit::{apply_env, eventually, tree, Bus, Rig};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const BIN: &str = env!("CARGO_BIN_EXE_malva-portald");
const T: Duration = Duration::from_secs(10);

struct Compositor(Child);

impl Drop for Compositor {
    fn drop(&mut self) {
        // only the process this test started
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_real_compositor_makes_a_real_png_of_the_screen() {
    let Some(compositor) = std::env::var_os("MALVA_COMPOSITOR") else {
        eprintln!("SKIPPED: MALVA_COMPOSITOR is not set");
        return;
    };
    let Some(ses) = Bus::start() else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let (root, dirs) = tree();
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::create_dir_all(dirs.compositor_socket().parent().unwrap()).unwrap();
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
    assert!(!comp.info().unwrap().locked);

    let pictures = root.path().join("pictures");
    std::fs::write(dirs.config_file("portald.conf"), format!("session-bus-address = {}\nscreenshot-dir = {}\n", ses.address, pictures.display())).unwrap();
    let mut rig = Rig::spawn_in(tempfile::tempdir().unwrap(), dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    let fe = connect(BusKind::Session, Some(&ses.address)).unwrap();
    let target = Target::new("org.freedesktop.impl.portal.desktop.malva", "/org/freedesktop/portal/desktop", "org.freedesktop.impl.portal.Screenshot");
    for n in 1..=2 {
        let h = format!("/org/freedesktop/portal/desktop/request/1_1/real{n}");
        let (code, results): (u32, HashMap<String, OwnedValue>) =
            call(&fe, &target, "Screenshot", &(ObjectPath::try_from(h.as_str()).unwrap(), "", "", HashMap::<&str, Value<'_>>::new())).unwrap().body().deserialize().unwrap();
        assert_eq!(code, 0, "{}\n{}", rig.log(), std::fs::read_to_string(&comp_log).unwrap_or_default());
        let uri = String::try_from(results["uri"].try_clone().unwrap()).unwrap();
        let bytes = std::fs::read(uri.strip_prefix("file://").unwrap()).unwrap();
        assert_eq!(&bytes[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        assert_eq!(&bytes[12..16], b"IHDR");
        let (w, h) = (u32::from_be_bytes(bytes[16..20].try_into().unwrap()), u32::from_be_bytes(bytes[20..24].try_into().unwrap()));
        assert_eq!((w, h), (1280, 720));
        assert!(bytes.ends_with(&[0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82]), "the file ends with the PNG end chunk");
    }
    assert_eq!(std::fs::read_dir(&pictures).unwrap().count(), 2);
    assert!(std::fs::read_dir(dirs.socket_dir().join("portald")).unwrap().next().is_none(), "no temporary file is left");
}
