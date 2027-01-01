//! A fake `org.freedesktop.login1`: the manager (power actions, inhibitors, sleep signals) and one session (lock, brightness).

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use zbus::blocking::Connection;
use zbus::zvariant::{OwnedFd as ZFd, OwnedObjectPath};

use crate::{builder, lock, props_changed, CallLog};

pub const NAME: &str = "org.freedesktop.login1";
pub const ROOT: &str = "/org/freedesktop/login1";
pub const SESSION: &str = "/org/freedesktop/login1/session/auto";

pub struct Inhibitor {
    pub what: String,
    pub who: String,
    pub why: String,
    pub mode: String,
    /// who the inhibitor belongs to (`ListInhibitors` reports it)
    pub uid: u32,
    /// our end of the socket pair; the inhibitor is released when the daemon closes its end
    end: UnixStream,
}

impl Inhibitor {
    /// `false` once the daemon has closed its end (that is how logind releases an inhibitor).
    pub fn alive(&self) -> bool {
        use std::io::Read;
        self.end.set_nonblocking(true).ok();
        let mut b = [0u8; 1];
        !matches!((&self.end).read(&mut b), Ok(0))
    }
}

#[derive(Default)]
pub struct State {
    pub inhibitors: Vec<Inhibitor>,
    pub can: std::collections::HashMap<String, String>,
    pub brightness: Vec<(String, String, u32)>,
    pub locked_hint: bool,
    pub idle_hint: bool,
    /// Where `SetBrightness` writes, like the kernel does: `<root>/class/<subsystem>/<name>/brightness`.
    pub sysfs: Option<std::path::PathBuf>,
    /// Answer `SetBrightness` with "access denied" (a session that is not the active one).
    pub refuse_brightness: bool,
}

pub struct Manager {
    pub state: Arc<Mutex<State>>,
    pub log: CallLog,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Manager {
    fn suspend(&self, interactive: bool) {
        self.log.push(format!("Suspend({interactive})"));
    }
    fn hibernate(&self, interactive: bool) {
        self.log.push(format!("Hibernate({interactive})"));
    }
    fn hybrid_sleep(&self, interactive: bool) {
        self.log.push(format!("HybridSleep({interactive})"));
    }
    fn reboot(&self, interactive: bool) {
        self.log.push(format!("Reboot({interactive})"));
    }
    fn power_off(&self, interactive: bool) {
        self.log.push(format!("PowerOff({interactive})"));
    }
    fn can_suspend(&self) -> String {
        lock(&self.state).can.get("suspend").cloned().unwrap_or_else(|| "yes".into())
    }
    fn can_hibernate(&self) -> String {
        lock(&self.state).can.get("hibernate").cloned().unwrap_or_else(|| "yes".into())
    }
    fn can_hybrid_sleep(&self) -> String {
        "na".into()
    }
    fn can_reboot(&self) -> String {
        lock(&self.state).can.get("reboot").cloned().unwrap_or_else(|| "yes".into())
    }
    fn can_power_off(&self) -> String {
        lock(&self.state).can.get("poweroff").cloned().unwrap_or_else(|| "yes".into())
    }
    fn inhibit(&self, what: String, who: String, why: String, mode: String) -> zbus::fdo::Result<ZFd> {
        self.log.push(format!("Inhibit({what},{who},{mode})"));
        let (ours, theirs) = UnixStream::pair().map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        lock(&self.state).inhibitors.push(Inhibitor { what, who, why, mode, uid: my_uid(), end: ours });
        let fd: OwnedFd = theirs.into();
        Ok(ZFd::from(fd))
    }
    fn list_inhibitors(&self) -> Vec<(String, String, String, String, u32, u32)> {
        lock(&self.state)
            .inhibitors
            .iter()
            .filter(|i| i.alive())
            .map(|i| (i.what.clone(), i.who.clone(), i.why.clone(), i.mode.clone(), i.uid, 4242))
            .collect()
    }
    fn get_session(&self, _id: String) -> OwnedObjectPath {
        OwnedObjectPath::try_from(SESSION).unwrap()
    }
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, _pid: u32) -> OwnedObjectPath {
        OwnedObjectPath::try_from(SESSION).unwrap()
    }
    fn lock_sessions(&self) {
        self.log.push("LockSessions()");
    }
    #[zbus(signal)]
    async fn prepare_for_sleep(emitter: &zbus::object_server::SignalEmitter<'_>, start: bool) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn prepare_for_shutdown(emitter: &zbus::object_server::SignalEmitter<'_>, start: bool) -> zbus::Result<()>;
}

pub struct Session {
    pub state: Arc<Mutex<State>>,
    pub log: CallLog,
}

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl Session {
    fn lock(&self) {
        self.log.push("Session.Lock()");
    }
    fn unlock(&self) {
        self.log.push("Session.Unlock()");
    }
    fn set_brightness(&self, subsystem: String, name: String, value: u32) -> zbus::fdo::Result<()> {
        self.log.push(format!("SetBrightness({subsystem},{name},{value})"));
        let mut st = lock(&self.state);
        if st.refuse_brightness {
            return Err(zbus::fdo::Error::AccessDenied("Access denied".into()));
        }
        if let Some(root) = st.sysfs.clone() {
            let dir = root.join("class").join(&subsystem).join(&name);
            let max: u32 = std::fs::read_to_string(dir.join("max_brightness")).ok().and_then(|t| t.trim().parse().ok()).ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no such device {subsystem}/{name}")))?;
            if value > max {
                return Err(zbus::fdo::Error::InvalidArgs(format!("brightness {value} is above the maximum {max}")));
            }
            std::fs::write(dir.join("brightness"), format!("{value}\n")).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        }
        st.brightness.push((subsystem, name, value));
        Ok(())
    }
    fn set_idle_hint(&self, idle: bool) {
        self.log.push(format!("SetIdleHint({idle})"));
        lock(&self.state).idle_hint = idle;
    }
    fn set_locked_hint(&self, locked: bool) {
        self.log.push(format!("SetLockedHint({locked})"));
        lock(&self.state).locked_hint = locked;
    }
    #[zbus(property)]
    fn id(&self) -> String {
        "1".into()
    }
    #[zbus(property)]
    fn active(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn locked_hint(&self) -> bool {
        lock(&self.state).locked_hint
    }
    #[zbus(property)]
    fn idle_hint(&self) -> bool {
        lock(&self.state).idle_hint
    }
    #[zbus(signal, name = "Lock")]
    async fn lock_signal(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal, name = "Unlock")]
    async fn unlock_signal(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

/// An inhibitor taken with [`FakeLogind::hold`]; dropping it releases it.
pub struct Held(#[allow(dead_code)] UnixStream);

/// The user id of this process: the inhibitors of the fake belong to whoever runs the test.
fn my_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0)
}

pub struct FakeLogind {
    pub conn: Connection,
    pub state: Arc<Mutex<State>>,
    pub log: CallLog,
}

impl FakeLogind {
    pub fn start(address: &str) -> FakeLogind {
        let state = Arc::new(Mutex::new(State::default()));
        let log = CallLog::default();
        let conn = builder(address)
            .serve_at(ROOT, Manager { state: state.clone(), log: log.clone() })
            .unwrap()
            .serve_at(SESSION, Session { state: state.clone(), log: log.clone() })
            .unwrap()
            .name(NAME)
            .unwrap()
            .build()
            .expect("cannot start the fake logind");
        FakeLogind { conn, state, log }
    }

    /// Let `SetBrightness` write into a fake `/sys` tree (see [`crate::sysfs::Sysfs`]).
    pub fn sysfs_root(&self, root: &std::path::Path) {
        lock(&self.state).sysfs = Some(root.to_path_buf());
    }

    pub fn refuse_brightness(&self, refuse: bool) {
        lock(&self.state).refuse_brightness = refuse;
    }

    pub fn set_can(&self, what: &str, answer: &str) {
        lock(&self.state).can.insert(what.into(), answer.into());
    }

    /// `(what, mode)` of every inhibitor still held.
    pub fn inhibitors(&self) -> Vec<(String, String)> {
        lock(&self.state).inhibitors.iter().filter(|i| i.alive()).map(|i| (i.what.clone(), i.mode.clone())).collect()
    }

    /// Takes an inhibitor the way a program would (as `uid`, or as the user running the test); it is released when the returned
    /// [`Held`] is dropped, like closing the file descriptor `Inhibit` returns.
    pub fn hold(&self, what: &str, who: &str, why: &str, mode: &str, uid: Option<u32>) -> Held {
        let (ours, theirs) = UnixStream::pair().expect("socket pair");
        lock(&self.state).inhibitors.push(Inhibitor { what: what.into(), who: who.into(), why: why.into(), mode: mode.into(), uid: uid.unwrap_or_else(my_uid), end: ours });
        Held(theirs)
    }

    pub fn prepare_for_sleep(&self, start: bool) {
        let _ = self.conn.emit_signal(None::<&str>, ROOT, "org.freedesktop.login1.Manager", "PrepareForSleep", &(start,));
    }

    /// What `loginctl lock-session` does: the session emits `Lock`.
    pub fn emit_lock(&self) {
        let _ = self.conn.emit_signal(None::<&str>, SESSION, "org.freedesktop.login1.Session", "Lock", &());
    }

    pub fn emit_unlock(&self) {
        let _ = self.conn.emit_signal(None::<&str>, SESSION, "org.freedesktop.login1.Session", "Unlock", &());
    }

    pub fn changed(&self, names: &[&str]) {
        props_changed(&self.conn, SESSION, "org.freedesktop.login1.Session", names);
    }
}
