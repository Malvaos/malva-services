//! A fake power-profiles-daemon, under both of the names it has had.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use zbus::blocking::Connection;
use zbus::zvariant::OwnedValue;

use crate::{builder, lock, props_changed};

pub struct Profiles {
    pub active: Arc<Mutex<String>>,
    pub available: Vec<String>,
}

fn list(p: &Profiles) -> Vec<HashMap<String, OwnedValue>> {
    p.available
        .iter()
        .map(|n| {
            let mut m = HashMap::new();
            m.insert("Profile".to_string(), OwnedValue::try_from(zbus::zvariant::Value::new(n.as_str())).unwrap());
            m.insert("Driver".to_string(), OwnedValue::try_from(zbus::zvariant::Value::new("placeholder")).unwrap());
            m
        })
        .collect()
}

pub struct Old(pub Profiles);
pub struct New(pub Profiles);

#[zbus::interface(name = "net.hadess.PowerProfiles")]
impl Old {
    #[zbus(property)]
    fn active_profile(&self) -> String {
        lock(&self.0.active).clone()
    }
    #[zbus(property)]
    fn set_active_profile(&mut self, v: String) -> zbus::Result<()> {
        if !self.0.available.contains(&v) {
            return Err(zbus::Error::Failure(format!("no such profile {v}")));
        }
        *lock(&self.0.active) = v;
        Ok(())
    }
    #[zbus(property)]
    fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        list(&self.0)
    }
    #[zbus(property)]
    fn performance_degraded(&self) -> String {
        String::new()
    }
}

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl New {
    #[zbus(property)]
    fn active_profile(&self) -> String {
        lock(&self.0.active).clone()
    }
    #[zbus(property)]
    fn set_active_profile(&mut self, v: String) -> zbus::Result<()> {
        if !self.0.available.contains(&v) {
            return Err(zbus::Error::Failure(format!("no such profile {v}")));
        }
        *lock(&self.0.active) = v;
        Ok(())
    }
    #[zbus(property)]
    fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        list(&self.0)
    }
}

pub struct FakePpd {
    pub conn: Connection,
    pub active: Arc<Mutex<String>>,
}

impl FakePpd {
    /// `new_name`: serve `org.freedesktop.UPower.PowerProfiles` (power-profiles-daemon 0.20 and later); otherwise the old
    /// `net.hadess.PowerProfiles`.
    pub fn start(address: &str, new_name: bool) -> FakePpd {
        let active = Arc::new(Mutex::new("balanced".to_string()));
        let mk = || Profiles { active: active.clone(), available: vec!["power-saver".into(), "balanced".into(), "performance".into()] };
        let b = builder(address);
        let conn = if new_name {
            b.serve_at("/org/freedesktop/UPower/PowerProfiles", New(mk())).unwrap().name("org.freedesktop.UPower.PowerProfiles").unwrap()
        } else {
            b.serve_at("/net/hadess/PowerProfiles", Old(mk())).unwrap().name("net.hadess.PowerProfiles").unwrap()
        }
        .build()
        .expect("cannot start the fake power-profiles-daemon");
        FakePpd { conn, active }
    }

    pub fn current(&self) -> String {
        lock(&self.active).clone()
    }

    pub fn set_from_outside(&self, name: &str, new_name: bool) {
        *lock(&self.active) = name.to_string();
        if new_name {
            props_changed(&self.conn, "/org/freedesktop/UPower/PowerProfiles", "org.freedesktop.UPower.PowerProfiles", &["ActiveProfile"]);
        } else {
            props_changed(&self.conn, "/net/hadess/PowerProfiles", "net.hadess.PowerProfiles", &["ActiveProfile"]);
        }
    }
}
