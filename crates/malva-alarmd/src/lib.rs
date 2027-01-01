//! `malva-alarmd`: rings the Clock's alarms and timers and sends the Calendar's event reminders on time, whether or not those
//! apps are open.
//!
//! It reads the apps' own files (`<data>/malva-clock/alarms.conf` and `timers.conf`, `<data>/malva-calendar/*.ics`) with the
//! apps' own parsers, so there is nothing to keep in step. When an alarm is due it sends a notification to the panel
//! (`malva-notify/1`, critical urgency, the Clock's wording) and runs the optional `ring-command`. While the Clock app is open
//! the daemon leaves alarms and timers to it; Calendar reminders use the Calendar's own notification ids, so the panel shows
//! one card even when both send it.
//!
//! * A one-time alarm that rang is switched off in the file, as the Clock itself does.
//! * An alarm missed because the computer slept or was off (later than `grace-seconds`, within `missed-hours`) is reported as
//!   "Missed alarm", not rung.
//! * If the panel is not running the notification waits and is retried for 10 minutes.
//!
//! `malva-ctl` verbs: `status`, `next [COUNT]`.
//!
//! Configuration (`<config>/malva/alarmd.conf`): `clock-dir`, `calendar-dir`, `grace-seconds` (300), `missed-hours` (12),
//! `clock-alarms`, `clock-timers`, `calendar-reminders` (all true), `clock-program` (`malva-clock`), `update-clock-files`
//! (true), `max-burst` (8), `poll-seconds` (30), `ring-command` (a program and arguments; `{sound}` becomes the
//! `sound.alarm-sound` setting), `ring-seconds` (30). SIGHUP re-reads the switches, grace and ring settings; `clock-dir`, `calendar-dir`, `panel-socket` and
//! `poll-seconds` need a restart.

#[path = "vendored/alarms.rs"]
#[allow(clippy::all, dead_code)]
#[rustfmt::skip]
pub mod alarms;
#[path = "vendored/civil.rs"]
#[allow(clippy::all, dead_code)]
#[rustfmt::skip]
pub mod civil;
#[path = "vendored/ics.rs"]
#[allow(clippy::all, dead_code)]
#[rustfmt::skip]
pub mod ics;
#[path = "vendored/model.rs"]
#[allow(clippy::all, dead_code)]
#[rustfmt::skip]
pub mod model;
#[path = "vendored/rrule.rs"]
#[allow(clippy::all, dead_code)]
#[rustfmt::skip]
pub mod rrule;
#[path = "vendored/timers.rs"]
#[allow(clippy::all, dead_code)]
#[rustfmt::skip]
pub mod timers;

pub mod engine;
pub mod procs;
pub mod sources;

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::notify::{self, Notification};
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::signals::Wake;
use malva_core::timefmt::unix_now_ms;
use malva_core::{fsutil, log_debug, log_info, log_warn};

use engine::{Config, Engine, Env, Kind, Upcoming};
use sources::Sources;

pub static SPEC: Spec = Spec {
    name: "alarmd",
    about:
        "The Malva alarm service: rings Clock alarms and timers and sends Calendar reminders on time, whether or not those apps are open.",
    options: &[],
    flags: &[],
};

/// How long a notification waits for the panel to come back.
const RETRY_FOR: Duration = Duration::from_secs(600);

/// The local UTC offset in seconds right now (`localtime_r`, so it follows `TZ`, `/etc/localtime` and daylight saving).
pub fn local_offset(unix_secs: i64) -> i32 {
    let t = unix_secs as libc::time_t;
    // SAFETY: `tm` is zeroed and localtime_r fills it; `t` is a valid time_t.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return 0;
        }
        tm.tm_gmtoff as i32
    }
}

#[derive(Default)]
struct Shared {
    upcoming: Vec<Upcoming>,
    now_local: i64,
    alarms_on: usize,
    timers_running: usize,
    reminders: usize,
    clock_running: bool,
    fired: u64,
    delivered: u64,
    waiting: usize,
    dropped: u64,
    ring_started: u64,
}

struct Ctl {
    shared: Arc<Mutex<Shared>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn stamp(local: i64) -> String {
    let (h, m, s) = civil::hms_of_secs(local);
    format!("{} {h:02}:{m:02}:{s:02}", civil::date_of_secs(local).iso())
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let s = lock(&self.shared);
        match req.verb.as_str() {
            "status" => {
                for (k, v) in [
                    ("alarms-on", s.alarms_on.to_string()),
                    ("timers-running", s.timers_running.to_string()),
                    ("calendar-reminders", s.reminders.to_string()),
                    ("clock-app-open", s.clock_running.to_string()),
                    ("fired", s.fired.to_string()),
                    ("delivered", s.delivered.to_string()),
                    ("waiting-for-panel", s.waiting.to_string()),
                    ("gave-up", s.dropped.to_string()),
                    ("sounds-started", s.ring_started.to_string()),
                ] {
                    reply.row(&[k, &v]);
                }
                Ok(())
            }
            "next" => {
                let n: usize = req.arg(0).map_or(Ok(10), |a| a.parse().map_err(|_| "next needs a number".to_string()))?;
                for u in s.upcoming.iter().take(n.min(100)) {
                    let kind = match u.kind {
                        Kind::Alarm => "alarm",
                        Kind::Timer => "timer",
                        Kind::Reminder => "reminder",
                        Kind::Missed => "missed",
                    };
                    reply.row(&[kind, &stamp(u.at_local), &(u.at_local - s.now_local).max(0).to_string(), &u.label]);
                }
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }
}

/// Notifications that have not reached the panel yet.
struct Outbox {
    panel: PathBuf,
    queue: VecDeque<(Notification, Instant)>,
}

impl Outbox {
    /// Sends `n`, or keeps it for a retry. True when it went out now.
    fn send(&mut self, n: Notification) -> bool {
        if self.queue.is_empty() && notify::send_to(&self.panel, &n).is_ok() {
            return true;
        }
        self.queue.push_back((n, Instant::now() + RETRY_FOR));
        false
    }

    /// Retries what waits. (delivered, given up).
    fn retry(&mut self) -> (usize, usize) {
        let (mut ok, mut gave_up) = (0, 0);
        let now = Instant::now();
        while let Some((n, deadline)) = self.queue.front() {
            if notify::send_to(&self.panel, n).is_ok() {
                self.queue.pop_front();
                ok += 1;
            } else if now >= *deadline {
                log_warn!("giving up on a notification the panel never took: {}", n.title);
                self.queue.pop_front();
                gave_up += 1;
            } else {
                break;
            }
        }
        (ok, gave_up)
    }
}

/// Runs `ring-command` for an alarm or timer and stops it again after `ring-seconds`.
struct Ringer {
    command: Vec<String>,
    keep: Duration,
    running: Vec<(Child, Instant)>,
}

impl Ringer {
    fn from_conf(conf: &malva_core::conf::Conf) -> Ringer {
        Ringer {
            command: conf.get("ring-command").map(|c| c.split_whitespace().map(str::to_string).collect()).unwrap_or_default(),
            keep: Duration::from_secs(conf.u64("ring-seconds", 30).clamp(1, 600)),
            running: Vec::new(),
        }
    }

    fn reap(&mut self) {
        let now = Instant::now();
        self.running.retain_mut(|(c, until)| {
            if matches!(c.try_wait(), Ok(Some(_))) {
                return false;
            }
            if now >= *until {
                let _ = c.kill();
                let _ = c.wait();
                return false;
            }
            true
        });
    }

    /// Starts the sound unless one is already playing. True when a process was started.
    fn start(&mut self, sound: &str) -> bool {
        self.reap();
        if self.command.is_empty() || !self.running.is_empty() {
            return false;
        }
        let args: Vec<String> = self.command.iter().map(|a| a.replace("{sound}", sound)).collect();
        match Command::new(&args[0]).args(&args[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(c) => {
                self.running.push((c, Instant::now() + self.keep));
                true
            }
            Err(e) => {
                log_warn!("cannot run ring-command `{}`: {e}", args[0]);
                false
            }
        }
    }

    fn stop_all(&mut self) {
        for (c, _) in &mut self.running {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.running.clear();
    }
}

fn read_state(path: &std::path::Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.lines().find_map(|l| l.strip_prefix("last-ms = ")).and_then(|v| v.trim().parse().ok())
}

fn write_state(path: &std::path::Path, last_ms: u64) {
    let text =
        format!("# malva-alarmd: where the last look stopped, so a restart does not ring the past or skip a moment\nlast-ms = {last_ms}\n");
    if let Err(e) = fsutil::write_atomic(path, text.as_bytes(), 0o600) {
        log_warn!("cannot save {}: {e}", path.display());
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let mut conf = ctx.conf.clone();
    let mut cfg = Config::from_conf(&conf);
    let dir = |key: &str, app: &str| conf_path(&ctx.conf, key).unwrap_or_else(|| ctx.dirs.app_data(app));
    let mut src = Sources::new(dir("clock-dir", "malva-clock"), dir("calendar-dir", "malva-calendar"));
    let poll_cap = Duration::from_secs(ctx.conf.u64("poll-seconds", 30).clamp(1, 300));
    let state_path = ctx.dirs.state_file("alarmd.state");
    let start_ms = unix_now_ms();
    let mut engine = match read_state(&state_path) {
        // a saved position from the future (the clock was set back since) is no use
        Some(ms) if ms <= start_ms => Engine::starting_at(ms),
        _ => Engine::starting_at(start_ms),
    };
    let mut outbox =
        Outbox { panel: conf_path(&ctx.conf, "panel-socket").unwrap_or_else(|| ctx.dirs.panel_socket()), queue: VecDeque::new() };
    let mut ringer = Ringer::from_conf(&ctx.conf);
    let shared = Arc::new(Mutex::new(Shared::default()));
    let server =
        ctx.serve(Arc::new(Ctl { shared: shared.clone() })).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready(&format!("watching {} and {}", src.clock_dir.display(), src.calendar_dir.display()));

    let mut last_saved = Instant::now();
    loop {
        let now_ms = unix_now_ms();
        let offset = local_offset((now_ms / 1000) as i64);
        let settings = Snapshot::from_dirs(&ctx.dirs);
        let clock_running = !cfg.clock_program.is_empty() && procs::running(&cfg.clock_program);
        let env = Env { now_ms, offset, clock_running, twelve_hour: !settings.bool("locale.clock-24h") };
        let changed = src.refresh(offset);
        log_debug!("poll: {changed:?}, clock app open: {clock_running}");

        let poll = engine.poll(&env, &cfg, &mut src);
        let sound = settings.get("sound.alarm-sound").unwrap_or("").to_string();

        // The Clock's files first, so that by the time a card shows up the alarm is already switched off in them.
        if cfg.update_clock_files && !clock_running {
            if poll.alarms_changed {
                if let Err(e) = src.save_alarms() {
                    log_warn!("cannot switch off the alarm that rang: {e}");
                }
            }
            if poll.timers_changed {
                if let Err(e) = src.save_timers() {
                    log_warn!("cannot mark the timer done: {e}");
                }
            }
        }
        let (mut fired, mut delivered, mut rung) = (0u64, 0u64, 0u64);
        for f in poll.fires {
            fired += 1;
            log_info!("{:?}: {}", f.kind, f.note.title);
            if outbox.send(f.note) {
                delivered += 1;
            }
            if f.ring && ringer.start(&sound) {
                rung += 1;
            }
        }
        let (ok, gave_up) = outbox.retry();
        ringer.reap();

        let mut sh = lock(&shared);
        sh.fired += fired;
        sh.delivered += delivered + ok as u64;
        sh.dropped += gave_up as u64;
        sh.ring_started += rung;
        sh.waiting = outbox.queue.len();
        sh.now_local = env.local();
        sh.upcoming = engine::upcoming(&env, &cfg, &src, 7 * 86_400, 100);
        sh.alarms_on = src.alarms.list.iter().filter(|a| a.enabled).count();
        sh.timers_running = src.timers.list.iter().filter(|t| matches!(t.state, timers::State::Running { .. })).count();
        sh.reminders = src.events.iter().filter(|e| e.alarm_min.is_some()).count();
        sh.clock_running = clock_running;
        drop(sh);

        if last_saved.elapsed() >= Duration::from_secs(30) {
            write_state(&state_path, engine.last_ms);
            last_saved = Instant::now();
        }

        let mut wait = Duration::from_millis(engine::sleep_for(&env, &cfg, &src, poll_cap.as_millis() as u64).max(50));
        if !outbox.queue.is_empty() {
            wait = wait.min(Duration::from_secs(2));
        }
        match ctx.waker.wait(wait) {
            Wake::Shutdown => break,
            Wake::Reload => {
                conf = ctx.load_conf();
                cfg = Config::from_conf(&conf);
                ringer.stop_all();
                ringer = Ringer::from_conf(&conf);
                log_info!("configuration reloaded");
            }
            Wake::Timeout => {}
        }
    }
    write_state(&state_path, engine.last_ms);
    ringer.stop_all();
    server.join();
    Ok(())
}

fn conf_path(conf: &malva_core::conf::Conf, key: &str) -> Option<PathBuf> {
    conf.get(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}
