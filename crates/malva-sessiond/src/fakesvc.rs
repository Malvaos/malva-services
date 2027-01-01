//! A stand-in for a Malva service, used only by the supervisor's tests (do not install it). It is run under a service's name (a symlink), and
//! does what `<state>/fake/<name>.mode` says: `ok` (ready, then wait), `crash` (exit 3 at once), `crash-late` (ready, exit 4
//! after 300 ms), `silent` (never says it is ready), `deaf` (ignores SIGTERM) or `sleepy` (ready after 800 ms). It records
//! each start in `<state>/fake/<name>.log` ("start", "term", "hup") so a test can see what happened and in what order.

use std::io::Write;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static TERM: AtomicBool = AtomicBool::new(false);
static HUP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: i32) {
    TERM.store(true, Ordering::SeqCst);
}
extern "C" fn on_hup(_: i32) {
    HUP.store(true, Ordering::SeqCst);
}

fn main() {
    let exe = std::env::args().next().unwrap_or_default();
    let name = exe.rsplit('/').next().unwrap_or("fake").trim_start_matches("malva-").to_string();
    let state = PathBuf::from(std::env::var("XDG_STATE_HOME").expect("XDG_STATE_HOME")).join("fake");
    let mode = std::fs::read_to_string(state.join(format!("{name}.mode"))).unwrap_or_else(|_| "ok".into());
    let mode = mode.trim();
    let note = |line: &str| {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(state.join(format!("{name}.log"))) {
            let _ = writeln!(f, "{t} {line}");
        }
    };
    let say = |msg: &str| {
        if let Some(p) = std::env::var_os("NOTIFY_SOCKET") {
            if let Ok(s) = UnixDatagram::unbound() {
                let _ = s.send_to(msg.as_bytes(), p);
            }
        }
    };
    // SAFETY: plain signal handlers that only store into atomics.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as extern "C" fn(i32) as usize);
        libc::signal(libc::SIGHUP, on_hup as extern "C" fn(i32) as usize);
        if mode == "deaf" {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }
    note("start");
    eprintln!("hello from {name} ({mode})");
    match mode {
        "crash" => std::process::exit(3),
        "silent" => {}
        "sleepy" => {
            std::thread::sleep(Duration::from_millis(800));
            say("READY=1\nSTATUS=late but here");
        }
        _ => say("READY=1\nSTATUS=fine"),
    }
    let t0 = std::time::Instant::now();
    loop {
        if TERM.load(Ordering::SeqCst) {
            note("term");
            say("STOPPING=1");
            return;
        }
        if HUP.swap(false, Ordering::SeqCst) {
            note("hup");
        }
        if mode == "crash-late" && t0.elapsed() > Duration::from_millis(300) {
            std::process::exit(4);
        }
        if t0.elapsed() > Duration::from_secs(90) {
            // A test that died must not leave a program that ignores SIGTERM running for ever.
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
