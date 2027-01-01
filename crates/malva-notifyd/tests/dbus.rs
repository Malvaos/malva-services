//! The real `malva-notifyd` on a real (private) D-Bus: a Rust client, GLib's `gdbus` as a second, independent client, the
//! panel played by a datagram socket.

use std::collections::HashMap;
use std::os::unix::net::UnixDatagram;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use malva_core::ctl::Client;
use malva_core::notify::{Notification, Urgency};
use malva_testkit::{eventually, Bus, Rig};
use zbus::blocking::Connection;
use zbus::zvariant::Value;

const BIN: &str = env!("CARGO_BIN_EXE_malva-notifyd");
const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const T: Duration = Duration::from_secs(5);

fn client(bus: &Bus) -> Connection {
    zbus::blocking::connection::Builder::address(bus.address.as_str()).unwrap().build().unwrap()
}

#[allow(clippy::too_many_arguments)]
fn notify(
    c: &Connection,
    app: &str,
    replaces: u32,
    icon: &str,
    summary: &str,
    body: &str,
    hints: HashMap<&str, Value<'_>>,
    timeout: i32,
) -> u32 {
    let reply = c
        .call_method(Some(DEST), PATH, Some(DEST), "Notify", &(app, replaces, icon, summary, body, Vec::<&str>::new(), hints, timeout))
        .unwrap();
    reply.body().deserialize::<u32>().unwrap()
}

struct Panel(UnixDatagram);

impl Panel {
    fn listen(path: &std::path::Path) -> Panel {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let s = UnixDatagram::bind(path).unwrap();
        s.set_read_timeout(Some(T)).unwrap();
        Panel(s)
    }
    fn next(&self) -> Notification {
        let mut buf = vec![0u8; 70_000];
        let n = self.0.recv(&mut buf).expect("the panel received nothing");
        Notification::from_wire(std::str::from_utf8(&buf[..n]).unwrap()).unwrap()
    }
}

fn start(bus: &Bus) -> Rig {
    let mut rig = Rig::spawn(BIN, &[], &[("DBUS_SESSION_BUS_ADDRESS", &bus.address)]);
    rig.wait_ready(T);
    rig
}

#[test]
fn notifications_flow_from_dbus_clients_to_the_panel() {
    let Some(bus) = Bus::start() else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let mut rig = start(&bus);
    let panel = Panel::listen(&rig.dirs.panel_socket());
    let c = client(&bus);

    // the identity and capabilities a client reads first
    let info: (String, String, String, String) =
        c.call_method(Some(DEST), PATH, Some(DEST), "GetServerInformation", &()).unwrap().body().deserialize().unwrap();
    assert_eq!((info.0.as_str(), info.3.as_str()), ("malva-notifyd", "1.2"));
    let caps: Vec<String> = c.call_method(Some(DEST), PATH, Some(DEST), "GetCapabilities", &()).unwrap().body().deserialize().unwrap();
    assert!(caps.contains(&"body".to_string()) && !caps.contains(&"actions".to_string()));

    // a Notify with hints and markup
    let mut hints = HashMap::new();
    hints.insert("urgency", Value::U8(2));
    let id = notify(&c, "Backup", 0, "dialog-warning", "Disk almost full", "<b>3%</b> left &amp; falling", hints, -1);
    assert_eq!(id, 1);
    let n = panel.next();
    assert_eq!(
        (n.app.as_str(), n.title.as_str(), n.body.as_str(), n.icon.as_str(), n.urgency, n.id.as_deref()),
        ("Backup", "Disk almost full", "3% left & falling", "alert", Urgency::Critical, Some("dbus-1"))
    );

    // replacing it keeps the id, so the panel replaces the card
    let again = notify(&c, "Backup", id, "dialog-warning", "Disk almost full", "2% left", HashMap::new(), -1);
    assert_eq!(again, id);
    assert_eq!(panel.next().id.as_deref(), Some("dbus-1"));

    // GLib's own client (what a GTK app or `notify-send` uses) works the same way
    let out = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            DEST,
            "--object-path",
            PATH,
            "--method",
            "org.freedesktop.Notifications.Notify",
            "gdbus-app",
            "0",
            "mail-unread",
            "From gdbus",
            "hello there",
            "[]",
            "{'urgency': <byte 0>}",
            "int32 -1",
        ])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .output();
    match out {
        Ok(o) if o.status.success() => {
            assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "(uint32 2,)");
            let n = panel.next();
            assert_eq!((n.app.as_str(), n.icon.as_str(), n.urgency), ("gdbus-app", "mail", Urgency::Low));
        }
        Ok(o) => panic!("gdbus failed: {}", String::from_utf8_lossy(&o.stderr)),
        Err(_) => eprintln!("gdbus is not installed: the second-client check was skipped"),
    }

    // status over malva-ctl
    let rows = Client::at(&rig.dirs, "notifyd").call("status", &[]).unwrap();
    let get = |k: &str| rows.iter().find(|r| r[0] == k).map(|r| r[1].clone()).unwrap();
    assert!(get("received").parse::<u32>().unwrap() >= 3);
    assert_eq!(get("waiting-for-panel"), "0");

    let st = rig.terminate(T);
    assert!(st.success(), "{st}; {}", rig.log());
    // the bus name is released
    let names: Vec<String> = c
        .call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListNames", &())
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert!(!names.iter().any(|n| n == DEST), "{names:?}");
}

#[test]
fn closing_and_expiring_send_notification_closed() {
    let Some(bus) = Bus::start() else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let rig = start(&bus);
    let panel = Panel::listen(&rig.dirs.panel_socket());
    let c = client(&bus);
    let proxy = zbus::blocking::Proxy::new(&c, DEST, PATH, DEST).unwrap();
    let signals = proxy.receive_signal("NotificationClosed").unwrap();
    let (tx, rx) = mpsc::channel::<(u32, u32)>();
    std::thread::spawn(move || {
        for m in signals {
            if let Ok(v) = m.body().deserialize::<(u32, u32)>() {
                if tx.send(v).is_err() {
                    return;
                }
            }
        }
    });

    // CloseNotification: reason 3; closing it again or an unknown id is quiet
    let a = notify(&c, "App", 0, "", "to close", "", HashMap::new(), 0);
    panel.next();
    c.call_method(Some(DEST), PATH, Some(DEST), "CloseNotification", &(a,)).unwrap();
    assert_eq!(rx.recv_timeout(T).unwrap(), (a, 3));
    c.call_method(Some(DEST), PATH, Some(DEST), "CloseNotification", &(a,)).unwrap();
    c.call_method(Some(DEST), PATH, Some(DEST), "CloseNotification", &(4242u32,)).unwrap();
    assert!(rx.recv_timeout(Duration::from_millis(600)).is_err(), "no signal for an id that was not open");

    // an expiring one: reason 1, once, after its timeout
    let b = notify(&c, "App", 0, "", "expires", "", HashMap::new(), 600);
    panel.next();
    assert_eq!(rx.recv_timeout(T).unwrap(), (b, 1));

    // a critical one never expires by itself
    let mut h = HashMap::new();
    h.insert("urgency", Value::U8(2));
    let k = notify(&c, "App", 0, "", "critical", "", h, 300);
    panel.next();
    assert!(rx.recv_timeout(Duration::from_millis(1500)).is_err(), "critical notification {k} expired");
}

#[test]
fn what_the_panel_missed_arrives_when_it_starts() {
    let Some(bus) = Bus::start() else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let rig = start(&bus);
    let c = client(&bus);
    // no panel yet: the call still succeeds and returns an id
    let id1 = notify(&c, "App", 0, "", "first", "", HashMap::new(), -1);
    let id2 = notify(&c, "App", 0, "", "second", "", HashMap::new(), -1);
    assert_eq!((id1, id2), (1, 2));
    let ctl = Client::at(&rig.dirs, "notifyd");
    let waiting = || ctl.call("status", &[]).unwrap().into_iter().find(|r| r[0] == "waiting-for-panel").map(|r| r[1].clone());
    assert_eq!(waiting().as_deref(), Some("2"));
    // the panel starts: within a moment both arrive, in order
    let panel = Panel::listen(&rig.dirs.panel_socket());
    assert_eq!(panel.next().title, "first");
    assert_eq!(panel.next().title, "second");
    assert!(eventually(T, || (waiting().as_deref() == Some("0")).then_some(())).is_some());
}

#[test]
fn a_second_daemon_cannot_take_the_name() {
    let Some(bus) = Bus::start() else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let first = start(&bus);
    // another process, its own runtime folder (so the control socket does not clash), same bus
    let (_root, dirs) = malva_testkit::tree();
    let mut cmd = Command::new(BIN);
    malva_testkit::apply_env(&mut cmd, &dirs);
    let out = cmd.env("DBUS_SESSION_BUS_ADDRESS", &bus.address).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("already owns org.freedesktop.Notifications"), "{err}");
    // the first one carries on
    assert!(Client::at(&first.dirs, "notifyd").ping().is_ok());
}

#[test]
fn without_a_session_bus_it_says_so_and_exits() {
    let (_root, dirs) = malva_testkit::tree();
    let mut cmd = Command::new(BIN);
    malva_testkit::apply_env(&mut cmd, &dirs);
    let out = cmd.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/nobus", dirs.runtime.display())).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("session bus"));
}
