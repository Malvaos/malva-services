//! Starts a real daemon binary with every XDG folder under one temporary folder, waits for its `READY=1`, and stops it with
//! SIGTERM, the way a service manager would. Used by each service's `tests/smoke.rs`.

use std::fs::File;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use malva_core::paths::Dirs;

pub struct Rig {
    pub root: tempfile::TempDir,
    pub dirs: Dirs,
    child: Option<Child>,
    notify: UnixDatagram,
}

/// A short temporary folder (socket paths are limited to about 100 bytes) with the standard sub-folders made.
pub fn tree() -> (tempfile::TempDir, Dirs) {
    let root = tempfile::Builder::new().prefix("mv").tempdir_in("/tmp").unwrap();
    let dirs = Dirs::under(root.path());
    for d in [&dirs.home, &dirs.runtime, &dirs.config, &dirs.data, &dirs.state, &dirs.cache] {
        std::fs::create_dir_all(d).unwrap();
    }
    (root, dirs)
}

pub fn apply_env(cmd: &mut Command, dirs: &Dirs) {
    cmd.env("HOME", &dirs.home)
        .env("XDG_RUNTIME_DIR", &dirs.runtime)
        .env("XDG_CONFIG_HOME", &dirs.config)
        .env("XDG_DATA_HOME", &dirs.data)
        .env("XDG_STATE_HOME", &dirs.state)
        .env("XDG_CACHE_HOME", &dirs.cache)
        .env_remove("JOURNAL_STREAM")
        .env_remove("WATCHDOG_USEC")
        .env_remove("WATCHDOG_PID");
}

impl Rig {
    /// Starts `bin` with `args` and `env` (on top of the folder variables). The service's log goes to `<root>/log`.
    pub fn spawn(bin: &str, args: &[&str], env: &[(&str, &str)]) -> Rig {
        let (root, dirs) = tree();
        Rig::spawn_in(root, dirs, bin, args, env)
    }

    pub fn spawn_in(root: tempfile::TempDir, dirs: Dirs, bin: &str, args: &[&str], env: &[(&str, &str)]) -> Rig {
        let notify_path = root.path().join("notify");
        let notify = UnixDatagram::bind(&notify_path).unwrap();
        notify.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let log = File::create(root.path().join("log")).unwrap();
        let mut cmd = Command::new(bin);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
        apply_env(&mut cmd, &dirs);
        cmd.env("NOTIFY_SOCKET", &notify_path);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().unwrap_or_else(|e| panic!("cannot start {bin}: {e}"));
        Rig { root, dirs, child: Some(child), notify }
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.root.path().join("log")).unwrap_or_default()
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().unwrap().id()
    }

    /// Waits for `READY=1` and returns its `STATUS=`. Panics (with the service's log) after `timeout`, or when it exits.
    pub fn wait_ready(&mut self, timeout: Duration) -> String {
        let end = Instant::now() + timeout;
        let mut buf = [0u8; 1024];
        loop {
            if let Ok(n) = self.notify.recv(&mut buf) {
                let msg = String::from_utf8_lossy(&buf[..n]).into_owned();
                if msg.contains("READY=1") {
                    return msg.lines().find_map(|l| l.strip_prefix("STATUS=")).unwrap_or("").to_string();
                }
            }
            if let Some(st) = self.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("the service exited early ({st}); its log:\n{}", self.log());
            }
            if Instant::now() > end {
                panic!("the service was not ready in time; its log:\n{}", self.log());
            }
        }
    }

    /// Reads further sdnotify messages for up to `wait` and returns the first that contains `needle`.
    pub fn wait_message(&self, needle: &str, wait: Duration) -> Option<String> {
        let end = Instant::now() + wait;
        let mut buf = [0u8; 1024];
        while Instant::now() < end {
            if let Ok(n) = self.notify.recv(&mut buf) {
                let msg = String::from_utf8_lossy(&buf[..n]).into_owned();
                if msg.contains(needle) {
                    return Some(msg);
                }
            }
        }
        None
    }

    pub fn is_running(&mut self) -> bool {
        self.child.as_mut().unwrap().try_wait().unwrap().is_none()
    }

    /// SIGTERM, then waits up to `wait` for it to exit. Panics (with the log) when it does not.
    pub fn terminate(&mut self, wait: Duration) -> ExitStatus {
        let mut child = self.child.take().unwrap();
        // SAFETY: plain kill(2) on a child process this test started.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let end = Instant::now() + wait;
        loop {
            if let Some(st) = child.try_wait().unwrap() {
                return st;
            }
            if Instant::now() > end {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the service ignored SIGTERM; its log:\n{}", self.log());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// SIGHUP.
    pub fn hup(&self) {
        // SAFETY: plain kill(2) on a child process this test started.
        unsafe { libc::kill(self.pid() as i32, libc::SIGHUP) };
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Polls `f` until it returns `Some`, up to `wait`.
pub fn eventually<T>(wait: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + wait;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub fn exists(p: &Path) -> bool {
    p.exists()
}

/// A private session bus (`dbus-daemon`), killed when dropped. `None` from [`Bus::start`] when `dbus-daemon` is not installed,
/// so a D-Bus test can say "skipped" instead of failing on a machine without it.
pub struct Bus {
    pub address: String,
    child: Child,
    _dir: tempfile::TempDir,
}

impl Bus {
    pub fn start() -> Option<Bus> {
        let dir = tempfile::Builder::new().prefix("mb").tempdir_in("/tmp").ok()?;
        let sock = dir.path().join("bus");
        let address = format!("unix:path={}", sock.display());
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--address", &address])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let bus = Bus { address, child, _dir: dir };
        eventually(Duration::from_secs(5), || sock.exists().then_some(()))?;
        Some(bus)
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A daemon's `run` on a thread of the test process: for a daemon whose binary the test cannot name (`CARGO_BIN_EXE_*` exists
/// only for the crate's own binaries), such as the real `malva-settingsd` in the power tests. It is the same code the binary
/// runs, with the same `Ctx`; only the process, the signal handlers and `NOTIFY_SOCKET` are not involved.
pub struct InProc {
    waker: std::sync::Arc<malva_core::signals::Waker>,
    thread: Option<std::thread::JoinHandle<Result<(), String>>>,
}

impl InProc {
    pub fn start(name: &'static str, dirs: &Dirs, conf: &str, run: fn(&malva_core::service::Ctx) -> Result<(), String>) -> InProc {
        let args = malva_core::args::Args::parse(Vec::<String>::new(), &[], &[]).unwrap();
        let ctx = malva_core::service::Ctx::new(name, dirs.clone(), args, malva_core::conf::Conf::parse(conf));
        let waker = ctx.waker.clone();
        let thread = std::thread::Builder::new().name(format!("inproc-{name}")).spawn(move || run(&ctx)).unwrap();
        let client = malva_core::ctl::Client::at(dirs, name);
        eventually(Duration::from_secs(10), || client.ping().ok()).unwrap_or_else(|| panic!("{name} did not start answering"));
        InProc { waker, thread: Some(thread) }
    }

    /// Asks it to stop and waits for `run` to return its result.
    pub fn stop(mut self) -> Result<(), String> {
        self.waker.shutdown();
        self.thread.take().unwrap().join().unwrap_or_else(|_| Err("the daemon panicked".into()))
    }
}

impl Drop for InProc {
    fn drop(&mut self) {
        self.waker.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A stand-in for another Malva service (the one a daemon under test asks to do something): it answers every verb with `ok`,
/// remembers what it was asked, and can be told to answer `status` with rows or to refuse a verb.
pub struct Stub {
    shared: std::sync::Arc<StubShared>,
    waker: std::sync::Arc<malva_core::signals::Waker>,
    server: Option<malva_core::ctl::Server>,
}

#[derive(Default)]
struct StubShared {
    calls: std::sync::Mutex<Vec<String>>,
    status: std::sync::Mutex<Vec<Vec<String>>>,
    refuse: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

struct StubHandler(std::sync::Arc<StubShared>);

impl malva_core::ctl::Handler for StubHandler {
    fn handle(&self, req: &malva_core::ctl::Request, reply: &mut malva_core::ctl::Reply) -> Result<(), String> {
        self.0.calls.lock().unwrap().push(req.to_line());
        if let Some(why) = self.0.refuse.lock().unwrap().get(&req.verb) {
            return Err(why.clone());
        }
        if req.verb == "status" {
            for r in self.0.status.lock().unwrap().iter() {
                reply.row(r);
            }
        } else {
            reply.one("ok");
        }
        Ok(())
    }
}

impl Stub {
    pub fn start(dirs: &Dirs, name: &'static str) -> Stub {
        let shared = std::sync::Arc::new(StubShared::default());
        let waker = malva_core::signals::Waker::new();
        let info = malva_core::ctl::ServerInfo { name: name.to_string(), version: malva_core::VERSION.to_string() };
        let server = malva_core::ctl::serve(&dirs.socket(name), info, std::sync::Arc::new(StubHandler(shared.clone())), waker.clone()).expect("cannot start the stand-in service");
        Stub { shared, waker, server: Some(server) }
    }

    /// Every request received so far, as `verb arg arg` lines, ping and version excluded.
    pub fn calls(&self) -> Vec<String> {
        self.shared.calls.lock().unwrap().iter().filter(|c| !matches!(c.as_str(), "ping" | "version")).cloned().collect()
    }

    pub fn count(&self, verb: &str) -> usize {
        self.calls().iter().filter(|c| c.split(' ').next() == Some(verb)).count()
    }

    pub fn clear(&self) {
        self.shared.calls.lock().unwrap().clear();
    }

    /// The rows `status` answers with.
    pub fn set_status(&self, rows: &[&[&str]]) {
        *self.shared.status.lock().unwrap() = rows.iter().map(|r| r.iter().map(|s| s.to_string()).collect()).collect();
    }

    /// Makes `verb` fail with `why`.
    pub fn refuse(&self, verb: &str, why: &str) {
        self.shared.refuse.lock().unwrap().insert(verb.into(), why.into());
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.waker.shutdown();
        if let Some(s) = self.server.take() {
            s.join();
        }
    }
}
