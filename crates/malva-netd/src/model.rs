//! What `malva-netd` knows about the network, and the rules that need no bus: how an access point's flags become a security
//! kind, how the list of access points is merged and ordered, what changed between two readings, and what a failed join means.

use malva_bus::event;

/// How a Wi-Fi network is protected, as far as joining it goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Security {
    #[default]
    Open,
    Wep,
    Wpa,
    Wpa2,
    Wpa3,
    /// WPA with 802.1X (a user name and a certificate or password): not supported yet.
    Enterprise,
    /// Opportunistic wireless encryption ("enhanced open"): no password.
    Owe,
}

const PRIVACY: u32 = 0x1;
const KEY_PSK: u32 = 0x100;
const KEY_8021X: u32 = 0x200;
const KEY_SAE: u32 = 0x400;
const KEY_OWE: u32 = 0x800;

impl Security {
    /// From NetworkManager's `Flags`, `WpaFlags` and `RsnFlags` of an access point.
    ///
    /// A network that offers both WPA2 and WPA3 (the usual "transitional" setup) counts as WPA2, because joining it with a
    /// plain pre-shared key works on every card.
    pub fn classify(flags: u32, wpa: u32, rsn: u32) -> Security {
        if rsn & KEY_PSK != 0 {
            Security::Wpa2
        } else if rsn & KEY_SAE != 0 {
            Security::Wpa3
        } else if (rsn | wpa) & KEY_8021X != 0 {
            Security::Enterprise
        } else if wpa & KEY_PSK != 0 {
            Security::Wpa
        } else if rsn & KEY_OWE != 0 {
            Security::Owe
        } else if flags & PRIVACY != 0 {
            Security::Wep
        } else {
            Security::Open
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Security::Open => "open",
            Security::Wep => "wep",
            Security::Wpa => "wpa",
            Security::Wpa2 => "wpa2",
            Security::Wpa3 => "wpa3",
            Security::Enterprise => "enterprise",
            Security::Owe => "owe",
        }
    }

    /// Joining needs a password the person types.
    pub fn needs_password(self) -> bool {
        matches!(self, Security::Wep | Security::Wpa | Security::Wpa2 | Security::Wpa3)
    }

    /// The little padlock.
    pub fn locked(self) -> bool {
        self != Security::Open
    }
}

/// A Wi-Fi network (all access points with one name merged).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Network {
    pub ssid: String,
    pub strength: u8,
    pub security: Security,
    pub freq: u32,
    /// The card is connected to it now.
    pub active: bool,
    /// A saved profile for it exists.
    pub saved: bool,
    /// Object path of the strongest access point.
    pub ap: String,
}

/// One access point as read from NetworkManager.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RawAp {
    pub path: String,
    pub ssid: Vec<u8>,
    pub strength: u8,
    pub flags: u32,
    pub wpa: u32,
    pub rsn: u32,
    pub freq: u32,
}

/// Merges access points by network name: the strongest one stands for the network; hidden networks (empty name) are left out;
/// the connected network comes first, then by strength, then by name.
pub fn merge_networks(aps: &[RawAp], active_ap: Option<&str>, saved_ssids: &[String]) -> Vec<Network> {
    let mut out: Vec<Network> = Vec::new();
    for ap in aps {
        let ssid = String::from_utf8_lossy(&ap.ssid).trim_matches('\0').to_string();
        if ssid.is_empty() {
            continue;
        }
        let is_active = active_ap == Some(ap.path.as_str());
        let n = Network {
            ssid: ssid.clone(),
            strength: ap.strength.min(100),
            security: Security::classify(ap.flags, ap.wpa, ap.rsn),
            freq: ap.freq,
            active: is_active,
            saved: saved_ssids.contains(&ssid),
            ap: ap.path.clone(),
        };
        match out.iter_mut().find(|o| o.ssid == ssid) {
            Some(o) => {
                let active = o.active || n.active;
                if n.strength > o.strength {
                    *o = n;
                }
                o.active = active;
            }
            None => out.push(n),
        }
    }
    out.sort_by(|a, b| b.active.cmp(&a.active).then(b.strength.cmp(&a.strength)).then_with(|| a.ssid.to_lowercase().cmp(&b.ssid.to_lowercase())));
    out
}

/// 0 to 4 bars, as the panel draws them.
pub fn bars(strength: u8) -> u8 {
    match strength {
        0 => 0,
        1..=24 => 1,
        25..=49 => 2,
        50..=74 => 3,
        _ => 4,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Other,
    Ethernet,
    Wifi,
}

impl Kind {
    pub fn from_device_type(t: u32) -> Kind {
        match t {
            1 => Kind::Ethernet,
            2 => Kind::Wifi,
            _ => Kind::Other,
        }
    }
    pub fn from_connection_type(t: &str) -> Kind {
        match t {
            "802-3-ethernet" => Kind::Ethernet,
            "802-11-wireless" => Kind::Wifi,
            _ => Kind::Other,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Kind::Other => "other",
            Kind::Ethernet => "ethernet",
            Kind::Wifi => "wifi",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub path: String,
    pub iface: String,
    pub kind: Kind,
    pub state: u32,
    pub hw: String,
    /// The name of the connection that is active on it.
    pub connection: String,
    pub ip: String,
    pub gateway: String,
    pub dns: Vec<String>,
    /// Megabits per second, for a cable.
    pub speed: u32,
}

impl Device {
    pub fn connected(&self) -> bool {
        self.state == 100
    }
    pub fn connecting(&self) -> bool {
        (40..=90).contains(&self.state)
    }
}

/// A saved connection profile.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub path: String,
    pub name: String,
    pub uuid: String,
    pub kind: Kind,
    pub ssid: Option<String>,
    pub autoconnect: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NetState {
    /// NetworkManager is on the bus.
    pub nm: bool,
    pub state: u32,
    pub connectivity: u32,
    pub networking: bool,
    pub wifi: bool,
    pub wifi_hw: bool,
    pub devices: Vec<Device>,
    pub networks: Vec<Network>,
    pub saved: Vec<Saved>,
    /// The name of the primary connection.
    pub primary: String,
}

impl NetState {
    pub fn wifi_device(&self) -> Option<&Device> {
        self.devices.iter().find(|d| d.kind == Kind::Wifi)
    }
    pub fn ethernet(&self) -> Option<&Device> {
        self.devices.iter().find(|d| d.kind == Kind::Ethernet)
    }
    /// The network the card is connected to.
    pub fn current(&self) -> Option<&Network> {
        let connected = self.wifi_device().is_some_and(Device::connected);
        self.networks.iter().find(|n| n.active).filter(|_| connected)
    }
    pub fn signal(&self) -> u8 {
        self.current().map(|n| n.strength).unwrap_or(0)
    }
    pub fn wired_up(&self) -> bool {
        self.ethernet().is_some_and(Device::connected)
    }
    pub fn find_network(&self, ssid: &str) -> Option<&Network> {
        self.networks.iter().find(|n| n.ssid == ssid)
    }
    pub fn snapshot_events(&self) -> Vec<Vec<String>> {
        self.events_all()
    }
    fn events_all(&self) -> Vec<Vec<String>> {
        vec![
            event("available", &[yn(self.nm)]),
            event("state", &[global_state_name(self.state), connectivity_name(self.connectivity)]),
            event("wifi", &[on_off(self.wifi && self.networking), on_off(self.wifi_hw)]),
            event("ssid", &[self.current().map(|n| n.ssid.as_str()).unwrap_or("-")]),
            event("signal", &[&bars(self.signal()).to_string()]),
            event("ethernet", &[if self.wired_up() { "up" } else { "down" }]),
            event("networks", &[&self.networks.len().to_string()]),
        ]
    }
}

pub fn yn(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

pub fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

/// `NMState`.
pub fn global_state_name(s: u32) -> &'static str {
    match s {
        10 => "asleep",
        20 => "disconnected",
        30 => "disconnecting",
        40 => "connecting",
        50 => "local",
        60 => "site",
        70 => "connected",
        _ => "unknown",
    }
}

/// `NMConnectivityState`.
pub fn connectivity_name(c: u32) -> &'static str {
    match c {
        1 => "none",
        2 => "portal",
        3 => "limited",
        4 => "full",
        _ => "unknown",
    }
}

/// `NMDeviceState`.
pub fn device_state_name(s: u32) -> &'static str {
    match s {
        10 => "unmanaged",
        20 => "unavailable",
        30 => "disconnected",
        40..=90 => "connecting",
        100 => "connected",
        110 => "disconnecting",
        120 => "failed",
        _ => "unknown",
    }
}

/// The events a watcher needs to go from `old` to `new`.
pub fn diff(old: &NetState, new: &NetState) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    if old.nm != new.nm {
        out.push(event("available", &[yn(new.nm)]));
    }
    if (old.state, old.connectivity) != (new.state, new.connectivity) {
        out.push(event("state", &[global_state_name(new.state), connectivity_name(new.connectivity)]));
    }
    if (old.wifi && old.networking, old.wifi_hw) != (new.wifi && new.networking, new.wifi_hw) {
        out.push(event("wifi", &[on_off(new.wifi && new.networking), on_off(new.wifi_hw)]));
    }
    let (so, sn) = (old.current().map(|n| n.ssid.as_str()), new.current().map(|n| n.ssid.as_str()));
    if so != sn {
        out.push(event("ssid", &[sn.unwrap_or("-")]));
    }
    if bars(old.signal()) != bars(new.signal()) || so != sn {
        out.push(event("signal", &[&bars(new.signal()).to_string()]));
    }
    if old.wired_up() != new.wired_up() {
        out.push(event("ethernet", &[if new.wired_up() { "up" } else { "down" }]));
    }
    let names = |s: &NetState| s.networks.iter().map(|n| (n.ssid.clone(), n.security, n.saved)).collect::<Vec<_>>();
    if names(old) != names(new) {
        out.push(event("networks", &[&new.networks.len().to_string()]));
    }
    out
}

/// What a join has come to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not over yet.
    Wait,
    Joined,
    Failed(String),
}

/// Follows the Wi-Fi card's `StateChanged` signals through one join and says when it is over.
#[derive(Clone, Debug)]
pub struct JoinTracker {
    key: Key,
    progressed: bool,
    need_auth: bool,
}

impl JoinTracker {
    pub fn new(key: Key) -> JoinTracker {
        JoinTracker { key, progressed: false, need_auth: false }
    }

    /// The card moved to `new` (NetworkManager's device state) for `reason`.
    ///
    /// * `activated` (100) is success.
    /// * `failed` (120) is failure.
    /// * `disconnected` or `unavailable` is failure **only if this join was seen to start** (a state from 40 to 90 came first):
    ///   the card says `disconnected` a moment after an earlier failed join too, and that late word must not fail the next try.
    /// * Seeing `need-auth` (60) and then failing with no better reason means the key was wrong or missing (reason 7).
    pub fn on_state(&mut self, new: u32, reason: u32) -> Verdict {
        match new {
            100 => Verdict::Joined,
            40..=90 => {
                self.progressed = true;
                self.need_auth |= new == 60;
                Verdict::Wait
            }
            120 | 30 | 20 if new == 120 || self.progressed => {
                let code = if self.need_auth && reason <= 1 { 7 } else { reason };
                Verdict::Failed(failure_reason(code, self.key))
            }
            _ => Verdict::Wait,
        }
    }
}

/// Whether `password` can be a key for a network of this kind; the text is what a person needs to fix it.
pub fn check_password(sec: Security, password: &str) -> Result<(), String> {
    let hex = |n: usize| password.len() == n && password.bytes().all(|b| b.is_ascii_hexdigit());
    match sec {
        Security::Wpa | Security::Wpa2 => {
            if (8..=63).contains(&password.len()) || hex(64) {
                Ok(())
            } else {
                Err("the password must be 8 to 63 characters".into())
            }
        }
        Security::Wpa3 => {
            if password.is_empty() || password.len() > 128 {
                Err("the password must be 1 to 128 characters".into())
            } else {
                Ok(())
            }
        }
        Security::Wep => {
            if matches!(password.len(), 5 | 13) || hex(10) || hex(26) {
                Ok(())
            } else {
                Err("a WEP key is 5 or 13 characters, or 10 or 26 hexadecimal digits".into())
            }
        }
        _ => Ok(()),
    }
}

/// Where the key of a join came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// The network has no key, or none was given.
    None,
    /// The person just typed it.
    Typed,
    /// It is in the saved profile.
    Saved,
}

/// A person-sized reason for a failed join, from NetworkManager's device state reason.
pub fn failure_reason(code: u32, key: Key) -> String {
    match (code, key) {
        (7, Key::Typed) => "wrong password".to_string(),
        (7, Key::Saved) => "the saved password no longer works".to_string(),
        (7, Key::None) => "a password is needed".to_string(),
        (8..=11, Key::None) => "the network refused the connection".to_string(),
        (8..=11, _) => "the network refused the connection (check the password)".to_string(),
        (5 | 6 | 15..=17, _) => "connected to the network but got no address".to_string(),
        (53, _) => "the network is out of range".to_string(),
        (4, _) => "the connection settings are not valid for this network".to_string(),
        (0 | 1, _) => "could not connect".to_string(),
        (n, _) => format!("could not connect (reason {n})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ap(path: &str, ssid: &str, strength: u8, flags: u32, wpa: u32, rsn: u32) -> RawAp {
        RawAp { path: path.into(), ssid: ssid.as_bytes().to_vec(), strength, flags, wpa, rsn, freq: 2437 }
    }

    #[test]
    fn security_is_read_from_the_flags() {
        assert_eq!(Security::classify(0, 0, 0), Security::Open);
        assert_eq!(Security::classify(1, 0, 0), Security::Wep);
        assert_eq!(Security::classify(1, 0x100, 0), Security::Wpa);
        assert_eq!(Security::classify(1, 0, 0x100), Security::Wpa2);
        assert_eq!(Security::classify(1, 0, 0x400), Security::Wpa3);
        assert_eq!(Security::classify(1, 0, 0x200), Security::Enterprise);
        assert_eq!(Security::classify(0, 0, 0x800), Security::Owe);
        // WPA2/WPA3 together is joined as WPA2; WPA2 and 802.1X together is a PSK network too
        assert_eq!(Security::classify(1, 0, 0x500), Security::Wpa2);
        assert_eq!(Security::classify(1, 0, 0x300), Security::Wpa2);
        assert!(Security::Wpa2.needs_password() && !Security::Open.needs_password() && !Security::Enterprise.needs_password() && !Security::Owe.needs_password());
        assert!(Security::Owe.locked() && !Security::Open.locked());
    }

    #[test]
    fn access_points_merge_by_name_and_sort() {
        let aps = vec![
            ap("/a1", "Home", 40, 1, 0, 0x100),
            ap("/a2", "Home", 80, 1, 0, 0x100),
            ap("/a3", "Cafe", 90, 0, 0, 0),
            ap("/a4", "", 99, 0, 0, 0),
            ap("/a5", "alpha", 60, 1, 0, 0x100),
            ap("/a6", "Zed", 60, 1, 0, 0x100),
        ];
        let saved = vec!["Home".to_string()];
        // the weak Home access point is the connected one: the network is connected, and keeps the stronger signal
        let n = merge_networks(&aps, Some("/a1"), &saved);
        let names: Vec<_> = n.iter().map(|x| x.ssid.as_str()).collect();
        assert_eq!(names, ["Home", "Cafe", "alpha", "Zed"], "connected first, then strength, then name ignoring case; the hidden one is gone");
        assert_eq!(n[0].strength, 80);
        assert!(n[0].active && n[0].saved && n[0].security == Security::Wpa2);
        assert_eq!(n[0].ap, "/a2");
        assert!(!n[1].active && !n[1].saved);
    }

    #[test]
    fn bars_match_the_panel() {
        assert_eq!([0, 1, 24, 25, 49, 50, 74, 75, 100].map(bars), [0, 1, 1, 2, 2, 3, 3, 4, 4]);
    }

    fn base() -> NetState {
        NetState {
            nm: true,
            state: 20,
            connectivity: 1,
            networking: true,
            wifi: true,
            wifi_hw: true,
            devices: vec![
                Device { path: "/w".into(), iface: "wlan0".into(), kind: Kind::Wifi, state: 30, ..Device::default() },
                Device { path: "/e".into(), iface: "eth0".into(), kind: Kind::Ethernet, state: 20, ..Device::default() },
            ],
            ..NetState::default()
        }
    }

    #[test]
    fn nothing_changed_nothing_said() {
        assert!(diff(&base(), &base()).is_empty());
    }

    #[test]
    fn joining_a_network_says_state_ssid_and_signal() {
        let old = base();
        let mut new = base();
        new.state = 70;
        new.connectivity = 4;
        new.devices[0].state = 100;
        new.networks = vec![Network { ssid: "Home".into(), strength: 80, active: true, ..Network::default() }];
        let ev = diff(&old, &new);
        assert!(ev.contains(&event("state", &["connected", "full"])));
        assert!(ev.contains(&event("ssid", &["Home"])));
        assert!(ev.contains(&event("signal", &["4"])));
        assert!(ev.contains(&event("networks", &["1"])));
        assert!(!ev.iter().any(|e| e[0] == "ethernet" || e[0] == "wifi"));
    }

    #[test]
    fn a_wobbling_signal_inside_one_bar_level_is_quiet() {
        let mut a = base();
        a.devices[0].state = 100;
        a.networks = vec![Network { ssid: "Home".into(), strength: 80, active: true, ..Network::default() }];
        let mut b = a.clone();
        b.networks[0].strength = 77;
        assert!(diff(&a, &b).is_empty());
        b.networks[0].strength = 60;
        assert_eq!(diff(&a, &b), vec![event("signal", &["3"])]);
    }

    #[test]
    fn an_active_network_on_a_card_that_is_not_connected_is_not_current() {
        let mut s = base();
        s.devices[0].state = 40;
        s.networks = vec![Network { ssid: "Home".into(), strength: 80, active: true, ..Network::default() }];
        assert!(s.current().is_none());
        assert_eq!(s.signal(), 0);
    }

    #[test]
    fn wifi_off_when_networking_is_off() {
        let old = base();
        let mut new = base();
        new.networking = false;
        assert_eq!(diff(&old, &new), vec![event("wifi", &["off", "on"])]);
    }

    #[test]
    fn a_new_watcher_gets_one_of_each() {
        let names: Vec<_> = base().snapshot_events().iter().map(|e| e[0].clone()).collect();
        assert_eq!(names, ["available", "state", "wifi", "ssid", "signal", "ethernet", "networks"]);
    }

    #[test]
    fn failures_are_said_in_words() {
        assert_eq!(failure_reason(7, Key::Typed), "wrong password");
        assert_eq!(failure_reason(7, Key::Saved), "the saved password no longer works");
        assert_eq!(failure_reason(7, Key::None), "a password is needed");
        assert!(failure_reason(53, Key::Typed).contains("out of range"));
        assert!(failure_reason(16, Key::Saved).contains("no address"));
        assert!(failure_reason(9, Key::Typed).contains("check the password"));
        assert!(!failure_reason(9, Key::None).contains("password"));
        assert_eq!(failure_reason(99, Key::Typed), "could not connect (reason 99)");
    }

    #[test]
    fn passwords_are_checked_against_the_network_kind() {
        assert!(check_password(Security::Wpa2, "short").is_err());
        assert!(check_password(Security::Wpa2, "longenough").is_ok());
        assert!(check_password(Security::Wpa2, &"a".repeat(64)).is_ok(), "64 hex digits is a raw key");
        assert!(check_password(Security::Wpa2, &"g".repeat(64)).is_err(), "64 characters that are not hex is too long");
        assert!(check_password(Security::Wpa2, &"a".repeat(64)).is_ok());
        assert!(check_password(Security::Wpa3, "x").is_ok());
        assert!(check_password(Security::Wpa3, "").is_err());
        assert!(check_password(Security::Wep, "12345").is_ok());
        assert!(check_password(Security::Wep, "1234").is_err());
        assert!(check_password(Security::Wep, "0123456789").is_ok());
        assert!(check_password(Security::Open, "").is_ok());
    }

    #[test]
    fn a_join_is_followed_through_the_cards_states() {
        // the good road
        let mut t = JoinTracker::new(Key::Typed);
        assert_eq!([40, 50, 70].map(|n| t.on_state(n, 0)), [Verdict::Wait, Verdict::Wait, Verdict::Wait]);
        assert_eq!(t.on_state(100, 0), Verdict::Joined);

        // the wrong key: need-auth, then failed with reason 7
        let mut t = JoinTracker::new(Key::Typed);
        for n in [40, 50, 60] {
            assert_eq!(t.on_state(n, 0), Verdict::Wait);
        }
        assert_eq!(t.on_state(120, 7), Verdict::Failed("wrong password".into()));

        // a card that goes from need-auth straight to disconnected, with no reason, is also a wrong key
        let mut t = JoinTracker::new(Key::Saved);
        for n in [40, 60] {
            t.on_state(n, 0);
        }
        assert_eq!(t.on_state(30, 0), Verdict::Failed("the saved password no longer works".into()));

        // the network is not there
        let mut t = JoinTracker::new(Key::None);
        t.on_state(40, 0);
        assert_eq!(t.on_state(120, 53), Verdict::Failed("the network is out of range".into()));
    }

    #[test]
    fn the_late_disconnected_of_an_earlier_failure_does_not_fail_the_next_join() {
        let mut t = JoinTracker::new(Key::Typed);
        // the previous attempt's last word arrives before this one has started
        assert_eq!(t.on_state(30, 0), Verdict::Wait);
        assert_eq!(t.on_state(20, 0), Verdict::Wait);
        // this attempt then runs
        for n in [40, 50, 70] {
            assert_eq!(t.on_state(n, 0), Verdict::Wait);
        }
        assert_eq!(t.on_state(100, 0), Verdict::Joined);
        // but `failed` always counts, even when nothing was seen before it
        let mut t = JoinTracker::new(Key::None);
        assert!(matches!(t.on_state(120, 0), Verdict::Failed(_)));
    }

    #[test]
    fn state_names() {
        assert_eq!(device_state_name(60), "connecting");
        assert_eq!(device_state_name(100), "connected");
        assert_eq!(device_state_name(120), "failed");
        assert_eq!(global_state_name(70), "connected");
        assert_eq!(connectivity_name(4), "full");
        assert_eq!(connectivity_name(0), "unknown");
    }
}
