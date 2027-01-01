//! `malva-netd`: Wi-Fi and Ethernet state, scanning, joining and forgetting networks, and airplane mode, on top of
//! NetworkManager (on the **system** bus).
//!
//! What it does:
//!
//! * It shows what the panel and the settings need in one place: whether NetworkManager runs, the connection state and
//!   whether the internet is reachable, the Wi-Fi card and the network it is on (name, signal, security), the cable, and the
//!   list of networks in range with a padlock and a "saved" mark.
//! * `wifi connect SSID [PASSWORD]` joins a network and **waits for the answer** (connected, or why not: wrong password, out of
//!   range, no address) by following the card's `StateChanged` signal. A network that was joined before is activated from its
//!   saved profile; with a new password the old profile is replaced. A profile that netd made for a join that failed is
//!   deleted again, so a mistyped password does not leave a broken network behind.
//! * It forgets networks, switches Wi-Fi off and on, and has an airplane mode that remembers whether Wi-Fi was on.
//!
//! `malva-ctl` verbs: `status`, `devices`, `info [IFACE]`, `wifi on|off|scan|list|connect SSID [PASSWORD]|disconnect|forget
//! SSID`, `airplane [on|off]`, `saved`, `up NAME|UUID`, `down [IFACE]`, `forget NAME|UUID`, `refresh`, and `watch` (events:
//! `available`, `state`, `wifi`, `ssid`, `signal`, `ethernet`, `networks`, then as they happen `connected SSID` and
//! `connect-failed SSID REASON`; a new watcher first gets one of each of the first seven).
//!
//! Configuration (`<config>/malva/netd.conf`): `bus-address` (a bus other than the system bus, for tests), `poll-seconds`
//! (15), `refresh-gap-ms` (1000: access points report their signal every few seconds, so refreshes caused by signals are at
//! least this far apart), `connect-timeout-seconds` (45). SIGHUP re-reads them.
//!
//! Not done: Wi-Fi with 802.1X (a clear error says so), hidden networks, a captive-portal helper, VPNs, mobile broadband,
//! static addresses and proxies, metered connections, and a hotspot.
//!
//! The D-Bus calls follow NetworkManager's documented API; they were tested against a fake that implements that API
//! (`malva-fakes`), not against a real NetworkManager.

pub mod model;

use std::collections::HashMap;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use malva_bus::zbus::blocking::Connection;
use malva_bus::zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use malva_bus::{call, call_ret, connect, event, get_all, has_owner, poke_on, pump, run_loop_with, set_prop, signal_rule, unwrap_value, v_array, v_bytes, v_str, v_u64, BusKind, Hub, Target, Tick};
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::{log_info, log_warn};

use model::*;

pub static SPEC: Spec = Spec {
    name: "netd",
    about: "The Malva network service: Wi-Fi and Ethernet, scanning, joining and forgetting networks, airplane mode (NetworkManager).",
    options: &[],
    flags: &[],
};

const NM: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const WIRED: &str = "org.freedesktop.NetworkManager.Device.Wired";
const AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const IP4: &str = "org.freedesktop.NetworkManager.IP4Config";
const SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
const SETTINGS_CONN: &str = "org.freedesktop.NetworkManager.Settings.Connection";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn at(path: &str, iface: &str) -> Target {
    Target::new(NM, path, iface)
}

fn root() -> Target {
    at(ROOT, NM)
}

/// NetworkManager writes "/" for "no object".
fn is_none(path: &str) -> bool {
    path.is_empty() || path == "/"
}

fn opath(p: &str) -> Result<ObjectPath<'_>, String> {
    ObjectPath::try_from(p).map_err(|e| format!("bad object path {p}: {e}"))
}

#[derive(Clone)]
struct Cfg {
    poll: Duration,
    gap: Duration,
    connect_timeout: Duration,
}

impl Cfg {
    fn from_conf(c: &malva_core::conf::Conf) -> Cfg {
        Cfg {
            poll: Duration::from_secs(c.u64("poll-seconds", 15).clamp(1, 3600)),
            gap: Duration::from_millis(c.u64("refresh-gap-ms", 1000).clamp(0, 60_000)),
            connect_timeout: Duration::from_secs(c.u64("connect-timeout-seconds", 45).clamp(3, 600)),
        }
    }
}

// --------------------------------------------------------------------------------------------------------- reading state

/// The value under `key` in a `a{sv}` item.
fn dict_get<'a>(v: &'a Value<'a>, key: &str) -> Option<&'a Value<'a>> {
    if let Value::Dict(d) = unwrap_value(v) {
        for (k, val) in d.iter() {
            if v_str(k).as_deref() == Some(key) {
                return Some(val);
            }
        }
    }
    None
}

/// Address with prefix, gateway and name servers of an `IP4Config` object.
fn read_ip4(conn: &Connection, path: &str) -> (String, String, Vec<String>) {
    let Ok(p) = get_all(conn, &at(path, IP4)) else { return Default::default() };
    let addr = p
        .raw("AddressData")
        .map(v_array)
        .and_then(|items| items.into_iter().next())
        .and_then(|item| {
            let a = dict_get(item, "address").and_then(v_str)?;
            Some(match dict_get(item, "prefix").and_then(v_u64) {
                Some(n) => format!("{a}/{n}"),
                None => a,
            })
        })
        .unwrap_or_default();
    let dns = p.raw("NameserverData").map(v_array).unwrap_or_default().into_iter().filter_map(|i| dict_get(i, "address").and_then(v_str)).collect();
    (addr, p.str("Gateway").filter(|g| !g.is_empty()).unwrap_or_default(), dns)
}

fn read_saved(conn: &Connection) -> Vec<Saved> {
    let Ok(paths) = call_ret::<_, Vec<OwnedObjectPath>>(conn, &at(SETTINGS, SETTINGS_IFACE), "ListConnections", &()) else { return Vec::new() };
    let mut out = Vec::new();
    for path in paths {
        let t = at(path.as_str(), SETTINGS_CONN);
        let Ok(all) = call_ret::<_, HashMap<String, HashMap<String, OwnedValue>>>(conn, &t, "GetSettings", &()) else { continue };
        let get = |sec: &str, key: &str| all.get(sec).and_then(|m| m.get(key));
        let kind = Kind::from_connection_type(&get("connection", "type").and_then(|v| v_str(v)).unwrap_or_default());
        if kind == Kind::Other {
            continue;
        }
        out.push(Saved {
            path: path.to_string(),
            name: get("connection", "id").and_then(|v| v_str(v)).unwrap_or_default(),
            uuid: get("connection", "uuid").and_then(|v| v_str(v)).unwrap_or_default(),
            kind,
            ssid: get("802-11-wireless", "ssid").and_then(|v| v_bytes(v)).map(|b| String::from_utf8_lossy(&b).into_owned()),
            autoconnect: get("connection", "autoconnect").and_then(|v| malva_bus::v_bool(v)).unwrap_or(true),
        });
    }
    out
}

fn read_ap(conn: &Connection, path: &str) -> Option<RawAp> {
    let p = get_all(conn, &at(path, AP)).ok()?;
    Some(RawAp {
        path: path.to_string(),
        ssid: p.bytes("Ssid").unwrap_or_default(),
        strength: p.u32("Strength").unwrap_or(0).min(100) as u8,
        flags: p.u32("Flags").unwrap_or(0),
        wpa: p.u32("WpaFlags").unwrap_or(0),
        rsn: p.u32("RsnFlags").unwrap_or(0),
        freq: p.u32("Frequency").unwrap_or(0),
    })
}

fn read_state(conn: &Connection) -> NetState {
    let mut s = NetState { nm: has_owner(conn, NM), ..NetState::default() };
    if !s.nm {
        return s;
    }
    let Ok(p) = get_all(conn, &root()) else {
        s.nm = false;
        return s;
    };
    s.state = p.u32("State").unwrap_or(0);
    s.connectivity = p.u32("Connectivity").unwrap_or(0);
    s.networking = p.bool("NetworkingEnabled").unwrap_or(true);
    s.wifi = p.bool("WirelessEnabled").unwrap_or(false);
    s.wifi_hw = p.bool("WirelessHardwareEnabled").unwrap_or(true);
    if let Some(primary) = p.str("PrimaryConnection").filter(|x| !is_none(x)) {
        s.primary = get_all(conn, &at(&primary, ACTIVE)).ok().and_then(|a| a.str("Id")).unwrap_or_default();
    }
    s.saved = read_saved(conn);
    let saved_ssids: Vec<String> = s.saved.iter().filter(|c| c.kind == Kind::Wifi).filter_map(|c| c.ssid.clone()).collect();

    for path in p.strings("Devices") {
        let Ok(d) = get_all(conn, &at(&path, DEVICE)) else { continue };
        let kind = Kind::from_device_type(d.u32("DeviceType").unwrap_or(0));
        if kind == Kind::Other {
            continue;
        }
        let mut dev = Device { path: path.clone(), iface: d.str("Interface").unwrap_or_default(), kind, state: d.u32("State").unwrap_or(0), ..Device::default() };
        if let Some(active) = d.str("ActiveConnection").filter(|x| !is_none(x)) {
            dev.connection = get_all(conn, &at(&active, ACTIVE)).ok().and_then(|a| a.str("Id")).unwrap_or_default();
        }
        if let Some(ip) = d.str("Ip4Config").filter(|x| !is_none(x)) {
            (dev.ip, dev.gateway, dev.dns) = read_ip4(conn, &ip);
        }
        match kind {
            Kind::Wifi => {
                if let Ok(w) = get_all(conn, &at(&path, WIRELESS)) {
                    dev.hw = w.str("HwAddress").unwrap_or_default();
                    let aps: Vec<RawAp> = w.strings("AccessPoints").iter().filter_map(|a| read_ap(conn, a)).collect();
                    let active_ap = w.str("ActiveAccessPoint").filter(|x| !is_none(x));
                    if s.networks.is_empty() {
                        s.networks = merge_networks(&aps, active_ap.as_deref(), &saved_ssids);
                    }
                }
            }
            Kind::Ethernet => {
                if let Ok(w) = get_all(conn, &at(&path, WIRED)) {
                    dev.hw = w.str("HwAddress").unwrap_or_default();
                    dev.speed = w.u32("Speed").unwrap_or(0);
                }
            }
            Kind::Other => {}
        }
        s.devices.push(dev);
    }
    s
}

// ---------------------------------------------------------------------------------------------------------------- joining

/// A join in progress: the `StateChanged` signals of the card finish it.
struct Pending {
    ssid: String,
    device: String,
    tx: Sender<Result<(), String>>,
    tracker: JoinTracker,
}

type Profile = HashMap<&'static str, HashMap<&'static str, Value<'static>>>;

fn new_uuid() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/uuid").map(|s| s.trim().to_string()).ok().filter(|s| s.len() == 36).unwrap_or_else(|| {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("{:08x}-0000-4000-8000-{:012x}", (n >> 32) as u32, n & 0xffff_ffff_ffff)
    })
}

/// The settings for a new Wi-Fi profile.
fn new_profile(ssid: &str, sec: Security, password: Option<&str>) -> Profile {
    let mut conn = HashMap::new();
    conn.insert("id", Value::new(ssid.to_string()));
    conn.insert("type", Value::new("802-11-wireless".to_string()));
    conn.insert("uuid", Value::new(new_uuid()));
    conn.insert("autoconnect", Value::Bool(true));
    let mut wifi = HashMap::new();
    wifi.insert("ssid", Value::new(ssid.as_bytes().to_vec()));
    wifi.insert("mode", Value::new("infrastructure".to_string()));
    let mut p = Profile::new();
    p.insert("connection", conn);
    p.insert("802-11-wireless", wifi);
    let mut v4 = HashMap::new();
    v4.insert("method", Value::new("auto".to_string()));
    p.insert("ipv4", v4);
    let mut v6 = HashMap::new();
    v6.insert("method", Value::new("auto".to_string()));
    p.insert("ipv6", v6);
    let mut sec_section = HashMap::new();
    match (sec, password) {
        (Security::Wpa | Security::Wpa2, Some(pw)) => {
            sec_section.insert("key-mgmt", Value::new("wpa-psk".to_string()));
            sec_section.insert("psk", Value::new(pw.to_string()));
        }
        (Security::Wpa3, Some(pw)) => {
            sec_section.insert("key-mgmt", Value::new("sae".to_string()));
            sec_section.insert("psk", Value::new(pw.to_string()));
        }
        (Security::Wep, Some(pw)) => {
            sec_section.insert("key-mgmt", Value::new("none".to_string()));
            sec_section.insert("wep-key0", Value::new(pw.to_string()));
            sec_section.insert("wep-key-type", Value::U32(1));
        }
        (Security::Owe, _) => {
            sec_section.insert("key-mgmt", Value::new("owe".to_string()));
        }
        _ => {}
    }
    if !sec_section.is_empty() {
        p.insert("802-11-wireless-security", sec_section);
        // a profile with security needs the card to say which section holds it
        if let Some(w) = p.get_mut("802-11-wireless") {
            w.insert("security", Value::new("802-11-wireless-security".to_string()));
        }
    }
    p
}

enum Plan {
    Activate(String),
    Add(Box<Profile>),
}

struct Core {
    conn: Connection,
    hub: Arc<Hub<NetState>>,
    prev: Mutex<NetState>,
    pending: Mutex<Option<Pending>>,
    dirs: Dirs,
    cfg: Mutex<Cfg>,
}

impl Core {
    /// Reads NetworkManager now, publishes the differences to the watchers and returns the new state.
    fn refresh(&self) -> NetState {
        let mut prev = lock(&self.prev);
        let new = read_state(&self.conn);
        let events = diff(&prev, &new);
        self.hub.publish(new.clone(), events);
        *prev = new.clone();
        new
    }

    fn live(&self) -> Result<NetState, String> {
        let s = self.refresh();
        if s.nm {
            Ok(s)
        } else {
            Err("NetworkManager is not running".into())
        }
    }

    /// The wifi card's `StateChanged` signal: how a join ends.
    fn on_state_changed(&self, device: &str, new: u32, reason: u32) {
        let mut g = lock(&self.pending);
        let Some(p) = g.as_mut() else { return };
        if p.device != device {
            return;
        }
        let verdict = p.tracker.on_state(new, reason);
        let result = match verdict {
            Verdict::Wait => return,
            Verdict::Joined => Ok(()),
            Verdict::Failed(why) => Err(why),
        };
        if let Some(p) = g.take() {
            let _ = p.tx.send(result);
        }
    }

    fn set_wifi(&self, on: bool) -> Result<(), String> {
        let s = self.live()?;
        if !s.networking {
            return Err("networking is switched off".into());
        }
        if on && !s.wifi_hw {
            return Err("Wi-Fi is switched off by a hardware switch".into());
        }
        set_prop(&self.conn, &root(), "WirelessEnabled", Value::Bool(on)).map_err(|e| format!("cannot switch Wi-Fi {}: {e}", on_off(on)))?;
        Ok(())
    }

    fn airplane_file(&self) -> std::path::PathBuf {
        self.dirs.state_file("netd-airplane")
    }

    fn airplane(&self, s: &NetState) -> bool {
        self.airplane_file().exists() && !(s.wifi && s.networking)
    }

    fn delete_profile(&self, path: &str) {
        if let Err(e) = call(&self.conn, &at(path, SETTINGS_CONN), "Delete", &()) {
            log_warn!("cannot delete the profile {path}: {e}");
        }
    }

    /// Joins `ssid` and returns when the card is connected or the join failed.
    fn join(&self, ssid: &str, password: Option<&str>) -> Result<String, String> {
        let s = self.live()?;
        if !s.networking {
            return Err("networking is switched off".into());
        }
        if !s.wifi {
            return Err("Wi-Fi is off".into());
        }
        let dev = s.wifi_device().ok_or("this computer has no Wi-Fi card")?.clone();
        let net = s.find_network(ssid).ok_or_else(|| format!("`{ssid}` is not in range (scan first)"))?.clone();
        if net.active && dev.connected() {
            return Ok(format!("already connected to {ssid}"));
        }
        if net.security == Security::Enterprise {
            return Err(format!("`{ssid}` uses WPA-Enterprise (802.1X), which is not supported yet"));
        }
        let saved = s.saved.iter().find(|c| c.kind == Kind::Wifi && c.ssid.as_deref() == Some(ssid)).cloned();
        let password = password.filter(|p| !p.is_empty() && net.security.needs_password());
        let plan = match (net.security.needs_password(), password, &saved) {
            (true, None, None) => return Err(format!("`{ssid}` needs a password")),
            (true, None, Some(c)) => Plan::Activate(c.path.clone()),
            (true, Some(pw), old) => {
                check_password(net.security, pw)?;
                if let Some(old) = old {
                    // a new password replaces the old profile
                    self.delete_profile(&old.path);
                }
                Plan::Add(Box::new(new_profile(ssid, net.security, Some(pw))))
            }
            (false, _, Some(c)) => Plan::Activate(c.path.clone()),
            (false, _, None) => Plan::Add(Box::new(new_profile(ssid, net.security, None))),
        };

        let key = match (&plan, net.security.needs_password()) {
            (Plan::Add(_), true) => Key::Typed,
            (Plan::Activate(_), true) => Key::Saved,
            _ => Key::None,
        };
        let (tx, rx) = channel();
        {
            let mut g = lock(&self.pending);
            if let Some(p) = g.as_ref() {
                return Err(format!("already connecting to `{}`", p.ssid));
            }
            *g = Some(Pending { ssid: ssid.to_string(), device: dev.path.clone(), tx, tracker: JoinTracker::new(key) });
        }
        let clear = || *lock(&self.pending) = None;

        let mut created: Option<String> = None;
        let started = match plan {
            Plan::Activate(path) => (|| -> Result<(), String> {
                call(&self.conn, &root(), "ActivateConnection", &(opath(&path)?, opath(&dev.path)?, opath(&net.ap)?)).map(|_| ()).map_err(|e| e.to_string())
            })(),
            Plan::Add(profile) => (|| -> Result<(), String> {
                let (saved_path, _active) = call_ret::<_, (OwnedObjectPath, OwnedObjectPath)>(&self.conn, &root(), "AddAndActivateConnection", &(*profile, opath(&dev.path)?, opath(&net.ap)?)).map_err(|e| e.to_string())?;
                created = Some(saved_path.to_string());
                Ok(())
            })(),
        };
        if let Err(e) = started {
            clear();
            self.refresh();
            return Err(format!("NetworkManager refused to start the connection: {e}"));
        }

        let timeout = lock(&self.cfg).connect_timeout;
        let deadline = Instant::now() + timeout;
        let outcome: Result<(), String> = loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(r) => break r,
                Err(RecvTimeoutError::Disconnected) => break Err("the connection attempt was dropped".into()),
                Err(RecvTimeoutError::Timeout) => {
                    // a missed signal must not hang the join: look at the card
                    let now = read_state(&self.conn);
                    if now.wifi_device().is_some_and(Device::connected) && now.current().is_some_and(|n| n.ssid == ssid) {
                        break Ok(());
                    }
                    if Instant::now() >= deadline {
                        break Err(format!("timed out after {} seconds", timeout.as_secs()));
                    }
                }
            }
        };
        clear();
        match outcome {
            Ok(()) => {
                self.refresh();
                self.hub.emit(event("connected", &[ssid]));
                log_info!("connected to `{ssid}`");
                Ok(format!("connected to {ssid}"))
            }
            Err(why) => {
                if why.starts_with("timed out") {
                    let _ = call(&self.conn, &at(&dev.path, DEVICE), "Disconnect", &());
                }
                if let Some(p) = created {
                    self.delete_profile(&p);
                }
                self.refresh();
                self.hub.emit(event("connect-failed", &[ssid, &why]));
                log_warn!("could not connect to `{ssid}`: {why}");
                Err(why)
            }
        }
    }

    fn scan(&self) -> Result<String, String> {
        let s = self.live()?;
        if !(s.wifi && s.networking) {
            return Err("Wi-Fi is off".into());
        }
        let dev = s.wifi_device().ok_or("this computer has no Wi-Fi card")?;
        match call(&self.conn, &at(&dev.path, WIRELESS), "RequestScan", &(HashMap::<String, Value<'_>>::new(),)) {
            Ok(_) => Ok("scanning".into()),
            // NetworkManager refuses a second scan within a few seconds of the last; the list is fresh enough
            Err(e) if e.to_string().to_ascii_lowercase().contains("immediately") || e.to_string().to_ascii_lowercase().contains("not allowed") => Ok("a scan ran just now".into()),
            Err(e) => Err(format!("cannot scan: {e}")),
        }
    }

    fn disconnect(&self, path: &str) -> Result<(), String> {
        call(&self.conn, &at(path, DEVICE), "Disconnect", &()).map(|_| ()).map_err(|e| format!("cannot disconnect: {e}"))
    }

    /// Deletes every saved profile for which `pred` holds; returns how many.
    fn forget_where(&self, s: &NetState, pred: impl Fn(&Saved) -> bool) -> usize {
        let mut n = 0;
        for c in s.saved.iter().filter(|c| pred(c)) {
            if call(&self.conn, &at(&c.path, SETTINGS_CONN), "Delete", &()).is_ok() {
                n += 1;
            } else {
                log_warn!("cannot delete the saved network `{}`", c.name);
            }
        }
        n
    }
}

// ----------------------------------------------------------------------------------------------------------- the service

struct Ctl {
    core: Arc<Core>,
}

impl Ctl {
    fn wifi_verb(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let core = &self.core;
        match req.need(0, "on, off, scan, list, connect, disconnect or forget")? {
            "on" => {
                core.set_wifi(true)?;
                let _ = std::fs::remove_file(core.airplane_file());
                core.refresh();
                reply.one("on");
            }
            "off" => {
                core.set_wifi(false)?;
                core.refresh();
                reply.one("off");
            }
            "scan" => reply.one(core.scan()?),
            "list" => {
                let s = core.live()?;
                for n in &s.networks {
                    reply.row(&[n.ssid.clone(), n.strength.to_string(), n.security.name().to_string(), yn(n.active).to_string(), yn(n.saved).to_string(), n.freq.to_string()]);
                }
            }
            "connect" => {
                let ssid = req.need(1, "a network name")?;
                reply.one(core.join(ssid, req.arg(2))?);
            }
            "disconnect" => {
                let s = core.live()?;
                let dev = s.wifi_device().ok_or("this computer has no Wi-Fi card")?;
                if !dev.connected() && !dev.connecting() {
                    return Err("Wi-Fi is not connected".into());
                }
                core.disconnect(&dev.path)?;
                core.refresh();
                reply.one("disconnected");
            }
            "forget" => {
                let ssid = req.need(1, "a network name")?;
                let s = core.live()?;
                let n = core.forget_where(&s, |c| c.kind == Kind::Wifi && c.ssid.as_deref() == Some(ssid));
                if n == 0 {
                    return Err(format!("no saved network called `{ssid}`"));
                }
                core.refresh();
                reply.one(format!("forgot {ssid}"));
            }
            other => return Err(format!("wifi: `{other}` is not on, off, scan, list, connect, disconnect or forget")),
        }
        Ok(())
    }
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let core = &self.core;
        match req.verb.as_str() {
            "status" => {
                let s = core.hub.get();
                reply.row(&["available", yn(s.nm)]);
                reply.row(&["networking", yn(s.nm && s.networking)]);
                reply.row(&["wifi", yn(s.nm && s.wifi && s.networking)]);
                reply.row(&["wifi-hw", yn(s.wifi_hw)]);
                reply.row(&["state", global_state_name(s.state)]);
                reply.row(&["connectivity", connectivity_name(s.connectivity)]);
                reply.row(&["primary", if s.primary.is_empty() { "-" } else { s.primary.as_str() }]);
                reply.row(&["wifi-device", s.wifi_device().map(|d| d.iface.as_str()).unwrap_or("-")]);
                reply.row(&["wifi-state", s.wifi_device().map(|d| device_state_name(d.state)).unwrap_or("-")]);
                let cur = s.current();
                reply.row(&["ssid", cur.map(|n| n.ssid.as_str()).unwrap_or("-")]);
                reply.row(&["signal".to_string(), cur.map(|n| n.strength.to_string()).unwrap_or_else(|| "-".into())]);
                reply.row(&["bars".to_string(), bars(s.signal()).to_string()]);
                reply.row(&["security", cur.map(|n| n.security.name()).unwrap_or("-")]);
                reply.row(&["ethernet", match s.ethernet() {
                    None => "none",
                    Some(d) if d.connected() => "up",
                    Some(_) => "down",
                }]);
                reply.row(&["airplane", yn(core.airplane(&s))]);
                Ok(())
            }
            "devices" => {
                let s = core.hub.get();
                for d in &s.devices {
                    reply.row(&[d.iface.clone(), d.kind.name().to_string(), device_state_name(d.state).to_string(), d.hw.clone(), if d.connection.is_empty() { "-".into() } else { d.connection.clone() }, if d.ip.is_empty() { "-".into() } else { d.ip.clone() }]);
                }
                Ok(())
            }
            "info" => {
                let s = core.hub.get();
                let dev = match req.arg(0) {
                    Some(i) => s.devices.iter().find(|d| d.iface == i).ok_or_else(|| format!("no network device called `{i}`"))?,
                    None => s.devices.iter().find(|d| d.connected()).or_else(|| s.wifi_device()).ok_or("this computer has no network device")?,
                };
                let dash = |x: &str| if x.is_empty() { "-".to_string() } else { x.to_string() };
                reply.row(&["interface".to_string(), dev.iface.clone()]);
                reply.row(&["kind".to_string(), dev.kind.name().to_string()]);
                reply.row(&["state".to_string(), device_state_name(dev.state).to_string()]);
                reply.row(&["hardware-address".to_string(), dash(&dev.hw)]);
                reply.row(&["connection".to_string(), dash(&dev.connection)]);
                reply.row(&["ip".to_string(), dash(&dev.ip)]);
                reply.row(&["gateway".to_string(), dash(&dev.gateway)]);
                reply.row(&["dns".to_string(), dash(&dev.dns.join(","))]);
                if dev.kind == Kind::Ethernet {
                    reply.row(&["speed".to_string(), if dev.speed > 0 { format!("{} Mb/s", dev.speed) } else { "-".into() }]);
                }
                Ok(())
            }
            "wifi" => self.wifi_verb(&Request { verb: req.verb.clone(), args: req.args.clone() }, reply),
            "airplane" => {
                let s = core.live()?;
                match req.arg(0) {
                    None => reply.one(on_off(core.airplane(&s))),
                    Some("on") => {
                        let file = core.airplane_file();
                        if let Some(dir) = file.parent() {
                            let _ = std::fs::create_dir_all(dir);
                        }
                        // remember whether Wi-Fi was on, so airplane mode off does not switch on what was off before
                        if !file.exists() {
                            std::fs::write(&file, if s.wifi { "wifi=on\n" } else { "wifi=off\n" }).map_err(|e| format!("cannot remember the Wi-Fi state: {e}"))?;
                        }
                        if s.wifi {
                            core.set_wifi(false)?;
                        }
                        core.refresh();
                        reply.one("on");
                    }
                    Some("off") => {
                        let file = core.airplane_file();
                        let before = std::fs::read_to_string(&file).unwrap_or_default();
                        let was_on = !before.contains("wifi=off");
                        let _ = std::fs::remove_file(&file);
                        if was_on && !s.wifi {
                            core.set_wifi(true)?;
                        }
                        core.refresh();
                        reply.one("off");
                    }
                    Some(other) => return Err(format!("airplane: `{other}` is not on or off")),
                }
                Ok(())
            }
            "saved" => {
                let s = core.live()?;
                for c in &s.saved {
                    reply.row(&[c.name.clone(), c.uuid.clone(), c.kind.name().to_string(), c.ssid.clone().unwrap_or_else(|| "-".into()), yn(c.autoconnect).to_string()]);
                }
                Ok(())
            }
            "up" => {
                let key = req.need(0, "a saved connection's name or id")?;
                let s = core.live()?;
                let c = s.saved.iter().find(|c| c.uuid == key || c.name == key).ok_or_else(|| format!("no saved connection called `{key}`"))?;
                if c.kind == Kind::Wifi {
                    // joining goes through the same path as `wifi connect`, so the result is waited for
                    let ssid = c.ssid.clone().ok_or("the saved connection has no network name")?;
                    reply.one(core.join(&ssid, None)?);
                    return Ok(());
                }
                let dev = s.ethernet().ok_or("this computer has no Ethernet port")?;
                call(&core.conn, &root(), "ActivateConnection", &(opath(&c.path)?, opath(&dev.path)?, opath("/")?)).map_err(|e| format!("cannot connect: {e}"))?;
                core.refresh();
                reply.one("connecting");
                Ok(())
            }
            "down" => {
                let s = core.live()?;
                let targets: Vec<&Device> = match req.arg(0) {
                    Some(i) => vec![s.devices.iter().find(|d| d.iface == i).ok_or_else(|| format!("no network device called `{i}`"))?],
                    None => s.devices.iter().filter(|d| d.connected() || d.connecting()).collect(),
                };
                if targets.is_empty() {
                    return Err("nothing is connected".into());
                }
                for d in targets {
                    core.disconnect(&d.path)?;
                }
                core.refresh();
                reply.one("disconnected");
                Ok(())
            }
            "forget" => {
                let key = req.need(0, "a saved connection's name or id")?;
                let s = core.live()?;
                if core.forget_where(&s, |c| c.uuid == key || c.name == key) == 0 {
                    return Err(format!("no saved connection called `{key}`"));
                }
                core.refresh();
                reply.one(format!("forgot {key}"));
                Ok(())
            }
            "refresh" => {
                core.refresh();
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

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let cfg = Cfg::from_conf(&ctx.conf);
    let conn = connect(BusKind::System, ctx.conf.get("bus-address"))?;
    let (hub, rx) = Hub::new(NetState::default());
    let core = Arc::new(Core { conn: conn.clone(), hub: hub.clone(), prev: Mutex::new(NetState::default()), pending: Mutex::new(None), dirs: ctx.dirs.clone(), cfg: Mutex::new(cfg.clone()) });

    // Signals only say "look again": NetworkManager's own, and names appearing (NetworkManager starting or stopping).
    poke_on(&conn, NM, None, hub.trigger())?;
    poke_on(&conn, "org.freedesktop.DBus", Some("org.freedesktop.DBus"), hub.trigger())?;
    // ...except one: how a join ends. The card's state changes are short (need-auth lasts a moment), so they are not left to
    // the refresh, which is rate-limited.
    {
        let c = core.clone();
        let rule = signal_rule(Some(NM), None, Some(DEVICE), Some("StateChanged"))?;
        pump(&conn, rule, move |m| {
            let path = m.header().path().map(|p| p.to_string()).unwrap_or_default();
            if let Ok((new, _old, reason)) = m.body().deserialize::<(u32, u32, u32)>() {
                c.on_state_changed(&path, new, reason);
            }
            true
        })?;
    }

    // the first reading comes before the first client can ask, so nobody sees an empty "unavailable" at start
    core.refresh();

    let handler = Arc::new(Ctl { core: core.clone() });
    let server = ctx.serve(handler).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready("watching NetworkManager");

    // The poll and refresh timings are fixed for the life of the process (a reload applies them at the next start); the connect
    // timeout is read on every join and follows a reload at once.
    run_loop_with(&ctx.waker, &rx, cfg.poll, cfg.gap, |tick| {
        if tick == Tick::Reload {
            *lock(&core.cfg) = Cfg::from_conf(&ctx.load_conf());
            log_info!("configuration reloaded");
        }
        core.refresh();
    });
    drop(server);
    Ok(())
}
