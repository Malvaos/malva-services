//! `malva-sessiond`: starts the Malva services when you log in, restarts them when they crash, and stops them in the reverse
//! order when you log out. It is for systems without systemd; with systemd, use the `malva-*.service` units instead (and do not
//! run both).
//!
//! * The services are `settingsd`, `notifyd` (after settingsd), `alarmd` (after notifyd), `trashd`, `searchd`, `clipd`,
//!   `thumbd`, `powerd`, `netd`, `btd`, `audiod`, `displayd` and `mountd` (all after settingsd), `idled` (after displayd and
//!   powerd, which it asks to dim, blank and suspend) and `portald` (after notifyd, which shows its notifications). The ones
//!   that need the compositor or a system service (`displayd`, `idled`, `netd`, ...) wait for it themselves and show "not
//!   available" until it is there, so no service has to come after the compositor. A service is started once the ones it comes
//!   after are ready (they say so with `READY=1`, the same sd_notify message systemd uses) or have given up; one that says
//!   nothing is treated as ready after `start-timeout`.
//! * A service that dies is started again after 0.5 s, 1 s, 2 s ... (at most 30 s); one that dies more than `max-restarts` times
//!   within a minute is given up on (state `failed`) until `start NAME`. A service that stays up for a minute starts afresh.
//! * Each service's log output is copied to this daemon's log with its name in front, and the last 200 lines are kept for `logs`.
//! * If this daemon is killed the services get SIGTERM from the kernel (they do not outlive the session).
//!
//! `malva-ctl` verbs: `status` (one row per service: name, state, pid, restarts, uptime seconds, last exit, status text,
//! `after`), `start|stop|restart NAME`, `reload [NAME]` (SIGHUP), `logs NAME [LINES]`, `shutdown`.
//!
//! Configuration (`<config>/malva/sessiond.conf`): `bin-dir` (repeated; where to find `malva-*` programs; the folder of this
//! program and then `PATH` are tried after; `strict-bin-dirs = true` looks only in `bin-dir`), `disable` (repeated; a service not to start), `arg.NAME` (extra command-line
//! arguments for that service, split on spaces), `start-timeout` (10 s), `stop-timeout` (5 s), `max-restarts` (5).
//!
//! No watchdog: nothing here can tell a hung service from a busy one, so a hung service is not restarted.

pub mod sup;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::service::{Ctx, Spec};
use malva_core::signals::{Wake, Waker};
use malva_core::{log_info, log_warn};

use sup::{default_defs, Limits, Supervisor};

pub static SPEC: Spec = Spec {
    name: "sessiond",
    about: "The Malva session supervisor: starts the Malva services in order, restarts them when they crash, stops them cleanly.",
    options: &[],
    flags: &[],
};

struct Ctl {
    sup: Arc<Supervisor>,
    waker: Arc<Waker>,
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        match req.verb.as_str() {
            "status" => {
                for r in self.sup.rows() {
                    reply.row(&[
                        r.name,
                        r.state.name().to_string(),
                        r.pid.map_or_else(|| "-".to_string(), |p| p.to_string()),
                        r.restarts.to_string(),
                        r.uptime.map_or_else(|| "-".to_string(), |u| u.to_string()),
                        if r.last_exit.is_empty() { "-".to_string() } else { r.last_exit },
                        if r.status.is_empty() { "-".to_string() } else { r.status },
                        if r.after.is_empty() { "-".to_string() } else { r.after.join(",") },
                    ]);
                }
                Ok(())
            }
            "start" => self.sup.start(req.need(0, "a service name")?),
            "stop" => self.sup.stop(req.need(0, "a service name")?),
            "restart" => self.sup.restart(req.need(0, "a service name")?),
            "reload" => {
                for n in self.sup.reload(req.arg(0))? {
                    reply.row(&[n]);
                }
                Ok(())
            }
            "logs" => {
                let n = req.arg(1).map_or(Ok(50), |a| a.parse().map_err(|_| "logs needs a number of lines".to_string()))?;
                for l in self.sup.logs(req.need(0, "a service name")?, n)? {
                    reply.row(&[l]);
                }
                Ok(())
            }
            "shutdown" => {
                self.waker.shutdown();
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }
}

fn limits_from(conf: &malva_core::conf::Conf) -> Limits {
    let d = Limits::default();
    Limits {
        start_timeout: Duration::from_secs(conf.u64("start-timeout", d.start_timeout.as_secs()).clamp(1, 600)),
        stop_timeout: Duration::from_secs(conf.u64("stop-timeout", d.stop_timeout.as_secs()).clamp(1, 600)),
        max_restarts: conf.u64("max-restarts", d.max_restarts as u64).clamp(1, 1000) as usize,
        ..d
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let conf = &ctx.conf;
    let mut defs = default_defs();
    for d in &mut defs {
        if let Some(a) = conf.get(&format!("arg.{}", d.name)) {
            d.args = a.split_whitespace().map(str::to_string).collect();
        }
    }
    let disabled: Vec<String> = conf.get_all("disable").into_iter().map(str::to_string).collect();
    for n in &disabled {
        if !defs.iter().any(|d| &d.name == n) {
            log_warn!("`disable = {n}`: there is no service called that");
        }
    }
    let mut bin_dirs: Vec<PathBuf> = conf.get_all("bin-dir").into_iter().map(PathBuf::from).collect();
    let strict = conf.bool("strict-bin-dirs", false);
    if !strict {
        if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)) {
            bin_dirs.push(dir);
        }
    }
    let sock_dir = ctx.dirs.socket_dir();
    malva_core::fsutil::private_dir(&sock_dir).map_err(|e| format!("cannot create {}: {e}", sock_dir.display()))?;
    let sup = Arc::new(Supervisor::new(defs, &disabled, limits_from(conf), bin_dirs, !strict, sock_dir)?);
    let server = ctx
        .serve(Arc::new(Ctl { sup: sup.clone(), waker: ctx.waker.clone() }))
        .map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready("supervising the Malva services");
    loop {
        sup.tick();
        match ctx.waker.wait(Duration::from_millis(100)) {
            Wake::Shutdown => break,
            Wake::Reload => {
                log_info!("reloading: sending SIGHUP to the services");
                let _ = sup.reload(None);
            }
            Wake::Timeout => {}
        }
    }
    malva_core::sdnotify::stopping();
    log_info!("stopping the services");
    sup.stop_all();
    server.join();
    Ok(())
}
