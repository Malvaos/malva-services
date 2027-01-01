//! `malva-idled`: what happens when nobody uses the computer, and the one place that starts the lock screen.
//!
//! * **The chain.** The compositor reports whether there was input within an idle time that this daemon sets
//!   (`idle-timeout`, the smallest of the stages' times). The stages are `session.idle-dim-seconds` (asks `malva-displayd` to
//!   `dim`), `session.idle-blank-seconds` (`blank`), `session.idle-lock-seconds` (starts the lock screen) and the suspend
//!   time of `power.sleep-on-battery-minutes` or `power.sleep-on-ac-minutes`, whichever matches the power source (asks
//!   `malva-powerd` to `suspend`). 0 means never. Input takes the dim and the blank back (`restore`).
//! * **Staying awake.** The chain stops, and a dim is taken back, while anything asks for the screen to stay on: a window with
//!   a Wayland idle inhibitor (the compositor reports it), a program using `org.freedesktop.ScreenSaver.Inhibit` on the session
//!   bus (this daemon provides that interface), or a `systemd-inhibit --what=idle` of the same user.
//! * **Locking.** `lock` starts the lock screen program (`lock-command`, default `malva-lock`) and answers when the compositor
//!   says the session is locked, so `malva-powerd` can lock before the computer goes to sleep. `loginctl lock-session` (logind's
//!   `Lock` signal on this session) and `org.freedesktop.ScreenSaver.Lock` start it too. Only one lock screen runs at a time.
//!
//! `malva-ctl` verbs: `status`, `lock` (waits up to `lock-wait-seconds`), `inhibitors`, `refresh`, and `watch` (events
//! `compositor yes|no`, `idle yes|no`, `stage dim|blank|lock|suspend|none`, `locked yes|no`, `inhibited yes|no`; a new watcher
//! first gets all five as they stand).
//!
//! Configuration (`<config>/malva/idled.conf`): `lock-command` (`malva-lock`), `lock-wait-seconds` (5), `compositor-socket`,
//! `bus-address` (the system bus, for tests), `session-bus-address`, `poll-seconds` (1), `refresh-gap-ms` (100),
//! `command-timeout-seconds` (2).
//!
//! Notes and limits: the compositor documents an `idle_changed` event but does not send it, so this daemon looks at the
//! compositor's `info` every second (a stage can be up to a second late). After an inhibitor ends while nobody has touched the
//! computer, the chain starts again from the first stage, so locking and suspending come later than the settings say. There is
//! no reset on resume from suspend (the next input starts the chain again).
//!
//! Tested against a stand-in compositor with replies captured from the real one, a fake logind, fake displayd and powerd
//! services and a private session bus; the idle flag was also checked against the real compositor.

pub mod locker;
pub mod model;
pub mod saver;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use malva_bus::{call_ret, connect, has_owner, pump, run_loop_with, signal_rule, BusKind, Hub, Target, Tick};
use malva_comp::Comp;
use malva_core::ctl::{unknown, Client, Handler, Reply, Request};
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::{log_info, log_warn};
use zbus::blocking::Connection;

use locker::{Locker, Started};
use model::*;
use saver::{Hooks, Registry, ScreenSaver};

pub static SPEC: Spec = Spec {
    name: "idled",
    about: "The Malva idle service: dim, blank, lock and suspend when idle; starts the lock screen; honours stay-awake requests.",
    options: &[],
    flags: &[],
};

const LOGIN: &str = "org.freedesktop.login1";

/// How often the compositor is asked whether input came, while the screen is idle.
const INPUT_LOOK: Duration = Duration::from_millis(200);

/// The least time between two restarts of a lock screen that is missing while the session is locked.
const RECOVER_GAP: Duration = Duration::from_secs(3);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn yn(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

#[derive(Clone)]
struct Cfg {
    bus_address: Option<String>,
    session_bus_address: Option<String>,
    compositor: Option<PathBuf>,
    lock_command: Vec<String>,
    lock_wait: Duration,
    poll: Duration,
    gap: Duration,
    timeout: Duration,
}

impl Cfg {
    fn from_conf(c: &malva_core::conf::Conf) -> Cfg {
        let command = c.string("lock-command", "malva-lock");
        Cfg {
            bus_address: c.get("bus-address").map(str::to_string),
            session_bus_address: c.get("session-bus-address").map(str::to_string),
            compositor: c.get("compositor-socket").map(PathBuf::from),
            lock_command: parse_command(&command).unwrap_or_else(|_| vec!["malva-lock".into()]),
            lock_wait: Duration::from_secs(c.u64("lock-wait-seconds", 5).clamp(1, 60)),
            poll: Duration::from_secs(c.u64("poll-seconds", 1).clamp(1, 600)),
            gap: Duration::from_millis(c.u64("refresh-gap-ms", 100).clamp(0, 10_000)),
            timeout: Duration::from_secs(c.u64("command-timeout-seconds", 2).clamp(1, 30)),
        }
    }
}

struct Core {
    cfg: Mutex<Cfg>,
    dirs: Dirs,
    hub: Arc<Hub<IdleState>>,
    poke: Sender<()>,
    prev: Mutex<IdleState>,
    chain: Mutex<Chain>,
    last_plan: Mutex<Option<Plan>>,
    /// What the compositor was last given as its idle timeout (`None`: never, or it went away since).
    sent: Mutex<Option<Option<u64>>>,
    locker: Locker,
    /// The chain is running (the compositor said idle): input must be noticed quickly, so a fast look is on.
    watching: AtomicBool,
    /// When a lock screen was last started because the session was locked with none running.
    recovered: Mutex<Option<Instant>>,
    /// The compositor said "locked" while the lock screen program that was started last was running.
    lock_seen: AtomicBool,
    registry: Arc<Mutex<Registry>>,
    /// logind `Lock` signals and `ScreenSaver.Lock` calls not yet acted on.
    lock_requests: Arc<AtomicU64>,
    system_bus: Mutex<Option<Connection>>,
    session_bus: Mutex<Option<Connection>>,
    lock_listener: Mutex<bool>,
    inhibitors: Mutex<Vec<Vec<String>>>,
    reported: Mutex<HashSet<String>>,
    op: Mutex<()>,
}

impl Core {
    fn cfg(&self) -> Cfg {
        lock(&self.cfg).clone()
    }

    fn comp(&self) -> Comp {
        let cfg = self.cfg();
        Comp::new(cfg.compositor.clone().unwrap_or_else(|| self.dirs.compositor_socket())).with_timeout(cfg.timeout)
    }

    fn report(&self, key: &str, msg: &str) {
        if lock(&self.reported).insert(key.to_string()) {
            log_warn!("{msg}");
        }
    }

    fn ok(&self, key: &str) {
        lock(&self.reported).remove(key);
    }

    /// A lock screen is running: one this daemon started, or one it did not (it holds the lock file).
    fn lock_screen_alive(&self) -> bool {
        self.locker.running() || locker::held_by_another(&self.dirs.lock_screen_lock())
    }

    fn start_lock(&self) -> Result<(), String> {
        if locker::held_by_another(&self.dirs.lock_screen_lock()) {
            return Ok(());
        }
        match self.locker.start(&self.cfg().lock_command)? {
            Started::Spawned => {
                self.lock_seen.store(false, Ordering::SeqCst);
                log_info!("started the lock screen")
            }
            Started::Running => {}
        }
        Ok(())
    }

    /// The `lock` verb: start the lock screen and answer once the compositor says the session is locked.
    fn lock_and_wait(&self) -> Result<String, String> {
        let cfg = self.cfg();
        let comp = self.comp();
        let info = comp.info().map_err(|e| format!("cannot lock the screen: {e}"))?;
        if info.locked {
            return Ok("already locked".into());
        }
        self.start_lock()?;
        let end = Instant::now() + cfg.lock_wait;
        loop {
            std::thread::sleep(Duration::from_millis(40));
            if comp.info().map(|i| i.locked).unwrap_or(false) {
                self.lock_seen.store(true, Ordering::SeqCst);
                let _ = self.poke.send(());
                return Ok("locked".into());
            }
            if !self.lock_screen_alive() {
                let st = self.locker.ended().or_else(|| self.locker.last_end()).unwrap_or_else(|| "no status".into());
                return Err(format!("the lock screen ended ({st}) before the session was locked"));
            }
            if Instant::now() > end {
                return Err(format!("the lock screen did not lock the session within {} seconds", cfg.lock_wait.as_secs()));
            }
        }
    }

    fn system(&self) -> Option<Connection> {
        let mut slot = lock(&self.system_bus);
        if slot.is_none() {
            match connect(BusKind::System, self.cfg().bus_address.as_deref()) {
                Ok(c) => {
                    self.ok("system-bus");
                    *slot = Some(c);
                }
                Err(e) => {
                    self.report("system-bus", &format!("{e}: logind's lock requests and idle inhibitors are not heard"));
                    return None;
                }
            }
        }
        slot.clone()
    }

    /// Listens for `loginctl lock-session` (the `Lock` signal of this session) once logind can be reached.
    fn ensure_lock_listener(&self) {
        let mut listening = lock(&self.lock_listener);
        if *listening {
            return;
        }
        let Some(conn) = self.system() else { return };
        let t = Target::new(LOGIN, "/org/freedesktop/login1", "org.freedesktop.login1.Manager");
        let path: zbus::zvariant::OwnedObjectPath = match call_ret(&conn, &t, "GetSessionByPID", &(std::process::id(),)) {
            Ok(p) => p,
            Err(e) => {
                self.report("session", &format!("cannot find this login session ({e}): `loginctl lock-session` will not lock the screen"));
                return;
            }
        };
        let rule = match signal_rule(Some(LOGIN), Some(path.as_str()), Some("org.freedesktop.login1.Session"), Some("Lock")) {
            Ok(r) => r,
            Err(e) => {
                self.report("session", &e);
                return;
            }
        };
        let (poke, counter) = (self.poke.clone(), self.lock_requests.clone());
        match pump(&conn, rule, move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            poke.send(()).is_ok()
        }) {
            Ok(_) => {
                self.ok("session");
                *listening = true;
            }
            Err(e) => self.report("session", &e),
        }
    }

    /// The idle blockers logind knows about, as (who, why).
    fn logind_blockers(&self) -> Vec<(String, String)> {
        let Some(conn) = self.system() else { return Vec::new() };
        let t = Target::new(LOGIN, "/org/freedesktop/login1", "org.freedesktop.login1.Manager");
        match call_ret::<_, Vec<(String, String, String, String, u32, u32)>>(&conn, &t, "ListInhibitors", &()) {
            Ok(list) => {
                self.ok("inhibitors");
                idle_blockers(&list, malva_core::paths::uid(), std::process::id())
            }
            Err(e) => {
                if matches!(e, malva_bus::Error::Local(_)) {
                    *lock(&self.system_bus) = None;
                    *lock(&self.lock_listener) = false;
                }
                self.report("inhibitors", &format!("cannot ask logind for idle inhibitors ({e}): those are not heard"));
                Vec::new()
            }
        }
    }

    fn on_battery(&self) -> Option<bool> {
        let rows = Client::at(&self.dirs, "powerd").with_timeout(self.cfg().timeout).call("status", &[]).ok()?;
        rows.iter().find(|r| r[0] == "on-battery").map(|r| r[1] == "yes")
    }

    /// Asks another Malva service to do something; a service that is not running is said once.
    fn ask(&self, service: &str, verb: &str, what: &str) {
        let key = format!("{service}-{verb}");
        match Client::at(&self.dirs, service).with_timeout(self.cfg().timeout).call(verb, &[]) {
            Ok(_) => {
                self.ok(&key);
                self.ok(&format!("{service}-away"));
            }
            // one mention per service, whichever of its verbs was wanted first
            Err(e) if e.is_unreachable() => self.report(&format!("{service}-away"), &format!("{service} is not running, so the screen cannot {what}")),
            Err(e) => self.report(&key, &format!("{service} refused to {verb}: {e}")),
        }
    }

    fn perform(&self, acts: Vec<Act>) {
        for act in acts {
            match act {
                Act::Fire(Stage::Dim) => self.ask("displayd", "dim", "dim"),
                Act::Fire(Stage::Blank) => self.ask("displayd", "blank", "go blank"),
                // starting is harmless while a lock screen runs; when the session is locked and none does (it crashed), this
                // brings one back
                Act::Fire(Stage::Lock) => match self.start_lock() {
                    Ok(()) => self.ok("lock"),
                    Err(e) => self.report("lock", &e),
                },
                Act::Fire(Stage::Suspend) => self.ask("powerd", "suspend", "go to sleep"),
                Act::Wake => self.ask("displayd", "restore", "come back"),
            }
        }
    }

    /// One look at everything: the compositor, the settings, the requests to stay awake; then the chain.
    fn tick(&self) {
        let _g = lock(&self.op);
        let snap = Snapshot::from_dirs(&self.dirs);
        self.ensure_lock_listener();

        let info = self.comp().info();
        let up = info.is_ok();
        let (idled, locked, comp_inhibited) = info.as_ref().map(|i| (i.idled, i.locked, i.idle_inhibited)).unwrap_or((false, false, false));
        if locked {
            self.lock_seen.store(true, Ordering::SeqCst);
        }
        if let Some(st) = self.locker.ended() {
            // after the session was unlocked the lock screen program quits: that is how it should end
            if self.lock_seen.load(Ordering::SeqCst) {
                log_info!("the lock screen ended ({st})");
            } else {
                self.report("lock-ended", &format!("the lock screen ended ({st}) without locking the session"));
            }
        }
        if self.lock_requests.swap(0, Ordering::SeqCst) > 0 && up {
            if let Err(e) = self.start_lock() {
                self.report("lock", &e);
            }
        }
        // The session is locked and nothing shows the password box (the lock screen crashed, or was killed): the screen stays
        // locked and black, so another one is started. Not more than once in a few seconds, in case it crashes at once.
        if up && locked && !self.lock_screen_alive() {
            let mut last = lock(&self.recovered);
            if last.map(|t| t.elapsed() >= RECOVER_GAP).unwrap_or(true) {
                *last = Some(Instant::now());
                log_warn!("the session is locked but no lock screen is running: starting it again");
                if let Err(e) = self.start_lock() {
                    self.report("lock", &e);
                }
            }
        }

        // who is asking for the screen to stay awake
        let session = lock(&self.session_bus).clone();
        if let Some(conn) = &session {
            // never hold the list while asking the bus: a request that arrives meanwhile waits for the list, and the answer
            // comes through the very connection that is waiting
            let senders = lock(&self.registry).senders();
            let dead: Vec<String> = senders.into_iter().filter(|name| !has_owner(conn, name)).collect();
            let gone = if dead.is_empty() { 0 } else { lock(&self.registry).drop_senders(&dead) };
            if gone > 0 {
                log_info!("{gone} request(s) to keep the screen awake ended with their program");
            }
        }
        let mut rows: Vec<Vec<String>> = Vec::new();
        if comp_inhibited {
            rows.push(vec!["wayland".into(), "a window".into(), "asked for the screen to stay on".into()]);
        }
        for (who, why) in self.logind_blockers() {
            rows.push(vec!["logind".into(), who, why]);
        }
        for i in lock(&self.registry).list() {
            rows.push(vec!["screensaver".into(), i.app.clone(), i.reason.clone()]);
        }
        let inhibited = !rows.is_empty();
        *lock(&self.inhibitors) = rows;

        // the plan, and what the compositor is told
        let on_bat = suspend_depends_on_power(&snap).then(|| self.on_battery()).flatten();
        let plan = Plan::from_settings(&snap, suspend_minutes(&snap, on_bat));
        let want = plan.compositor_timeout_ms();
        let mut acts = Vec::new();
        if !up {
            // the compositor is gone: whatever was dimmed is given back, and it is told its timeout again when it returns
            acts.extend(lock(&self.chain).reset());
            *lock(&self.sent) = None;
        } else {
            // a changed plan is simply counted against: the stages that are due by the new times fire
            *lock(&self.last_plan) = Some(plan);
            if *lock(&self.sent) != Some(want) {
                let cmd = match want {
                    Some(ms) => format!("idle-timeout {ms}"),
                    None => "idle-timeout off".to_string(),
                };
                match self.comp().call(&cmd) {
                    Ok(_) => {
                        self.ok("timeout");
                        *lock(&self.sent) = Some(want);
                        acts.extend(lock(&self.chain).reset());
                    }
                    Err(e) => self.report("timeout", &format!("the compositor refused `{cmd}`: {e}")),
                }
            }
            if let Some(Some(ms)) = *lock(&self.sent) {
                acts.extend(lock(&self.chain).step(Instant::now(), &plan, ms, idled, inhibited));
            }
        }
        self.perform(acts);

        self.watching.store(lock(&self.chain).active(), Ordering::SeqCst);
        let state = IdleState { comp: up, idle: idled, locked, inhibited, stage: lock(&self.chain).stage(), timeout_ms: lock(&self.sent).flatten() };
        let mut prev = lock(&self.prev);
        let events = diff(&prev, &state);
        self.hub.publish(state.clone(), events);
        *prev = state;
    }
}

impl Hooks for Core {
    fn lock(&self) -> Result<(), String> {
        self.start_lock()
    }

    fn locked(&self) -> bool {
        self.hub.get().locked
    }

    fn poke(&self) {
        let _ = self.poke.send(());
    }
}

struct Ctl {
    core: Arc<Core>,
}

fn secs(n: u64) -> String {
    if n == 0 {
        "-".into()
    } else {
        n.to_string()
    }
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let core = &self.core;
        match req.verb.as_str() {
            "status" => {
                let s = core.hub.get();
                let plan = lock(&core.last_plan).unwrap_or_default();
                reply.row(&["compositor", yn(s.comp)]);
                reply.row(&["idle", yn(s.idle)]);
                reply.row(&["stage", s.stage.map(Stage::name).unwrap_or("none")]);
                reply.row(&["locked", yn(s.locked)]);
                reply.row(&["lock-screen-running", yn(core.lock_screen_alive())]);
                reply.row(&["inhibited", yn(s.inhibited)]);
                reply.row(&["inhibitors".to_string(), lock(&core.inhibitors).len().to_string()]);
                reply.row(&["timeout-seconds".to_string(), s.timeout_ms.map(|m| (m / 1000).to_string()).unwrap_or_else(|| "-".into())]);
                reply.row(&["dim-seconds".to_string(), secs(plan.dim)]);
                reply.row(&["blank-seconds".to_string(), secs(plan.blank)]);
                reply.row(&["lock-seconds".to_string(), secs(plan.lock)]);
                reply.row(&["suspend-seconds".to_string(), secs(plan.suspend)]);
                Ok(())
            }
            "lock" => core.lock_and_wait().map(|v| reply.one(v)),
            "inhibitors" => {
                for r in lock(&core.inhibitors).iter() {
                    reply.row(r);
                }
                Ok(())
            }
            "refresh" => {
                core.tick();
                reply.one("ok");
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<std::sync::mpsc::Receiver<Vec<String>>, String>> {
        (req.verb == "watch").then(|| Ok(self.core.hub.subscribe(|s| s.snapshot_events())))
    }
}

/// Provides `org.freedesktop.ScreenSaver` on the session bus. Without a session bus, or when another program already has the
/// name, the daemon goes on without it.
fn serve_screensaver(core: &Arc<Core>) {
    let conn = match connect(BusKind::Session, core.cfg().session_bus_address.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            log_warn!("{e}: programs cannot ask for the screen to stay awake through org.freedesktop.ScreenSaver");
            return;
        }
    };
    for path in saver::PATHS {
        let obj = ScreenSaver { registry: core.registry.clone(), hooks: core.clone() };
        if let Err(e) = conn.object_server().at(path, obj) {
            log_warn!("cannot offer {path}: {e}");
            return;
        }
    }
    // not queued: when somebody else provides the interface this daemon does not wait to take over from it
    match conn.request_name_with_flags(saver::NAME, zbus::fdo::RequestNameFlags::DoNotQueue.into()) {
        Ok(zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner) => {}
        Ok(other) => {
            log_warn!("another program already provides {} ({other}): requests to keep the screen awake through it are not heard", saver::NAME);
            return;
        }
        Err(zbus::Error::NameTaken) => {
            log_warn!("another program already provides {}: requests to keep the screen awake through it are not heard", saver::NAME);
            return;
        }
        Err(e) => {
            log_warn!("cannot take the name {} ({e}): requests to keep the screen awake through it are not heard", saver::NAME);
            return;
        }
    }
    *lock(&core.session_bus) = Some(conn);
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let cfg = Cfg::from_conf(&ctx.conf);
    let (hub, rx) = Hub::new(IdleState::default());
    let core = Arc::new(Core {
        cfg: Mutex::new(cfg.clone()),
        dirs: ctx.dirs.clone(),
        hub: hub.clone(),
        poke: hub.trigger(),
        prev: Mutex::new(IdleState::default()),
        chain: Mutex::new(Chain::default()),
        last_plan: Mutex::new(None),
        sent: Mutex::new(None),
        locker: Locker::new(),
        lock_seen: AtomicBool::new(false),
        watching: AtomicBool::new(false),
        recovered: Mutex::new(None),
        registry: Arc::new(Mutex::new(Registry::default())),
        lock_requests: Arc::new(AtomicU64::new(0)),
        system_bus: Mutex::new(None),
        session_bus: Mutex::new(None),
        lock_listener: Mutex::new(false),
        inhibitors: Mutex::new(Vec::new()),
        reported: Mutex::new(HashSet::new()),
        op: Mutex::new(()),
    });
    malva_core::settings::follow(&ctx.dirs, &["session.", "power."], hub.trigger()).map_err(|e| e.to_string())?;
    serve_screensaver(&core);
    core.tick();

    let handler = Arc::new(Ctl { core: core.clone() });
    let server = ctx.serve(handler).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready("watching the compositor's idle state");

    // While the screen is dimmed or the chain is counting, input has to bring it back at once, not at the next poll.
    let looker = {
        let (core, waker) = (core.clone(), ctx.waker.clone());
        std::thread::Builder::new().name("idled-input".into()).spawn(move || {
            while !waker.is_shutdown() {
                std::thread::sleep(INPUT_LOOK);
                if core.watching.load(Ordering::SeqCst) {
                    if let Ok(info) = core.comp().info() {
                        if !info.idled {
                            let _ = core.poke.send(());
                        }
                    }
                }
            }
        })
    };
    run_loop_with(&ctx.waker, &rx, cfg.poll, cfg.gap, |tick| {
        if tick == Tick::Reload {
            *lock(&core.cfg) = Cfg::from_conf(&ctx.load_conf());
            log_info!("configuration reloaded");
        }
        core.tick();
    });
    // a dimmed screen is given back when the service stops
    let acts = lock(&core.chain).reset();
    core.perform(acts);
    drop(server);
    if let Ok(t) = looker {
        let _ = t.join();
    }
    Ok(())
}
