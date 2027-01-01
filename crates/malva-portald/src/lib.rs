//! `malva-portald`: the Malva backend for `xdg-desktop-portal` (`org.freedesktop.impl.portal.desktop.malva` on the session bus).
//!
//! The portal frontend is what apps talk to, sandboxed or not; it hands each request to a backend that knows the desktop. This one
//! offers four portals:
//!
//! * **Settings**: `org.freedesktop.appearance` (`color-scheme`, `accent-color`, `contrast`, `reduced-motion`) and four keys of
//!   `org.gnome.desktop.interface` (`color-scheme`, `text-scaling-factor`, `enable-animations`, `clock-format`), from the Malva
//!   settings (`appearance.*`, `a11y.*`, `locale.clock-24h`), with `SettingChanged` when they change. `appearance.theme = system`
//!   is reported as "no preference".
//! * **Inhibit**: an app that asks to stop the computer from sleeping or going idle gets a logind `block` inhibitor for as long as
//!   its request lives, which `malva-idled` and `malva-powerd` already respect. Holding back a logout or a user switch is not
//!   something this daemon can do and is ignored (said once in the log). `CreateMonitor` reports whether the screen is locked.
//! * **Notification**: handed to `malva-notifyd` through `org.freedesktop.Notifications`, so it gets the same do-not-disturb,
//!   rate limit and backlog as every other notification. Buttons are not offered: nothing can bring a click back to the app.
//! * **Screenshot**: a picture of the whole screen from the compositor's own `shot` command, saved in `Pictures/Screenshots`.
//!   Never while the screen is locked. Programs outside a sandbox (empty app id) get it without being asked, sandboxed ones only
//!   after `consent-command` says yes. `PickColor` answers "no".
//!
//! `malva-ctl` verbs: `status`, `inhibitors` (rows app, what, why).
//!
//! Configuration (`<config>/malva/portald.conf`): `screenshot-host-apps` (`allow`), `screenshot-sandboxed-apps` (`ask`),
//! `consent-command` (a program, with fixed arguments if wanted; it is run as `<command> screenshot <app id>` and its exit status
//! 0 means yes, 1 no; none by default, so sandboxed apps are refused), `consent-timeout-seconds` (60), `screenshot-dir`
//! (`$XDG_PICTURES_DIR/Screenshots`), `compositor-socket`, `bus-address` (the system bus, for tests), `session-bus-address`,
//! `monitor-poll-ms` (1000), `max-inhibits` (128), `max-inhibits-per-app` (32), `max-monitors` (32).
//!
//! Not offered: file chooser, app chooser, print, account, background, camera/microphone/location access, remote desktop, screen
//! cast and colour picking. `malva-portals.conf` sends everything else to the GTK backend when it is installed.

pub mod consent;
pub mod model;
pub mod portal;
pub mod shot;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use malva_bus::{connect, run_loop_with, BusKind, Tick};
use malva_comp::Comp;
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::log_info;
use zbus::blocking::Connection;

use model::{settings_of, Entry, Policy};
use portal::{Inhibit, Notes, Notification, Reap, Req, RequestObj, Screenshot, SessionObj, Settings, BACKEND_NAME, PATH};

pub static SPEC: Spec = Spec {
    name: "portald",
    about: "The Malva desktop portal backend: appearance settings, stay-awake requests, notifications and screenshots.",
    options: &[],
    flags: &[],
};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
pub struct Cfg {
    pub bus_address: Option<String>,
    pub session_bus_address: Option<String>,
    pub compositor_socket: PathBuf,
    pub consent_command: Option<String>,
    pub consent_timeout: Duration,
    pub host_policy: Policy,
    pub sandboxed_policy: Policy,
    pub shot_dir: Option<PathBuf>,
    pub monitor_poll: Duration,
    pub max_inhibits: usize,
    pub max_inhibits_per_app: usize,
    pub max_monitors: usize,
}

impl Cfg {
    pub fn from_conf(c: &malva_core::conf::Conf, dirs: &Dirs) -> Cfg {
        Cfg {
            bus_address: c.get("bus-address").map(str::to_string),
            session_bus_address: c.get("session-bus-address").map(str::to_string),
            compositor_socket: c.get("compositor-socket").map(PathBuf::from).unwrap_or_else(|| dirs.compositor_socket()),
            consent_command: c.get("consent-command").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            consent_timeout: Duration::from_secs(c.u64("consent-timeout-seconds", 60).clamp(1, 600)),
            host_policy: Policy::parse(c.get("screenshot-host-apps").unwrap_or(""), Policy::Allow),
            sandboxed_policy: Policy::parse(c.get("screenshot-sandboxed-apps").unwrap_or(""), Policy::Ask),
            shot_dir: c.get("screenshot-dir").map(PathBuf::from).filter(|p| p.is_absolute()),
            monitor_poll: Duration::from_millis(c.u64("monitor-poll-ms", 1000).clamp(50, 60_000)),
            max_inhibits: c.u64("max-inhibits", 128).clamp(1, 4096) as usize,
            max_inhibits_per_app: c.u64("max-inhibits-per-app", 32).clamp(1, 1024) as usize,
            max_monitors: c.u64("max-monitors", 32).clamp(1, 1024) as usize,
        }
    }
}

pub struct Portal {
    pub cfg: Cfg,
    pub dirs: Dirs,
    /// The connection the portal objects live on. Nothing that waits for an answer is called through it from a method handler.
    pub(crate) serve: Connection,
    /// A second session connection for the calls this daemon makes to other services.
    pub(crate) client: Connection,
    pub(crate) system: Mutex<Option<Connection>>,
    pub(crate) current: Mutex<Vec<Entry>>,
    pub(crate) reqs: Mutex<HashMap<String, Req>>,
    pub(crate) monitors: Mutex<HashMap<String, Option<bool>>>,
    pub(crate) notes: Mutex<Notes>,
    pub(crate) gate: Mutex<()>,
    pub(crate) reap: Mutex<Sender<Reap>>,
    pub(crate) shot_n: AtomicU64,
    pub(crate) warned: Mutex<HashSet<String>>,
}

struct Ctl {
    portal: Arc<Portal>,
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        match req.verb.as_str() {
            "status" => {
                let (inhibitors, requests, sessions, notifications) = self.portal.counts();
                for (k, v) in [("inhibitors", inhibitors), ("requests", requests), ("sessions", sessions), ("notifications", notifications), ("settings", lock(&self.portal.current).len())] {
                    reply.row(&[k.to_string(), v.to_string()]);
                }
                Ok(())
            }
            "inhibitors" => {
                for (app, what, why) in self.portal.inhibitors() {
                    reply.row(&[app, what, why]);
                }
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let cfg = Cfg::from_conf(&ctx.conf, &ctx.dirs);
    let serve = connect(BusKind::Session, cfg.session_bus_address.as_deref()).map_err(|e| format!("there is no session bus to serve the portal on: {e}"))?;
    let client = connect(BusKind::Session, cfg.session_bus_address.as_deref())?;
    let (reap_tx, reap_rx) = channel::<Reap>();
    let portal = Arc::new(Portal {
        cfg: cfg.clone(),
        dirs: ctx.dirs.clone(),
        serve: serve.clone(),
        client,
        system: Mutex::new(None),
        current: Mutex::new(settings_of(&Snapshot::from_dirs(&ctx.dirs))),
        reqs: Mutex::new(HashMap::new()),
        monitors: Mutex::new(HashMap::new()),
        notes: Mutex::new(Notes::default()),
        gate: Mutex::new(()),
        reap: Mutex::new(reap_tx),
        shot_n: AtomicU64::new(0),
        warned: Mutex::new(HashSet::new()),
    });

    let os = serve.object_server();
    os.at(PATH, Settings { portal: portal.clone() }).map_err(|e| e.to_string())?;
    os.at(PATH, Inhibit { portal: portal.clone() }).map_err(|e| e.to_string())?;
    os.at(PATH, Notification { portal: portal.clone() }).map_err(|e| e.to_string())?;
    os.at(PATH, Screenshot { portal: portal.clone() }).map_err(|e| e.to_string())?;
    // not queued: when another backend already has the name, the portal frontend is talking to it, and this one has no work
    match serve.request_name_with_flags(BACKEND_NAME, zbus::fdo::RequestNameFlags::DoNotQueue.into()) {
        Ok(zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner) => {}
        Ok(other) => return Err(format!("another program already provides {BACKEND_NAME} ({other})")),
        Err(zbus::Error::NameTaken) => return Err(format!("another program already provides {BACKEND_NAME}")),
        Err(e) => return Err(format!("cannot take the name {BACKEND_NAME}: {e}")),
    }

    // objects are taken away a moment after the method that closed them has returned
    let reaper = {
        let serve = serve.clone();
        std::thread::Builder::new()
            .name("reaper".into())
            .spawn(move || {
                while let Ok(r) = reap_rx.recv() {
                    std::thread::sleep(Duration::from_millis(30));
                    let os = serve.object_server();
                    let _ = match &r {
                        Reap::Request(h) => os.remove::<RequestObj, _>(h.as_str()),
                        Reap::Session(h) => os.remove::<SessionObj, _>(h.as_str()),
                    };
                }
            })
            .map_err(|e| e.to_string())?
    };

    // whether the screen is locked, for the sessions that ask
    let monitor = {
        let (p, waker) = (portal.clone(), ctx.waker.clone());
        let sock = cfg.compositor_socket.clone();
        let poll = cfg.monitor_poll;
        std::thread::Builder::new()
            .name("monitor".into())
            .spawn(move || {
                while !waker.is_shutdown() {
                    if p.has_monitors() {
                        if let Ok(i) = Comp::new(sock.clone()).with_timeout(Duration::from_secs(2)).info() {
                            p.monitor_tick(i.locked);
                        }
                        let mut waited = Duration::ZERO;
                        while waited < poll && !waker.is_shutdown() {
                            std::thread::sleep(Duration::from_millis(25));
                            waited += Duration::from_millis(25);
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            })
            .map_err(|e| e.to_string())?
    };

    let (poke_tx, poke_rx) = channel::<()>();
    malva_core::settings::follow(&ctx.dirs, &["appearance.", "a11y.", "locale."], poke_tx).map_err(|e| e.to_string())?;

    let _server = ctx.serve(Arc::new(Ctl { portal: portal.clone() })).map_err(|e| format!("cannot serve {}: {e}", ctx.socket().display()))?;
    ctx.ready(&format!("portal backend {BACKEND_NAME}"));

    run_loop_with(&ctx.waker, &poke_rx, Duration::from_secs(30), Duration::from_millis(100), |tick| match tick {
        Tick::Reload => log_info!("the configuration is read when the daemon starts"),
        _ => portal.set_settings(settings_of(&Snapshot::from_dirs(&portal.dirs))),
    });

    // leave nothing behind: end the inhibitors, remove the objects, and let go of the cycle between them and the portal
    let handles: Vec<String> = lock(&portal.reqs).drain().map(|(h, _)| h).collect();
    let sessions: Vec<String> = lock(&portal.monitors).drain().map(|(h, _)| h).collect();
    let os = serve.object_server();
    for h in &handles {
        let _ = os.remove::<RequestObj, _>(h.as_str());
    }
    for h in &sessions {
        let _ = os.remove::<SessionObj, _>(h.as_str());
    }
    let _ = os.remove::<Settings, _>(PATH);
    let _ = os.remove::<Inhibit, _>(PATH);
    let _ = os.remove::<Notification, _>(PATH);
    let _ = os.remove::<Screenshot, _>(PATH);
    let _ = monitor.join();
    drop(portal);
    drop(reaper);
    Ok(())
}

