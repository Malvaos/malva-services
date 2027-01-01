//! A fake `org.freedesktop.UDisks2`: drives and volumes under an object manager, `Filesystem.Mount/Unmount`,
//! `Drive.Eject/PowerOff`, and the signals the real daemon sends when a drive appears or goes.
//!
//! Written from the UDisks2 documentation (the `Block`, `Filesystem` and `Drive` interfaces and the error names), not captured
//! from a real udisksd. Mounting here only changes the state the fake reports; nothing is mounted.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::{builder, lock, props_changed, CallLog};

pub const NAME: &str = "org.freedesktop.UDisks2";
pub const ROOT: &str = "/org/freedesktop/UDisks2";

#[derive(Clone, Debug)]
pub struct DriveData {
    pub id: String,
    pub vendor: String,
    pub model: String,
    pub removable: bool,
    pub ejectable: bool,
    pub can_power_off: bool,
    pub optical: bool,
    pub bus: String,
    pub size: u64,
    pub media_available: bool,
}

impl DriveData {
    /// A USB flash drive: removable, not ejectable (nothing to eject, it is powered off), can be powered off.
    pub fn usb_stick(id: &str, vendor: &str, model: &str, size: u64) -> DriveData {
        DriveData { id: id.into(), vendor: vendor.into(), model: model.into(), removable: true, ejectable: false, can_power_off: true, optical: false, bus: "usb".into(), size, media_available: true }
    }

    /// The computer's own disk.
    pub fn internal(id: &str, size: u64) -> DriveData {
        DriveData { id: id.into(), vendor: "ATA".into(), model: "Internal SSD".into(), removable: false, ejectable: false, can_power_off: false, optical: false, bus: "ata".into(), size, media_available: true }
    }

    /// An SD card reader slot: the card is ejected, the reader stays.
    pub fn card_reader(id: &str, size: u64) -> DriveData {
        DriveData { id: id.into(), vendor: "Generic".into(), model: "SD Reader".into(), removable: true, ejectable: true, can_power_off: false, optical: false, bus: "usb".into(), size, media_available: true }
    }
}

#[derive(Clone, Debug)]
pub struct VolData {
    /// The name under `block_devices/`, e.g. `sdb1`.
    pub id: String,
    pub drive: Option<String>,
    pub label: String,
    pub uuid: String,
    pub fstype: String,
    /// `filesystem`, `crypto`, `other` or empty (a disk with a partition table).
    pub usage: String,
    pub size: u64,
    pub read_only: bool,
    pub hint_auto: bool,
    pub hint_ignore: bool,
    pub hint_system: bool,
    pub hint_name: String,
    /// Where it is mounted now.
    pub mounted: Option<String>,
}

impl VolData {
    pub fn filesystem(id: &str, drive: &str, label: &str, fstype: &str, size: u64) -> VolData {
        VolData {
            id: id.into(),
            drive: Some(drive.into()),
            label: label.into(),
            uuid: format!("UUID-{id}"),
            fstype: fstype.into(),
            usage: "filesystem".into(),
            size,
            read_only: false,
            hint_auto: true,
            hint_ignore: false,
            hint_system: false,
            hint_name: String::new(),
            mounted: None,
        }
    }

    pub fn system(mut self) -> VolData {
        self.hint_system = true;
        self
    }
}

#[derive(Default)]
struct St {
    drives: Vec<DriveData>,
    vols: Vec<VolData>,
    /// `Mount:sdb1` / `Unmount:sdb1` / `Eject:Foo` / `PowerOff:Foo` -> (error name, text)
    failures: HashMap<String, (String, String)>,
    busy: Vec<String>,
    media_root: String,
    /// How long after an eject or power-off reply the objects go (milliseconds; 30 when not set).
    removal_delay: Option<u64>,
}

struct Shared {
    st: Mutex<St>,
    log: CallLog,
    conn: OnceLock<Connection>,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.UDisks2.Error")]
pub enum UdError {
    #[zbus(error)]
    ZBus(zbus::Error),
    AlreadyMounted(String),
    NotMounted(String),
    DeviceBusy(String),
    NotAuthorizedCanObtain(String),
    NotAuthorized(String),
    NotSupported(String),
    OptionNotPermitted(String),
    Failed(String),
}

fn ud_error(name: &str, text: String) -> UdError {
    match name {
        "AlreadyMounted" => UdError::AlreadyMounted(text),
        "NotMounted" => UdError::NotMounted(text),
        "DeviceBusy" => UdError::DeviceBusy(text),
        "NotAuthorizedCanObtain" => UdError::NotAuthorizedCanObtain(text),
        "NotAuthorized" => UdError::NotAuthorized(text),
        "NotSupported" => UdError::NotSupported(text),
        "OptionNotPermitted" => UdError::OptionNotPermitted(text),
        _ => UdError::Failed(text),
    }
}

fn block_path(id: &str) -> String {
    format!("{ROOT}/block_devices/{id}")
}

fn drive_path(id: &str) -> String {
    format!("{ROOT}/drives/{id}")
}

fn op(p: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(p.to_string()).unwrap()
}

fn nul(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}

impl Shared {
    fn vol<R>(&self, id: &str, f: impl FnOnce(&mut VolData) -> R) -> Option<R> {
        lock(&self.st).vols.iter_mut().find(|v| v.id == id).map(f)
    }

    fn drive<R>(&self, id: &str, f: impl FnOnce(&mut DriveData) -> R) -> Option<R> {
        lock(&self.st).drives.iter_mut().find(|d| d.id == id).map(f)
    }

    fn failure(&self, key: &str) -> Option<UdError> {
        lock(&self.st).failures.get(key).map(|(n, t)| ud_error(n, t.clone()))
    }
}

pub struct Block(Arc<Shared>, String);
pub struct Filesystem(Arc<Shared>, String);
pub struct Encrypted(Arc<Shared>, String);
pub struct Drive(Arc<Shared>, String);

#[zbus::interface(name = "org.freedesktop.UDisks2.Block")]
impl Block {
    #[zbus(property)]
    fn device(&self) -> Vec<u8> {
        nul(&format!("/dev/{}", self.1))
    }
    #[zbus(property)]
    fn preferred_device(&self) -> Vec<u8> {
        nul(&format!("/dev/{}", self.1))
    }
    #[zbus(property)]
    fn id(&self) -> String {
        format!("by-id-{}", self.1)
    }
    #[zbus(property)]
    fn id_label(&self) -> String {
        self.0.vol(&self.1, |v| v.label.clone()).unwrap_or_default()
    }
    #[zbus(property, name = "IdUUID")]
    fn id_uuid(&self) -> String {
        self.0.vol(&self.1, |v| v.uuid.clone()).unwrap_or_default()
    }
    #[zbus(property)]
    fn id_type(&self) -> String {
        self.0.vol(&self.1, |v| v.fstype.clone()).unwrap_or_default()
    }
    #[zbus(property)]
    fn id_usage(&self) -> String {
        self.0.vol(&self.1, |v| v.usage.clone()).unwrap_or_default()
    }
    #[zbus(property)]
    fn size(&self) -> u64 {
        self.0.vol(&self.1, |v| v.size).unwrap_or(0)
    }
    #[zbus(property)]
    fn read_only(&self) -> bool {
        self.0.vol(&self.1, |v| v.read_only).unwrap_or(false)
    }
    #[zbus(property)]
    fn hint_auto(&self) -> bool {
        self.0.vol(&self.1, |v| v.hint_auto).unwrap_or(false)
    }
    #[zbus(property)]
    fn hint_ignore(&self) -> bool {
        self.0.vol(&self.1, |v| v.hint_ignore).unwrap_or(false)
    }
    #[zbus(property)]
    fn hint_system(&self) -> bool {
        self.0.vol(&self.1, |v| v.hint_system).unwrap_or(false)
    }
    #[zbus(property)]
    fn hint_name(&self) -> String {
        self.0.vol(&self.1, |v| v.hint_name.clone()).unwrap_or_default()
    }
    #[zbus(property)]
    fn drive(&self) -> OwnedObjectPath {
        match self.0.vol(&self.1, |v| v.drive.clone()).flatten() {
            Some(d) => op(&drive_path(&d)),
            None => op("/"),
        }
    }
    #[zbus(property)]
    fn crypto_backing_device(&self) -> OwnedObjectPath {
        op("/")
    }
}

/// An encrypted (LUKS) volume that has not been unlocked. There is no `Unlock` here: the service under test never calls it.
#[zbus::interface(name = "org.freedesktop.UDisks2.Encrypted")]
impl Encrypted {
    #[zbus(property)]
    fn hint_encryption_type(&self) -> String {
        let _ = (&self.0, &self.1);
        "luks".into()
    }
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Filesystem")]
impl Filesystem {
    #[zbus(property)]
    fn mount_points(&self) -> Vec<Vec<u8>> {
        self.0.vol(&self.1, |v| v.mounted.clone()).flatten().map(|m| vec![nul(&m)]).unwrap_or_default()
    }

    fn mount(&self, options: HashMap<String, OwnedValue>) -> Result<String, UdError> {
        let mut keys: Vec<&str> = options.keys().map(String::as_str).collect();
        keys.sort();
        self.0.log.push(format!("Mount({},[{}])", self.1, keys.join(",")));
        if let Some(e) = self.0.failure(&format!("Mount:{}", self.1)) {
            return Err(e);
        }
        let root = lock(&self.0.st).media_root.clone();
        let id = self.1.clone();
        let result = self.0.vol(&id, |v| match &v.mounted {
            Some(m) => Err(UdError::AlreadyMounted(format!("Device /dev/{id} is already mounted at `{m}'."))),
            None => {
                let name = if v.label.is_empty() { v.uuid.clone() } else { v.label.clone() };
                let path = format!("{root}/{name}");
                v.mounted = Some(path.clone());
                Ok(path)
            }
        });
        let path = result.unwrap_or_else(|| Err(UdError::Failed("no such device".into())))?;
        if let Some(c) = self.0.conn.get() {
            props_changed(c, &block_path(&self.1), "org.freedesktop.UDisks2.Filesystem", &["MountPoints"]);
        }
        Ok(path)
    }

    fn unmount(&self, _options: HashMap<String, OwnedValue>) -> Result<(), UdError> {
        self.0.log.push(format!("Unmount({})", self.1));
        if let Some(e) = self.0.failure(&format!("Unmount:{}", self.1)) {
            return Err(e);
        }
        let id = self.1.clone();
        let busy = lock(&self.0.st).busy.contains(&id);
        let result = self.0.vol(&id, |v| match &v.mounted {
            None => Err(UdError::NotMounted(format!("Device /dev/{id} is not mounted."))),
            Some(_) if busy => Err(UdError::DeviceBusy(format!("Error unmounting /dev/{id}: target is busy"))),
            Some(_) => {
                v.mounted = None;
                Ok(())
            }
        });
        result.unwrap_or_else(|| Err(UdError::Failed("no such device".into())))?;
        if let Some(c) = self.0.conn.get() {
            props_changed(c, &block_path(&self.1), "org.freedesktop.UDisks2.Filesystem", &["MountPoints"]);
        }
        Ok(())
    }
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Drive")]
impl Drive {
    #[zbus(property)]
    fn id(&self) -> String {
        self.1.clone()
    }
    #[zbus(property)]
    fn vendor(&self) -> String {
        self.0.drive(&self.1, |d| d.vendor.clone()).unwrap_or_default()
    }
    #[zbus(property)]
    fn model(&self) -> String {
        self.0.drive(&self.1, |d| d.model.clone()).unwrap_or_default()
    }
    #[zbus(property)]
    fn removable(&self) -> bool {
        self.0.drive(&self.1, |d| d.removable).unwrap_or(false)
    }
    #[zbus(property)]
    fn ejectable(&self) -> bool {
        self.0.drive(&self.1, |d| d.ejectable).unwrap_or(false)
    }
    #[zbus(property)]
    fn can_power_off(&self) -> bool {
        self.0.drive(&self.1, |d| d.can_power_off).unwrap_or(false)
    }
    #[zbus(property)]
    fn optical(&self) -> bool {
        self.0.drive(&self.1, |d| d.optical).unwrap_or(false)
    }
    #[zbus(property)]
    fn media_available(&self) -> bool {
        self.0.drive(&self.1, |d| d.media_available).unwrap_or(false)
    }
    #[zbus(property)]
    fn media_removable(&self) -> bool {
        self.0.drive(&self.1, |d| d.removable).unwrap_or(false)
    }
    #[zbus(property)]
    fn connection_bus(&self) -> String {
        self.0.drive(&self.1, |d| d.bus.clone()).unwrap_or_default()
    }
    #[zbus(property)]
    fn size(&self) -> u64 {
        self.0.drive(&self.1, |d| d.size).unwrap_or(0)
    }

    fn eject(&self, _options: HashMap<String, OwnedValue>) -> Result<(), UdError> {
        self.0.log.push(format!("Eject({})", self.1));
        self.leave(false)
    }

    fn power_off(&self, _options: HashMap<String, OwnedValue>) -> Result<(), UdError> {
        self.0.log.push(format!("PowerOff({})", self.1));
        self.leave(true)
    }
}

impl Drive {
    /// Eject (the media goes, the reader stays) or power off (the whole drive goes). Fails while a volume of it is mounted.
    fn leave(&self, power_off: bool) -> Result<(), UdError> {
        let key = format!("{}:{}", if power_off { "PowerOff" } else { "Eject" }, self.1);
        if let Some(e) = self.0.failure(&key) {
            return Err(e);
        }
        let (ejectable, can_off) = self.0.drive(&self.1, |d| (d.ejectable, d.can_power_off)).ok_or_else(|| UdError::Failed("no such drive".into()))?;
        if (power_off && !can_off) || (!power_off && !ejectable) {
            return Err(UdError::NotSupported("Operation not supported by this drive".into()));
        }
        let ids: Vec<String> = lock(&self.0.st).vols.iter().filter(|v| v.drive.as_deref() == Some(self.1.as_str())).map(|v| v.id.clone()).collect();
        if lock(&self.0.st).vols.iter().any(|v| ids.contains(&v.id) && v.mounted.is_some()) {
            return Err(UdError::DeviceBusy(format!("Device {} is in use", self.1)));
        }
        // the objects go after the call has returned: removing them from inside their own method call would wait for itself
        let (shared, drive) = (self.0.clone(), self.1.clone());
        let delay = lock(&self.0.st).removal_delay.unwrap_or(30);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(delay));
            if power_off {
                unplug(&shared, &drive);
            } else {
                for id in &ids {
                    unregister_volume(&shared, id);
                }
                shared.drive(&drive, |d| d.media_available = false);
                if let Some(c) = shared.conn.get() {
                    props_changed(c, &drive_path(&drive), "org.freedesktop.UDisks2.Drive", &["MediaAvailable"]);
                }
            }
        });
        Ok(())
    }
}

fn register_volume(shared: &Arc<Shared>, id: &str) {
    let Some(conn) = shared.conn.get() else { return };
    let o = conn.object_server();
    let path = block_path(id);
    let has_fs = shared.vol(id, |v| v.usage == "filesystem").unwrap_or(false);
    let _ = o.at(path.as_str(), Block(shared.clone(), id.to_string()));
    if has_fs {
        let _ = o.at(path.as_str(), Filesystem(shared.clone(), id.to_string()));
    }
    if shared.vol(id, |v| v.usage == "crypto").unwrap_or(false) {
        let _ = o.at(path.as_str(), Encrypted(shared.clone(), id.to_string()));
    }
}

fn unregister_volume(shared: &Arc<Shared>, id: &str) {
    if let Some(conn) = shared.conn.get() {
        let o = conn.object_server();
        let path = block_path(id);
        let _ = o.remove::<Filesystem, _>(path.as_str());
        let _ = o.remove::<Encrypted, _>(path.as_str());
        let _ = o.remove::<Block, _>(path.as_str());
    }
    lock(&shared.st).vols.retain(|v| v.id != id);
}

/// The whole drive goes: its volumes first, then the drive.
fn unplug(shared: &Arc<Shared>, drive: &str) {
    let ids: Vec<String> = lock(&shared.st).vols.iter().filter(|v| v.drive.as_deref() == Some(drive)).map(|v| v.id.clone()).collect();
    for id in ids {
        unregister_volume(shared, &id);
    }
    if let Some(conn) = shared.conn.get() {
        let _ = conn.object_server().remove::<Drive, _>(drive_path(drive).as_str());
    }
    lock(&shared.st).drives.retain(|d| d.id != drive);
}

#[derive(Clone)]
pub struct FakeUdisks {
    pub conn: Connection,
    shared: Arc<Shared>,
    pub log: CallLog,
}

impl FakeUdisks {
    pub fn start(address: &str) -> FakeUdisks {
        let log = CallLog::default();
        let shared = Arc::new(Shared { st: Mutex::new(St { media_root: "/run/media/tester".into(), ..St::default() }), log: log.clone(), conn: OnceLock::new() });
        let conn = builder(address).serve_at(ROOT, zbus::fdo::ObjectManager).unwrap().name(NAME).unwrap().build().expect("cannot start the fake UDisks2");
        shared.conn.set(conn.clone()).ok();
        FakeUdisks { conn, shared, log }
    }

    /// A drive and the volumes on it appear (the drive first, as udisks does).
    pub fn plug(&self, drive: DriveData, vols: Vec<VolData>) {
        self.plug_drive(drive);
        for v in vols {
            self.plug_volume(v);
        }
    }

    pub fn plug_drive(&self, drive: DriveData) {
        let id = drive.id.clone();
        lock(&self.shared.st).drives.push(drive);
        let _ = self.conn.object_server().at(drive_path(&id).as_str(), Drive(self.shared.clone(), id));
    }

    pub fn plug_volume(&self, vol: VolData) {
        let id = vol.id.clone();
        lock(&self.shared.st).vols.push(vol);
        register_volume(&self.shared, &id);
    }

    /// How long after the reply of an eject or power-off the drive's objects go. The real daemon removes them when the kernel
    /// has let go of the device, which can be before the reply has been read: 0 makes the fake do the same.
    pub fn set_removal_delay(&self, ms: u64) {
        lock(&self.shared.st).removal_delay = Some(ms);
    }

    /// The person pulls the drive out without ejecting it.
    pub fn yank(&self, drive: &str) {
        unplug(&self.shared, drive);
    }

    /// Only one volume goes (a card taken out of a reader).
    pub fn remove_volume(&self, id: &str) {
        unregister_volume(&self.shared, id);
    }

    pub fn volume(&self, id: &str) -> Option<VolData> {
        self.shared.vol(id, |v| v.clone())
    }

    pub fn has_drive(&self, id: &str) -> bool {
        lock(&self.shared.st).drives.iter().any(|d| d.id == id)
    }

    pub fn mounted(&self, id: &str) -> Option<String> {
        self.volume(id).and_then(|v| v.mounted)
    }

    /// Another program (a file manager, `udisksctl`) mounts or unmounts: the state changes and the signal is sent.
    pub fn set_mounted_externally(&self, id: &str, at: Option<&str>) {
        self.shared.vol(id, |v| v.mounted = at.map(str::to_string));
        props_changed(&self.conn, &block_path(id), "org.freedesktop.UDisks2.Filesystem", &["MountPoints"]);
    }

    /// `Unmount` of this volume answers "target is busy" (something has a file open on it).
    pub fn set_busy(&self, id: &str, busy: bool) {
        let mut st = lock(&self.shared.st);
        st.busy.retain(|b| b != id);
        if busy {
            st.busy.push(id.to_string());
        }
    }

    /// The call `method:id` (`Mount:sdb1`, `Unmount:sdb1`, `Eject:Foo`, `PowerOff:Foo`) answers with this error
    /// (`AlreadyMounted`, `NotMounted`, `DeviceBusy`, `NotAuthorizedCanObtain`, `NotAuthorized`, `NotSupported`,
    /// `OptionNotPermitted` or anything else for `Failed`).
    pub fn fail(&self, call: &str, error: &str, text: &str) {
        lock(&self.shared.st).failures.insert(call.to_string(), (error.to_string(), text.to_string()));
    }

    pub fn stop_failing(&self) {
        lock(&self.shared.st).failures.clear();
    }

    pub fn set_media_root(&self, root: &str) {
        lock(&self.shared.st).media_root = root.to_string();
    }

    pub fn calls(&self) -> Vec<String> {
        self.log.all()
    }

    /// udisksd goes away: the name is released.
    pub fn stop(&self) {
        let _ = self.conn.release_name(NAME);
    }
}
