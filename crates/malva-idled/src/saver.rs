//! `org.freedesktop.ScreenSaver` on the session bus: the interface that Electron apps, mpv, VLC and others use to ask for the
//! screen to stay awake (`Inhibit`) and to lock it (`Lock`). An inhibit belongs to the program that asked; when that program
//! leaves the bus it is dropped, so a crashed player does not keep the screen awake for ever.

use std::sync::{Arc, Mutex, MutexGuard};

/// One program may hold this many inhibits, and all programs together this many (a runaway client cannot grow the list).
pub const MAX_PER_SENDER: usize = 64;
pub const MAX_TOTAL: usize = 256;
/// Longest application name or reason kept, in characters.
pub const MAX_TEXT: usize = 120;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inhibit {
    pub cookie: u32,
    /// The unique bus name of the program that asked.
    pub sender: String,
    pub app: String,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct Registry {
    list: Vec<Inhibit>,
    next: u32,
}

/// Text from another program is cut short and stripped of control characters before it is kept or shown.
pub fn tidy(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(MAX_TEXT).collect()
}

impl Registry {
    pub fn add(&mut self, sender: &str, app: &str, reason: &str) -> Result<u32, String> {
        if self.list.len() >= MAX_TOTAL {
            return Err("too many requests to keep the screen awake".into());
        }
        if self.list.iter().filter(|i| i.sender == sender).count() >= MAX_PER_SENDER {
            return Err("this program already asked to keep the screen awake too many times".into());
        }
        // a cookie is never 0 and never one that is in use
        let cookie = loop {
            self.next = self.next.wrapping_add(1).max(1);
            if !self.list.iter().any(|i| i.cookie == self.next) {
                break self.next;
            }
        };
        self.list.push(Inhibit { cookie, sender: sender.to_string(), app: tidy(app), reason: tidy(reason) });
        Ok(cookie)
    }

    /// Only the program that asked can take its request back.
    pub fn remove(&mut self, sender: &str, cookie: u32) -> Result<(), String> {
        match self.list.iter().position(|i| i.cookie == cookie) {
            None => Err(format!("no request with cookie {cookie}")),
            Some(p) if self.list[p].sender != sender => Err(format!("cookie {cookie} belongs to another program")),
            Some(p) => {
                self.list.remove(p);
                Ok(())
            }
        }
    }

    /// The programs (bus names) that have requests, each once. Ask the bus about these with the list unlocked, then call
    /// [`Registry::drop_senders`]: asking while holding the list can deadlock, because the bus connection that has to deliver the
    /// answer may be busy in a request that is waiting for the list.
    pub fn senders(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for i in &self.list {
            if !out.contains(&i.sender) {
                out.push(i.sender.clone());
            }
        }
        out
    }

    /// Drops what belongs to these programs; returns how many requests were dropped.
    pub fn drop_senders(&mut self, gone: &[String]) -> usize {
        let before = self.list.len();
        self.list.retain(|i| !gone.contains(&i.sender));
        before - self.list.len()
    }

    pub fn list(&self) -> &[Inhibit] {
        &self.list
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

/// What the interface needs from the daemon.
pub trait Hooks: Send + Sync + 'static {
    /// Start the lock screen (not waiting for it). `Err` says why not.
    fn lock(&self) -> Result<(), String>;
    /// The screen is locked right now.
    fn locked(&self) -> bool;
    /// Something changed that the daemon should look at.
    fn poke(&self);
}

pub struct ScreenSaver {
    pub registry: Arc<Mutex<Registry>>,
    pub hooks: Arc<dyn Hooks>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn sender_of(hdr: &zbus::message::Header<'_>) -> zbus::fdo::Result<String> {
    hdr.sender().map(|s| s.to_string()).ok_or_else(|| zbus::fdo::Error::Failed("no sender".into()))
}

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaver {
    fn inhibit(&self, #[zbus(header)] hdr: zbus::message::Header<'_>, application_name: String, reason_for_inhibit: String) -> zbus::fdo::Result<u32> {
        let sender = sender_of(&hdr)?;
        let cookie = lock(&self.registry).add(&sender, &application_name, &reason_for_inhibit).map_err(zbus::fdo::Error::LimitsExceeded)?;
        self.hooks.poke();
        Ok(cookie)
    }

    fn un_inhibit(&self, #[zbus(header)] hdr: zbus::message::Header<'_>, cookie: u32) -> zbus::fdo::Result<()> {
        let sender = sender_of(&hdr)?;
        lock(&self.registry).remove(&sender, cookie).map_err(zbus::fdo::Error::InvalidArgs)?;
        self.hooks.poke();
        Ok(())
    }

    /// Whether the screen saver (the lock screen) is showing.
    fn get_active(&self) -> bool {
        self.hooks.locked()
    }

    /// `true` locks the screen; `false` cannot unlock it (only the password does). Returns whether the request was done.
    fn set_active(&self, active: bool) -> bool {
        active && self.hooks.lock().is_ok()
    }

    fn lock(&self) -> zbus::fdo::Result<()> {
        self.hooks.lock().map_err(zbus::fdo::Error::Failed)
    }

    /// Programs call this after they handled input of their own; the compositor already sees real input, so there is nothing
    /// to add.
    fn simulate_user_activity(&self) {}
}

pub const NAME: &str = "org.freedesktop.ScreenSaver";
/// Both paths are in use by clients.
pub const PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_can_ask_and_take_its_request_back_and_only_its_own() {
        let mut r = Registry::default();
        let a = r.add(":1.5", "mpv", "Playing a video").unwrap();
        let b = r.add(":1.6", "firefox", "Video").unwrap();
        assert_ne!(a, b);
        assert!(a != 0 && b != 0);
        assert_eq!(r.list().len(), 2);
        assert!(r.remove(":1.6", a).unwrap_err().contains("another program"), "not by someone else");
        assert_eq!(r.list().len(), 2);
        assert!(r.remove(":1.5", 4242).unwrap_err().contains("no request"));
        r.remove(":1.5", a).unwrap();
        assert!(r.remove(":1.5", a).is_err(), "a cookie works once");
        assert_eq!(r.list().len(), 1);
    }

    #[test]
    fn requests_of_programs_that_left_the_bus_are_dropped() {
        let mut r = Registry::default();
        r.add(":1.5", "mpv", "x").unwrap();
        r.add(":1.5", "mpv", "y").unwrap();
        r.add(":1.6", "vlc", "z").unwrap();
        assert_eq!(r.senders(), [":1.5", ":1.6"], "each program once, in the order it first asked");
        assert_eq!(r.drop_senders(&[":1.5".to_string()]), 2);
        assert_eq!(r.list().len(), 1);
        assert_eq!(r.list()[0].app, "vlc");
        assert_eq!(r.drop_senders(&[]), 0);
        assert_eq!(r.drop_senders(&[":1.9".to_string()]), 0, "a program that never asked changes nothing");
        assert_eq!(r.drop_senders(&[":1.6".to_string()]), 1);
        assert!(r.is_empty());
        assert!(r.senders().is_empty());
    }

    #[test]
    fn one_program_cannot_fill_the_list() {
        let mut r = Registry::default();
        for _ in 0..MAX_PER_SENDER {
            r.add(":1.1", "a", "b").unwrap();
        }
        assert!(r.add(":1.1", "a", "b").is_err());
        assert!(r.add(":1.2", "a", "b").is_ok(), "others are not affected");
        let mut r = Registry::default();
        for i in 0..MAX_TOTAL {
            r.add(&format!(":1.{i}"), "a", "b").unwrap();
        }
        assert!(r.add(":2.0", "a", "b").is_err());
    }

    #[test]
    fn cookies_are_never_zero_and_never_reused_while_held() {
        let mut r = Registry { next: u32::MAX - 1, ..Registry::default() };
        let a = r.add(":1.1", "a", "b").unwrap();
        let b = r.add(":1.1", "a", "b").unwrap();
        let c = r.add(":1.1", "a", "b").unwrap();
        assert!(a != 0 && b != 0 && c != 0, "{a} {b} {c}");
        assert!(a != b && b != c && a != c);
        // after wrapping, a cookie still in use is skipped
        r.next = a.wrapping_sub(1);
        let d = r.add(":1.1", "a", "b").unwrap();
        assert!(![a, b, c].contains(&d));
    }

    #[test]
    fn text_from_programs_is_cut_and_cleaned() {
        assert_eq!(tidy("play\ning\u{1b}[31m"), "playing[31m");
        assert_eq!(tidy(&"x".repeat(500)).chars().count(), MAX_TEXT);
        assert_eq!(tidy("Vidéo ▶"), "Vidéo ▶");
        let mut r = Registry::default();
        r.add(":1.1", &"y".repeat(1000), "a\u{7}b").unwrap();
        assert_eq!(r.list()[0].app.chars().count(), MAX_TEXT);
        assert_eq!(r.list()[0].reason, "ab");
    }
}
