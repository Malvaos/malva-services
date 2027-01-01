//! `malva-notifyd`: the notification service.
//!
//! Programs that use `libnotify` or `notify-send` talk to `org.freedesktop.Notifications` on the session bus. The Malva panel
//! owns the notification centre and listens on a plain socket (`malva-notify/1`), so this daemon takes the bus name, turns each
//! `Notify` call into one datagram for the panel, and answers the rest of the interface (`CloseNotification`,
//! `GetCapabilities`, `GetServerInformation`, `NotificationClosed`).
//!
//! It also keeps what the panel misses while it is not running (the last 50, in order), drops identical notifications that
//! repeat within a second and holds back an app that sends more than 30 in 10 seconds (critical ones are exempt).
//!
//! `malva-ctl` verbs: `status`.
//!
//! Configuration (`<config>/malva/notifyd.conf`): `panel-socket`, `bus-address` (for tests; the session bus otherwise),
//! `default-timeout-ms`, `max-backlog`, `rate-burst`, `rate-window-seconds`, `dedupe-window-ms`. SIGHUP re-reads them.

pub mod core;
pub mod dbus;
pub mod text;

use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::service::{Ctx, Spec};
use malva_core::signals::Wake;
use malva_core::{log_info, log_warn};

use crate::core::{Config, Core};

pub static SPEC: Spec = Spec {
    name: "notifyd",
    about: "The Malva notification service: answers org.freedesktop.Notifications on D-Bus and hands every notification to the panel.",
    options: &[],
    flags: &[],
};

struct Ctl {
    core: Arc<Mutex<Core>>,
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        match req.verb.as_str() {
            "status" => {
                let c = dbus::lock(&self.core);
                let s = c.stats;
                for (k, v) in [
                    ("received", s.received),
                    ("delivered", s.delivered),
                    ("queued-ever", s.queued),
                    ("waiting-for-panel", c.backlog_len() as u64),
                    ("dropped-queue-full", s.backlog_overflow),
                    ("identical-repeats", s.deduped),
                    ("rate-limited", s.rate_limited),
                    ("empty", s.empty),
                    ("open", c.live_count() as u64),
                ] {
                    reply.row(&[k, &v.to_string()]);
                }
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }
}

fn panel_socket(ctx: &Ctx) -> PathBuf {
    ctx.conf.get("panel-socket").map(PathBuf::from).unwrap_or_else(|| ctx.dirs.panel_socket())
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let panel = panel_socket(ctx);
    let core = Arc::new(Mutex::new(Core::new(panel.clone(), Config::from_conf(&ctx.conf))));
    let (sig_tx, sig_rx) = channel::<(u32, u32)>();

    let builder = match ctx.conf.get("bus-address") {
        Some(a) => zbus::blocking::connection::Builder::address(a),
        None => zbus::blocking::connection::Builder::session(),
    }
    .map_err(|e| format!("cannot reach the session bus: {e}"))?;
    let conn = builder
        .serve_at(dbus::PATH, dbus::Notifications { core: core.clone(), signals: sig_tx.clone() })
        .and_then(|b| b.build())
        .map_err(|e| format!("cannot use the session bus: {e}"))?;
    // DoNotQueue: if another daemon owns the name we must fail, not wait in the queue and pretend to be the server
    conn.request_name_with_flags(dbus::NAME, zbus::fdo::RequestNameFlags::DoNotQueue.into()).map_err(|e| match e {
        zbus::Error::NameTaken => format!(
            "another program already owns {} on the session bus (another notification daemon is running); stop it first",
            dbus::NAME
        ),
        e => format!("cannot take {} on the session bus: {e}", dbus::NAME),
    })?;

    let server =
        ctx.serve(Arc::new(Ctl { core: core.clone() })).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready(&format!("serving {} for {}", dbus::NAME, panel.display()));

    // The one thread that emits signals: closes asked for over D-Bus, and notifications whose time ran out.
    let mut last_tick = Instant::now();
    loop {
        match sig_rx.recv_timeout(Duration::from_millis(200)) {
            Ok((id, reason)) => {
                if let Err(e) = dbus::emit_closed(&conn, id, reason) {
                    log_warn!("cannot send NotificationClosed for {id}: {e}");
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        match ctx.waker.wait(Duration::ZERO) {
            Wake::Shutdown => break,
            Wake::Reload => {
                dbus::lock(&core).set_config(Config::from_conf(&ctx.load_conf()));
                log_info!("configuration reloaded");
            }
            Wake::Timeout => {}
        }
        if last_tick.elapsed() >= Duration::from_millis(500) {
            last_tick = Instant::now();
            let expired = dbus::lock(&core).tick(Instant::now());
            for id in expired {
                if let Err(e) = dbus::emit_closed(&conn, id, dbus::REASON_EXPIRED) {
                    log_warn!("cannot send NotificationClosed for {id}: {e}");
                }
            }
        }
    }
    // let the bus name go before the socket: clients then see "no owner" rather than a daemon that does not answer
    drop(conn);
    server.join();
    Ok(())
}
