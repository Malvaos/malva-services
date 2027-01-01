//! The supervisor: what runs, in what order, and what to do when it stops.
//!
//! Everything is decided in [`Supervisor::tick`], called by the one main-loop thread; the control socket only records what was
//! asked for. Services are started when the ones they come `after` are ready (or have settled: stopped, failed or switched
//! off), restarted with a growing delay when they die, and given up on when they die too often.

use std::collections::VecDeque;
use std::io::BufRead;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use malva_core::{log_error, log_info, log_warn};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Def {
    pub name: String,
    /// A program name (looked up in the bin dirs, then `PATH`) or an absolute path.
    pub bin: String,
    pub after: Vec<String>,
    pub args: Vec<String>,
}

/// The services Malva ships, in the order they come up.
pub fn default_defs() -> Vec<Def> {
    let d = |name: &str, after: &[&str]| Def {
        name: name.to_string(),
        bin: format!("malva-{name}"),
        after: after.iter().map(|s| s.to_string()).collect(),
        args: Vec::new(),
    };
    vec![
        d("settingsd", &[]),
        d("notifyd", &["settingsd"]),
        d("alarmd", &["notifyd"]),
        d("trashd", &["settingsd"]),
        d("searchd", &["settingsd"]),
        d("clipd", &["settingsd"]),
        d("thumbd", &["settingsd"]),
        d("powerd", &["settingsd"]),
        d("netd", &["settingsd"]),
        d("btd", &["settingsd"]),
        d("audiod", &["settingsd"]),
        d("displayd", &["settingsd"]),
        d("mountd", &["settingsd"]),
        // asks displayd to dim and blank and powerd to suspend
        d("idled", &["displayd", "powerd"]),
        // shows notifications through notifyd
        d("portald", &["notifyd"]),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Wants to run; waiting for what it comes after, or about to be started.
    Waiting,
    /// Started; has not said it is ready.
    Starting,
    Running,
    /// Died; will be started again at the time noted.
    Backoff,
    /// Died too often, or could not be started. `start` tries again.
    Failed,
    /// Told to stop (SIGTERM sent).
    Stopping,
    Stopped,
    Disabled,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Starting => "starting",
            State::Running => "running",
            State::Backoff => "restarting",
            State::Failed => "failed",
            State::Stopping => "stopping",
            State::Stopped => "stopped",
            State::Disabled => "disabled",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub start_timeout: Duration,
    pub stop_timeout: Duration,
    /// Deaths within a minute that make it give up.
    pub max_restarts: usize,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            start_timeout: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(5),
            max_restarts: 5,
            backoff_base: Duration::from_millis(500),
            backoff_max: Duration::from_secs(30),
        }
    }
}

#[derive(Default)]
struct Note {
    ready: bool,
    status: String,
}

pub struct Svc {
    pub def: Def,
    /// Position in the list; names the service's readiness socket.
    idx: usize,
    pub state: State,
    want: bool,
    restart_asked: bool,
    child: Option<Child>,
    started: Option<Instant>,
    until: Option<Instant>,
    term_sent: Option<Instant>,
    killed: bool,
    pub restarts: u32,
    recent: VecDeque<Instant>,
    pub last_exit: String,
    note: Arc<Mutex<Note>>,
    log: Arc<Mutex<VecDeque<String>>>,
    notify_stop: Option<Arc<AtomicBool>>,
}

pub struct Row {
    pub name: String,
    pub state: State,
    pub pid: Option<u32>,
    pub restarts: u32,
    pub uptime: Option<u64>,
    pub last_exit: String,
    pub status: String,
    pub after: Vec<String>,
}

pub struct Supervisor {
    svcs: Mutex<Vec<Svc>>,
    pub limits: Limits,
    bin_dirs: Vec<PathBuf>,
    /// Look in `PATH` too when a program is not in `bin_dirs`.
    use_path: bool,
    sock_dir: PathBuf,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Checks that every `after` names a service and that there is no cycle; returns the names in start order.
pub fn order(defs: &[Def]) -> Result<Vec<String>, String> {
    let mut done: Vec<String> = Vec::new();
    let mut left: Vec<&Def> = defs.iter().collect();
    for d in defs {
        for a in &d.after {
            if !defs.iter().any(|x| &x.name == a) {
                return Err(format!("{} comes after {a}, which is not a service", d.name));
            }
        }
    }
    while !left.is_empty() {
        let (ready, rest): (Vec<&Def>, Vec<&Def>) = left.into_iter().partition(|d| d.after.iter().all(|a| done.contains(a)));
        if ready.is_empty() {
            return Err(format!(
                "the services {} wait for each other",
                rest.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
        done.extend(ready.iter().map(|d| d.name.clone()));
        left = rest;
    }
    Ok(done)
}

fn describe_exit(s: ExitStatus) -> String {
    match (s.code(), s.signal()) {
        (Some(0), _) => "exited normally".to_string(),
        (Some(c), _) => format!("exited with code {c}"),
        (None, Some(sig)) => format!("killed by signal {sig}"),
        _ => "ended".to_string(),
    }
}

fn find_bin(bin: &str, dirs: &[PathBuf], use_path: bool) -> Option<PathBuf> {
    let exe = |p: &Path| {
        use std::os::unix::fs::PermissionsExt;
        p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    };
    if bin.contains('/') {
        let p = PathBuf::from(bin);
        return exe(&p).then_some(p);
    }
    let path = if use_path { std::env::var_os("PATH").unwrap_or_default() } else { Default::default() };
    dirs.iter().cloned().chain(std::env::split_paths(&path)).map(|d| d.join(bin)).find(|p| exe(p))
}

impl Supervisor {
    pub fn new(
        defs: Vec<Def>,
        disabled: &[String],
        limits: Limits,
        bin_dirs: Vec<PathBuf>,
        use_path: bool,
        sock_dir: PathBuf,
    ) -> Result<Supervisor, String> {
        order(&defs)?;
        let svcs = defs
            .into_iter()
            .enumerate()
            .map(|(idx, def)| {
                let off = disabled.contains(&def.name);
                Svc {
                    def,
                    idx,
                    state: if off { State::Disabled } else { State::Waiting },
                    want: !off,
                    restart_asked: false,
                    child: None,
                    started: None,
                    until: None,
                    term_sent: None,
                    killed: false,
                    restarts: 0,
                    recent: VecDeque::new(),
                    last_exit: String::new(),
                    note: Arc::new(Mutex::new(Note::default())),
                    log: Arc::new(Mutex::new(VecDeque::new())),
                    notify_stop: None,
                }
            })
            .collect();
        Ok(Supervisor { svcs: Mutex::new(svcs), limits, bin_dirs, use_path, sock_dir })
    }

    fn svcs(&self) -> MutexGuard<'_, Vec<Svc>> {
        lock(&self.svcs)
    }

    // ---- what the control socket may ask ----------------------------------------------------------------------------

    pub fn start(&self, name: &str) -> Result<(), String> {
        let mut v = self.svcs();
        let s = v.iter_mut().find(|s| s.def.name == name).ok_or_else(|| format!("no service called `{name}`"))?;
        s.want = true;
        s.restart_asked = false;
        if matches!(s.state, State::Failed | State::Stopped | State::Disabled | State::Backoff) && s.child.is_none() {
            s.state = State::Waiting;
            s.recent.clear();
            s.until = None;
        }
        Ok(())
    }

    pub fn stop(&self, name: &str) -> Result<(), String> {
        let mut v = self.svcs();
        let s = v.iter_mut().find(|s| s.def.name == name).ok_or_else(|| format!("no service called `{name}`"))?;
        s.want = false;
        s.restart_asked = false;
        if s.child.is_none() && s.state != State::Disabled {
            s.state = State::Stopped;
        }
        Ok(())
    }

    pub fn restart(&self, name: &str) -> Result<(), String> {
        let mut v = self.svcs();
        let s = v.iter_mut().find(|s| s.def.name == name).ok_or_else(|| format!("no service called `{name}`"))?;
        s.want = true;
        if s.child.is_some() {
            s.restart_asked = true;
        } else {
            s.state = State::Waiting;
            s.recent.clear();
            s.until = None;
        }
        Ok(())
    }

    /// Sends SIGHUP (the services read their configuration again). The names that got it.
    pub fn reload(&self, name: Option<&str>) -> Result<Vec<String>, String> {
        let v = self.svcs();
        if let Some(n) = name {
            if !v.iter().any(|s| s.def.name == n) {
                return Err(format!("no service called `{n}`"));
            }
        }
        let mut sent = Vec::new();
        for s in v.iter().filter(|s| name.is_none_or(|n| n == s.def.name)) {
            if let (Some(c), true) = (&s.child, matches!(s.state, State::Starting | State::Running)) {
                signal(c.id(), libc::SIGHUP);
                sent.push(s.def.name.clone());
            }
        }
        Ok(sent)
    }

    pub fn rows(&self) -> Vec<Row> {
        self.svcs()
            .iter()
            .map(|s| Row {
                name: s.def.name.clone(),
                state: s.state,
                pid: s.child.as_ref().map(Child::id),
                restarts: s.restarts,
                uptime: s.child.as_ref().and(s.started).map(|t| t.elapsed().as_secs()),
                last_exit: s.last_exit.clone(),
                status: lock(&s.note).status.clone(),
                after: s.def.after.clone(),
            })
            .collect()
    }

    pub fn logs(&self, name: &str, n: usize) -> Result<Vec<String>, String> {
        let v = self.svcs();
        let s = v.iter().find(|s| s.def.name == name).ok_or_else(|| format!("no service called `{name}`"))?;
        let l = lock(&s.log);
        Ok(l.iter().skip(l.len().saturating_sub(n)).cloned().collect())
    }

    // ---- the loop ---------------------------------------------------------------------------------------------------

    /// One round of looking at everything. Call it every 100 ms or so.
    pub fn tick(&self) {
        let now = Instant::now();
        let mut v = self.svcs();
        for i in 0..v.len() {
            self.reap(&mut v[i], now);
            let s = &mut v[i];
            if s.child.is_none() {
                continue;
            }
            if s.state == State::Starting {
                if lock(&s.note).ready {
                    s.state = State::Running;
                    log_info!("{} is ready", s.def.name);
                } else if s.started.is_some_and(|t| now - t > self.limits.start_timeout) {
                    s.state = State::Running;
                    log_warn!(
                        "{} did not say it was ready within {} s; treating it as running",
                        s.def.name,
                        self.limits.start_timeout.as_secs()
                    );
                }
            }
            let must_go = !s.want || s.restart_asked;
            if must_go && s.term_sent.is_none() {
                if let Some(c) = &s.child {
                    signal(c.id(), libc::SIGTERM);
                }
                s.term_sent = Some(now);
                s.state = State::Stopping;
            }
            if let (Some(t), false) = (s.term_sent, s.killed) {
                if now - t > self.limits.stop_timeout {
                    if let Some(c) = &s.child {
                        log_warn!("{} ignored SIGTERM; killing it", s.def.name);
                        signal(c.id(), libc::SIGKILL);
                    }
                    s.killed = true;
                }
            }
        }
        for i in 0..v.len() {
            let ready_to_go = {
                let s = &v[i];
                s.child.is_none()
                    && s.want
                    && (s.state == State::Waiting || (s.state == State::Backoff && s.until.is_none_or(|t| now >= t)))
            };
            if !ready_to_go {
                continue;
            }
            let blocked = v[i].def.after.iter().any(|a| {
                v.iter().any(|d| &d.def.name == a && d.want && matches!(d.state, State::Waiting | State::Starting | State::Backoff))
            });
            if !blocked {
                self.launch(&mut v[i], now);
            }
        }
    }

    fn reap(&self, s: &mut Svc, now: Instant) {
        let Some(child) = s.child.as_mut() else { return };
        let status = match child.try_wait() {
            Ok(Some(st)) => st,
            Ok(None) => return,
            Err(e) => {
                log_warn!("cannot ask about {}: {e}", s.def.name);
                return;
            }
        };
        s.child = None;
        if let Some(stop) = s.notify_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        let _ = std::fs::remove_file(self.sock_path(s.idx));
        s.last_exit = describe_exit(status);
        let ran = s.started.map(|t| now - t).unwrap_or_default();
        s.term_sent = None;
        s.killed = false;
        if s.restart_asked {
            s.restart_asked = false;
            s.state = State::Waiting;
            s.recent.clear();
            log_info!("{} stopped for a restart", s.def.name);
        } else if !s.want {
            s.state = State::Stopped;
            log_info!("{} stopped ({})", s.def.name, s.last_exit);
        } else {
            s.restarts += 1;
            if ran >= Duration::from_secs(60) {
                s.recent.clear();
            }
            s.recent.push_back(now);
            while s.recent.front().is_some_and(|t| now - *t > Duration::from_secs(60)) {
                s.recent.pop_front();
            }
            if s.recent.len() > self.limits.max_restarts {
                s.state = State::Failed;
                log_error!(
                    "{} {} {} times in a minute; giving up (`start {}` tries again)",
                    s.def.name,
                    s.last_exit,
                    s.recent.len(),
                    s.def.name
                );
            } else {
                let n = (s.recent.len() as u32).saturating_sub(1).min(16);
                let delay = (self.limits.backoff_base * 2u32.saturating_pow(n)).min(self.limits.backoff_max);
                s.state = State::Backoff;
                s.until = Some(now + delay);
                log_warn!("{} {}; starting it again in {:.1} s", s.def.name, s.last_exit, delay.as_secs_f32());
            }
        }
    }

    /// Where service number `idx` sends its readiness messages. Numbered, not named: a Unix socket path is limited to about
    /// 100 bytes, and `sd-settingsd.sock` is longer than the control socket `settingsd.sock` that the service must also bind in the
    /// same folder, so a long runtime folder could make this the one that fails.
    fn sock_path(&self, idx: usize) -> PathBuf {
        self.sock_dir.join(format!("sd-{idx}.sock"))
    }

    fn launch(&self, s: &mut Svc, now: Instant) {
        let Some(bin) = find_bin(&s.def.bin, &self.bin_dirs, self.use_path) else {
            s.state = State::Failed;
            s.last_exit = format!("cannot find {}", s.def.bin);
            log_error!("{}: cannot find the program `{}`", s.def.name, s.def.bin);
            return;
        };
        let sock = self.sock_path(s.idx);
        let _ = std::fs::remove_file(&sock);
        let notify = match UnixDatagram::bind(&sock) {
            Ok(n) => n,
            Err(e) => {
                s.state = State::Failed;
                s.last_exit = format!("cannot open {}: {e}", sock.display());
                log_error!("{}: {}", s.def.name, s.last_exit);
                return;
            }
        };
        let _ = notify.set_read_timeout(Some(Duration::from_millis(200)));
        let mut cmd = Command::new(&bin);
        cmd.args(&s.def.args)
            .env("NOTIFY_SOCKET", &sock)
            .env_remove("WATCHDOG_USEC")
            .env_remove("WATCHDOG_PID")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0);
        // SAFETY: prctl(PR_SET_PDEATHSIG) is async-signal-safe and touches no memory; it makes the service stop if this
        // supervisor dies without cleaning up. (The kernel ties it to the *thread* that started the service, so services must
        // only be started from the thread that runs `tick`, which lives as long as the process; `launch` is private to it.)
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(mut child) => {
                *lock(&s.note) = Note::default();
                let stop = Arc::new(AtomicBool::new(false));
                s.notify_stop = Some(stop.clone());
                let note = s.note.clone();
                std::thread::spawn(move || listen(notify, note, stop));
                if let Some(err) = child.stderr.take() {
                    let (name, log) = (s.def.name.clone(), s.log.clone());
                    std::thread::spawn(move || forward(err, &name, log));
                }
                log_info!("started {} (pid {})", s.def.name, child.id());
                s.child = Some(child);
                s.started = Some(now);
                s.until = None;
                s.state = State::Starting;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&sock);
                s.state = State::Failed;
                s.last_exit = format!("cannot run {}: {e}", bin.display());
                log_error!("{}: {}", s.def.name, s.last_exit);
            }
        }
    }

    /// Stops everything, last started first: SIGTERM, then SIGKILL after the stop timeout. Blocks until all have gone.
    pub fn stop_all(&self) {
        let names: Vec<String> = {
            let defs: Vec<Def> = self.svcs().iter().map(|s| s.def.clone()).collect();
            order(&defs).unwrap_or_default().into_iter().rev().collect()
        };
        for name in names {
            let _ = self.stop(&name);
            let t0 = Instant::now();
            loop {
                self.tick_stopping();
                let gone = self.svcs().iter().find(|s| s.def.name == name).is_none_or(|s| s.child.is_none());
                if gone || t0.elapsed() > self.limits.stop_timeout + Duration::from_secs(2) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// Like `tick`, but never starts anything (used while shutting down).
    fn tick_stopping(&self) {
        let now = Instant::now();
        let mut v = self.svcs();
        for i in 0..v.len() {
            self.reap(&mut v[i], now);
            let s = &mut v[i];
            if s.child.is_none() || s.want {
                continue;
            }
            if s.term_sent.is_none() {
                if let Some(c) = &s.child {
                    signal(c.id(), libc::SIGTERM);
                }
                s.term_sent = Some(now);
                s.state = State::Stopping;
            } else if let (Some(t), false) = (s.term_sent, s.killed) {
                if now - t > self.limits.stop_timeout {
                    if let Some(c) = &s.child {
                        signal(c.id(), libc::SIGKILL);
                    }
                    s.killed = true;
                }
            }
        }
    }
}

fn signal(pid: u32, sig: i32) {
    // SAFETY: kill(2) with a pid this supervisor started and has not yet reaped, so it cannot belong to another process.
    unsafe { libc::kill(pid as i32, sig) };
}

/// Reads the sd_notify messages of one service until told to stop.
fn listen(sock: UnixDatagram, note: Arc<Mutex<Note>>, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; 4096];
    while !stop.load(Ordering::SeqCst) {
        let Ok(n) = sock.recv(&mut buf) else { continue };
        let text = String::from_utf8_lossy(&buf[..n]);
        let mut g = lock(&note);
        for line in text.lines() {
            if line == "READY=1" {
                g.ready = true;
            } else if let Some(s) = line.strip_prefix("STATUS=") {
                g.status = s.to_string();
            }
        }
    }
}

/// Copies a service's log lines to ours (prefixed with its name) and keeps the last 200.
fn forward(err: std::process::ChildStderr, name: &str, log: Arc<Mutex<VecDeque<String>>>) {
    for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
        eprintln!("[{name}] {line}");
        let mut l = lock(&log);
        if l.len() >= 200 {
            l.pop_front();
        }
        l.push_back(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(name: &str, after: &[&str]) -> Def {
        Def { name: name.into(), bin: name.into(), after: after.iter().map(|s| s.to_string()).collect(), args: vec![] }
    }

    #[test]
    fn the_default_services_start_in_a_sane_order() {
        let o = order(&default_defs()).unwrap();
        assert_eq!(o[0], "settingsd");
        let pos = |n: &str| o.iter().position(|x| x == n).unwrap();
        assert!(pos("notifyd") < pos("alarmd"));
        assert!(pos("displayd") < pos("idled") && pos("powerd") < pos("idled"), "idled asks both");
        assert!(pos("notifyd") < pos("portald"));
        assert_eq!(o.len(), 15);
        let names: Vec<_> = default_defs().into_iter().map(|d| d.name).collect();
        for n in ["settingsd", "notifyd", "alarmd", "trashd", "searchd", "clipd", "thumbd", "powerd", "netd", "btd", "audiod", "displayd", "mountd", "idled", "portald"] {
            assert!(names.iter().any(|x| x == n), "{n} is missing");
        }
    }

    #[test]
    fn unknown_names_and_cycles_are_refused() {
        assert!(order(&[d("a", &["ghost"])]).unwrap_err().contains("ghost"));
        let e = order(&[d("a", &["b"]), d("b", &["a"]), d("c", &[])]).unwrap_err();
        assert!(e.contains("a, b") && e.contains("wait for each other"), "{e}");
        assert_eq!(order(&[d("b", &["a"]), d("a", &[])]).unwrap(), ["a", "b"], "whatever order they are listed in");
        assert!(Supervisor::new(vec![d("a", &["a"])], &[], Limits::default(), vec![], true, PathBuf::from("/tmp")).is_err());
    }

    #[test]
    fn the_readiness_socket_path_is_never_longer_than_a_control_socket_path() {
        let s = Supervisor::new(default_defs(), &[], Limits::default(), vec![], true, PathBuf::from("/run/user/1000/malva")).unwrap();
        let longest_control = default_defs().iter().map(|d| format!("/run/user/1000/malva/{}.sock", d.name).len()).max().unwrap();
        for i in 0..default_defs().len() {
            assert!(s.sock_path(i).to_string_lossy().len() <= longest_control, "{:?}", s.sock_path(i));
        }
    }

    #[test]
    fn exits_are_described_in_words() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(describe_exit(ExitStatus::from_raw(0)), "exited normally");
        assert_eq!(describe_exit(ExitStatus::from_raw(1 << 8)), "exited with code 1");
        assert_eq!(describe_exit(ExitStatus::from_raw(9)), "killed by signal 9");
    }

    #[test]
    fn binaries_are_found_in_the_given_folders_then_the_path() {
        let dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        let p = dir.path().join("malva-x");
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        assert!(find_bin("malva-x", &[dir.path().to_path_buf()], true).is_none(), "not executable yet");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find_bin("malva-x", &[dir.path().to_path_buf()], true), Some(p.clone()));
        assert_eq!(find_bin(p.to_str().unwrap(), &[], true), Some(p));
        assert!(find_bin("sh", &[], true).is_some(), "PATH is searched last");
        assert!(find_bin("sh", &[], false).is_none(), "unless told not to");
        assert!(find_bin("definitely-not-installed-anywhere", &[], true).is_none());
    }

    #[test]
    fn disabled_services_are_not_wanted_and_names_are_checked() {
        let s = Supervisor::new(default_defs(), &["clipd".to_string()], Limits::default(), vec![], true, PathBuf::from("/tmp")).unwrap();
        let rows = s.rows();
        assert_eq!(rows.iter().find(|r| r.name == "clipd").unwrap().state, State::Disabled);
        assert_eq!(rows.iter().find(|r| r.name == "notifyd").unwrap().state, State::Waiting);
        assert!(s.start("ghost").is_err() && s.stop("ghost").is_err() && s.restart("ghost").is_err() && s.reload(Some("ghost")).is_err());
        s.start("clipd").unwrap();
        assert_eq!(s.rows().iter().find(|r| r.name == "clipd").unwrap().state, State::Waiting);
        s.stop("clipd").unwrap();
        assert_eq!(s.rows().iter().find(|r| r.name == "clipd").unwrap().state, State::Stopped);
        assert!(s.logs("clipd", 5).unwrap().is_empty());
    }
}
