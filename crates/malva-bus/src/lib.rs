//! What the daemons that talk to system services over D-Bus (NetworkManager, BlueZ, UPower, logind, UDisks2...) share.
//!
//! * [`connect`]: the session or system bus, or the address in the daemon's `bus-address` option (that is how the tests put a
//!   daemon on a private bus with fake services).
//! * [`Props`], [`get_all`], [`get_prop`], [`set_prop`], [`managed_objects`]: read and write properties without a
//!   generated proxy per interface, with typed getters that return `None` instead of panicking when a service sends a
//!   different type than expected.
//! * [`call`]: one method call with a timeout-free blocking reply and an [`Error`] that tells "the service is not there" apart
//!   from "the service refused".
//! * [`pump`]: a thread that turns the signals matching a rule into calls of a closure.
//! * [`Hub`] and [`run_loop`]: the state every daemon keeps (a snapshot behind a lock, the watchers of its `watch` verb) and the
//!   loop that refreshes it when a signal arrives, on a timer, and on SIGHUP.
//!
//! The model every daemon follows: **a signal does not carry the new state, it only says "look again"**. The daemon re-reads
//! what it shows and compares it with the last snapshot; the differences become `watch` events. So a missed or reordered
//! signal costs at most one poll interval, and a service that restarts is picked up the same way.

pub use zbus;

use std::collections::HashMap;
use std::fmt;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use malva_core::signals::{Wake, Waker};
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusKind {
    Session,
    System,
}

/// Why a call did not work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Nobody owns the name (the service is not installed or not running).
    Absent(String),
    /// The service answered with an error (`org.bluez.Error.Failed: ...`).
    Remote(String),
    /// Our side: the message could not be built or the connection broke.
    Local(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Absent(s) => write!(f, "{s} is not running"),
            Error::Remote(s) | Error::Local(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    pub fn is_absent(&self) -> bool {
        matches!(self, Error::Absent(_))
    }
}

fn convert(e: zbus::Error, dest: &str) -> Error {
    match &e {
        zbus::Error::MethodError(name, text, _) => {
            let n = name.as_str();
            if n == "org.freedesktop.DBus.Error.ServiceUnknown" || n == "org.freedesktop.DBus.Error.NameHasNoOwner" {
                Error::Absent(dest.to_string())
            } else {
                match text {
                    Some(t) if !t.is_empty() => Error::Remote(format!("{n}: {t}")),
                    _ => Error::Remote(n.to_string()),
                }
            }
        }
        zbus::Error::FDO(f) => {
            let s = f.to_string();
            if s.contains("ServiceUnknown") || s.contains("NameHasNoOwner") {
                Error::Absent(dest.to_string())
            } else {
                Error::Remote(s)
            }
        }
        _ => Error::Local(e.to_string()),
    }
}

/// Connects to a bus. `address` (a daemon's `bus-address` option) wins over `kind`.
pub fn connect(kind: BusKind, address: Option<&str>) -> Result<Connection, String> {
    let what = match kind {
        BusKind::Session => "session",
        BusKind::System => "system",
    };
    let builder = match (address, kind) {
        (Some(a), _) => zbus::blocking::connection::Builder::address(a),
        (None, BusKind::Session) => zbus::blocking::connection::Builder::session(),
        (None, BusKind::System) => zbus::blocking::connection::Builder::system(),
    }
    .map_err(|e| format!("cannot reach the {what} bus: {e}"))?;
    builder.build().map_err(|e| format!("cannot use the {what} bus: {e}"))
}

/// A bus object: where to call.
#[derive(Clone, Debug)]
pub struct Target {
    pub dest: String,
    pub path: String,
    pub iface: String,
}

impl Target {
    pub fn new(dest: &str, path: &str, iface: &str) -> Target {
        Target { dest: dest.into(), path: path.into(), iface: iface.into() }
    }
    pub fn at(&self, path: &str) -> Target {
        Target { path: path.into(), ..self.clone() }
    }
    pub fn iface(&self, iface: &str) -> Target {
        Target { iface: iface.into(), ..self.clone() }
    }
}

/// One method call. The reply message is returned so the caller picks the body type.
pub fn call<B>(conn: &Connection, t: &Target, method: &str, body: &B) -> Result<zbus::Message, Error>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    conn.call_method(Some(t.dest.as_str()), t.path.as_str(), Some(t.iface.as_str()), method, body).map_err(|e| convert(e, &t.dest))
}

/// A call whose reply is one value of type `R`.
pub fn call_ret<B, R>(conn: &Connection, t: &Target, method: &str, body: &B) -> Result<R, Error>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
    R: serde::de::DeserializeOwned + zbus::zvariant::Type,
{
    let m = call(conn, t, method, body)?;
    m.body().deserialize::<R>().map_err(|e| Error::Local(format!("{method}: unexpected reply: {e}")))
}

/// `true` when somebody owns `name` on the bus.
pub fn has_owner(conn: &Connection, name: &str) -> bool {
    let t = Target::new("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus");
    call_ret::<_, bool>(conn, &t, "NameHasOwner", &(name,)).unwrap_or(false)
}

// ---------------------------------------------------------------------------------------------------------------- values

/// Looks through the variant wrappers some services add (`v` inside `v`).
pub fn unwrap_value<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
    let mut v = v;
    while let Value::Value(inner) = v {
        v = inner;
    }
    v
}

pub fn v_str(v: &Value<'_>) -> Option<String> {
    match unwrap_value(v) {
        Value::Str(s) => Some(s.as_str().to_string()),
        Value::ObjectPath(p) => Some(p.as_str().to_string()),
        Value::Signature(s) => Some(s.to_string()),
        _ => None,
    }
}

pub fn v_bool(v: &Value<'_>) -> Option<bool> {
    match unwrap_value(v) {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

/// Any unsigned or non-negative signed integer, as `u64`.
pub fn v_u64(v: &Value<'_>) -> Option<u64> {
    match unwrap_value(v) {
        Value::U8(n) => Some(u64::from(*n)),
        Value::U16(n) => Some(u64::from(*n)),
        Value::U32(n) => Some(u64::from(*n)),
        Value::U64(n) => Some(*n),
        Value::I16(n) => u64::try_from(*n).ok(),
        Value::I32(n) => u64::try_from(*n).ok(),
        Value::I64(n) => u64::try_from(*n).ok(),
        _ => None,
    }
}

pub fn v_i64(v: &Value<'_>) -> Option<i64> {
    match unwrap_value(v) {
        Value::U8(n) => Some(i64::from(*n)),
        Value::U16(n) => Some(i64::from(*n)),
        Value::U32(n) => Some(i64::from(*n)),
        Value::U64(n) => i64::try_from(*n).ok(),
        Value::I16(n) => Some(i64::from(*n)),
        Value::I32(n) => Some(i64::from(*n)),
        Value::I64(n) => Some(*n),
        _ => None,
    }
}

pub fn v_f64(v: &Value<'_>) -> Option<f64> {
    match unwrap_value(v) {
        Value::F64(n) => Some(*n),
        other => v_i64(other).map(|n| n as f64),
    }
}

/// The elements of an array value, or empty.
pub fn v_array<'a>(v: &'a Value<'a>) -> Vec<&'a Value<'a>> {
    match unwrap_value(v) {
        Value::Array(a) => a.iter().collect(),
        _ => Vec::new(),
    }
}

pub fn v_bytes(v: &Value<'_>) -> Option<Vec<u8>> {
    match unwrap_value(v) {
        Value::Array(a) => a.iter().map(|e| if let Value::U8(b) = unwrap_value(e) { Some(*b) } else { None }).collect(),
        _ => None,
    }
}

pub fn v_strings(v: &Value<'_>) -> Vec<String> {
    v_array(v).into_iter().filter_map(v_str).collect()
}

/// The properties of one interface: `GetAll`'s answer with typed getters.
#[derive(Default, Debug)]
pub struct Props(pub HashMap<String, OwnedValue>);

impl Props {
    pub fn raw(&self, k: &str) -> Option<&Value<'static>> {
        self.0.get(k).map(|v| &**v)
    }
    pub fn str(&self, k: &str) -> Option<String> {
        self.raw(k).and_then(v_str)
    }
    pub fn bool(&self, k: &str) -> Option<bool> {
        self.raw(k).and_then(v_bool)
    }
    pub fn u64(&self, k: &str) -> Option<u64> {
        self.raw(k).and_then(v_u64)
    }
    pub fn u32(&self, k: &str) -> Option<u32> {
        self.u64(k).and_then(|n| u32::try_from(n).ok())
    }
    pub fn i64(&self, k: &str) -> Option<i64> {
        self.raw(k).and_then(v_i64)
    }
    pub fn f64(&self, k: &str) -> Option<f64> {
        self.raw(k).and_then(v_f64)
    }
    pub fn bytes(&self, k: &str) -> Option<Vec<u8>> {
        self.raw(k).and_then(v_bytes)
    }
    pub fn strings(&self, k: &str) -> Vec<String> {
        self.raw(k).map(v_strings).unwrap_or_default()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

const PROPS: &str = "org.freedesktop.DBus.Properties";

pub fn get_all(conn: &Connection, t: &Target) -> Result<Props, Error> {
    let pt = t.iface(PROPS);
    let map: HashMap<String, OwnedValue> = call_ret(conn, &pt, "GetAll", &(t.iface.as_str(),))?;
    Ok(Props(map))
}

pub fn get_prop(conn: &Connection, t: &Target, name: &str) -> Result<OwnedValue, Error> {
    let pt = t.iface(PROPS);
    call_ret::<_, OwnedValue>(conn, &pt, "Get", &(t.iface.as_str(), name))
}

pub fn set_prop(conn: &Connection, t: &Target, name: &str, value: Value<'_>) -> Result<(), Error> {
    let pt = t.iface(PROPS);
    call(conn, &pt, "Set", &(t.iface.as_str(), name, value)).map(|_| ())
}

/// `object path -> interface -> properties`, from `org.freedesktop.DBus.ObjectManager.GetManagedObjects`.
pub type Managed = HashMap<String, HashMap<String, Props>>;

pub fn managed_objects(conn: &Connection, dest: &str, path: &str) -> Result<Managed, Error> {
    let t = Target::new(dest, path, "org.freedesktop.DBus.ObjectManager");
    let raw: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = call_ret(conn, &t, "GetManagedObjects", &())?;
    Ok(raw
        .into_iter()
        .map(|(p, ifs)| (p.as_str().to_string(), ifs.into_iter().map(|(i, props)| (i, Props(props))).collect()))
        .collect())
}

// --------------------------------------------------------------------------------------------------------------- signals

/// A match rule for signals (`None` = any). `path_namespace` also matches everything below that path.
pub fn signal_rule(sender: Option<&str>, path_namespace: Option<&str>, interface: Option<&str>, member: Option<&str>) -> Result<zbus::MatchRule<'static>, String> {
    let mut b = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal);
    let e = |what: &str, e: zbus::Error| format!("bad {what} in a match rule: {e}");
    if let Some(s) = sender {
        b = b.sender(s.to_string()).map_err(|x| e("sender", x))?;
    }
    if let Some(p) = path_namespace {
        b = b.path_namespace(p.to_string()).map_err(|x| e("path", x))?;
    }
    if let Some(i) = interface {
        b = b.interface(i.to_string()).map_err(|x| e("interface", x))?;
    }
    if let Some(m) = member {
        b = b.member(m.to_string()).map_err(|x| e("member", x))?;
    }
    Ok(b.build())
}

/// Starts a thread that calls `f` for each signal that matches `rule`, until `f` returns `false` or the connection ends.
pub fn pump(
    conn: &Connection,
    rule: zbus::MatchRule<'static>,
    mut f: impl FnMut(&zbus::Message) -> bool + Send + 'static,
) -> Result<std::thread::JoinHandle<()>, String> {
    let it = MessageIterator::for_match_rule(rule, conn, Some(256)).map_err(|e| format!("cannot subscribe to signals: {e}"))?;
    std::thread::Builder::new()
        .name("bus-signals".into())
        .spawn(move || {
            for m in it {
                match m {
                    Ok(m) => {
                        if !f(&m) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| format!("cannot start a thread: {e}"))
}

/// Pokes `tx` whenever a signal from `sender` (optionally narrowed to an interface) arrives. The common case.
pub fn poke_on(conn: &Connection, sender: &str, interface: Option<&str>, hub_poke: Sender<()>) -> Result<(), String> {
    let rule = signal_rule(Some(sender), None, interface, None)?;
    pump(conn, rule, move |_| hub_poke.send(()).is_ok())?;
    Ok(())
}

// ------------------------------------------------------------------------------------------------------------------ hub

struct Inner<T> {
    state: T,
    watchers: Vec<Sender<Vec<String>>>,
}

/// The state a daemon shows (a snapshot) and the watchers of its `watch` verb.
pub struct Hub<T> {
    inner: Mutex<Inner<T>>,
    trigger: Sender<()>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl<T: Clone> Hub<T> {
    /// The hub and the receiver for [`run_loop`].
    pub fn new(initial: T) -> (Arc<Hub<T>>, Receiver<()>) {
        let (trigger, rx) = channel();
        (Arc::new(Hub { inner: Mutex::new(Inner { state: initial, watchers: Vec::new() }), trigger }), rx)
    }

    pub fn get(&self) -> T {
        lock(&self.inner).state.clone()
    }

    pub fn with<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        f(&lock(&self.inner).state)
    }

    /// Asks the loop to read the state again.
    pub fn poke(&self) {
        let _ = self.trigger.send(());
    }

    /// A clone of the trigger, for signal pumps.
    pub fn trigger(&self) -> Sender<()> {
        self.trigger.clone()
    }

    /// Replaces the state and sends `events` to every watcher (watchers that went away are dropped).
    pub fn publish(&self, new: T, events: Vec<Vec<String>>) {
        let mut g = lock(&self.inner);
        g.state = new;
        g.watchers.retain(|w| events.iter().all(|e| w.send(e.clone()).is_ok()));
    }

    /// Sends an event that is not a state change.
    pub fn emit(&self, event: Vec<String>) {
        lock(&self.inner).watchers.retain(|w| w.send(event.clone()).is_ok());
    }

    /// A new watcher. It first receives `snapshot(state)` (what is true now), then every later event, in order.
    pub fn subscribe(&self, snapshot: impl FnOnce(&T) -> Vec<Vec<String>>) -> Receiver<Vec<String>> {
        let (tx, rx) = channel();
        let mut g = lock(&self.inner);
        for e in snapshot(&g.state) {
            let _ = tx.send(e);
        }
        g.watchers.push(tx);
        rx
    }

    pub fn watcher_count(&self) -> usize {
        lock(&self.inner).watchers.len()
    }
}

/// Why [`run_loop`] is calling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    /// The first call, before anything else.
    Start,
    /// A signal or a verb asked for a refresh.
    Poke,
    /// The poll interval ran out.
    Poll,
    /// SIGHUP.
    Reload,
}

/// Calls `f` for the start, for each poke (a burst of pokes counts once), every `poll`, and on SIGHUP, until SIGTERM.
pub fn run_loop(waker: &Waker, rx: &Receiver<()>, poll: Duration, f: impl FnMut(Tick)) {
    run_loop_with(waker, rx, poll, Duration::ZERO, f)
}

/// [`run_loop`] that also leaves at least `min_gap` between two refreshes caused by pokes: for services whose signals never stop
/// (NetworkManager sends the signal strength of every access point every few seconds).
pub fn run_loop_with(waker: &Waker, rx: &Receiver<()>, poll: Duration, min_gap: Duration, mut f: impl FnMut(Tick)) {
    f(Tick::Start);
    let mut last = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => {
                // a burst of signals (NetworkManager sends dozens for one connection) is one refresh
                std::thread::sleep(Duration::from_millis(40));
                while rx.try_recv().is_ok() {}
                let wait_until = last + min_gap;
                while Instant::now() < wait_until && !waker.is_shutdown() {
                    std::thread::sleep(Duration::from_millis(50));
                }
                while rx.try_recv().is_ok() {}
                f(Tick::Poke);
                last = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        match waker.wait(Duration::ZERO) {
            Wake::Shutdown => return,
            Wake::Reload => f(Tick::Reload),
            Wake::Timeout => {}
        }
        if last.elapsed() >= poll {
            f(Tick::Poll);
            last = Instant::now();
        }
    }
}

/// `watch` rows for a list of (name, fields): turns "what is true now" into the events a new watcher first receives.
pub fn event(name: &str, fields: &[&str]) -> Vec<String> {
    let mut v = vec![name.to_string()];
    v.extend(fields.iter().map(|s| s.to_string()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_watcher_gets_the_snapshot_then_the_changes() {
        let (hub, _rx) = Hub::new(1u32);
        let w = hub.subscribe(|s| vec![event("n", &[&s.to_string()])]);
        hub.publish(2, vec![event("n", &["2"])]);
        assert_eq!(w.recv().unwrap(), vec!["n", "1"]);
        assert_eq!(w.recv().unwrap(), vec!["n", "2"]);
        assert_eq!(hub.get(), 2);
    }

    #[test]
    fn dead_watchers_are_dropped() {
        let (hub, _rx) = Hub::new(0u32);
        let w = hub.subscribe(|_| vec![]);
        assert_eq!(hub.watcher_count(), 1);
        drop(w);
        hub.emit(event("x", &[]));
        assert_eq!(hub.watcher_count(), 0);
    }

    #[test]
    fn value_helpers_look_through_variants_and_refuse_wrong_types() {
        let v = Value::new(Value::new(7u32));
        assert_eq!(v_u64(&v), Some(7));
        assert_eq!(v_str(&v), None);
        assert_eq!(v_bool(&Value::new(true)), Some(true));
        assert_eq!(v_i64(&Value::new(-3i32)), Some(-3));
        assert_eq!(v_u64(&Value::new(-3i32)), None);
        assert_eq!(v_f64(&Value::new(2u8)), Some(2.0));
        assert_eq!(v_bytes(&Value::new(vec![104u8, 105])), Some(b"hi".to_vec()));
        assert_eq!(v_strings(&Value::new(vec!["a", "b"])), vec!["a", "b"]);
    }

    #[test]
    fn run_loop_calls_start_poke_poll_and_stops() {
        let waker = Waker::new();
        let (hub, rx) = Hub::new(());
        let w2 = waker.clone();
        let h2 = hub.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            h2.poke();
            h2.poke();
            std::thread::sleep(Duration::from_millis(400));
            w2.shutdown();
        });
        let mut seen = Vec::new();
        run_loop(&waker, &rx, Duration::from_millis(300), |t| seen.push(t));
        t.join().unwrap();
        assert_eq!(seen[0], Tick::Start);
        assert_eq!(seen.iter().filter(|t| **t == Tick::Poke).count(), 1, "two pokes in a burst are one refresh: {seen:?}");
        assert!(seen.contains(&Tick::Poll), "{seen:?}");
    }
}
