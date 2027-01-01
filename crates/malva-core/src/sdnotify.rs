//! Telling systemd (or `malva-sessiond`, which speaks the same protocol) that the service is ready and alive.
//!
//! The manager passes a datagram socket in `$NOTIFY_SOCKET`; `READY=1` says start-up is over, `STATUS=` is shown by
//! `systemctl status`, and when the unit has `WatchdogSec=` a `WATCHDOG=1` has to arrive at least that often.

use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::signals::Waker;

/// Sends `msg` to the socket named by `path` (a leading `@` means a Linux abstract socket).
pub fn notify_to(path: &str, msg: &str) -> io::Result<()> {
    let sock = UnixDatagram::unbound()?;
    sock.set_write_timeout(Some(Duration::from_millis(500)))?;
    if let Some(name) = path.strip_prefix('@') {
        let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
        sock.send_to_addr(msg.as_bytes(), &addr)?;
    } else {
        sock.send_to(msg.as_bytes(), path)?;
    }
    Ok(())
}

/// Sends `msg` to `$NOTIFY_SOCKET`. False when there is none (the service was started by hand) or the send failed.
pub fn notify(msg: &str) -> bool {
    match std::env::var("NOTIFY_SOCKET") {
        Ok(p) if !p.is_empty() => notify_to(&p, msg).is_ok(),
        _ => false,
    }
}

pub fn ready(status: &str) -> bool {
    notify(&format!("READY=1\nSTATUS={}", one_line(status)))
}

pub fn status(status: &str) -> bool {
    notify(&format!("STATUS={}", one_line(status)))
}

pub fn stopping() -> bool {
    notify("STOPPING=1")
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

/// How often to send `WATCHDOG=1`: half of `$WATCHDOG_USEC`, and only when the watchdog is meant for this process.
pub fn watchdog_interval() -> Option<Duration> {
    let usec: u64 = std::env::var("WATCHDOG_USEC").ok()?.parse().ok()?;
    if let Ok(pid) = std::env::var("WATCHDOG_PID") {
        if pid.parse::<u32>().ok()? != std::process::id() {
            return None;
        }
    }
    (usec > 0).then(|| Duration::from_micros(usec / 2))
}

/// Starts the thread that keeps the watchdog fed until shutdown. `None` when no watchdog is set.
pub fn spawn_watchdog(waker: Arc<Waker>) -> Option<JoinHandle<()>> {
    let every = watchdog_interval()?;
    std::thread::Builder::new()
        .name("watchdog".into())
        .spawn(move || loop {
            notify("WATCHDOG=1");
            if waker.wait_shutdown(every) {
                return;
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_reaches_a_path_socket() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("notify");
        let rx = UnixDatagram::bind(&p).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        notify_to(p.to_str().unwrap(), "READY=1\nSTATUS=up").unwrap();
        let mut buf = [0u8; 256];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1\nSTATUS=up");
    }

    #[test]
    fn a_message_reaches_an_abstract_socket() {
        let name = format!("malva-core-test-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let rx = UnixDatagram::bind_addr(&addr).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        notify_to(&format!("@{name}"), "WATCHDOG=1").unwrap();
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"WATCHDOG=1");
    }

    #[test]
    fn status_text_stays_on_one_line() {
        assert_eq!(one_line("a\nb\r\nc"), "a b  c");
    }

    #[test]
    fn no_manager_means_false() {
        // NOTIFY_SOCKET is not set in the test environment
        if std::env::var_os("NOTIFY_SOCKET").is_none() {
            assert!(!ready("x"));
        }
    }
}
