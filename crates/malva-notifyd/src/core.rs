//! The part of `malva-notifyd` that decides things, with no D-Bus in it: which id a notification gets, what the panel is
//! sent, when a notification expires, what happens while the panel is not running, and how a flood is held back.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use malva_core::conf::Conf;
use malva_core::notify::{self, Notification, Urgency};

use crate::text;

/// What a `Notify` call carried, with the hints we use already picked out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Incoming {
    pub app_name: String,
    pub replaces_id: u32,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    /// `[key, label, key, label, ...]` as D-Bus sends them.
    pub actions: Vec<String>,
    /// The `urgency` hint: 0 low, 1 normal, 2 critical.
    pub urgency: Option<u8>,
    /// Milliseconds; -1 means "the server decides", 0 "never".
    pub expire_timeout: i32,
    pub desktop_entry: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub default_timeout: Duration,
    pub max_backlog: usize,
    /// At most this many notifications from one app per `rate_window` (critical ones are exempt).
    pub rate_burst: usize,
    pub rate_window: Duration,
    /// An identical notification from the same app within this time is the same notification.
    pub dedupe_window: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            default_timeout: Duration::from_millis(5000),
            max_backlog: 50,
            rate_burst: 30,
            rate_window: Duration::from_secs(10),
            dedupe_window: Duration::from_secs(1),
        }
    }
}

impl Config {
    pub fn from_conf(c: &Conf) -> Config {
        let d = Config::default();
        Config {
            default_timeout: Duration::from_millis(c.u64("default-timeout-ms", d.default_timeout.as_millis() as u64).min(86_400_000)),
            max_backlog: c.u64("max-backlog", d.max_backlog as u64).clamp(1, 10_000) as usize,
            rate_burst: c.u64("rate-burst", d.rate_burst as u64).max(1) as usize,
            rate_window: Duration::from_secs(c.u64("rate-window-seconds", d.rate_window.as_secs()).max(1)),
            dedupe_window: Duration::from_millis(c.u64("dedupe-window-ms", d.dedupe_window.as_millis() as u64)),
        }
    }
}

/// What became of a notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// The panel has it.
    Delivered,
    /// The panel is not listening; it is kept and sent when the panel appears.
    Queued,
    /// The same notification was sent a moment ago; this one is the same one.
    Deduped,
    /// The app sent too many; this one was dropped.
    RateLimited,
    /// Neither a title nor a body was left after cleaning.
    Empty,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub received: u64,
    pub delivered: u64,
    pub queued: u64,
    pub backlog_overflow: u64,
    pub deduped: u64,
    pub rate_limited: u64,
    pub empty: u64,
}

struct Live {
    expires: Option<Instant>,
}

struct Recent {
    fingerprint: String,
    id: u32,
    at: Instant,
}

pub struct Core {
    panel: PathBuf,
    cfg: Config,
    last_id: u32,
    live: HashMap<u32, Live>,
    recent: Vec<Recent>,
    rate: HashMap<String, VecDeque<Instant>>,
    backlog: VecDeque<Notification>,
    pub stats: Stats,
}

/// What the panel is sent for `inc` with id `id`: the same notification, in the panel's own words.
pub fn build(id: u32, inc: &Incoming) -> Notification {
    let app = inc.app_name.trim();
    let app = if !app.is_empty() { app } else { inc.desktop_entry.as_deref().filter(|d| !d.trim().is_empty()).unwrap_or("Application") };
    let mut n = Notification::new(app, inc.summary.trim(), text::strip_markup(&inc.body).trim());
    n.icon = text::icon_for(&inc.app_icon);
    if n.icon.is_empty() {
        n.icon = inc.desktop_entry.as_deref().map(text::icon_for).unwrap_or_default();
    }
    n.urgency = match inc.urgency {
        Some(0) => Urgency::Low,
        Some(2..) => Urgency::Critical,
        _ => Urgency::Normal,
    };
    // the panel replaces a notification that has the same id: the D-Bus id is what makes `replaces_id` work
    n.id = Some(format!("dbus-{id}"));
    // D-Bus sends [key, label, key, label ...]; the panel wants the labels. The `default` action is the click on the
    // notification itself, not a button.
    n.actions = inc
        .actions
        .chunks(2)
        .filter(|c| c.len() == 2 && c[0] != "default" && !c[1].trim().is_empty())
        .map(|c| c[1].trim().replace('|', "/"))
        .collect();
    n
}

impl Core {
    pub fn new(panel: PathBuf, cfg: Config) -> Core {
        Core {
            panel,
            cfg,
            last_id: 0,
            live: HashMap::new(),
            recent: Vec::new(),
            rate: HashMap::new(),
            backlog: VecDeque::new(),
            stats: Stats::default(),
        }
    }

    pub fn set_config(&mut self, cfg: Config) {
        self.cfg = cfg;
    }

    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    pub fn backlog_len(&self) -> usize {
        self.backlog.len()
    }

    fn alloc(&mut self) -> u32 {
        loop {
            self.last_id = self.last_id.wrapping_add(1);
            if self.last_id != 0 && !self.live.contains_key(&self.last_id) {
                return self.last_id;
            }
        }
    }

    /// Handles one `Notify` call: gives it an id and sends it on. The id is always valid to return to the caller.
    pub fn notify(&mut self, inc: Incoming, now: Instant) -> (u32, Fate) {
        self.stats.received += 1;
        let replacing = inc.replaces_id != 0;
        let critical = matches!(inc.urgency, Some(2..));
        let app_key = inc.app_name.trim().to_lowercase();
        if !replacing {
            // the same thing again within a moment: a program stuck in a loop, or a double click
            let fingerprint = format!("{app_key}\u{1}{}\u{1}{}\u{1}{:?}", inc.summary, inc.body, inc.urgency);
            let window = self.cfg.dedupe_window;
            self.recent.retain(|r| now.duration_since(r.at) < window);
            if let Some(r) = self.recent.iter().find(|r| r.fingerprint == fingerprint) {
                self.stats.deduped += 1;
                return (r.id, Fate::Deduped);
            }
            if !critical {
                let q = self.rate.entry(app_key.clone()).or_default();
                while q.front().is_some_and(|t| now.duration_since(*t) >= self.cfg.rate_window) {
                    q.pop_front();
                }
                if q.len() >= self.cfg.rate_burst {
                    self.stats.rate_limited += 1;
                    if q.len() == self.cfg.rate_burst {
                        // say it once per window, not once per dropped notification
                        malva_core::log_warn!("`{}` sends too many notifications; dropping the extra ones", inc.app_name);
                        q.push_back(now);
                    }
                    let id = self.alloc();
                    return (id, Fate::RateLimited);
                }
                q.push_back(now);
            }
        }
        let id = if replacing { inc.replaces_id } else { self.alloc() };
        let n = build(id, &inc);
        if n.title.is_empty() && n.body.is_empty() {
            self.stats.empty += 1;
            return (id, Fate::Empty);
        }
        let expires = if critical {
            None
        } else {
            match inc.expire_timeout {
                0 => None,
                t if t < 0 => Some(now + self.cfg.default_timeout),
                t => Some(now + Duration::from_millis((t as u64).min(86_400_000))),
            }
        };
        self.live.insert(id, Live { expires });
        if !replacing {
            let fingerprint = format!("{app_key}\u{1}{}\u{1}{}\u{1}{:?}", inc.summary, inc.body, inc.urgency);
            self.recent.push(Recent { fingerprint, id, at: now });
        }
        (id, self.deliver(n))
    }

    fn deliver(&mut self, n: Notification) -> Fate {
        // anything waiting goes first, so the panel sees them in the order they were sent
        self.flush();
        if self.backlog.is_empty() && notify::send_to(&self.panel, &n).is_ok() {
            self.stats.delivered += 1;
            return Fate::Delivered;
        }
        self.stats.queued += 1;
        if let Some(old) = n.id.as_ref().and_then(|id| self.backlog.iter_mut().find(|q| q.id.as_ref() == Some(id))) {
            *old = n; // a newer version of a notification that never reached the panel
        } else {
            if self.backlog.len() >= self.cfg.max_backlog {
                self.backlog.pop_front();
                self.stats.backlog_overflow += 1;
            }
            self.backlog.push_back(n);
        }
        Fate::Queued
    }

    /// Sends what is waiting. The number delivered; stops at the first failure (the panel is still away).
    pub fn flush(&mut self) -> usize {
        let mut sent = 0;
        while let Some(n) = self.backlog.front() {
            if notify::send_to(&self.panel, n).is_err() {
                break;
            }
            self.backlog.pop_front();
            self.stats.delivered += 1;
            sent += 1;
        }
        sent
    }

    /// `CloseNotification`: true when the notification was known.
    pub fn close(&mut self, id: u32) -> bool {
        self.live.remove(&id).is_some()
    }

    /// Housekeeping: sends what is waiting and returns the ids whose time ran out (each gets `NotificationClosed`, reason 1).
    pub fn tick(&mut self, now: Instant) -> Vec<u32> {
        self.flush();
        let mut gone: Vec<u32> = self.live.iter().filter(|(_, l)| l.expires.is_some_and(|e| e <= now)).map(|(id, _)| *id).collect();
        gone.sort_unstable();
        for id in &gone {
            self.live.remove(id);
        }
        let window = self.cfg.dedupe_window;
        self.recent.retain(|r| now.duration_since(r.at) < window);
        self.rate.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < self.cfg.rate_window));
        gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    fn inc(app: &str, summary: &str, body: &str) -> Incoming {
        Incoming { app_name: app.into(), summary: summary.into(), body: body.into(), expire_timeout: -1, ..Incoming::default() }
    }

    struct Panel {
        _dir: tempfile::TempDir,
        path: PathBuf,
        sock: Option<UnixDatagram>,
    }

    impl Panel {
        fn absent() -> Panel {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("notify.sock");
            Panel { _dir: dir, path, sock: None }
        }
        fn start(&mut self) {
            let s = UnixDatagram::bind(&self.path).unwrap();
            s.set_nonblocking(true).unwrap();
            self.sock = Some(s);
        }
        fn stop(&mut self) {
            self.sock = None;
            let _ = std::fs::remove_file(&self.path);
        }
        fn got(&self) -> Vec<Notification> {
            let mut out = Vec::new();
            let mut buf = vec![0u8; 70_000];
            while let Ok(n) = self.sock.as_ref().unwrap().recv(&mut buf) {
                out.push(Notification::from_wire(std::str::from_utf8(&buf[..n]).unwrap()).unwrap());
            }
            out
        }
    }

    fn core(p: &Panel) -> Core {
        Core::new(p.path.clone(), Config::default())
    }

    #[test]
    fn a_notification_reaches_the_panel_in_its_own_words() {
        let mut p = Panel::absent();
        p.start();
        let mut c = core(&p);
        let mut i = inc("Mail", "New message", "<b>Ana</b> wrote &amp; waited");
        i.app_icon = "mail-unread".into();
        i.urgency = Some(2);
        i.actions = vec!["default".into(), "Open".into(), "reply".into(), "Reply".into(), "x".into(), "A|B".into()];
        let (id, fate) = c.notify(i, Instant::now());
        assert_eq!((id, fate), (1, Fate::Delivered));
        let got = p.got();
        assert_eq!(got.len(), 1);
        let n = &got[0];
        assert_eq!(
            (n.app.as_str(), n.title.as_str(), n.body.as_str(), n.icon.as_str(), n.urgency, n.id.as_deref()),
            ("Mail", "New message", "Ana wrote & waited", "mail", Urgency::Critical, Some("dbus-1"))
        );
        assert_eq!(n.actions, ["Reply", "A/B"]);
    }

    #[test]
    fn ids_count_up_and_replaces_id_reuses_the_id() {
        let mut p = Panel::absent();
        p.start();
        let mut c = core(&p);
        let t = Instant::now();
        assert_eq!(c.notify(inc("A", "one", ""), t).0, 1);
        assert_eq!(c.notify(inc("A", "two", ""), t).0, 2);
        let mut r = inc("A", "two, again", "");
        r.replaces_id = 2;
        assert_eq!(c.notify(r, t).0, 2);
        let got = p.got();
        assert_eq!(got.len(), 3);
        assert_eq!(got[2].id.as_deref(), Some("dbus-2"));
        assert_eq!(got[2].title, "two, again");
        // a replacement of an id that is no longer alive still works
        let mut r = inc("A", "late", "");
        r.replaces_id = 99;
        assert_eq!(c.notify(r, t).0, 99);
        assert_eq!(c.live_count(), 3);
    }

    #[test]
    fn ids_skip_zero_and_live_ones_when_they_wrap() {
        let p = Panel::absent();
        let mut c = core(&p);
        c.last_id = u32::MAX - 1;
        c.live.insert(u32::MAX, Live { expires: None });
        assert_eq!(c.alloc(), 1, "wraps past the live u32::MAX and past 0");
    }

    #[test]
    fn what_the_panel_misses_is_kept_and_sent_in_order_when_it_appears() {
        let mut p = Panel::absent();
        let mut c = core(&p);
        let t = Instant::now();
        assert_eq!(c.notify(inc("A", "first", ""), t).1, Fate::Queued);
        assert_eq!(c.notify(inc("A", "second", ""), t).1, Fate::Queued);
        // a newer version of a queued notification replaces it in place
        let mut r = inc("A", "first (updated)", "");
        r.replaces_id = 1;
        assert_eq!(c.notify(r, t).1, Fate::Queued);
        assert_eq!(c.backlog_len(), 2);
        p.start();
        assert_eq!(c.tick(t), Vec::<u32>::new());
        let got = p.got();
        assert_eq!(got.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["first (updated)", "second"]);
        assert_eq!(c.backlog_len(), 0);
        // new ones go straight through again
        assert_eq!(c.notify(inc("A", "third", ""), t).1, Fate::Delivered);
    }

    #[test]
    fn a_new_notification_does_not_overtake_the_queue() {
        let mut p = Panel::absent();
        let mut c = core(&p);
        let t = Instant::now();
        c.notify(inc("A", "old", ""), t);
        p.start();
        c.notify(inc("A", "new", ""), t);
        let got = p.got();
        assert_eq!(got.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["old", "new"]);
    }

    #[test]
    fn the_queue_is_bounded_and_drops_the_oldest() {
        let p = Panel::absent();
        let mut c = Core::new(p.path.clone(), Config { max_backlog: 3, dedupe_window: Duration::ZERO, ..Config::default() });
        let t = Instant::now();
        for i in 0..5 {
            c.notify(inc("A", &format!("n{i}"), ""), t);
        }
        assert_eq!(c.backlog_len(), 3);
        assert_eq!(c.stats.backlog_overflow, 2);
        assert_eq!(c.backlog.front().unwrap().title, "n2");
    }

    #[test]
    fn a_panel_that_left_is_a_queue_again() {
        let mut p = Panel::absent();
        p.start();
        let mut c = core(&p);
        let t = Instant::now();
        assert_eq!(c.notify(inc("A", "a", ""), t).1, Fate::Delivered);
        p.stop();
        assert_eq!(c.notify(inc("A", "b", ""), t).1, Fate::Queued);
    }

    #[test]
    fn an_identical_notification_a_moment_later_is_the_same_one() {
        let mut p = Panel::absent();
        p.start();
        let mut c = core(&p);
        let t = Instant::now();
        let (id, _) = c.notify(inc("A", "same", "text"), t);
        assert_eq!(c.notify(inc("A", "same", "text"), t + Duration::from_millis(300)), (id, Fate::Deduped));
        assert_eq!(p.got().len(), 1);
        // later it is a new notification; a different app is a different one
        assert_eq!(c.notify(inc("A", "same", "text"), t + Duration::from_secs(2)).1, Fate::Delivered);
        assert_eq!(c.notify(inc("B", "same", "text"), t + Duration::from_secs(2)).1, Fate::Delivered);
    }

    #[test]
    fn a_flood_is_held_back_but_critical_ones_get_through() {
        let mut p = Panel::absent();
        p.start();
        let mut c = Core::new(p.path.clone(), Config { rate_burst: 5, ..Config::default() });
        let t = Instant::now();
        let mut fates = Vec::new();
        for i in 0..8 {
            fates.push(c.notify(inc("Spammer", &format!("spam {i}"), ""), t).1);
        }
        assert_eq!(fates.iter().filter(|f| **f == Fate::Delivered).count(), 5);
        assert_eq!(fates.iter().filter(|f| **f == Fate::RateLimited).count(), 3);
        let mut crit = inc("Spammer", "disk full", "");
        crit.urgency = Some(2);
        assert_eq!(c.notify(crit, t).1, Fate::Delivered);
        // another app is not affected, and the window passes
        assert_eq!(c.notify(inc("Other", "hi", ""), t).1, Fate::Delivered);
        assert_eq!(c.notify(inc("Spammer", "later", ""), t + Duration::from_secs(11)).1, Fate::Delivered);
        assert_eq!(c.stats.rate_limited, 3);
    }

    #[test]
    fn timeouts_and_what_never_expires() {
        let mut p = Panel::absent();
        p.start();
        let mut c = core(&p);
        let t = Instant::now();
        let mut a = inc("A", "default timeout", "");
        a.expire_timeout = -1;
        let mut b = inc("A", "two seconds", "");
        b.expire_timeout = 2000;
        let mut n = inc("A", "never", "");
        n.expire_timeout = 0;
        let mut k = inc("A", "critical", "");
        k.urgency = Some(2);
        k.expire_timeout = 1000;
        let ids: Vec<u32> = [a, b, n, k].into_iter().map(|i| c.notify(i, t).0).collect();
        assert_eq!(c.tick(t + Duration::from_millis(1500)), Vec::<u32>::new());
        assert_eq!(c.tick(t + Duration::from_millis(2500)), vec![ids[1]]);
        assert_eq!(c.tick(t + Duration::from_secs(6)), vec![ids[0]]);
        assert_eq!(c.tick(t + Duration::from_secs(3600)), Vec::<u32>::new());
        assert_eq!(c.live_count(), 2, "the one that never expires and the critical one stay");
        assert!(c.close(ids[2]));
        assert!(!c.close(ids[2]));
    }

    #[test]
    fn nothing_to_show_is_not_sent() {
        let mut p = Panel::absent();
        p.start();
        let mut c = core(&p);
        let (id, fate) = c.notify(inc("A", "  ", "<b></b>"), Instant::now());
        assert_eq!(fate, Fate::Empty);
        assert!(id > 0);
        assert!(p.got().is_empty());
    }

    #[test]
    fn app_name_falls_back_to_the_desktop_entry() {
        let mut i = inc("", "t", "");
        i.desktop_entry = Some("org.example.Player".into());
        assert_eq!(build(1, &i).app, "org.example.Player");
        assert_eq!(build(1, &inc("", "t", "")).app, "Application");
        let mut j = inc("X", "t", "");
        j.desktop_entry = Some("mail".into());
        assert_eq!(build(1, &j).icon, "mail", "the desktop entry's icon is used when the app gave none");
    }

    #[test]
    fn config_comes_from_the_conf_file() {
        let c = Config::from_conf(&Conf::parse("default-timeout-ms = 8000\nmax-backlog = 7\nrate-burst = 3\nrate-window-seconds = 60\n"));
        assert_eq!(c.default_timeout, Duration::from_secs(8));
        assert_eq!((c.max_backlog, c.rate_burst, c.rate_window), (7, 3, Duration::from_secs(60)));
        assert_eq!(Config::from_conf(&Conf::default()), Config::default());
    }
}
