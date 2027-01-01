//! Fake system services for the tests, speaking the real D-Bus interfaces on a private bus.
//!
//! Each fake is the part of the real service's interface that a Malva daemon uses, with the real names, paths, types and
//! signals, and with state a test can change (`set_*`, which also emits `PropertiesChanged` the way the real service does)
//! and calls it can read back (`calls()`). They are written from the services' published D-Bus documentation, **not**
//! captured from the real services: they prove the daemons make the calls the documentation describes and survive the answers
//! the documentation allows, not that a real NetworkManager or BlueZ behaves that way.

pub mod bluez;
pub mod compositor;
pub mod logind;
pub mod nm;
pub mod ppd;
pub mod sysfs;
pub mod udisks;
pub mod upower;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use zbus::blocking::Connection;
use zbus::zvariant::Value;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A connection to the bus at `address` with the well-known `name`, used by every fake.
pub(crate) fn builder(address: &str) -> zbus::blocking::connection::Builder<'static> {
    let a: zbus::Address = address.parse().expect("bad bus address");
    zbus::blocking::connection::Builder::address(a).expect("bad bus address")
}

/// Emits `org.freedesktop.DBus.Properties.PropertiesChanged` naming `names` as invalidated: a client re-reads them.
pub fn props_changed(conn: &Connection, path: &str, iface: &str, names: &[&str]) {
    let changed: HashMap<&str, Value<'_>> = HashMap::new();
    let _ = conn.emit_signal(
        None::<&str>,
        path,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &(iface, changed, names.to_vec()),
    );
}

/// Calls the fake received, in order, as `Method(arg, arg)` text.
#[derive(Clone, Default)]
pub struct CallLog(Arc<Mutex<Vec<String>>>);

impl CallLog {
    pub fn push(&self, s: impl Into<String>) {
        lock(&self.0).push(s.into());
    }
    pub fn all(&self) -> Vec<String> {
        lock(&self.0).clone()
    }
    pub fn contains(&self, needle: &str) -> bool {
        lock(&self.0).iter().any(|c| c.contains(needle))
    }
    pub fn count(&self, needle: &str) -> usize {
        lock(&self.0).iter().filter(|c| c.contains(needle)).count()
    }
    pub fn clear(&self) {
        lock(&self.0).clear();
    }
}
