//! The D-Bus side: the four interfaces the portal frontend calls on this backend, the request and session objects it asks for,
//! and the tables behind them.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use malva_bus::{call_ret, Target};
use malva_core::{log_info, log_warn};
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedFd as ZFd, OwnedValue, StructureBuilder, Value};

use crate::model::*;
use crate::shot::Shot;
use crate::{lock, Portal};

pub const PATH: &str = "/org/freedesktop/portal/desktop";
pub const BACKEND_NAME: &str = "org.freedesktop.impl.portal.desktop.malva";
const LOGIN: &str = "org.freedesktop.login1";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const INHIBIT_IFACE: &str = "org.freedesktop.impl.portal.Inhibit";

/// How long a call to another service may take before the portal call that needs it fails.
const CALL_LIMIT: Duration = Duration::from_secs(3);

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.portal.Error")]
pub enum PortalError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    InvalidArgument(String),
    NotFound(String),
    Exists(String),
    NotAllowed(String),
}

/// Runs `f` on its own thread and waits at most `limit` for it, so a service that hangs cannot hang a portal call (and with it the
/// connection the call came in on).
pub fn bounded<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit).ok()
}

/// What a request or session object stands for.
pub enum Kind {
    Inhibit,
    Screenshot,
    Monitor,
}

pub struct Req {
    pub app: String,
    pub kind: Kind,
    pub why: String,
    pub what: String,
    pub cancel: Arc<AtomicBool>,
    /// The logind inhibitor: closing the descriptor ends it.
    pub fd: Option<ZFd>,
}

impl Req {
    pub fn new(app: &str, kind: Kind) -> Req {
        Req { app: app.to_string(), kind, why: String::new(), what: String::new(), cancel: Arc::new(AtomicBool::new(false)), fd: None }
    }
}

/// The notifications that can still be replaced or withdrawn: (app, id) to the number the notification service gave.
#[derive(Default)]
pub struct Notes {
    map: HashMap<(String, String), u32>,
    order: VecDeque<(String, String)>,
}

const MAX_NOTES: usize = 256;

impl Notes {
    pub fn get(&self, app: &str, id: &str) -> Option<u32> {
        self.map.get(&(app.to_string(), id.to_string())).copied()
    }

    pub fn put(&mut self, app: &str, id: &str, n: u32) {
        let key = (app.to_string(), id.to_string());
        if self.map.insert(key.clone(), n).is_none() {
            self.order.push_back(key);
            while self.order.len() > MAX_NOTES {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
        }
    }

    pub fn take(&mut self, app: &str, id: &str) -> Option<u32> {
        let key = (app.to_string(), id.to_string());
        let n = self.map.remove(&key);
        self.order.retain(|k| *k != key);
        n
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

pub enum Reap {
    Request(String),
    Session(String),
}

pub fn to_value(v: &Val) -> OwnedValue {
    let value = match v {
        Val::U32(n) => Value::U32(*n),
        Val::F64(f) => Value::F64(*f),
        Val::Bool(b) => Value::Bool(*b),
        Val::Str(s) => Value::from(s.clone()),
        Val::Rgb(r, g, b) => Value::Structure(StructureBuilder::new().add_field(*r).add_field(*g).add_field(*b).build().expect("three fields")),
    };
    OwnedValue::try_from(value).expect("no file descriptors in a setting")
}

/// A string option, however the caller wrapped it.
pub fn opt_str(o: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let v = o.get(key)?;
    match &**v {
        Value::Str(s) => Some(s.to_string()),
        Value::Value(inner) => match &**inner {
            Value::Str(s) => Some(s.to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// The name of a serialized `GIcon` (`("themed", <["name", ...]>)` or `("file", <"/path">)`); bytes icons are not used.
pub fn icon_name(o: &HashMap<String, OwnedValue>) -> String {
    let Some(v) = o.get("icon") else { return String::new() };
    let inner = |v: &Value<'_>| -> Option<String> {
        let Value::Structure(s) = v else { return None };
        let [Value::Str(kind), Value::Value(data)] = s.fields() else { return None };
        match (kind.as_str(), &**data) {
            ("themed", Value::Array(a)) => a.iter().find_map(|n| if let Value::Str(s) = n { Some(s.to_string()) } else { None }),
            ("file", Value::Str(s)) => Some(s.strip_prefix("file://").unwrap_or(s).to_string()),
            _ => None,
        }
    };
    let found = match &**v {
        Value::Value(w) => inner(w),
        other => inner(other),
    };
    found.unwrap_or_default()
}

pub struct RequestObj {
    pub portal: Arc<Portal>,
    pub handle: String,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestObj {
    fn close(&self) {
        self.portal.close_request(&self.handle);
    }
}

pub struct SessionObj {
    pub portal: Arc<Portal>,
    pub handle: String,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionObj {
    fn close(&self) {
        self.portal.close_session(&self.handle);
    }

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

impl Portal {
    fn warn_once(&self, key: &str, text: &str) {
        if lock(&self.warned).insert(key.to_string()) {
            log_warn!("{text}");
        }
    }

    // ---------------------------------------------------------------- settings

    pub fn read_all(&self, patterns: &[String]) -> HashMap<String, HashMap<String, OwnedValue>> {
        let mut out: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        for (ns, key, v) in lock(&self.current).iter().filter(|e| namespace_matches(patterns, e.0)) {
            out.entry(ns.to_string()).or_default().insert(key.to_string(), to_value(v));
        }
        out
    }

    pub fn read(&self, ns: &str, key: &str) -> Result<OwnedValue, PortalError> {
        lock(&self.current)
            .iter()
            .find(|e| e.0 == ns && e.1 == key)
            .map(|e| to_value(&e.2))
            .ok_or_else(|| PortalError::NotFound(format!("no setting {} {}", tidy(ns, MAX_NAME), tidy(key, MAX_NAME))))
    }

    /// Takes the new values and tells everyone who listens about the ones that changed.
    pub fn set_settings(&self, new: Vec<Entry>) {
        let changed = {
            let mut cur = lock(&self.current);
            let c = changed(&cur, &new);
            *cur = new;
            c
        };
        for (ns, key, v) in changed {
            if let Err(e) = self.serve.emit_signal(None::<&str>, PATH, "org.freedesktop.impl.portal.Settings", "SettingChanged", &(ns, key, to_value(&v))) {
                log_warn!("cannot tell about the change of {ns} {key}: {e}");
            }
        }
    }

    // ---------------------------------------------------------------- request and session objects

    fn export_request(self: &Arc<Self>, handle: &str, req: Req) -> Result<(), PortalError> {
        if !valid_request_handle(handle) {
            return Err(PortalError::InvalidArgument(format!("{} is not a request handle", tidy(handle, MAX_NAME))));
        }
        let mut t = lock(&self.reqs);
        if t.contains_key(handle) {
            return Err(PortalError::Exists(format!("the request {} exists", tidy(handle, MAX_NAME))));
        }
        match self.serve.object_server().at(handle, RequestObj { portal: self.clone(), handle: handle.to_string() }) {
            Ok(true) => {
                t.insert(handle.to_string(), req);
                Ok(())
            }
            Ok(false) => Err(PortalError::Exists(format!("the path {} is in use", tidy(handle, MAX_NAME)))),
            Err(e) => Err(PortalError::Failed(format!("cannot export the request: {e}"))),
        }
    }

    /// Ends a request: stops what waits for it, releases what it holds and removes its object (a moment later, because an object
    /// cannot be removed while one of its own methods is running).
    pub fn close_request(&self, handle: &str) {
        let removed = lock(&self.reqs).remove(handle);
        if let Some(r) = removed {
            r.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(r);
            let _ = lock(&self.reap).send(Reap::Request(handle.to_string()));
        }
    }

    pub fn close_session(&self, handle: &str) {
        let had = lock(&self.monitors).remove(handle).is_some();
        if had {
            let _ = lock(&self.reap).send(Reap::Session(handle.to_string()));
        }
    }

    // ---------------------------------------------------------------- inhibit

    fn system_bus(&self) -> Result<Connection, String> {
        let mut c = lock(&self.system);
        if let Some(conn) = c.as_ref() {
            return Ok(conn.clone());
        }
        let conn = malva_bus::connect(malva_bus::BusKind::System, self.cfg.bus_address.as_deref())?;
        *c = Some(conn.clone());
        Ok(conn)
    }

    fn logind_inhibit(&self, what: &[&str], who: &str, why: &str) -> Result<ZFd, String> {
        let conn = self.system_bus()?;
        let (what, who, why) = (what.join(":"), who.to_string(), why.to_string());
        let r = bounded(CALL_LIMIT, move || {
            let t = Target::new(LOGIN, "/org/freedesktop/login1", "org.freedesktop.login1.Manager");
            call_ret::<_, ZFd>(&conn, &t, "Inhibit", &(what.as_str(), who.as_str(), why.as_str(), "block"))
        });
        match r {
            Some(Ok(fd)) => Ok(fd),
            Some(Err(e)) => {
                // a restarted logind needs a new connection to be seen as the same name; the next call starts over
                *lock(&self.system) = None;
                Err(format!("logind refused: {e}"))
            }
            None => Err("logind did not answer".into()),
        }
    }

    pub fn inhibit(self: &Arc<Self>, handle: &str, app_id: &str, flags: u32, reason: Option<&str>) -> Result<(), PortalError> {
        if !valid_request_handle(handle) {
            return Err(PortalError::InvalidArgument(format!("{} is not a request handle", tidy(handle, MAX_NAME))));
        }
        let w = wanted(flags);
        if w.ignored {
            self.warn_once("inhibit-logout", "an app asked to hold back logging out or switching user; only sleeping and going idle can be held back");
        }
        let (app, who, why) = (tidy(app_id, MAX_NAME), who(app_id), why(reason));
        {
            let t = lock(&self.reqs);
            let held = |r: &&Req| r.fd.is_some();
            if t.values().filter(held).count() >= self.cfg.max_inhibits || t.values().filter(held).filter(|r| r.app == app).count() >= self.cfg.max_inhibits_per_app {
                return Err(PortalError::Failed("too many requests to stay awake".into()));
            }
        }
        let mut req = Req::new(&app, Kind::Inhibit);
        req.why = why.clone();
        req.what = w.what.join(",");
        if !w.what.is_empty() {
            req.fd = Some(self.logind_inhibit(&w.what, &who, &why).map_err(PortalError::Failed)?);
        }
        // when the export fails the descriptor goes out of scope with `req`, which ends the inhibitor again
        self.export_request(handle, req)?;
        log_info!("{who} keeps the computer from {}", if w.what.is_empty() { "nothing (not something that can be held back)".to_string() } else { w.what.join(" and ") });
        Ok(())
    }

    pub fn create_monitor(self: &Arc<Self>, session_handle: &str) -> Result<(), PortalError> {
        if !valid_session_handle(session_handle) {
            return Err(PortalError::InvalidArgument(format!("{} is not a session handle", tidy(session_handle, MAX_NAME))));
        }
        let mut m = lock(&self.monitors);
        if m.len() >= self.cfg.max_monitors {
            return Err(PortalError::Failed("too many sessions".into()));
        }
        if m.contains_key(session_handle) {
            return Err(PortalError::Exists("the session exists".into()));
        }
        match self.serve.object_server().at(session_handle, SessionObj { portal: self.clone(), handle: session_handle.to_string() }) {
            Ok(true) => {
                m.insert(session_handle.to_string(), None);
                Ok(())
            }
            Ok(false) => Err(PortalError::Exists("the path is in use".into())),
            Err(e) => Err(PortalError::Failed(format!("cannot export the session: {e}"))),
        }
    }

    /// Tells every monitor whose state is not the one it was last told. Called with what the compositor says.
    pub fn monitor_tick(&self, locked: bool) {
        let due: Vec<String> = {
            let mut m = lock(&self.monitors);
            m.iter_mut().filter(|(_, last)| **last != Some(locked)).map(|(h, last)| {
                *last = Some(locked);
                h.clone()
            }).collect()
        };
        for h in due {
            let Ok(path) = ObjectPath::try_from(h.as_str()) else { continue };
            let state: HashMap<&str, Value<'_>> = HashMap::from([("screensaver-active", Value::Bool(locked)), ("session-state", Value::U32(1))]);
            if let Err(e) = self.serve.emit_signal(None::<&str>, PATH, INHIBIT_IFACE, "StateChanged", &(path, state)) {
                log_warn!("cannot send the state to {h}: {e}");
            }
        }
    }

    pub fn has_monitors(&self) -> bool {
        !lock(&self.monitors).is_empty()
    }

    // ---------------------------------------------------------------- notifications

    fn notifications_call<R: serde::de::DeserializeOwned + zbus::zvariant::Type + Send + 'static>(
        &self,
        method: &'static str,
        body: impl serde::Serialize + zbus::zvariant::DynamicType + Send + 'static,
    ) -> Result<R, String> {
        let conn = self.client.clone();
        match bounded(CALL_LIMIT, move || call_ret::<_, R>(&conn, &Target::new(NOTIFICATIONS, "/org/freedesktop/Notifications", NOTIFICATIONS), method, &body)) {
            Some(Ok(r)) => Ok(r),
            Some(Err(e)) if e.is_absent() => Err("the notification service is not running".into()),
            Some(Err(e)) => Err(format!("the notification service refused: {e}")),
            None => Err("the notification service did not answer".into()),
        }
    }

    pub fn add_notification(&self, app_id: &str, id: &str, o: &HashMap<String, OwnedValue>) -> Result<(), PortalError> {
        let id = tidy(id, MAX_NAME);
        if id.is_empty() {
            return Err(PortalError::InvalidArgument("a notification needs an id".into()));
        }
        let n = note(app_id, &opt_str(o, "title").unwrap_or_default(), &opt_str(o, "body").unwrap_or_default(), &icon_name(o), &opt_str(o, "priority").unwrap_or_default());
        if n.title.is_empty() && n.body.is_empty() {
            return Err(PortalError::InvalidArgument("a notification needs a title or a text".into()));
        }
        let app_key = tidy(app_id, MAX_NAME);
        let replaces = lock(&self.notes).get(&app_key, &id).unwrap_or(0);
        let mut hints: HashMap<String, Value<'static>> = HashMap::new();
        hints.insert("urgency".into(), Value::U8(n.urgency));
        if !app_key.is_empty() {
            hints.insert("desktop-entry".into(), Value::from(app_key.clone()));
        }
        let actions: Vec<String> = Vec::new();
        let number: u32 = self
            .notifications_call("Notify", (n.app.clone(), replaces, n.icon.clone(), n.title.clone(), n.body.clone(), actions, hints, -1i32))
            .map_err(PortalError::Failed)?;
        lock(&self.notes).put(&app_key, &id, number);
        Ok(())
    }

    pub fn remove_notification(&self, app_id: &str, id: &str) -> Result<(), PortalError> {
        let (app_key, id) = (tidy(app_id, MAX_NAME), tidy(id, MAX_NAME));
        let Some(number) = lock(&self.notes).take(&app_key, &id) else { return Ok(()) };
        // an unknown number is not an error for the freedesktop interface either
        self.notifications_call::<()>("CloseNotification", (number,)).map_err(PortalError::Failed)
    }

    // ---------------------------------------------------------------- screenshots

    pub fn begin_screenshot(self: &Arc<Self>, handle: &str, app_id: &str) -> Result<Arc<AtomicBool>, PortalError> {
        let req = Req::new(&tidy(app_id, MAX_NAME), Kind::Screenshot);
        let cancel = req.cancel.clone();
        self.export_request(handle, req)?;
        Ok(cancel)
    }

    // ---------------------------------------------------------------- what `status` and `inhibitors` show

    pub fn inhibitors(&self) -> Vec<(String, String, String)> {
        let mut v: Vec<_> = lock(&self.reqs).values().filter(|r| matches!(r.kind, Kind::Inhibit)).map(|r| (r.app.clone(), r.what.clone(), r.why.clone())).collect();
        v.sort();
        v
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let t = lock(&self.reqs);
        (t.values().filter(|r| matches!(r.kind, Kind::Inhibit) && r.fd.is_some()).count(), t.len(), lock(&self.monitors).len(), lock(&self.notes).len())
    }
}

pub struct Settings {
    pub portal: Arc<Portal>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Settings")]
impl Settings {
    fn read_all(&self, namespaces: Vec<String>) -> HashMap<String, HashMap<String, OwnedValue>> {
        self.portal.read_all(&namespaces)
    }

    fn read(&self, namespace: &str, key: &str) -> Result<OwnedValue, PortalError> {
        self.portal.read(namespace, key)
    }

    fn read_one(&self, namespace: &str, key: &str) -> Result<OwnedValue, PortalError> {
        self.portal.read(namespace, key)
    }

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

pub struct Inhibit {
    pub portal: Arc<Portal>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Inhibit")]
impl Inhibit {
    fn inhibit(&self, handle: ObjectPath<'_>, app_id: &str, _window: &str, flags: u32, options: HashMap<String, OwnedValue>) -> Result<(), PortalError> {
        let reason = opt_str(&options, "reason");
        self.portal.inhibit(handle.as_str(), app_id, flags, reason.as_deref())
    }

    fn create_monitor(&self, _handle: ObjectPath<'_>, session_handle: ObjectPath<'_>, _app_id: &str, _window: &str) -> Result<u32, PortalError> {
        self.portal.create_monitor(session_handle.as_str()).map(|()| 0)
    }

    /// Nothing here ever sends the "query end" state, so there is nothing to answer.
    fn query_end_response(&self, _session_handle: ObjectPath<'_>) {}

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        3
    }
}

pub struct Notification {
    pub portal: Arc<Portal>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Notification")]
impl Notification {
    fn add_notification(&self, app_id: &str, id: &str, notification: HashMap<String, OwnedValue>) -> Result<(), PortalError> {
        self.portal.add_notification(app_id, id, &notification)
    }

    fn remove_notification(&self, app_id: &str, id: &str) -> Result<(), PortalError> {
        self.portal.remove_notification(app_id, id)
    }

    #[zbus(property(emits_changed_signal = "const"), name = "SupportedOptions")]
    fn supported_options(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

pub struct Screenshot {
    pub portal: Arc<Portal>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Screenshot {
    /// Asynchronous on purpose: this waits for the person (and for the compositor), and a method that blocked would hold up every
    /// other call on this connection.
    async fn screenshot(&self, handle: ObjectPath<'_>, app_id: String, _parent_window: String, _options: HashMap<String, OwnedValue>) -> Result<(u32, HashMap<String, OwnedValue>), PortalError> {
        let handle = handle.to_string();
        let cancel = self.portal.begin_screenshot(&handle, &app_id)?;
        let (tx, rx) = channel();
        {
            let (p, app) = (self.portal.clone(), tidy(&app_id, MAX_NAME));
            std::thread::spawn(move || {
                let _ = tx.send(p.take_screenshot(&app, &cancel));
            });
        }
        let shot = loop {
            match rx.try_recv() {
                Ok(s) => break s,
                Err(TryRecvError::Empty) => {
                    async_io::Timer::after(Duration::from_millis(25)).await;
                }
                Err(TryRecvError::Disconnected) => break Shot::Failed("the screenshot job ended without an answer".into()),
            }
        };
        self.portal.close_request(&handle);
        let mut results = HashMap::new();
        if let Shot::Done(uri) = &shot {
            results.insert("uri".to_string(), OwnedValue::try_from(Value::from(uri.clone())).expect("text"));
        }
        Ok((shot.response(), results))
    }

    /// Picking a colour needs a pointer-driven picker; there is none, so the answer is "no".
    fn pick_color(&self, _handle: ObjectPath<'_>, app_id: &str, _parent_window: &str, _options: HashMap<String, OwnedValue>) -> (u32, HashMap<String, OwnedValue>) {
        self.portal.warn_once("pick-color", &format!("{:?} asked to pick a colour from the screen, which is not offered", tidy(app_id, MAX_NAME)));
        (2, HashMap::new())
    }

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_table_replaces_withdraws_and_stays_small() {
        let mut n = Notes::default();
        assert_eq!(n.get("a", "1"), None);
        n.put("a", "1", 10);
        n.put("a", "1", 11);
        n.put("b", "1", 12);
        assert_eq!((n.get("a", "1"), n.get("b", "1"), n.len()), (Some(11), Some(12), 2));
        assert_eq!(n.take("a", "1"), Some(11));
        assert_eq!(n.take("a", "1"), None);
        for i in 0..(MAX_NOTES + 50) {
            n.put("c", &i.to_string(), i as u32 + 1);
        }
        assert_eq!(n.len(), MAX_NOTES);
        assert_eq!(n.get("c", "0"), None, "the oldest are forgotten first");
        assert_eq!(n.get("c", &(MAX_NOTES + 49).to_string()), Some(MAX_NOTES as u32 + 50));
        assert_eq!(n.get("b", "1"), None);
        assert!(!n.is_empty());
    }

    #[test]
    fn a_call_that_never_returns_is_given_up_on() {
        let t = std::time::Instant::now();
        assert_eq!(bounded(Duration::from_millis(100), || std::thread::sleep(Duration::from_secs(3))), None);
        assert!(t.elapsed() < Duration::from_secs(2));
        assert_eq!(bounded(Duration::from_secs(2), || 7), Some(7));
    }

    fn dict(entries: Vec<(&str, Value<'_>)>) -> HashMap<String, OwnedValue> {
        entries.into_iter().map(|(k, v)| (k.to_string(), OwnedValue::try_from(v).unwrap())).collect()
    }

    fn themed(names: &[&str]) -> Value<'static> {
        let arr: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        Value::Structure(StructureBuilder::new().add_field("themed".to_string()).add_field(Value::from(arr)).build().unwrap())
    }

    #[test]
    fn icons_are_read_from_serialized_gicons() {
        assert_eq!(icon_name(&dict(vec![("icon", themed(&["mail-unread", "mail"]))])), "mail-unread");
        let file = Value::Structure(StructureBuilder::new().add_field("file".to_string()).add_field(Value::from("file:///usr/share/x.png".to_string())).build().unwrap());
        assert_eq!(icon_name(&dict(vec![("icon", file)])), "/usr/share/x.png");
        let bytes = Value::Structure(StructureBuilder::new().add_field("bytes".to_string()).add_field(Value::from(vec![1u8, 2, 3])).build().unwrap());
        assert_eq!(icon_name(&dict(vec![("icon", bytes)])), "");
        assert_eq!(icon_name(&dict(vec![("icon", Value::from("plain".to_string()))])), "");
        assert_eq!(icon_name(&dict(vec![])), "");
        assert_eq!(icon_name(&dict(vec![("icon", themed(&[]))])), "");
    }

    #[test]
    fn text_options_are_read_with_or_without_an_extra_variant() {
        let o = dict(vec![("title", Value::from("Hi".to_string())), ("body", Value::Value(Box::new(Value::from("There".to_string())))), ("n", Value::U32(3))]);
        assert_eq!(opt_str(&o, "title").as_deref(), Some("Hi"));
        assert_eq!(opt_str(&o, "body").as_deref(), Some("There"));
        assert_eq!(opt_str(&o, "n"), None);
        assert_eq!(opt_str(&o, "missing"), None);
    }

    #[test]
    fn setting_values_have_the_types_the_portal_documents() {
        assert_eq!(to_value(&Val::U32(2)).value_signature().to_string(), "u");
        assert_eq!(to_value(&Val::Rgb(0.1, 0.2, 0.3)).value_signature().to_string(), "(ddd)");
        assert_eq!(to_value(&Val::Str("x".into())).value_signature().to_string(), "s");
        assert_eq!(to_value(&Val::F64(1.5)).value_signature().to_string(), "d");
        assert_eq!(to_value(&Val::Bool(true)).value_signature().to_string(), "b");
    }
}
