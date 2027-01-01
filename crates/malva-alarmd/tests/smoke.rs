//! The real `malva-alarmd` binary against a fake panel (a datagram socket) and real files: timers and reminders that come due,
//! alarms missed while the computer was off, a panel that is not there yet, the Clock app being open, SIGHUP and SIGTERM.
//!
//! The daemon runs with `TZ=UTC` so the wall clock the files talk about is the one the test reads.

use std::os::unix::net::UnixDatagram;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use malva_alarmd::civil::{date_of_secs, hms_of_secs};
use malva_core::ctl::Client;
use malva_core::notify::{Notification, Urgency};
use malva_core::paths::Dirs;
use malva_testkit::{eventually, tree, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-alarmd");
const T: Duration = Duration::from_secs(8);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

/// The text of a floating ICS date-time for `secs` (UTC is the wall clock here).
fn ics_time(secs: i64) -> String {
    let (h, m, s) = hms_of_secs(secs);
    format!("{}T{h:02}{m:02}{s:02}", date_of_secs(secs).compact())
}

fn panel(dirs: &Dirs) -> UnixDatagram {
    std::fs::create_dir_all(dirs.socket_dir()).unwrap();
    let s = UnixDatagram::bind(dirs.panel_socket()).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    s
}

/// Everything the panel receives within `wait`, or until `want` notifications arrived.
fn receive(sock: &UnixDatagram, want: usize, wait: Duration) -> Vec<Notification> {
    let end = std::time::Instant::now() + wait;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 70_000];
    while out.len() < want && std::time::Instant::now() < end {
        if let Ok(n) = sock.recv(&mut buf) {
            out.push(Notification::from_wire(std::str::from_utf8(&buf[..n]).unwrap()).expect("a valid malva-notify/1 message"));
        }
    }
    out
}

fn write(dirs: &Dirs, app: &str, file: &str, text: &str) {
    let dir = dirs.app_data(app);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), text).unwrap();
}

fn conf(dirs: &Dirs, text: &str) {
    let p = dirs.config_file("alarmd.conf");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn start(root: tempfile::TempDir, dirs: Dirs) -> Rig {
    Rig::spawn_in(root, dirs, BIN, &[], &[("TZ", "UTC")])
}

fn status(dirs: &Dirs, key: &str) -> String {
    let rows = Client::at(dirs, "alarmd").call("status", &[]).unwrap();
    rows.iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
}

/// A process that stands in for the Clock app: a copy of `sleep` under its own name, so other tests' processes cannot be
/// mistaken for it.
fn fake_clock_app(dirs: &Dirs) -> Child {
    let exe = ["/usr/bin/sleep", "/bin/sleep"].into_iter().find(|p| std::path::Path::new(p).exists()).expect("a sleep program");
    let copy = dirs.home.join("fakeclockapp");
    std::fs::copy(exe, &copy).unwrap();
    Command::new(copy).arg("60").stdin(Stdio::null()).spawn().unwrap()
}

#[test]
fn a_timer_and_a_reminder_come_due_while_no_app_is_open() {
    let (root, dirs) = tree();
    let fake = panel(&dirs);
    let now = now_ms();
    write(&dirs, "malva-clock", "timers.conf", &format!("1|Tea|180|running|{}\n", now + 2000));
    let start_secs = (now / 1000) as i64 + 62;
    write(
        &dirs,
        "malva-calendar",
        "home.ics",
        &format!(
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:dent@x\nSUMMARY:Dentist\nLOCATION:Main St\nDTSTART:{}\nDTEND:{}\nBEGIN:VALARM\nTRIGGER:-PT1M\nEND:VALARM\nEND:VEVENT\nEND:VCALENDAR\n",
            ics_time(start_secs),
            ics_time(start_secs + 3600)
        ),
    );
    let mut rig = start(root, dirs.clone());
    rig.wait_ready(T);

    let got = receive(&fake, 2, T);
    assert_eq!(got.len(), 2, "log:\n{}", rig.log());
    let timer = got.iter().find(|n| n.title == "Time's up").expect("the timer");
    assert_eq!((timer.app.as_str(), timer.body.as_str()), ("Clock", "Tea"));
    assert_eq!(timer.urgency, Urgency::Critical);
    let rem = got.iter().find(|n| n.title == "Dentist").expect("the reminder");
    assert_eq!(rem.app, "Calendar");
    assert!(rem.body.ends_with(" · Main St"), "{}", rem.body);
    assert_eq!(rem.id.as_deref(), Some(format!("calendar-dent@x-{start_secs}").as_str()));

    // the timer is marked done in the Clock's own file, and nothing is sent twice
    let timers = std::fs::read_to_string(dirs.app_data("malva-clock").join("timers.conf")).unwrap();
    assert!(timers.contains("1|Tea|180|done|0"), "{timers}");
    assert!(receive(&fake, 1, Duration::from_millis(1500)).is_empty());
    assert_eq!(status(&dirs, "fired"), "2");
    assert_eq!(status(&dirs, "delivered"), "2");
    assert_eq!(status(&dirs, "timers-running"), "0");
    assert_eq!(status(&dirs, "calendar-reminders"), "1");

    // SIGTERM: clean exit, socket gone, the place where it stopped is saved privately
    let sock = dirs.socket("alarmd");
    let st = rig.terminate(T);
    assert!(st.success(), "{st}; log:\n{}", rig.log());
    assert!(!sock.exists());
    let state = std::fs::read_to_string(dirs.state_file("alarmd.state")).unwrap();
    assert!(state.contains("last-ms = "), "{state}");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(dirs.state_file("alarmd.state")).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn an_alarm_missed_while_the_computer_was_off_is_reported_and_used_up() {
    let (root, dirs) = tree();
    let fake = panel(&dirs);
    let now = (now_ms() / 1000) as i64;
    // it stopped 10 minutes ago; the one-time alarm was due about 7 minutes ago
    let ago = now - 7 * 60;
    let (h, m, _) = hms_of_secs(ago);
    write(
        &dirs,
        "malva-clock",
        "alarms.conf",
        &format!("[alarm]\nid=1\ntime={h:02}:{m:02}\nlabel=Gym\ndays=0\nenabled=true\nsnooze=true\n"),
    );
    let state = dirs.state_file("alarmd.state");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(&state, format!("last-ms = {}\n", now_ms() - 10 * 60 * 1000)).unwrap();

    let mut rig = start(root, dirs.clone());
    rig.wait_ready(T);
    let got = receive(&fake, 1, T);
    assert_eq!(got.len(), 1, "log:\n{}", rig.log());
    assert_eq!(got[0].title, "Missed alarm");
    assert_eq!(got[0].body, format!("{h:02}:{m:02} · Gym"));
    assert_eq!(got[0].urgency, Urgency::Normal);

    let alarms = std::fs::read_to_string(dirs.app_data("malva-clock").join("alarms.conf")).unwrap();
    assert!(alarms.contains("enabled=false"), "{alarms}");
    assert!(receive(&fake, 1, Duration::from_millis(1200)).is_empty());
    let rows = Client::at(&dirs, "alarmd").call("next", &[]).unwrap();
    assert!(rows.is_empty(), "nothing is scheduled any more: {rows:?}");
}

#[test]
fn a_restart_does_not_ring_the_past() {
    let (root, dirs) = tree();
    let fake = panel(&dirs);
    let now = (now_ms() / 1000) as i64;
    let (h, m, _) = hms_of_secs(now - 3 * 60);
    write(
        &dirs,
        "malva-clock",
        "alarms.conf",
        &format!("[alarm]\nid=1\ntime={h:02}:{m:02}\nlabel=Old\ndays=0\nenabled=true\nsnooze=true\n"),
    );
    // no saved state: the first look starts now
    let mut rig = start(root, dirs.clone());
    rig.wait_ready(T);
    assert!(receive(&fake, 1, Duration::from_millis(1500)).is_empty(), "log:\n{}", rig.log());
    let next = Client::at(&dirs, "alarmd").call("next", &["5"]).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0][0], "alarm");
    assert_eq!(next[0][3], "Old");
    assert!(Client::at(&dirs, "alarmd").call("next", &["x"]).is_err());
    assert!(Client::at(&dirs, "alarmd").call("bogus", &[]).is_err());
}

#[test]
fn a_notification_waits_for_a_panel_that_starts_late() {
    let (root, dirs) = tree();
    write(&dirs, "malva-clock", "timers.conf", &format!("1||60|running|{}\n", now_ms() + 1000));
    let mut rig = start(root, dirs.clone());
    rig.wait_ready(T);
    assert!(eventually(T, || (status(&dirs, "waiting-for-panel") == "1").then_some(())).is_some(), "log:\n{}", rig.log());
    assert_eq!(status(&dirs, "delivered"), "0");

    let fake = panel(&dirs);
    let got = receive(&fake, 1, T);
    assert_eq!(got.len(), 1, "log:\n{}", rig.log());
    assert_eq!((got[0].title.as_str(), got[0].body.as_str()), ("Time's up", "1 min"));
    assert!(eventually(T, || (status(&dirs, "waiting-for-panel") == "0").then_some(())).is_some());
    assert_eq!(status(&dirs, "delivered"), "1");
}

#[test]
fn while_the_clock_app_is_open_the_daemon_stays_out_of_the_way() {
    let (root, dirs) = tree();
    let fake = panel(&dirs);
    write(&dirs, "malva-clock", "timers.conf", &format!("1|Egg|60|running|{}\n", now_ms() + 1000));
    conf(&dirs, "clock-program = fakeclockapp\npoll-seconds = 1\n");
    let mut app = fake_clock_app(&dirs);
    let mut rig = start(root, dirs.clone());
    rig.wait_ready(T);
    assert!(eventually(T, || (status(&dirs, "clock-app-open") == "true").then_some(())).is_some(), "log:\n{}", rig.log());
    assert!(receive(&fake, 1, Duration::from_millis(2500)).is_empty(), "the app rings it, not the daemon");
    let timers = std::fs::read_to_string(dirs.app_data("malva-clock").join("timers.conf")).unwrap();
    assert!(timers.contains("|running|"), "left exactly as it was: {timers}");

    // the app is closed with the timer still running (it never rang): now the daemon does
    app.kill().unwrap();
    app.wait().unwrap();
    let got = receive(&fake, 1, T);
    assert_eq!(got.len(), 1, "log:\n{}", rig.log());
    assert_eq!(got[0].body, "Egg");
}

#[test]
fn sighup_reads_the_switches_again() {
    let (root, dirs) = tree();
    let fake = panel(&dirs);
    write(&dirs, "malva-clock", "timers.conf", &format!("1|Late|60|running|{}\n", now_ms() + 1500));
    conf(&dirs, "clock-timers = false\npoll-seconds = 1\n");
    let mut rig = start(root, dirs.clone());
    rig.wait_ready(T);
    assert!(receive(&fake, 1, Duration::from_millis(2500)).is_empty(), "timers are switched off");
    conf(&dirs, "clock-timers = true\npoll-seconds = 1\n");
    rig.hup();
    let got = receive(&fake, 1, T);
    assert_eq!(got.len(), 1, "log:\n{}", rig.log());
    assert_eq!(got[0].title, "Time's up");
    assert!(rig.log().contains("configuration reloaded"), "{}", rig.log());
}

#[test]
fn a_ring_command_runs_with_the_alarm_sound_and_is_stopped_again() {
    let (root, dirs) = tree();
    let fake = panel(&dirs);
    let out = dirs.home.join("rang");
    write(&dirs, "malva-clock", "timers.conf", &format!("1||60|running|{}\n", now_ms() + 1000));
    // a tiny program that records its argument, then would keep "playing"
    let script = dirs.home.join("ring.sh");
    std::fs::write(&script, format!("#!/bin/sh\necho \"$1\" > {}\nexec sleep 30\n", out.display())).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let settings = dirs.config_file("settings.conf");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "sound.alarm-sound = Chimes\n").unwrap();
    conf(&dirs, &format!("ring-command = {} {{sound}}\nring-seconds = 1\npoll-seconds = 1\n", script.display()));
    let mut rig = start(root, dirs.clone());
    rig.wait_ready(T);
    assert_eq!(receive(&fake, 1, T).len(), 1, "log:\n{}", rig.log());
    assert!(eventually(T, || std::fs::read_to_string(&out).ok().filter(|s| !s.is_empty())).is_some(), "log:\n{}", rig.log());
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "Chimes");
    assert_eq!(status(&dirs, "sounds-started"), "1");
}
