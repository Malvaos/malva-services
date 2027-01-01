//! A fake BlueZ: one adapter, devices (some only "nearby" until discovery runs), an agent manager, and pairing that calls the
//! registered agent the way BlueZ does (`RequestConfirmation`, `RequestPinCode`, `RequestPasskey`, `RequestAuthorization`).

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use zbus::blocking::Connection;
use zbus::message::Header;
use zbus::zvariant::OwnedObjectPath;

use crate::{builder, lock, props_changed, CallLog};

pub const NAME: &str = "org.bluez";
pub const ADAPTER: &str = "/org/bluez/hci0";

/// How a device pairs.
#[derive(Clone, Debug, PartialEq)]
pub enum Pairing {
    JustWorks,
    /// The agent is asked to confirm this passkey.
    Confirm(u32),
    /// The agent must give this PIN.
    Pin(String),
    /// The agent must give this passkey.
    Passkey(u32),
    /// The device turns pairing down.
    Refuses,
    /// The device does not answer.
    Silent,
}

#[derive(Clone, Debug)]
pub struct DevData {
    pub addr: String,
    pub alias: String,
    pub icon: String,
    pub class: u32,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub rssi: i16,
    pub battery: Option<u8>,
    pub pairing: Pairing,
    pub connect_fails: bool,
}

impl DevData {
    pub fn new(addr: &str, alias: &str, icon: &str) -> DevData {
        DevData { addr: addr.into(), alias: alias.into(), icon: icon.into(), class: 0, paired: false, trusted: false, connected: false, rssi: -60, battery: None, pairing: Pairing::JustWorks, connect_fails: false }
    }
}

pub fn dev_path(addr: &str) -> String {
    format!("{ADAPTER}/dev_{}", addr.replace(':', "_"))
}

#[derive(Default)]
pub struct BtState {
    pub powered: bool,
    pub discovering: bool,
    pub discoverable: bool,
    pub pairable: bool,
    pub alias: String,
    pub discoverable_timeout: u32,
    pub devices: Vec<DevData>,
    /// Devices that show up when discovery starts.
    pub nearby: Vec<DevData>,
    /// (caller's unique name, object path, capability) of the registered agent, and whether it is the default one.
    pub agent: Option<(String, String, String)>,
    pub agent_default: bool,
    pub cancelled: bool,
    /// The next `RegisterAgent` is answered only after BlueZ has called `Release` on the agent (as it does when another agent
    /// replaces it): the agent is then gone again.
    pub release_on_register: bool,
}

pub struct Shared {
    pub st: Mutex<BtState>,
    pub log: CallLog,
    pub conn: OnceLock<Connection>,
}

impl Shared {
    fn changed(&self, path: &str, iface: &str, names: &[&str]) {
        if let Some(c) = self.conn.get() {
            props_changed(c, path, iface, names);
        }
    }
    fn changed_later(self: &Arc<Self>, path: String, iface: &'static str, names: &'static [&'static str]) {
        let me = self.clone();
        std::thread::spawn(move || me.changed(&path, iface, names));
    }
    fn dev<R>(&self, addr: &str, f: impl FnOnce(&mut DevData) -> R) -> Option<R> {
        lock(&self.st).devices.iter_mut().find(|d| d.addr == addr).map(f)
    }
}

fn op(p: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(p).unwrap()
}

#[derive(zbus::DBusError, Debug)]
#[zbus(prefix = "org.bluez.Error")]
pub enum BluezError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    DoesNotExist(String),
    AlreadyExists(String),
    NotReady(String),
    AuthenticationFailed(String),
    AuthenticationCanceled(String),
    AuthenticationRejected(String),
    AuthenticationTimeout(String),
    ConnectionAttemptFailed(String),
}

pub struct Adapter(pub Arc<Shared>);

#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    fn start_discovery(&self) -> Result<(), BluezError> {
        self.0.log.push("StartDiscovery()");
        {
            let mut s = lock(&self.0.st);
            if !s.powered {
                return Err(BluezError::NotReady("Resource Not Ready".into()));
            }
            s.discovering = true;
        }
        // nearby devices appear on the object tree, as BlueZ adds them while it scans
        let sh = self.0.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let found: Vec<DevData> = {
                let mut s = lock(&sh.st);
                let n = std::mem::take(&mut s.nearby);
                s.devices.extend(n.iter().cloned());
                n
            };
            if let Some(c) = sh.conn.get() {
                for d in found {
                    let _ = c.object_server().at(dev_path(&d.addr), Device(sh.clone(), d.addr.clone()));
                    if d.battery.is_some() {
                        let _ = c.object_server().at(dev_path(&d.addr), Battery(sh.clone(), d.addr.clone()));
                    }
                }
            }
            sh.changed(ADAPTER, "org.bluez.Adapter1", &["Discovering"]);
        });
        Ok(())
    }

    fn stop_discovery(&self) -> Result<(), BluezError> {
        self.0.log.push("StopDiscovery()");
        let mut s = lock(&self.0.st);
        if !s.discovering {
            return Err(BluezError::Failed("No discovery started".into()));
        }
        s.discovering = false;
        drop(s);
        self.0.changed_later(ADAPTER.into(), "org.bluez.Adapter1", &["Discovering"]);
        Ok(())
    }

    async fn remove_device(&self, device: OwnedObjectPath, #[zbus(object_server)] server: &zbus::ObjectServer) -> Result<(), BluezError> {
        self.0.log.push(format!("RemoveDevice({})", device.as_str()));
        let addr = {
            let mut s = lock(&self.0.st);
            let idx = s.devices.iter().position(|d| dev_path(&d.addr) == device.as_str()).ok_or_else(|| BluezError::DoesNotExist("Does Not Exist".into()))?;
            s.devices.remove(idx).addr
        };
        let _ = server.remove::<Device, _>(dev_path(&addr)).await;
        let _ = server.remove::<Battery, _>(dev_path(&addr)).await;
        Ok(())
    }

    #[zbus(property)]
    fn address(&self) -> String {
        "00:1A:7D:DA:71:13".into()
    }
    #[zbus(property)]
    fn name(&self) -> String {
        lock(&self.0.st).alias.clone()
    }
    #[zbus(property)]
    fn alias(&self) -> String {
        lock(&self.0.st).alias.clone()
    }
    #[zbus(property)]
    fn set_alias(&self, v: String) {
        self.0.log.push(format!("SetAlias({v})"));
        lock(&self.0.st).alias = v;
    }
    #[zbus(property)]
    fn powered(&self) -> bool {
        lock(&self.0.st).powered
    }
    #[zbus(property)]
    fn set_powered(&self, v: bool) {
        self.0.log.push(format!("SetPowered({v})"));
        let mut s = lock(&self.0.st);
        s.powered = v;
        if !v {
            s.discovering = false;
            for d in &mut s.devices {
                d.connected = false;
            }
        }
    }
    #[zbus(property)]
    fn discovering(&self) -> bool {
        lock(&self.0.st).discovering
    }
    #[zbus(property)]
    fn discoverable(&self) -> bool {
        lock(&self.0.st).discoverable
    }
    #[zbus(property)]
    fn set_discoverable(&self, v: bool) {
        self.0.log.push(format!("SetDiscoverable({v})"));
        lock(&self.0.st).discoverable = v;
    }
    #[zbus(property)]
    fn pairable(&self) -> bool {
        lock(&self.0.st).pairable
    }
    #[zbus(property)]
    fn set_pairable(&self, v: bool) {
        lock(&self.0.st).pairable = v;
    }
    #[zbus(property)]
    fn discoverable_timeout(&self) -> u32 {
        lock(&self.0.st).discoverable_timeout
    }
    #[zbus(property)]
    fn set_discoverable_timeout(&self, v: u32) {
        self.0.log.push(format!("SetDiscoverableTimeout({v})"));
        lock(&self.0.st).discoverable_timeout = v;
    }
}

pub struct Device(pub Arc<Shared>, pub String);

impl Device {
    fn data(&self) -> Option<DevData> {
        lock(&self.0.st).devices.iter().find(|d| d.addr == self.1).cloned()
    }
}

async fn ask_agent(conn: &zbus::Connection, agent: &(String, String, String), method: &str, body: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> Result<zbus::Message, zbus::Error> {
    conn.call_method(Some(agent.0.as_str()), agent.1.as_str(), Some("org.bluez.Agent1"), method, body).await
}

#[zbus::interface(name = "org.bluez.Device1")]
impl Device {
    async fn pair(&self, #[zbus(connection)] conn: &zbus::Connection) -> Result<(), BluezError> {
        self.0.log.push(format!("Pair({})", self.1));
        let dev = self.data().ok_or_else(|| BluezError::DoesNotExist("Does Not Exist".into()))?;
        if dev.paired {
            return Err(BluezError::AlreadyExists("Already Exists".into()));
        }
        let agent = lock(&self.0.st).agent.clone();
        lock(&self.0.st).cancelled = false;
        let path = dev_path(&self.1);
        let need_agent = || agent.clone().ok_or_else(|| BluezError::AuthenticationFailed("No agent available for the request".into()));
        let failed = |e: zbus::Error, cancelled: bool| -> BluezError {
            let t = e.to_string();
            if cancelled || t.contains("Canceled") {
                BluezError::AuthenticationCanceled("Authentication Canceled".into())
            } else if t.contains("Rejected") {
                BluezError::AuthenticationRejected("Authentication Rejected".into())
            } else {
                BluezError::AuthenticationFailed("Authentication Failed".into())
            }
        };
        match &dev.pairing {
            Pairing::JustWorks => {}
            Pairing::Refuses => return Err(BluezError::AuthenticationRejected("Authentication Rejected".into())),
            Pairing::Silent => {
                async_io::Timer::after(Duration::from_secs(2)).await;
                return Err(BluezError::AuthenticationTimeout("Authentication Timeout".into()));
            }
            Pairing::Confirm(code) => {
                let a = need_agent()?;
                let o = op(&path);
                ask_agent(conn, &a, "RequestConfirmation", &(o, *code)).await.map_err(|e| failed(e, lock(&self.0.st).cancelled))?;
            }
            Pairing::Pin(pin) => {
                let a = need_agent()?;
                let reply = ask_agent(conn, &a, "RequestPinCode", &(op(&path),)).await.map_err(|e| failed(e, lock(&self.0.st).cancelled))?;
                let got: String = reply.body().deserialize().unwrap_or_default();
                if &got != pin {
                    return Err(BluezError::AuthenticationFailed("Authentication Failed".into()));
                }
            }
            Pairing::Passkey(n) => {
                let a = need_agent()?;
                let reply = ask_agent(conn, &a, "RequestPasskey", &(op(&path),)).await.map_err(|e| failed(e, lock(&self.0.st).cancelled))?;
                let got: u32 = reply.body().deserialize().unwrap_or(u32::MAX);
                if got != *n {
                    return Err(BluezError::AuthenticationFailed("Authentication Failed".into()));
                }
            }
        }
        self.0.dev(&self.1, |d| d.paired = true);
        self.0.changed_later(path, "org.bluez.Device1", &["Paired"]);
        Ok(())
    }

    async fn cancel_pairing(&self, #[zbus(connection)] conn: &zbus::Connection) -> Result<(), BluezError> {
        self.0.log.push(format!("CancelPairing({})", self.1));
        let agent = {
            let mut s = lock(&self.0.st);
            s.cancelled = true;
            s.agent.clone()
        };
        if let Some(a) = agent {
            let _ = ask_agent(conn, &a, "Cancel", &()).await;
        }
        Ok(())
    }

    fn connect(&self) -> Result<(), BluezError> {
        self.0.log.push(format!("Connect({})", self.1));
        let d = self.data().ok_or_else(|| BluezError::DoesNotExist("Does Not Exist".into()))?;
        if !lock(&self.0.st).powered {
            return Err(BluezError::NotReady("Resource Not Ready".into()));
        }
        if d.connect_fails {
            return Err(BluezError::ConnectionAttemptFailed("Host is down".into()));
        }
        self.0.dev(&self.1, |d| d.connected = true);
        self.0.changed_later(dev_path(&self.1), "org.bluez.Device1", &["Connected"]);
        Ok(())
    }

    fn disconnect(&self) -> Result<(), BluezError> {
        self.0.log.push(format!("Disconnect({})", self.1));
        self.0.dev(&self.1, |d| d.connected = false).ok_or_else(|| BluezError::DoesNotExist("Does Not Exist".into()))?;
        self.0.changed_later(dev_path(&self.1), "org.bluez.Device1", &["Connected"]);
        Ok(())
    }

    #[zbus(property)]
    fn address(&self) -> String {
        self.1.clone()
    }
    #[zbus(property)]
    fn name(&self) -> String {
        self.data().map(|d| d.alias).unwrap_or_default()
    }
    #[zbus(property)]
    fn alias(&self) -> String {
        self.data().map(|d| d.alias).unwrap_or_default()
    }
    #[zbus(property)]
    fn icon(&self) -> String {
        self.data().map(|d| d.icon).unwrap_or_default()
    }
    #[zbus(property)]
    fn class(&self) -> u32 {
        self.data().map(|d| d.class).unwrap_or(0)
    }
    #[zbus(property)]
    fn paired(&self) -> bool {
        self.data().is_some_and(|d| d.paired)
    }
    #[zbus(property)]
    fn trusted(&self) -> bool {
        self.data().is_some_and(|d| d.trusted)
    }
    #[zbus(property)]
    fn set_trusted(&self, v: bool) {
        self.0.log.push(format!("SetTrusted({},{v})", self.1));
        self.0.dev(&self.1, |d| d.trusted = v);
    }
    #[zbus(property)]
    fn blocked(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn connected(&self) -> bool {
        self.data().is_some_and(|d| d.connected)
    }
    #[zbus(property, name = "RSSI")]
    fn rssi(&self) -> i16 {
        self.data().map(|d| d.rssi).unwrap_or(0)
    }
    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> Vec<String> {
        vec!["0000110b-0000-1000-8000-00805f9b34fb".into()]
    }
    #[zbus(property)]
    fn adapter(&self) -> OwnedObjectPath {
        op(ADAPTER)
    }
}

pub struct Battery(pub Arc<Shared>, pub String);

#[zbus::interface(name = "org.bluez.Battery1")]
impl Battery {
    #[zbus(property)]
    fn percentage(&self) -> u8 {
        lock(&self.0.st).devices.iter().find(|d| d.addr == self.1).and_then(|d| d.battery).unwrap_or(0)
    }
}

pub struct AgentManager(pub Arc<Shared>);

#[zbus::interface(name = "org.bluez.AgentManager1")]
impl AgentManager {
    async fn register_agent(&self, agent: OwnedObjectPath, capability: String, #[zbus(header)] hdr: Header<'_>, #[zbus(connection)] conn: &zbus::Connection) -> Result<(), BluezError> {
        self.0.log.push(format!("RegisterAgent({},{capability})", agent.as_str()));
        let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        let (entry, release) = {
            let mut s = lock(&self.0.st);
            if s.agent.is_some() {
                return Err(BluezError::AlreadyExists("Already Exists".into()));
            }
            let entry = (sender, agent.to_string(), capability);
            s.agent = Some(entry.clone());
            (entry, std::mem::take(&mut s.release_on_register))
        };
        if release {
            let _ = ask_agent(conn, &entry, "Release", &()).await;
            self.0.log.push("Release() sent to the agent");
            let mut s = lock(&self.0.st);
            s.agent = None;
            s.agent_default = false;
        }
        Ok(())
    }
    fn request_default_agent(&self, agent: OwnedObjectPath) -> Result<(), BluezError> {
        self.0.log.push(format!("RequestDefaultAgent({})", agent.as_str()));
        let mut s = lock(&self.0.st);
        if s.agent.as_ref().map(|a| a.1.as_str()) != Some(agent.as_str()) {
            return Err(BluezError::DoesNotExist("Does Not Exist".into()));
        }
        s.agent_default = true;
        Ok(())
    }
    fn unregister_agent(&self, agent: OwnedObjectPath) -> Result<(), BluezError> {
        self.0.log.push(format!("UnregisterAgent({})", agent.as_str()));
        let mut s = lock(&self.0.st);
        s.agent = None;
        s.agent_default = false;
        Ok(())
    }
}

#[derive(Clone)]
pub struct FakeBluez {
    pub conn: Connection,
    pub shared: Arc<Shared>,
    pub log: CallLog,
}

impl FakeBluez {
    /// Like [`FakeBluez::start`], but the first agent to register is released again while it is still being registered.
    pub fn start_releasing_the_first_agent(address: &str) -> FakeBluez {
        FakeBluez::start_with(address, true)
    }

    pub fn start(address: &str) -> FakeBluez {
        FakeBluez::start_with(address, false)
    }

    fn start_with(address: &str, release_on_register: bool) -> FakeBluez {
        let log = CallLog::default();
        let shared = Arc::new(Shared {
            st: Mutex::new(BtState { powered: true, pairable: true, alias: "malva-laptop".into(), discoverable_timeout: 180, release_on_register, ..BtState::default() }),
            log: log.clone(),
            conn: OnceLock::new(),
        });
        let conn = builder(address)
            .serve_at("/", zbus::fdo::ObjectManager)
            .unwrap()
            .serve_at(ADAPTER, Adapter(shared.clone()))
            .unwrap()
            .serve_at("/org/bluez", AgentManager(shared.clone()))
            .unwrap()
            .name(NAME)
            .unwrap()
            .build()
            .expect("cannot start the fake BlueZ");
        shared.conn.set(conn.clone()).ok();
        FakeBluez { conn, shared, log }
    }

    fn register(&self, d: &DevData) {
        let o = self.conn.object_server();
        o.at(dev_path(&d.addr), Device(self.shared.clone(), d.addr.clone())).unwrap();
        if d.battery.is_some() {
            o.at(dev_path(&d.addr), Battery(self.shared.clone(), d.addr.clone())).unwrap();
        }
    }

    /// A device that is on the tree already (BlueZ knows it).
    pub fn add_device(&self, d: DevData) {
        lock(&self.shared.st).devices.push(d.clone());
        self.register(&d);
    }

    /// A device that appears when discovery starts.
    pub fn add_nearby(&self, d: DevData) {
        lock(&self.shared.st).nearby.push(d);
    }

    pub fn set_connected(&self, addr: &str, on: bool) {
        self.shared.dev(addr, |d| d.connected = on);
        props_changed(&self.conn, &dev_path(addr), "org.bluez.Device1", &["Connected"]);
    }

    pub fn set_battery(&self, addr: &str, pct: u8) {
        self.shared.dev(addr, |d| d.battery = Some(pct));
        props_changed(&self.conn, &dev_path(addr), "org.bluez.Battery1", &["Percentage"]);
    }

    pub fn set_powered_externally(&self, on: bool) {
        {
            let mut s = lock(&self.shared.st);
            s.powered = on;
            if !on {
                s.discovering = false;
                for d in &mut s.devices {
                    d.connected = false;
                }
            }
        }
        props_changed(&self.conn, ADAPTER, "org.bluez.Adapter1", &["Powered", "Discovering"]);
    }

    /// BlueZ goes away: the name is released, as when the real daemon exits. (Dropping the value does not do it, because the
    /// connection and the objects it serves hold each other.)
    pub fn stop(&self) {
        let _ = self.conn.release_name(NAME);
    }

    pub fn device(&self, addr: &str) -> Option<DevData> {
        lock(&self.shared.st).devices.iter().find(|d| d.addr == addr).cloned()
    }
    pub fn adapter_powered(&self) -> bool {
        lock(&self.shared.st).powered
    }
    pub fn adapter_discovering(&self) -> bool {
        lock(&self.shared.st).discovering
    }
    pub fn adapter_alias(&self) -> String {
        lock(&self.shared.st).alias.clone()
    }
    pub fn adapter_discoverable(&self) -> (bool, u32) {
        let s = lock(&self.shared.st);
        (s.discoverable, s.discoverable_timeout)
    }
    pub fn agent(&self) -> Option<(String, bool)> {
        let s = lock(&self.shared.st);
        s.agent.as_ref().map(|a| (a.1.clone(), s.agent_default))
    }

    fn agent_call<B: serde::Serialize + zbus::zvariant::DynamicType>(&self, method: &str, body: &B) -> Result<zbus::Message, String> {
        let a = lock(&self.shared.st).agent.clone().ok_or("no agent registered")?;
        self.conn.call_method(Some(a.0.as_str()), a.1.as_str(), Some("org.bluez.Agent1"), method, body).map_err(|e| e.to_string())
    }

    /// A remote device asks to pair with us (`RequestAuthorization`). Blocks until the agent answers.
    pub fn request_authorization(&self, addr: &str) -> Result<(), String> {
        self.agent_call("RequestAuthorization", &(op(&dev_path(addr)),)).map(|_| ())
    }

    /// A paired device asks to use a service (`AuthorizeService`).
    pub fn authorize_service(&self, addr: &str, uuid: &str) -> Result<(), String> {
        self.agent_call("AuthorizeService", &(op(&dev_path(addr)), uuid)).map(|_| ())
    }

    /// The pairing code a remote device wants us to show (`DisplayPasskey`).
    pub fn display_passkey(&self, addr: &str, passkey: u32) -> Result<(), String> {
        self.agent_call("DisplayPasskey", &(op(&dev_path(addr)), passkey, 0u16)).map(|_| ())
    }

    /// BlueZ tells the agent it is no longer needed.
    pub fn cancel_agent(&self) -> Result<(), String> {
        self.agent_call("Cancel", &()).map(|_| ())
    }
}
