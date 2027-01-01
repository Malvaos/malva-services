//! A fake NetworkManager: one Wi-Fi card, one Ethernet port, access points, saved connections, and the connect / fail behaviour
//! a client sees (including a wrong password: the card goes to "need auth", then back to "disconnected").

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use zbus::blocking::Connection;
use zbus::object_server::ObjectServer;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::{builder, lock, props_changed, CallLog};

pub const NAME: &str = "org.freedesktop.NetworkManager";
pub const ROOT: &str = "/org/freedesktop/NetworkManager";
pub const WIFI_DEV: &str = "/org/freedesktop/NetworkManager/Devices/1";
pub const ETH_DEV: &str = "/org/freedesktop/NetworkManager/Devices/2";
pub const SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
const IP4: &str = "/org/freedesktop/NetworkManager/IP4Config/1";

pub const FLAG_PRIVACY: u32 = 1;
pub const KEY_PSK: u32 = 0x100;
pub const KEY_8021X: u32 = 0x200;
pub const KEY_SAE: u32 = 0x400;

#[derive(Clone, Debug)]
pub struct ApData {
    pub id: u32,
    pub ssid: String,
    pub strength: u8,
    pub flags: u32,
    pub wpa: u32,
    pub rsn: u32,
    pub freq: u32,
    pub password: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SavedData {
    pub id: u32,
    pub name: String,
    pub uuid: String,
    pub kind: String,
    pub ssid: Option<String>,
    pub psk: Option<String>,
    pub autoconnect: bool,
}

#[derive(Clone, Debug)]
pub struct ActiveData {
    pub id: u32,
    pub saved: u32,
    pub name: String,
    pub uuid: String,
    pub kind: String,
    pub device: String,
    pub ap: Option<u32>,
}

pub struct NmState {
    pub state: u32,
    pub connectivity: u32,
    pub networking: bool,
    pub wifi_enabled: bool,
    pub wifi_hw: bool,
    pub aps: Vec<ApData>,
    pub saved: Vec<SavedData>,
    pub actives: Vec<ActiveData>,
    pub wifi_state: u32,
    pub eth_state: u32,
    pub eth_present: bool,
    pub next: u32,
    pub scans: u32,
    /// A join that never gets anywhere (the card stays disconnected).
    pub stall: bool,
    /// Counts activations: a card has one state machine, so a newer one stops the older one's remaining steps.
    pub generation: u32,
    /// `StateChanged` is not sent (the properties still change).
    pub quiet: bool,
}

pub struct Shared {
    pub st: Mutex<NmState>,
    pub log: CallLog,
    pub conn: OnceLock<Connection>,
}

fn op(p: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(p).unwrap()
}

fn ap_path(id: u32) -> String {
    format!("{ROOT}/AccessPoint/{id}")
}
fn saved_path(id: u32) -> String {
    format!("{SETTINGS}/{id}")
}
fn active_path(id: u32) -> String {
    format!("{ROOT}/ActiveConnection/{id}")
}

fn ov<'a>(v: impl Into<Value<'a>>) -> OwnedValue {
    OwnedValue::try_from(v.into()).unwrap()
}

impl Shared {
    fn changed(&self, path: &str, iface: &str, names: &[&str]) {
        if let Some(c) = self.conn.get() {
            props_changed(c, path, iface, names);
        }
    }

    /// Recomputes everything derived from the devices after any change and tells the clients.
    fn settle(&self) {
        {
            let mut s = lock(&self.st);
            let connected = s.wifi_state == 100 || s.eth_state == 100;
            s.state = if !s.networking {
                10
            } else if connected {
                70
            } else {
                20
            };
            s.connectivity = if connected { 4 } else { 1 };
        }
        self.changed(ROOT, NAME, &["State", "Connectivity", "ActiveConnections", "PrimaryConnection", "WirelessEnabled", "NetworkingEnabled"]);
        self.changed(WIFI_DEV, "org.freedesktop.NetworkManager.Device", &["State", "ActiveConnection"]);
        self.changed(WIFI_DEV, "org.freedesktop.NetworkManager.Device.Wireless", &["ActiveAccessPoint", "AccessPoints"]);
        self.changed(ETH_DEV, "org.freedesktop.NetworkManager.Device", &["State", "ActiveConnection"]);
    }

    /// Everything that emits goes through a plain thread, never the bus executor that is running a method call.
    fn settle_later(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::spawn(move || me.settle());
    }

    fn changed_later(self: &Arc<Self>, path: &'static str, iface: &'static str, names: &'static [&'static str]) {
        let me = self.clone();
        std::thread::spawn(move || me.changed(path, iface, names));
    }

    /// Moves the Wi-Fi card to `new` and tells the clients (`StateChanged`, then the properties). Blocking: call it from a thread.
    fn wifi_to(&self, new: u32, reason: u32) {
        let (old, quiet) = {
            let mut s = lock(&self.st);
            (std::mem::replace(&mut s.wifi_state, new), s.quiet)
        };
        if let (Some(c), false) = (self.conn.get(), quiet) {
            let _ = c.emit_signal(None::<&str>, WIFI_DEV, "org.freedesktop.NetworkManager.Device", "StateChanged", &(new, old, reason));
        }
        self.settle();
    }
}

pub struct Root(pub Arc<Shared>);

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Root {
    fn get_devices(&self) -> Vec<OwnedObjectPath> {
        let s = lock(&self.0.st);
        let mut v = vec![op(WIFI_DEV)];
        if s.eth_present {
            v.push(op(ETH_DEV));
        }
        v
    }

    async fn activate_connection(
        &self,
        connection: OwnedObjectPath,
        device: OwnedObjectPath,
        specific_object: OwnedObjectPath,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        self.0.log.push(format!("ActivateConnection({},{},{})", connection.as_str(), device.as_str(), specific_object.as_str()));
        let id: u32 = connection.as_str().rsplit('/').next().and_then(|n| n.parse().ok()).ok_or_else(|| zbus::fdo::Error::InvalidArgs("no such connection".into()))?;
        let saved = lock(&self.0.st).saved.iter().find(|c| c.id == id).cloned().ok_or_else(|| zbus::fdo::Error::InvalidArgs("no such connection".into()))?;
        let ap_id: Option<u32> = specific_object.as_str().rsplit('/').next().and_then(|n| n.parse().ok()).filter(|_| specific_object.as_str().contains("AccessPoint"));
        let dev = if saved.kind == "802-11-wireless" { WIFI_DEV } else { ETH_DEV };
        start_activation(&self.0, server, &saved, dev, ap_id, saved.psk.clone()).await
    }

    async fn add_and_activate_connection(
        &self,
        connection: HashMap<String, HashMap<String, OwnedValue>>,
        device: OwnedObjectPath,
        specific_object: OwnedObjectPath,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> zbus::fdo::Result<(OwnedObjectPath, OwnedObjectPath)> {
        self.0.log.push(format!("AddAndActivateConnection({},{})", device.as_str(), specific_object.as_str()));
        let get = |sec: &str, key: &str| connection.get(sec).and_then(|m| m.get(key));
        let name = get("connection", "id").and_then(|v| malva_bus::v_str(v)).unwrap_or_default();
        let kind = get("connection", "type").and_then(|v| malva_bus::v_str(v)).unwrap_or_default();
        let uuid = get("connection", "uuid").and_then(|v| malva_bus::v_str(v)).unwrap_or_default();
        let ssid = get("802-11-wireless", "ssid").and_then(|v| malva_bus::v_bytes(v)).map(|b| String::from_utf8_lossy(&b).into_owned());
        let psk = get("802-11-wireless-security", "psk").and_then(|v| malva_bus::v_str(v));
        let ap_id: Option<u32> = specific_object.as_str().rsplit('/').next().and_then(|n| n.parse().ok()).filter(|_| specific_object.as_str().contains("AccessPoint"));
        let id = {
            let mut s = lock(&self.0.st);
            s.next += 1;
            let id = s.next;
            s.saved.push(SavedData { id, name, uuid, kind, ssid, psk: psk.clone(), autoconnect: true });
            id
        };
        let saved = lock(&self.0.st).saved.iter().find(|c| c.id == id).cloned().unwrap();
        server.at(saved_path(id), SavedConn(self.0.clone(), id)).await.map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        self.0.changed_later(SETTINGS, "org.freedesktop.NetworkManager.Settings", &["Connections"]);
        let dev = if saved.kind == "802-11-wireless" { WIFI_DEV } else { ETH_DEV };
        let active = start_activation(&self.0, server, &saved, dev, ap_id, psk).await?;
        Ok((op(&saved_path(id)), active))
    }

    fn deactivate_connection(&self, active_connection: OwnedObjectPath) -> zbus::fdo::Result<()> {
        self.0.log.push(format!("DeactivateConnection({})", active_connection.as_str()));
        disconnect_all(&self.0);
        Ok(())
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        lock(&self.0.st).state
    }
    #[zbus(property)]
    fn connectivity(&self) -> u32 {
        lock(&self.0.st).connectivity
    }
    #[zbus(property)]
    fn networking_enabled(&self) -> bool {
        lock(&self.0.st).networking
    }
    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        lock(&self.0.st).wifi_enabled
    }
    #[zbus(property)]
    fn set_wireless_enabled(&mut self, on: bool) {
        self.0.log.push(format!("SetWirelessEnabled({on})"));
        let to = {
            let mut s = lock(&self.0.st);
            s.wifi_enabled = on;
            s.generation += 1;
            if !on {
                s.actives.retain(|a| a.device != WIFI_DEV);
                Some(20)
            } else if s.wifi_state == 20 {
                Some(30)
            } else {
                None
            }
        };
        let sh = self.0.clone();
        std::thread::spawn(move || match to {
            Some(n) => sh.wifi_to(n, 39),
            None => sh.settle(),
        });
    }
    #[zbus(property)]
    fn wireless_hardware_enabled(&self) -> bool {
        lock(&self.0.st).wifi_hw
    }
    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        self.get_devices()
    }
    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        lock(&self.0.st).actives.iter().map(|a| op(&active_path(a.id))).collect()
    }
    #[zbus(property)]
    fn primary_connection(&self) -> OwnedObjectPath {
        lock(&self.0.st).actives.first().map(|a| op(&active_path(a.id))).unwrap_or_else(|| op("/"))
    }
}

async fn start_activation(sh: &Arc<Shared>, server: &ObjectServer, saved: &SavedData, dev: &str, ap_id: Option<u32>, psk: Option<String>) -> zbus::fdo::Result<OwnedObjectPath> {
    // the access point: the given one, or (for a saved Wi-Fi connection) the one with that SSID
    let ap = {
        let s = lock(&sh.st);
        match ap_id {
            Some(id) => s.aps.iter().find(|a| a.id == id).cloned(),
            None => s.aps.iter().find(|a| Some(&a.ssid) == saved.ssid.as_ref()).cloned(),
        }
    };
    // (works, why not): 7 = no secrets (wrong key), 53 = the network is not there
    let verdict: (bool, u32) = match &ap {
        Some(a) if a.password.is_some() && a.password != psk => (false, 7),
        Some(_) => (true, 0),
        None if dev == ETH_DEV => (true, 0),
        None => (false, 53),
    };
    let aid = {
        let mut s = lock(&sh.st);
        s.next += 1;
        s.next
    };
    {
        let mut s = lock(&sh.st);
        s.actives.retain(|a| a.device != dev);
        s.actives.push(ActiveData {
            id: aid,
            saved: saved.id,
            name: saved.name.clone(),
            uuid: saved.uuid.clone(),
            kind: saved.kind.clone(),
            device: dev.to_string(),
            ap: ap.as_ref().map(|a| a.id),
        });
    }
    server.at(active_path(aid), Active(sh.clone(), aid)).await.map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
    let sh2 = sh.clone();
    if dev == ETH_DEV {
        lock(&sh.st).eth_state = 100;
        sh.settle_later();
    } else {
        let mine = {
            let mut s = lock(&sh.st);
            s.generation += 1;
            s.generation
        };
        if !lock(&sh.st).stall {
            // prepare, config, ip-config, then activated; or prepare, config, need-auth, failed, disconnected
            std::thread::spawn(move || {
                // one step, unless a newer activation (or a disconnect) took over the card in the meantime
                let step = |n: u32, reason: u32| -> bool {
                    if lock(&sh2.st).generation != mine {
                        return false;
                    }
                    sh2.wifi_to(n, reason);
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    true
                };
                if verdict.0 {
                    let _ = step(40, 0) && step(50, 0) && step(70, 0) && step(100, 0);
                } else {
                    let _ = step(40, 0)
                        && step(50, 0)
                        && (verdict.1 != 7 || step(60, 0))
                        && {
                            lock(&sh2.st).actives.retain(|a| a.id != aid);
                            true
                        }
                        && step(120, verdict.1)
                        && step(30, 0);
                }
            });
        }
    }
    Ok(op(&active_path(aid)))
}

fn disconnect_all(sh: &Arc<Shared>) {
    let was_wifi = {
        let mut s = lock(&sh.st);
        s.generation += 1;
        s.actives.clear();
        if s.eth_state == 100 {
            s.eth_state = 30;
        }
        s.wifi_state == 100
    };
    let sh2 = sh.clone();
    std::thread::spawn(move || if was_wifi { sh2.wifi_to(30, 39) } else { sh2.settle() });
}

pub struct Device(pub Arc<Shared>, pub bool);

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl Device {
    fn disconnect(&self) {
        self.0.log.push(format!("Disconnect({})", if self.1 { "wifi" } else { "eth" }));
        disconnect_all(&self.0);
    }
    #[zbus(property)]
    fn interface(&self) -> String {
        if self.1 { "wlan0" } else { "eth0" }.into()
    }
    #[zbus(property)]
    fn device_type(&self) -> u32 {
        if self.1 { 2 } else { 1 }
    }
    #[zbus(property)]
    fn state(&self) -> u32 {
        let s = lock(&self.0.st);
        if self.1 { s.wifi_state } else { s.eth_state }
    }
    #[zbus(property)]
    fn state_reason(&self) -> (u32, u32) {
        let s = lock(&self.0.st);
        ((if self.1 { s.wifi_state } else { s.eth_state }), if self.1 && s.wifi_state == 30 { 7 } else { 0 })
    }
    #[zbus(property)]
    fn active_connection(&self) -> OwnedObjectPath {
        let s = lock(&self.0.st);
        let dev = if self.1 { WIFI_DEV } else { ETH_DEV };
        s.actives.iter().find(|a| a.device == dev).map(|a| op(&active_path(a.id))).unwrap_or_else(|| op("/"))
    }
    #[zbus(property)]
    fn ip4_config(&self) -> OwnedObjectPath {
        let s = lock(&self.0.st);
        let dev = if self.1 { WIFI_DEV } else { ETH_DEV };
        if s.actives.iter().any(|a| a.device == dev) { op(IP4) } else { op("/") }
    }
    #[zbus(property)]
    fn managed(&self) -> bool {
        true
    }
}

pub struct Wireless(pub Arc<Shared>);

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl Wireless {
    fn request_scan(&self, _options: HashMap<String, OwnedValue>) -> zbus::fdo::Result<()> {
        self.0.log.push("RequestScan()");
        let mut s = lock(&self.0.st);
        if !s.wifi_enabled {
            return Err(zbus::fdo::Error::Failed("Wi-Fi is disabled".into()));
        }
        s.scans += 1;
        Ok(())
    }
    #[zbus(property)]
    fn access_points(&self) -> Vec<OwnedObjectPath> {
        let s = lock(&self.0.st);
        if !s.wifi_enabled {
            return Vec::new();
        }
        s.aps.iter().map(|a| op(&ap_path(a.id))).collect()
    }
    #[zbus(property)]
    fn active_access_point(&self) -> OwnedObjectPath {
        let s = lock(&self.0.st);
        s.actives.iter().find(|a| a.device == WIFI_DEV).and_then(|a| a.ap).map(|id| op(&ap_path(id))).unwrap_or_else(|| op("/"))
    }
    #[zbus(property)]
    fn hw_address(&self) -> String {
        "AA:BB:CC:00:00:01".into()
    }
}

pub struct Wired(pub Arc<Shared>);

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wired")]
impl Wired {
    #[zbus(property)]
    fn hw_address(&self) -> String {
        "AA:BB:CC:00:00:02".into()
    }
    #[zbus(property)]
    fn speed(&self) -> u32 {
        1000
    }
}

pub struct Ap(pub Arc<Shared>, pub u32);

impl Ap {
    fn get(&self) -> ApData {
        lock(&self.0.st).aps.iter().find(|a| a.id == self.1).cloned().unwrap_or(ApData { id: self.1, ssid: String::new(), strength: 0, flags: 0, wpa: 0, rsn: 0, freq: 2412, password: None })
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl Ap {
    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        self.get().ssid.into_bytes()
    }
    #[zbus(property)]
    fn strength(&self) -> u8 {
        self.get().strength
    }
    #[zbus(property)]
    fn flags(&self) -> u32 {
        self.get().flags
    }
    #[zbus(property)]
    fn wpa_flags(&self) -> u32 {
        self.get().wpa
    }
    #[zbus(property)]
    fn rsn_flags(&self) -> u32 {
        self.get().rsn
    }
    #[zbus(property)]
    fn frequency(&self) -> u32 {
        self.get().freq
    }
    #[zbus(property)]
    fn hw_address(&self) -> String {
        format!("00:11:22:33:44:{:02X}", self.1)
    }
}

pub struct SettingsRoot(pub Arc<Shared>);

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
impl SettingsRoot {
    fn list_connections(&self) -> Vec<OwnedObjectPath> {
        lock(&self.0.st).saved.iter().map(|c| op(&saved_path(c.id))).collect()
    }
}

pub struct SavedConn(pub Arc<Shared>, pub u32);

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl SavedConn {
    fn get_settings(&self) -> HashMap<String, HashMap<String, OwnedValue>> {
        let s = lock(&self.0.st);
        let Some(c) = s.saved.iter().find(|c| c.id == self.1) else { return HashMap::new() };
        let mut conn = HashMap::new();
        conn.insert("id".to_string(), ov(c.name.as_str()));
        conn.insert("uuid".to_string(), ov(c.uuid.as_str()));
        conn.insert("type".to_string(), ov(c.kind.as_str()));
        conn.insert("autoconnect".to_string(), ov(c.autoconnect));
        let mut all = HashMap::new();
        all.insert("connection".to_string(), conn);
        if let Some(ssid) = &c.ssid {
            let mut w = HashMap::new();
            w.insert("ssid".to_string(), ov(ssid.as_bytes().to_vec()));
            w.insert("mode".to_string(), ov("infrastructure"));
            all.insert("802-11-wireless".to_string(), w);
        }
        all
    }

    async fn delete(&self, #[zbus(object_server)] server: &ObjectServer) -> zbus::fdo::Result<()> {
        self.0.log.push(format!("Delete({})", self.1));
        // like the real one: deleting a profile takes its connection down
        let (wifi_was_up, eth_was_up) = {
            let mut s = lock(&self.0.st);
            s.saved.retain(|c| c.id != self.1);
            let gone: Vec<String> = s.actives.iter().filter(|a| a.saved == self.1).map(|a| a.device.clone()).collect();
            s.actives.retain(|a| a.saved != self.1);
            let eth = gone.iter().any(|d| d == ETH_DEV) && s.eth_state == 100;
            if eth {
                s.eth_state = 30;
            }
            (gone.iter().any(|d| d == WIFI_DEV) && s.wifi_state == 100, eth)
        };
        if wifi_was_up || eth_was_up {
            let sh = self.0.clone();
            std::thread::spawn(move || if wifi_was_up { sh.wifi_to(30, 38) } else { sh.settle() });
        }
        let _ = server.remove::<SavedConn, _>(saved_path(self.1)).await;
        self.0.changed_later(SETTINGS, "org.freedesktop.NetworkManager.Settings", &["Connections"]);
        Ok(())
    }
}

pub struct Active(pub Arc<Shared>, pub u32);

impl Active {
    fn get(&self) -> Option<ActiveData> {
        lock(&self.0.st).actives.iter().find(|a| a.id == self.1).cloned()
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl Active {
    #[zbus(property)]
    fn id(&self) -> String {
        self.get().map(|a| a.name).unwrap_or_default()
    }
    #[zbus(property)]
    fn uuid(&self) -> String {
        self.get().map(|a| a.uuid).unwrap_or_default()
    }
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        self.get().map(|a| a.kind).unwrap_or_default()
    }
    #[zbus(property)]
    fn state(&self) -> u32 {
        let device = self.get().map(|a| a.device); // takes the lock itself: not while this function holds it
        let s = lock(&self.0.st);
        let up = match device {
            Some(d) if d == WIFI_DEV => s.wifi_state == 100,
            Some(_) => s.eth_state == 100,
            None => false,
        };
        if up { 2 } else { 1 }
    }
    #[zbus(property)]
    fn connection(&self) -> OwnedObjectPath {
        self.get().map(|a| op(&saved_path(a.saved))).unwrap_or_else(|| op("/"))
    }
    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        self.get().map(|a| vec![op(&a.device)]).unwrap_or_default()
    }
}

pub struct Ip4(pub Arc<Shared>);

#[zbus::interface(name = "org.freedesktop.NetworkManager.IP4Config")]
impl Ip4 {
    #[zbus(property)]
    fn address_data(&self) -> Vec<HashMap<String, OwnedValue>> {
        let mut m = HashMap::new();
        m.insert("address".to_string(), ov("192.168.1.23"));
        m.insert("prefix".to_string(), ov(24u32));
        vec![m]
    }
    #[zbus(property)]
    fn gateway(&self) -> String {
        "192.168.1.1".into()
    }
    #[zbus(property)]
    fn nameserver_data(&self) -> Vec<HashMap<String, OwnedValue>> {
        let mut m = HashMap::new();
        m.insert("address".to_string(), ov("1.1.1.1"));
        vec![m]
    }
}

pub struct FakeNm {
    pub conn: Connection,
    pub shared: Arc<Shared>,
    pub log: CallLog,
}

impl FakeNm {
    pub fn start(address: &str) -> FakeNm {
        let log = CallLog::default();
        let shared = Arc::new(Shared {
            st: Mutex::new(NmState {
                state: 20,
                connectivity: 1,
                networking: true,
                wifi_enabled: true,
                wifi_hw: true,
                aps: Vec::new(),
                saved: Vec::new(),
                actives: Vec::new(),
                wifi_state: 30,
                eth_state: 20,
                eth_present: true,
                next: 100,
                scans: 0,
                stall: false,
                generation: 0,
                quiet: false,
            }),
            log: log.clone(),
            conn: OnceLock::new(),
        });
        let conn = builder(address)
            .serve_at(ROOT, Root(shared.clone()))
            .unwrap()
            .serve_at(WIFI_DEV, Device(shared.clone(), true))
            .unwrap()
            .serve_at(WIFI_DEV, Wireless(shared.clone()))
            .unwrap()
            .serve_at(ETH_DEV, Device(shared.clone(), false))
            .unwrap()
            .serve_at(ETH_DEV, Wired(shared.clone()))
            .unwrap()
            .serve_at(SETTINGS, SettingsRoot(shared.clone()))
            .unwrap()
            .serve_at(IP4, Ip4(shared.clone()))
            .unwrap()
            .name(NAME)
            .unwrap()
            .build()
            .expect("cannot start the fake NetworkManager");
        shared.conn.set(conn.clone()).ok();
        FakeNm { conn, shared, log }
    }

    /// Adds an access point (`password`: `Some` makes it a WPA2-PSK network that wants exactly that key).
    pub fn add_ap(&self, ssid: &str, strength: u8, password: Option<&str>) -> u32 {
        let id = {
            let mut s = lock(&self.shared.st);
            s.next += 1;
            let id = s.next;
            let (flags, wpa, rsn) = if password.is_some() { (FLAG_PRIVACY, 0, KEY_PSK) } else { (0, 0, 0) };
            s.aps.push(ApData { id, ssid: ssid.into(), strength, flags, wpa, rsn, freq: 2437, password: password.map(String::from) });
            id
        };
        self.conn.object_server().at(ap_path(id), Ap(self.shared.clone(), id)).unwrap();
        self.shared.changed(WIFI_DEV, "org.freedesktop.NetworkManager.Device.Wireless", &["AccessPoints"]);
        id
    }

    pub fn add_enterprise_ap(&self, ssid: &str, strength: u8) -> u32 {
        let id = self.add_ap(ssid, strength, None);
        let mut s = lock(&self.shared.st);
        let ap = s.aps.iter_mut().find(|a| a.id == id).unwrap();
        ap.flags = FLAG_PRIVACY;
        ap.rsn = KEY_8021X;
        id
    }

    pub fn set_ap_flags(&self, id: u32, flags: u32, wpa: u32, rsn: u32, freq: u32) {
        let mut s = lock(&self.shared.st);
        if let Some(a) = s.aps.iter_mut().find(|a| a.id == id) {
            a.flags = flags;
            a.wpa = wpa;
            a.rsn = rsn;
            a.freq = freq;
        }
    }

    pub fn set_strength(&self, id: u32, strength: u8) {
        if let Some(a) = lock(&self.shared.st).aps.iter_mut().find(|a| a.id == id) {
            a.strength = strength;
        }
        self.shared.changed(&ap_path(id), "org.freedesktop.NetworkManager.AccessPoint", &["Strength"]);
    }

    pub fn remove_ap(&self, id: u32) {
        lock(&self.shared.st).aps.retain(|a| a.id != id);
        let _ = self.conn.object_server().remove::<Ap, _>(ap_path(id));
        self.shared.changed(WIFI_DEV, "org.freedesktop.NetworkManager.Device.Wireless", &["AccessPoints"]);
    }

    /// A saved Wi-Fi profile made earlier (a network the person already joined).
    pub fn add_saved_wifi(&self, ssid: &str, psk: Option<&str>) -> u32 {
        let id = {
            let mut s = lock(&self.shared.st);
            s.next += 1;
            let id = s.next;
            s.saved.push(SavedData { id, name: ssid.into(), uuid: format!("00000000-0000-4000-8000-{id:012}"), kind: "802-11-wireless".into(), ssid: Some(ssid.into()), psk: psk.map(String::from), autoconnect: true });
            id
        };
        self.conn.object_server().at(saved_path(id), SavedConn(self.shared.clone(), id)).unwrap();
        self.shared.changed(SETTINGS, "org.freedesktop.NetworkManager.Settings", &["Connections"]);
        id
    }

    /// Plugging a cable in: the Ethernet port connects.
    pub fn plug_cable(&self, plugged: bool) {
        if plugged {
            let id = {
                let mut s = lock(&self.shared.st);
                s.next += 1;
                let id = s.next;
                s.saved.push(SavedData { id, name: "Wired connection 1".into(), uuid: format!("00000000-0000-4000-8000-{id:012}"), kind: "802-3-ethernet".into(), ssid: None, psk: None, autoconnect: true });
                s.next += 1;
                let aid = s.next;
                s.actives.push(ActiveData { id: aid, saved: id, name: "Wired connection 1".into(), uuid: format!("00000000-0000-4000-8000-{id:012}"), kind: "802-3-ethernet".into(), device: ETH_DEV.into(), ap: None });
                s.eth_state = 100;
                (id, aid)
            };
            let o = self.conn.object_server();
            o.at(saved_path(id.0), SavedConn(self.shared.clone(), id.0)).unwrap();
            o.at(active_path(id.1), Active(self.shared.clone(), id.1)).unwrap();
        } else {
            let mut s = lock(&self.shared.st);
            s.actives.retain(|a| a.device != ETH_DEV);
            s.eth_state = 20;
        }
        self.shared.settle();
    }

    pub fn wifi_enabled(&self) -> bool {
        lock(&self.shared.st).wifi_enabled
    }
    pub fn scans(&self) -> u32 {
        lock(&self.shared.st).scans
    }
    pub fn saved_names(&self) -> Vec<String> {
        lock(&self.shared.st).saved.iter().map(|c| c.name.clone()).collect()
    }
    /// From now on a join starts and never ends.
    pub fn stall_joins(&self, on: bool) {
        lock(&self.shared.st).stall = on;
    }
    /// From now on the card's `StateChanged` signal is not sent.
    pub fn quiet_state_signals(&self, on: bool) {
        lock(&self.shared.st).quiet = on;
    }
    pub fn wifi_state(&self) -> u32 {
        lock(&self.shared.st).wifi_state
    }
    pub fn set_connectivity(&self, c: u32) {
        lock(&self.shared.st).connectivity = c;
        self.shared.changed(ROOT, NAME, &["Connectivity"]);
    }
}
