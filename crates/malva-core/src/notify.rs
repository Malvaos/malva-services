//! The `malva-notify/1` wire format: one datagram sent to the panel's socket is one notification.
//!
//! This is the same format `malva-panel`, `malva-clock` and `malva-calendar` use (their `notify.rs`): the line `malva-notify/1`,
//! then `key: value` lines. Newlines inside a value are written `\n` and a backslash `\\`. Keys: `app`, `title`, `body`, `icon`
//! (a Malva glyph name), `urgency` (low, normal, critical), `id` (a second notification with the same id replaces the first)
//! and `actions` (labels separated by `|`).
//!
//! Unlike the apps' copy, [`send_to`] has no `notify-send` fallback: `malva-notifyd` owns the D-Bus name that `notify-send`
//! talks to, so falling back to it would send the notification round in a circle.

use std::io;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::time::Duration;

pub const HEADER: &str = "malva-notify/1";
/// Larger notifications are cut: one datagram must fit the socket buffer.
pub const MAX_WIRE: usize = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Urgency {
    Low,
    Normal,
    Critical,
}

impl Urgency {
    pub fn name(self) -> &'static str {
        match self {
            Urgency::Low => "low",
            Urgency::Normal => "normal",
            Urgency::Critical => "critical",
        }
    }
    pub fn parse(s: &str) -> Urgency {
        match s.trim() {
            "low" => Urgency::Low,
            "critical" => Urgency::Critical,
            _ => Urgency::Normal,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub app: String,
    pub title: String,
    pub body: String,
    pub icon: String,
    pub urgency: Urgency,
    pub id: Option<String>,
    pub actions: Vec<String>,
}

impl Notification {
    pub fn new(app: &str, title: &str, body: &str) -> Notification {
        Notification {
            app: app.into(),
            title: title.into(),
            body: body.into(),
            icon: String::new(),
            urgency: Urgency::Normal,
            id: None,
            actions: Vec::new(),
        }
    }

    pub fn to_wire(&self) -> String {
        let mut s = String::from(HEADER);
        let mut line = |k: &str, v: &str| {
            if !v.is_empty() {
                s.push('\n');
                s.push_str(k);
                s.push_str(": ");
                s.push_str(&escape(v));
            }
        };
        line("app", &self.app);
        line("title", &self.title);
        line("body", &self.body);
        line("icon", &self.icon);
        line("urgency", self.urgency.name());
        if let Some(id) = &self.id {
            line("id", id);
        }
        line("actions", &self.actions.join("|"));
        if s.len() > MAX_WIRE {
            let mut cut = MAX_WIRE;
            while !s.is_char_boundary(cut) {
                cut -= 1;
            }
            s.truncate(cut);
        }
        s
    }

    /// Reads a datagram. `None` when it is not a `malva-notify/1` message or has neither a title nor a body.
    pub fn from_wire(text: &str) -> Option<Notification> {
        let mut lines = text.lines();
        if lines.next()?.trim() != HEADER {
            return None;
        }
        let mut n = Notification::new("", "", "");
        for l in lines {
            let Some((k, v)) = l.split_once(':') else {
                continue;
            };
            let v = unescape(v.strip_prefix(' ').unwrap_or(v));
            match k.trim() {
                "app" => n.app = v,
                "title" => n.title = v,
                "body" => n.body = v,
                "icon" => n.icon = v,
                "urgency" => n.urgency = Urgency::parse(&v),
                "id" => n.id = Some(v).filter(|x| !x.is_empty()),
                "actions" => n.actions = v.split('|').filter(|a| !a.is_empty()).map(str::to_string).collect(),
                _ => {}
            }
        }
        (!n.title.is_empty() || !n.body.is_empty()).then_some(n)
    }
}

pub fn escape(v: &str) -> String {
    v.replace('\\', "\\\\").replace('\r', "").replace('\n', "\\n")
}

pub fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(o) => {
                    out.push('\\');
                    out.push(o);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Sends `n` to the socket at `path`. An error means nobody is listening (no file, or a stale one).
pub fn send_to(path: &Path, n: &Notification) -> io::Result<()> {
    let sock = UnixDatagram::unbound()?;
    sock.set_write_timeout(Some(Duration::from_millis(300)))?;
    sock.send_to(n.to_wire().as_bytes(), path).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_every_field() {
        let mut n = Notification::new("Calendar", "Design review", "Today at 10:00\nRoom 4 \\ north");
        n.icon = "calendar".into();
        n.urgency = Urgency::Critical;
        n.id = Some("cal-1".into());
        n.actions = vec!["Snooze".into(), "Open".into()];
        let wire = n.to_wire();
        assert!(wire.starts_with("malva-notify/1\n"));
        assert!(!wire.contains("10:00\nRoom"));
        assert_eq!(Notification::from_wire(&wire), Some(n));
    }

    /// The exact bytes the panel's own test suite expects: if this changes, the panel stops understanding us.
    #[test]
    fn matches_the_panels_wire_byte_for_byte() {
        let mut n = Notification::new("Clock", "Timer finished", "10:00\nlater");
        n.icon = "alarm".into();
        n.urgency = Urgency::Critical;
        n.id = Some("t1".into());
        n.actions = vec!["Stop".into(), "Snooze".into()];
        assert_eq!(
            n.to_wire(),
            "malva-notify/1\napp: Clock\ntitle: Timer finished\nbody: 10:00\\nlater\nicon: alarm\nurgency: critical\nid: t1\nactions: Stop|Snooze"
        );
        // and the other way round: a datagram laid out as the panel documents it
        let got = Notification::from_wire("malva-notify/1\napp: Files\ntitle: Done\nurgency: low\nid: copy-1").unwrap();
        assert_eq!((got.app.as_str(), got.urgency, got.id.as_deref()), ("Files", Urgency::Low, Some("copy-1")));
    }

    #[test]
    fn minimal_and_bad_messages() {
        let n = Notification::from_wire("malva-notify/1\ntitle: Hi").unwrap();
        assert_eq!((n.title.as_str(), n.body.as_str(), n.urgency), ("Hi", "", Urgency::Normal));
        assert!(Notification::from_wire("malva-notify/1\napp: x").is_none());
        assert!(Notification::from_wire("hello\ntitle: Hi").is_none());
        assert!(Notification::from_wire("").is_none());
        let n = Notification::from_wire("malva-notify/1\nfoo: bar\nnonsense\nbody: text").unwrap();
        assert_eq!(n.body, "text");
    }

    #[test]
    fn long_messages_are_cut_on_a_character() {
        let n = Notification::new("a", "t", &"é".repeat(40_000));
        let w = n.to_wire();
        assert!(w.len() <= MAX_WIRE);
        assert!(Notification::from_wire(&w).is_some());
    }

    #[test]
    fn escapes_are_reversible() {
        for s in ["", "a\\nb", "line1\nline2", "back\\slash", "\\", "end\\"] {
            assert_eq!(unescape(&escape(s)), s.replace('\r', ""));
        }
    }

    #[test]
    fn a_datagram_reaches_a_listener_and_a_missing_one_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("n.sock");
        let n = Notification::new("Clock", "Timer finished", "");
        assert!(send_to(&path, &n).is_err());
        let server = UnixDatagram::bind(&path).unwrap();
        server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        send_to(&path, &n).unwrap();
        let mut buf = [0u8; 4096];
        let len = server.recv(&mut buf).unwrap();
        assert_eq!(Notification::from_wire(std::str::from_utf8(&buf[..len]).unwrap()), Some(n));
    }
}
