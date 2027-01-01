//! `malva-btd`: the Bluetooth adapter and devices, scanning, pairing (with the PIN and passkey questions answered by a
//! person), connecting, and removing devices, on top of BlueZ (on the **system** bus).
//!
//! What it does:
//!
//! * It shows the adapter (on or off, scanning, visible to others) and the devices BlueZ knows, in the order a list wants them
//!   (connected, paired, nearest), with a kind and the name of a Material Symbols glyph for each, and the battery level of
//!   devices that report one.
//! * It is BlueZ's **pairing agent** (`org.bluez.Agent1`, capability `KeyboardDisplay`). When a device needs a confirmation,
//!   a PIN, a passkey or an authorisation, btd makes a *prompt* and waits for a person to answer it with the `answer` or
//!   `reject` verbs (the Settings app does that), up to `prompt-timeout-seconds`. A request that a remote device started
//!   (nobody pressed "pair" here) is also announced to the panel as a notification.
//! * `pair ADDR` pairs, marks the device trusted and connects it, and waits for the outcome.
//! * Scanning stops by itself after `scan-timeout-seconds`, so a settings page that was closed does not leave the radio busy.
//!
//! `malva-ctl` verbs: `status`, `devices [all|paired|connected]`, `info ADDR`, `power on|off`, `scan on|off`, `pair ADDR`,
//! `cancel ADDR`, `connect ADDR`, `disconnect ADDR`, `remove ADDR`, `trust ADDR on|off`, `rename NAME`, `discoverable
//! on|off [SECONDS]`, `prompts`, `answer ID TEXT`, `reject ID`, `refresh`, and `watch`. Events: `available`, `powered`,
//! `discovering`, `discoverable`, `devices PAIRED CONNECTED`, `connected ADDR NAME` (a new watcher gets one for each connected
//! device), then as they happen `device-added`, `device-removed`, `renamed`, `paired`, `unpaired`, `connected`,
//! `disconnected`, `battery ADDR PERCENT`, `pair-failed ADDR REASON`, `prompt ID KIND ADDR NAME TEXT` and `prompt-done ID HOW`.
//!
//! Configuration (`<config>/malva/btd.conf`): `bus-address` (a bus other than the system bus, for tests), `panel-socket`,
//! `poll-seconds` (10), `refresh-gap-ms` (300: devices report their signal strength all the time while scanning),
//! `scan-timeout-seconds` (120), `prompt-timeout-seconds` (60). SIGHUP re-reads them (the two timeouts at once, the other
//! two at the next start).
//!
//! Not done: file transfer (OBEX), the audio profile choice (A2DP or headset), LE-only devices that need GATT, several
//! adapters (the first one is used), and blocking devices.
//!
//! The D-Bus calls follow BlueZ's documented API; they were tested against a fake that implements that API (`malva-fakes`),
//! not against a real BlueZ.

pub mod model;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use malva_bus::zbus::blocking::Connection;
use malva_bus::zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};
use malva_bus::{call, connect, event, has_owner, managed_objects, poke_on, run_loop_with, set_prop, BusKind, Hub, Target, Tick};
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::notify::{send_to, Notification, Urgency};
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::{log_info, log_warn};

use model::*;

pub static SPEC: Spec = Spec {
    name: "btd",
    about: "The Malva Bluetooth service: adapter and devices, scanning, pairing with PIN and passkey prompts, connecting (BlueZ).",
    options: &[],
    flags: &[],
};

const BLUEZ: &str = "org.bluez";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
const DEVICE_IFACE: &str = "org.bluez.Device1";
const BATTERY_IFACE: &str = "org.bluez.Battery1";
const AGENT_PATH: &str = "/org/malva/btd/agent";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn at(path: &str, iface: &str) -> Target {
    Target::new(BLUEZ, path, iface)
}

#[derive(Clone)]
struct Cfg {
    panel_socket: Option<String>,
    poll: Duration,
    gap: Duration,
    scan_timeout: Duration,
    prompt_timeout: Duration,
}

impl Cfg {
    fn from_conf(c: &malva_core::conf::Conf) -> Cfg {
        Cfg {
            panel_socket: c.get("panel-socket").map(str::to_string),
            poll: Duration::from_secs(c.u64("poll-seconds", 10).clamp(1, 3600)),
            gap: Duration::from_millis(c.u64("refresh-gap-ms", 300).clamp(0, 60_000)),
            scan_timeout: Duration::from_secs(c.u64("scan-timeout-seconds", 120).clamp(1, 3600)),
            prompt_timeout: Duration::from_secs(c.u64("prompt-timeout-seconds", 60).clamp(1, 600)),
        }
    }
}

// --------------------------------------------------------------------------------------------------------- reading state

fn read_state(conn: &Connection) -> BtState {
    let mut s = BtState { bluez: has_owner(conn, BLUEZ), ..BtState::default() };
    if !s.bluez {
        return s;
    }
    let Ok(objects) = managed_objects(conn, BLUEZ, "/") else { return s };
    let mut paths: Vec<&String> = objects.keys().collect();
    paths.sort();
    let Some(adapter_path) = paths.iter().find(|p| objects[**p].contains_key(ADAPTER_IFACE)).map(|p| (*p).clone()) else { return s };
    if let Some(p) = objects[&adapter_path].get(ADAPTER_IFACE) {
        s.adapter = Some(Adapter {
            path: adapter_path.clone(),
            address: p.str("Address").unwrap_or_default(),
            alias: p.str("Alias").or_else(|| p.str("Name")).unwrap_or_default(),
            powered: p.bool("Powered").unwrap_or(false),
            discovering: p.bool("Discovering").unwrap_or(false),
            discoverable: p.bool("Discoverable").unwrap_or(false),
            pairable: p.bool("Pairable").unwrap_or(false),
        });
    }
    for path in paths {
        let Some(d) = objects[path].get(DEVICE_IFACE) else { continue };
        if d.str("Adapter").is_some_and(|a| a != adapter_path) {
            continue;
        }
        let address = d.str("Address").unwrap_or_default();
        let icon = d.str("Icon").unwrap_or_default();
        s.devices.push(Device {
            path: path.clone(),
            alias: d.str("Alias").or_else(|| d.str("Name")).filter(|a| !a.is_empty()).unwrap_or_else(|| address.replace(':', "-")),
            kind: Kind::from(&icon, d.u32("Class").unwrap_or(0)),
            icon,
            paired: d.bool("Paired").unwrap_or(false),
            trusted: d.bool("Trusted").unwrap_or(false),
            connected: d.bool("Connected").unwrap_or(false),
            blocked: d.bool("Blocked").unwrap_or(false),
            rssi: d.i64("RSSI").and_then(|n| i16::try_from(n).ok()),
            battery: objects[path].get(BATTERY_IFACE).and_then(|b| b.u32("Percentage")).map(|n| n.min(100) as u8),
            address,
        });
    }
    sort_devices(&mut s.devices);
    s
}

// ---------------------------------------------------------------------------------------------------------------- prompts

struct Slot {
    prompt: Prompt,
    answer: Option<Answer>,
    cancelled: bool,
    created: Instant,
}

#[derive(Default)]
struct Book {
    next: u32,
    slots: Vec<Slot>,
}

/// What a prompt came to.
enum Poll {
    Waiting,
    Answered(Answer),
    Cancelled,
}

#[derive(zbus::DBusError, Debug)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
    Canceled(String),
}

struct Core {
    conn: Connection,
    hub: Arc<Hub<BtState>>,
    prev: Mutex<BtState>,
    dirs: Dirs,
    cfg: Mutex<Cfg>,
    book: Mutex<Book>,
    /// The address of the device a `pair` verb is pairing now: its questions come from the person who asked, so they are not
    /// announced as notifications.
    pairing: Mutex<Option<String>>,
    scan_since: Mutex<Option<Instant>>,
    agent_registered: Mutex<bool>,
    /// How many times BlueZ has released the agent; a registration that sees this change underneath it did not hold.
    agent_releases: AtomicU64,
}

impl Core {
    fn refresh(&self) -> BtState {
        let mut prev = lock(&self.prev);
        let new = read_state(&self.conn);
        let events = diff(&prev, &new);
        self.hub.publish(new.clone(), events);
        // a pairing code on the screen is no longer needed once the device is paired
        for e in &events_paired(&prev, &new) {
            self.close_where(|p| matches!(p.kind, PromptKind::DisplayPasskey | PromptKind::DisplayPin) && p.address == *e, "paired");
        }
        *prev = new.clone();
        new
    }

    fn live(&self) -> Result<BtState, String> {
        let s = self.refresh();
        if !s.bluez {
            return Err("BlueZ is not running".into());
        }
        if s.adapter.is_none() {
            return Err("this computer has no Bluetooth adapter".into());
        }
        Ok(s)
    }

    fn powered(&self) -> Result<BtState, String> {
        let s = self.live()?;
        if !s.powered() {
            return Err("Bluetooth is off".into());
        }
        Ok(s)
    }

    fn device(&self, address: &str) -> Result<(BtState, Device), String> {
        let s = self.live()?;
        let d = s.find(address).cloned().ok_or_else(|| format!("no device with the address `{address}` (scan first)"))?;
        Ok((s, d))
    }

    fn adapter_path(&self) -> Result<String, String> {
        Ok(self.live()?.adapter.map(|a| a.path).unwrap_or_default())
    }

    // ---- the agent

    fn ensure_agent(&self) {
        let bluez = self.hub.with(|s| s.bluez);
        if !bluez {
            *lock(&self.agent_registered) = false;
            return;
        }
        if *lock(&self.agent_registered) {
            return;
        }
        // BlueZ calls the agent (Release, among others) through this same connection, and those calls need `agent_registered`.
        // So it is never held while waiting for BlueZ; a Release that comes meanwhile is counted instead.
        let releases = self.agent_releases.load(Ordering::SeqCst);
        let manager = at("/org/bluez", "org.bluez.AgentManager1");
        let Ok(path) = ObjectPath::try_from(AGENT_PATH) else { return };
        match call(&self.conn, &manager, "RegisterAgent", &(&path, "KeyboardDisplay")) {
            Ok(_) => {}
            Err(e) if e.to_string().contains("AlreadyExists") => {}
            Err(e) => {
                log_warn!("cannot register the pairing agent: {e}");
                return;
            }
        }
        if self.agent_releases.load(Ordering::SeqCst) != releases {
            log_info!("BlueZ released the pairing agent while it was being registered; trying again");
            return;
        }
        if let Err(e) = call(&self.conn, &manager, "RequestDefaultAgent", &(&path,)) {
            log_warn!("cannot become the default pairing agent: {e}");
        }
        if self.agent_releases.load(Ordering::SeqCst) != releases {
            log_info!("BlueZ released the pairing agent while it was being registered; trying again");
            return;
        }
        *lock(&self.agent_registered) = true;
        log_info!("registered as BlueZ's pairing agent");
    }

    fn notify(&self, title: &str, body: &str, id: &str) {
        let mut n = Notification::new("Bluetooth", title, body);
        n.icon = "bluetooth".to_string();
        n.urgency = Urgency::Normal;
        n.id = Some(id.to_string());
        let sock = lock(&self.cfg).panel_socket.as_ref().map(std::path::PathBuf::from).unwrap_or_else(|| self.dirs.panel_socket());
        if let Err(e) = send_to(&sock, &n) {
            log_warn!("cannot hand a notification to the panel ({}): {e}", sock.display());
        }
    }

    fn alias_of(&self, path: &str) -> (String, String) {
        let address = address_from_path(path);
        let alias = self.hub.with(|s| s.find(&address).map(|d| d.alias.clone())).unwrap_or_else(|| address.clone());
        (address, alias)
    }

    /// Puts a question on the book and tells the watchers; returns its id.
    fn open_prompt(&self, kind: PromptKind, device_path: &str, text: &str) -> u32 {
        let (address, alias) = self.alias_of(device_path);
        let id = {
            let mut b = lock(&self.book);
            b.next += 1;
            let id = b.next;
            b.slots.push(Slot { prompt: Prompt { id, kind, address: address.clone(), alias: alias.clone(), text: text.to_string() }, answer: None, cancelled: false, created: Instant::now() });
            id
        };
        // (the book is not locked while the watchers are told: a new watcher locks the hub, then the book)
        self.hub.emit(event("prompt", &[&id.to_string(), kind.name(), &address, &alias, text]));
        let ours = lock(&self.pairing).as_deref() == Some(address.as_str());
        if !ours && kind.needs_answer() {
            let body = match kind {
                PromptKind::Confirm => format!("{alias} wants to pair. Make sure the code {text} is the same on both. Open Settings, Bluetooth to answer."),
                PromptKind::AuthorizeService => format!("{alias} wants to use a Bluetooth service. Open Settings, Bluetooth to answer."),
                _ => format!("{alias} wants to pair. Open Settings, Bluetooth to answer."),
            };
            self.notify("Bluetooth request", &body, &format!("bluetooth.prompt.{id}"));
        }
        id
    }

    fn close_where(&self, pred: impl Fn(&Prompt) -> bool, how: &str) {
        let closed: Vec<u32> = {
            let mut b = lock(&self.book);
            let ids = b.slots.iter().filter(|s| pred(&s.prompt)).map(|s| s.prompt.id).collect::<Vec<_>>();
            b.slots.retain(|s| !ids.contains(&s.prompt.id));
            ids
        };
        for id in closed {
            self.hub.emit(event("prompt-done", &[&id.to_string(), how]));
        }
    }

    fn poll_prompt(&self, id: u32) -> Poll {
        let b = lock(&self.book);
        match b.slots.iter().find(|s| s.prompt.id == id) {
            None => Poll::Cancelled,
            Some(s) if s.cancelled => Poll::Cancelled,
            Some(s) => s.answer.clone().map(Poll::Answered).unwrap_or(Poll::Waiting),
        }
    }

    /// BlueZ asks a question and waits: a person answers within the timeout, or the question is dropped.
    async fn ask(&self, kind: PromptKind, device_path: &str, text: &str) -> Result<Answer, AgentError> {
        let id = self.open_prompt(kind, device_path, text);
        let deadline = Instant::now() + lock(&self.cfg).prompt_timeout;
        let (result, how) = loop {
            match self.poll_prompt(id) {
                Poll::Answered(a) => break (Ok(a), "answered"),
                Poll::Cancelled => break (Err(AgentError::Canceled("the request was cancelled".into())), "cancelled"),
                Poll::Waiting => {}
            }
            if Instant::now() >= deadline {
                break (Err(AgentError::Canceled("nobody answered in time".into())), "timeout");
            }
            async_io::Timer::after(Duration::from_millis(40)).await;
        };
        self.close_where(|p| p.id == id, how);
        result
    }

    fn answer(&self, id: u32, text: &str, reject: bool) -> Result<(), String> {
        let mut b = lock(&self.book);
        let slot = b.slots.iter_mut().find(|s| s.prompt.id == id).ok_or_else(|| format!("no question with the number {id} (it may have timed out)"))?;
        if slot.answer.is_some() {
            return Err(format!("question {id} was answered already"));
        }
        slot.answer = Some(if reject { Answer::No } else { parse_answer(slot.prompt.kind, text)? });
        Ok(())
    }

    fn cancel_prompts(&self) {
        for s in lock(&self.book).slots.iter_mut() {
            s.cancelled = true;
        }
        self.close_where(|p| !p.kind.needs_answer(), "cancelled");
    }

    /// Passkeys that were only shown go away after a minute.
    fn expire_displays(&self) {
        let old: Vec<u32> = lock(&self.book).slots.iter().filter(|s| !s.prompt.kind.needs_answer() && s.created.elapsed() > Duration::from_secs(60)).map(|s| s.prompt.id).collect();
        self.close_where(|p| old.contains(&p.id), "timeout");
    }

    // ---- scanning

    fn stop_scan(&self) {
        *lock(&self.scan_since) = None;
        if let Ok(path) = self.adapter_path() {
            // "No discovery started" is fine: it is already off
            let _ = call(&self.conn, &at(&path, ADAPTER_IFACE), "StopDiscovery", &());
        }
    }

    fn check_scan_timeout(&self, s: &BtState) {
        let mut since = lock(&self.scan_since);
        let on = s.adapter.as_ref().is_some_and(|a| a.discovering);
        match (*since, on) {
            (_, false) => *since = None,
            (Some(t), true) if t.elapsed() >= lock(&self.cfg).scan_timeout => {
                *since = None;
                drop(since);
                log_info!("scanning stopped by itself after the time limit");
                if let Some(a) = &s.adapter {
                    let _ = call(&self.conn, &at(&a.path, ADAPTER_IFACE), "StopDiscovery", &());
                }
            }
            _ => {}
        }
    }

    // ---- verbs that wait

    fn pair(&self, address: &str) -> Result<String, String> {
        let s = self.powered()?;
        let d = s.find(address).cloned().ok_or_else(|| format!("no device with the address `{address}` (scan first)"))?;
        if d.paired {
            return Err("already paired".into());
        }
        self.ensure_agent();
        if !*lock(&self.agent_registered) {
            return Err("BlueZ did not accept Malva as the pairing agent".into());
        }
        {
            let mut p = lock(&self.pairing);
            if let Some(other) = p.as_ref() {
                return Err(format!("already pairing with {other}"));
            }
            *p = Some(d.address.clone());
        }
        let result = call(&self.conn, &at(&d.path, DEVICE_IFACE), "Pair", &());
        *lock(&self.pairing) = None;
        match result {
            Ok(_) => {
                if let Err(e) = set_prop(&self.conn, &at(&d.path, DEVICE_IFACE), "Trusted", Value::Bool(true)) {
                    log_warn!("cannot mark {} as trusted: {e}", d.alias);
                }
                let connected = call(&self.conn, &at(&d.path, DEVICE_IFACE), "Connect", &());
                self.refresh();
                match connected {
                    Ok(_) => Ok(format!("paired with {}", d.alias)),
                    Err(e) => Ok(format!("paired with {}, but it did not connect: {}", d.alias, bluez_error(&e.to_string()))),
                }
            }
            Err(e) => {
                let why = bluez_error(&e.to_string());
                self.refresh();
                self.hub.emit(event("pair-failed", &[&d.address, &why]));
                log_warn!("pairing with {} failed: {why}", d.alias);
                Err(why)
            }
        }
    }
}

/// Addresses of the devices that became paired between two readings.
fn events_paired(old: &BtState, new: &BtState) -> Vec<String> {
    new.devices.iter().filter(|n| n.paired && old.devices.iter().find(|o| o.address == n.address).is_some_and(|o| !o.paired)).map(|d| d.address.clone()).collect()
}

struct Agent {
    core: Arc<Core>,
}

fn rejected() -> AgentError {
    AgentError::Rejected("rejected".into())
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl Agent {
    fn release(&self) {
        log_info!("BlueZ released the pairing agent");
        self.core.agent_releases.fetch_add(1, Ordering::SeqCst);
        *lock(&self.core.agent_registered) = false;
        self.core.hub.poke(); // register again soon, if BlueZ is still there
    }

    async fn request_pin_code(&self, device: OwnedObjectPath) -> Result<String, AgentError> {
        match self.core.ask(PromptKind::Pin, device.as_str(), "").await? {
            Answer::Text(t) => Ok(t),
            _ => Err(rejected()),
        }
    }

    fn display_pin_code(&self, device: OwnedObjectPath, pincode: String) {
        self.core.open_prompt(PromptKind::DisplayPin, device.as_str(), &pincode);
    }

    async fn request_passkey(&self, device: OwnedObjectPath) -> Result<u32, AgentError> {
        match self.core.ask(PromptKind::Passkey, device.as_str(), "").await? {
            Answer::Number(n) => Ok(n),
            _ => Err(rejected()),
        }
    }

    fn display_passkey(&self, device: OwnedObjectPath, passkey: u32, _entered: u16) {
        // BlueZ repeats this call as the other person types; one prompt is enough
        let address = address_from_path(device.as_str());
        let shown = lock(&self.core.book).slots.iter().any(|s| s.prompt.kind == PromptKind::DisplayPasskey && s.prompt.address == address);
        if !shown {
            self.core.open_prompt(PromptKind::DisplayPasskey, device.as_str(), &format_passkey(passkey));
        }
    }

    async fn request_confirmation(&self, device: OwnedObjectPath, passkey: u32) -> Result<(), AgentError> {
        match self.core.ask(PromptKind::Confirm, device.as_str(), &format_passkey(passkey)).await? {
            Answer::Yes => Ok(()),
            _ => Err(rejected()),
        }
    }

    async fn request_authorization(&self, device: OwnedObjectPath) -> Result<(), AgentError> {
        match self.core.ask(PromptKind::Authorize, device.as_str(), "").await? {
            Answer::Yes => Ok(()),
            _ => Err(rejected()),
        }
    }

    async fn authorize_service(&self, device: OwnedObjectPath, uuid: String) -> Result<(), AgentError> {
        // a device that was paired here has been allowed already; anything else is asked
        let address = address_from_path(device.as_str());
        if self.core.hub.with(|s| s.find(&address).is_some_and(|d| d.paired && d.trusted)) {
            return Ok(());
        }
        match self.core.ask(PromptKind::AuthorizeService, device.as_str(), &uuid).await? {
            Answer::Yes => Ok(()),
            _ => Err(rejected()),
        }
    }

    fn cancel(&self) {
        self.core.cancel_prompts();
    }
}

// ----------------------------------------------------------------------------------------------------------- the service

struct Ctl {
    core: Arc<Core>,
}

fn row_of(d: &Device) -> Vec<String> {
    vec![
        d.address.clone(),
        d.alias.clone(),
        d.kind.name().to_string(),
        d.kind.glyph().to_string(),
        yn(d.paired).to_string(),
        yn(d.trusted).to_string(),
        yn(d.connected).to_string(),
        d.rssi.map(|r| r.to_string()).unwrap_or_else(|| "-".into()),
        d.battery.map(|b| b.to_string()).unwrap_or_else(|| "-".into()),
    ]
}

fn on_off_arg(req: &Request, i: usize) -> Result<bool, String> {
    match req.need(i, "on or off")? {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!("`{other}` is not on or off")),
    }
}

impl Ctl {
    fn with_device(&self, req: &Request, f: impl FnOnce(&Core, &BtState, &Device) -> Result<String, String>) -> Result<String, String> {
        let addr = req.need(0, "a device address")?;
        let (s, d) = self.core.device(addr)?;
        f(&self.core, &s, &d)
    }
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let core = &self.core;
        match req.verb.as_str() {
            "status" => {
                let s = core.hub.get();
                let a = s.adapter.clone().unwrap_or_default();
                reply.row(&["available", yn(s.bluez && s.adapter.is_some())]);
                reply.row(&["powered", yn(a.powered)]);
                reply.row(&["discovering", yn(a.discovering)]);
                reply.row(&["discoverable", yn(a.discoverable)]);
                reply.row(&["pairable", yn(a.pairable)]);
                reply.row(&["name", if a.alias.is_empty() { "-" } else { a.alias.as_str() }]);
                reply.row(&["address", if a.address.is_empty() { "-" } else { a.address.as_str() }]);
                reply.row(&["paired".to_string(), s.paired_count().to_string()]);
                reply.row(&["connected".to_string(), s.connected_count().to_string()]);
                reply.row(&["agent", yn(*lock(&core.agent_registered))]);
                reply.row(&["prompts".to_string(), lock(&core.book).slots.len().to_string()]);
                Ok(())
            }
            "devices" => {
                let s = core.hub.get();
                let which = req.arg(0).unwrap_or("");
                for d in &s.devices {
                    let named = d.alias != d.address.replace(':', "-");
                    let show = match which {
                        "all" => true,
                        "paired" => d.paired,
                        "connected" => d.connected,
                        "" => d.paired || named,
                        other => return Err(format!("`{other}` is not all, paired or connected")),
                    };
                    if show {
                        reply.row(&row_of(d));
                    }
                }
                Ok(())
            }
            "info" => {
                let addr = req.need(0, "a device address")?;
                let s = core.hub.get();
                let d = s.find(addr).ok_or_else(|| format!("no device with the address `{addr}`"))?;
                let r = row_of(d);
                for (k, v) in ["address", "name", "kind", "glyph", "paired", "trusted", "connected", "rssi", "battery"].iter().zip(r) {
                    reply.row(&[k.to_string(), v]);
                }
                Ok(())
            }
            "power" => {
                let on = on_off_arg(req, 0)?;
                let path = core.adapter_path()?;
                set_prop(&core.conn, &at(&path, ADAPTER_IFACE), "Powered", Value::Bool(on)).map_err(|e| bluez_error(&e.to_string()))?;
                core.refresh();
                reply.one(on_off(on));
                Ok(())
            }
            "scan" => {
                if on_off_arg(req, 0)? {
                    let s = core.powered()?;
                    let path = s.adapter.map(|a| a.path).unwrap_or_default();
                    match call(&core.conn, &at(&path, ADAPTER_IFACE), "StartDiscovery", &()) {
                        Ok(_) => {}
                        // already scanning (by us or by another program): fine
                        Err(e) if e.to_string().contains("InProgress") => {}
                        Err(e) => return Err(bluez_error(&e.to_string())),
                    }
                    *lock(&core.scan_since) = Some(Instant::now());
                    core.refresh();
                    reply.one("scanning");
                } else {
                    core.stop_scan();
                    core.refresh();
                    reply.one("stopped");
                }
                Ok(())
            }
            "pair" => {
                let addr = req.need(0, "a device address")?;
                reply.one(core.pair(addr)?);
                Ok(())
            }
            "cancel" => {
                let r = self.with_device(req, |c, _, d| {
                    call(&c.conn, &at(&d.path, DEVICE_IFACE), "CancelPairing", &()).map_err(|e| bluez_error(&e.to_string()))?;
                    Ok("cancelling".into())
                })?;
                reply.one(r);
                Ok(())
            }
            "connect" => {
                let r = self.with_device(req, |c, s, d| {
                    if !s.powered() {
                        return Err("Bluetooth is off".into());
                    }
                    if !d.paired {
                        return Err("pair the device first".into());
                    }
                    call(&c.conn, &at(&d.path, DEVICE_IFACE), "Connect", &()).map_err(|e| bluez_error(&e.to_string()))?;
                    c.refresh();
                    Ok(format!("connected to {}", d.alias))
                })?;
                reply.one(r);
                Ok(())
            }
            "disconnect" => {
                let r = self.with_device(req, |c, _, d| {
                    call(&c.conn, &at(&d.path, DEVICE_IFACE), "Disconnect", &()).map_err(|e| bluez_error(&e.to_string()))?;
                    c.refresh();
                    Ok(format!("disconnected from {}", d.alias))
                })?;
                reply.one(r);
                Ok(())
            }
            "remove" => {
                let r = self.with_device(req, |c, s, d| {
                    let adapter = s.adapter.as_ref().map(|a| a.path.clone()).unwrap_or_default();
                    let path = ObjectPath::try_from(d.path.as_str()).map_err(|e| e.to_string())?;
                    call(&c.conn, &at(&adapter, ADAPTER_IFACE), "RemoveDevice", &(&path,)).map_err(|e| bluez_error(&e.to_string()))?;
                    c.refresh();
                    Ok(format!("removed {}", d.alias))
                })?;
                reply.one(r);
                Ok(())
            }
            "trust" => {
                let on = on_off_arg(req, 1)?;
                let r = self.with_device(req, |c, _, d| {
                    set_prop(&c.conn, &at(&d.path, DEVICE_IFACE), "Trusted", Value::Bool(on)).map_err(|e| bluez_error(&e.to_string()))?;
                    c.refresh();
                    Ok(format!("{} is {}trusted", d.alias, if on { "" } else { "not " }))
                })?;
                reply.one(r);
                Ok(())
            }
            "rename" => {
                let name = req.need(0, "a name")?.trim();
                if name.is_empty() || name.len() > 248 {
                    return Err("a Bluetooth name is 1 to 248 bytes".into());
                }
                let path = core.adapter_path()?;
                set_prop(&core.conn, &at(&path, ADAPTER_IFACE), "Alias", Value::new(name.to_string())).map_err(|e| bluez_error(&e.to_string()))?;
                core.refresh();
                reply.one(name.to_string());
                Ok(())
            }
            "discoverable" => {
                let on = on_off_arg(req, 0)?;
                let secs: u32 = match req.arg(1) {
                    Some(n) => n.parse().map_err(|_| format!("`{n}` is not a number of seconds"))?,
                    None => 180,
                };
                let s = core.powered()?;
                let path = s.adapter.map(|a| a.path).unwrap_or_default();
                if on {
                    set_prop(&core.conn, &at(&path, ADAPTER_IFACE), "DiscoverableTimeout", Value::U32(secs)).map_err(|e| bluez_error(&e.to_string()))?;
                }
                set_prop(&core.conn, &at(&path, ADAPTER_IFACE), "Discoverable", Value::Bool(on)).map_err(|e| bluez_error(&e.to_string()))?;
                core.refresh();
                reply.one(on_off(on));
                Ok(())
            }
            "prompts" => {
                for s in lock(&core.book).slots.iter() {
                    let p = &s.prompt;
                    reply.row(&[p.id.to_string(), p.kind.name().to_string(), p.address.clone(), p.alias.clone(), p.text.clone()]);
                }
                Ok(())
            }
            "answer" | "reject" => {
                let id: u32 = req.need(0, "the number of the question")?.parse().map_err(|_| "the number of the question must be a number".to_string())?;
                let reject = req.verb == "reject";
                let text = if reject { "" } else { req.need(1, "an answer")? };
                core.answer(id, text, reject)?;
                reply.one("ok");
                Ok(())
            }
            "refresh" => {
                core.refresh();
                core.ensure_agent();
                reply.one("ok");
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<std::sync::mpsc::Receiver<Vec<String>>, String>> {
        (req.verb == "watch").then(|| {
            let core = self.core.clone();
            Ok(self.core.hub.subscribe(move |s| {
                let mut v = s.snapshot_events();
                for slot in lock(&core.book).slots.iter() {
                    let p = &slot.prompt;
                    v.push(event("prompt", &[&p.id.to_string(), p.kind.name(), &p.address, &p.alias, &p.text]));
                }
                v
            }))
        })
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let cfg = Cfg::from_conf(&ctx.conf);
    let conn = connect(BusKind::System, ctx.conf.get("bus-address"))?;
    let (hub, rx) = Hub::new(BtState::default());
    let core = Arc::new(Core {
        conn: conn.clone(),
        hub: hub.clone(),
        prev: Mutex::new(BtState::default()),
        dirs: ctx.dirs.clone(),
        cfg: Mutex::new(cfg.clone()),
        book: Mutex::new(Book::default()),
        pairing: Mutex::new(None),
        scan_since: Mutex::new(None),
        agent_registered: Mutex::new(false),
        agent_releases: AtomicU64::new(0),
    });

    // BlueZ's own signals, and names appearing (BlueZ starting or stopping), only say "look again".
    poke_on(&conn, BLUEZ, None, hub.trigger())?;
    poke_on(&conn, "org.freedesktop.DBus", Some("org.freedesktop.DBus"), hub.trigger())?;

    // the agent BlueZ calls when a device needs a PIN, a passkey or a yes
    conn.object_server().at(AGENT_PATH, Agent { core: core.clone() }).map_err(|e| format!("cannot serve the pairing agent: {e}"))?;

    // the first reading comes before the first client can ask, so nobody sees an empty "unavailable" at start
    core.refresh();
    core.ensure_agent();

    let handler = Arc::new(Ctl { core: core.clone() });
    let server = ctx.serve(handler).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready("watching BlueZ");

    run_loop_with(&ctx.waker, &rx, cfg.poll, cfg.gap, |tick| {
        if tick == Tick::Reload {
            *lock(&core.cfg) = Cfg::from_conf(&ctx.load_conf());
            log_info!("configuration reloaded");
        }
        let s = core.refresh();
        core.ensure_agent();
        core.check_scan_timeout(&s);
        core.expire_displays();
    });
    if *lock(&core.agent_registered) {
        if let Ok(path) = ObjectPath::try_from(AGENT_PATH) {
            let _ = call(&conn, &at("/org/bluez", "org.bluez.AgentManager1"), "UnregisterAgent", &(&path,));
        }
    }
    drop(server);
    Ok(())
}
