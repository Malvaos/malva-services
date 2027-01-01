//! A fake `org.freedesktop.UPower`: a battery, mains power and a lid.

use std::sync::{Arc, Mutex};

use zbus::blocking::Connection;
use zbus::zvariant::OwnedObjectPath;

use crate::{builder, lock, props_changed};

pub const NAME: &str = "org.freedesktop.UPower";
pub const ROOT: &str = "/org/freedesktop/UPower";
pub const DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
pub const BATTERY: &str = "/org/freedesktop/UPower/devices/battery_BAT0";
pub const MAINS: &str = "/org/freedesktop/UPower/devices/line_power_AC";

#[derive(Clone, Debug)]
pub struct DeviceState {
    /// 1 line power, 2 battery, 3 UPS, 5 mouse, 6 keyboard, 8 phone ...
    pub kind: u32,
    /// 1 charging, 2 discharging, 3 empty, 4 fully charged
    pub state: u32,
    pub percentage: f64,
    pub time_to_empty: i64,
    pub time_to_full: i64,
    pub present: bool,
    pub online: bool,
    pub model: String,
    /// 1 none, 2 discharging, 3 low, 4 critical, 5 action
    pub warning: u32,
}

impl DeviceState {
    pub fn battery(percentage: f64, state: u32) -> DeviceState {
        DeviceState {
            kind: 2,
            state,
            percentage,
            time_to_empty: if state == 2 { (percentage * 180.0) as i64 } else { 0 },
            time_to_full: if state == 1 { ((100.0 - percentage) * 90.0) as i64 } else { 0 },
            present: true,
            online: false,
            model: "FAKE-BAT".into(),
            warning: 1,
        }
    }
}

pub struct Device(pub Arc<Mutex<DeviceState>>);

#[zbus::interface(name = "org.freedesktop.UPower.Device")]
impl Device {
    #[zbus(property, name = "Type")]
    fn kind(&self) -> u32 {
        lock(&self.0).kind
    }
    #[zbus(property)]
    fn state(&self) -> u32 {
        lock(&self.0).state
    }
    #[zbus(property)]
    fn percentage(&self) -> f64 {
        lock(&self.0).percentage
    }
    #[zbus(property)]
    fn time_to_empty(&self) -> i64 {
        lock(&self.0).time_to_empty
    }
    #[zbus(property)]
    fn time_to_full(&self) -> i64 {
        lock(&self.0).time_to_full
    }
    #[zbus(property)]
    fn is_present(&self) -> bool {
        lock(&self.0).present
    }
    #[zbus(property)]
    fn online(&self) -> bool {
        lock(&self.0).online
    }
    #[zbus(property)]
    fn model(&self) -> String {
        lock(&self.0).model.clone()
    }
    #[zbus(property)]
    fn warning_level(&self) -> u32 {
        lock(&self.0).warning
    }
    #[zbus(property)]
    fn icon_name(&self) -> String {
        "battery-symbolic".into()
    }
}

#[derive(Default)]
pub struct RootState {
    pub on_battery: bool,
    pub lid_present: bool,
    pub lid_closed: bool,
}

pub struct Root {
    pub state: Arc<Mutex<RootState>>,
    pub devices: Vec<String>,
}

#[zbus::interface(name = "org.freedesktop.UPower")]
impl Root {
    fn enumerate_devices(&self) -> Vec<OwnedObjectPath> {
        self.devices.iter().filter_map(|p| OwnedObjectPath::try_from(p.as_str()).ok()).collect()
    }
    fn get_display_device(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(DISPLAY).unwrap()
    }
    #[zbus(property)]
    fn on_battery(&self) -> bool {
        lock(&self.state).on_battery
    }
    #[zbus(property)]
    fn lid_is_present(&self) -> bool {
        lock(&self.state).lid_present
    }
    #[zbus(property)]
    fn lid_is_closed(&self) -> bool {
        lock(&self.state).lid_closed
    }
    #[zbus(property)]
    fn daemon_version(&self) -> String {
        "1.90.0-fake".into()
    }
}

pub struct FakeUpower {
    pub conn: Connection,
    pub root: Arc<Mutex<RootState>>,
    pub battery: Arc<Mutex<DeviceState>>,
    pub mains: Arc<Mutex<DeviceState>>,
}

impl FakeUpower {
    pub fn start(address: &str) -> FakeUpower {
        let root = Arc::new(Mutex::new(RootState { on_battery: true, lid_present: true, lid_closed: false }));
        let battery = Arc::new(Mutex::new(DeviceState::battery(80.0, 2)));
        let mains = Arc::new(Mutex::new(DeviceState {
            kind: 1,
            state: 0,
            percentage: 0.0,
            time_to_empty: 0,
            time_to_full: 0,
            present: true,
            online: false,
            model: String::new(),
            warning: 1,
        }));
        let conn = builder(address)
            .serve_at(ROOT, Root { state: root.clone(), devices: vec![BATTERY.into(), MAINS.into()] })
            .unwrap()
            .serve_at(DISPLAY, Device(battery.clone()))
            .unwrap()
            .serve_at(BATTERY, Device(battery.clone()))
            .unwrap()
            .serve_at(MAINS, Device(mains.clone()))
            .unwrap()
            .name(NAME)
            .unwrap()
            .build()
            .expect("cannot start the fake UPower");
        FakeUpower { conn, root, battery, mains }
    }

    /// Plugs in or unplugs the charger and tells the clients, the way UPower does.
    pub fn set_mains(&self, plugged: bool) {
        lock(&self.root).on_battery = !plugged;
        {
            let mut m = lock(&self.mains);
            m.online = plugged;
            let mut b = lock(&self.battery);
            b.state = if plugged { 1 } else { 2 };
            b.time_to_full = if plugged { ((100.0 - b.percentage) * 90.0) as i64 } else { 0 };
            b.time_to_empty = if plugged { 0 } else { (b.percentage * 180.0) as i64 };
        }
        props_changed(&self.conn, ROOT, "org.freedesktop.UPower", &["OnBattery"]);
        props_changed(&self.conn, MAINS, "org.freedesktop.UPower.Device", &["Online"]);
        for p in [BATTERY, DISPLAY] {
            props_changed(&self.conn, p, "org.freedesktop.UPower.Device", &["State", "TimeToFull", "TimeToEmpty"]);
        }
    }

    pub fn set_percentage(&self, p: f64) {
        {
            let mut b = lock(&self.battery);
            b.percentage = p;
            b.warning = if p <= 5.0 {
                4
            } else if p <= 15.0 {
                3
            } else {
                1
            };
        }
        for path in [BATTERY, DISPLAY] {
            props_changed(&self.conn, path, "org.freedesktop.UPower.Device", &["Percentage", "WarningLevel"]);
        }
    }

    pub fn set_lid_closed(&self, closed: bool) {
        lock(&self.root).lid_closed = closed;
        props_changed(&self.conn, ROOT, "org.freedesktop.UPower", &["LidIsClosed"]);
    }

    pub fn remove_battery(&self) {
        lock(&self.battery).present = false;
        for path in [BATTERY, DISPLAY] {
            props_changed(&self.conn, path, "org.freedesktop.UPower.Device", &["IsPresent"]);
        }
    }
}
