//! The D-Bus face: `org.freedesktop.Notifications` at `/org/freedesktop/Notifications`, version 1.2 of the spec.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use zbus::zvariant::OwnedValue;

use crate::core::{Core, Incoming};

pub const NAME: &str = "org.freedesktop.Notifications";
pub const PATH: &str = "/org/freedesktop/Notifications";

/// `NotificationClosed` reasons from the spec.
pub const REASON_EXPIRED: u32 = 1;
pub const REASON_CLOSED_BY_CALL: u32 = 3;

pub struct Notifications {
    pub core: Arc<Mutex<Core>>,
    /// (id, reason) for `NotificationClosed`; a separate thread emits them, never a method handler.
    pub signals: Sender<(u32, u32)>,
}

pub fn lock(core: &Mutex<Core>) -> MutexGuard<'_, Core> {
    core.lock().unwrap_or_else(|e| e.into_inner())
}

fn hint_byte(h: &HashMap<String, OwnedValue>, key: &str) -> Option<u8> {
    let v = h.get(key)?;
    // clients send the urgency as a byte, but some use a wider integer
    if let Ok(b) = u8::try_from(v) {
        return Some(b);
    }
    if let Ok(i) = i32::try_from(v) {
        return Some(i.clamp(0, 255) as u8);
    }
    if let Ok(i) = u32::try_from(v) {
        return Some(i.min(255) as u8);
    }
    None
}

fn hint_text(h: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let v = h.get(key)?.try_clone().ok()?;
    String::try_from(v).ok()
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    fn get_capabilities(&self) -> Vec<String> {
        // body: the panel shows a body (markup is stripped, so "body-markup" is not claimed);
        // persistence: the notification centre keeps them until they are dismissed.
        // Not claimed: "actions" (the panel does not show action buttons) and "sound".
        vec!["body".into(), "persistence".into()]
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let inc = Incoming {
            app_name,
            replaces_id,
            app_icon,
            summary,
            body,
            actions,
            urgency: hint_byte(&hints, "urgency"),
            expire_timeout,
            desktop_entry: hint_text(&hints, "desktop-entry"),
        };
        let (id, fate) = lock(&self.core).notify(inc, Instant::now());
        malva_core::log_debug!("Notify -> id {id}: {fate:?}");
        id
    }

    fn close_notification(&self, id: u32) {
        // an unknown id is not an error: clients close notifications that expired a moment ago
        if lock(&self.core).close(id) {
            let _ = self.signals.send((id, REASON_CLOSED_BY_CALL));
        }
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        ("malva-notifyd".into(), "Malva".into(), malva_core::VERSION.into(), "1.2".into())
    }
}

/// Emits `NotificationClosed(id, reason)`.
pub fn emit_closed(conn: &zbus::blocking::Connection, id: u32, reason: u32) -> zbus::Result<()> {
    conn.emit_signal(None::<&str>, PATH, NAME, "NotificationClosed", &(id, reason))
}
