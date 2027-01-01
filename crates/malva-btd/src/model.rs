//! What `malva-btd` knows about Bluetooth and the rules that need no bus: device kinds and their glyphs, the order of the
//! device list, what changed between two readings, the pairing prompts and how a typed answer is read, and BlueZ errors in words.

use malva_bus::event;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Kind {
    Headphones,
    Speaker,
    Phone,
    Computer,
    Mouse,
    Keyboard,
    Gamepad,
    Watch,
    Printer,
    Camera,
    Display,
    Tablet,
    #[default]
    Other,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Headphones => "headphones",
            Kind::Speaker => "speaker",
            Kind::Phone => "phone",
            Kind::Computer => "computer",
            Kind::Mouse => "mouse",
            Kind::Keyboard => "keyboard",
            Kind::Gamepad => "gamepad",
            Kind::Watch => "watch",
            Kind::Printer => "printer",
            Kind::Camera => "camera",
            Kind::Display => "display",
            Kind::Tablet => "tablet",
            Kind::Other => "other",
        }
    }

    /// The Google Material Symbols (Rounded) glyph name for it.
    pub fn glyph(self) -> &'static str {
        match self {
            Kind::Headphones => "headphones",
            Kind::Speaker => "speaker",
            Kind::Phone => "smartphone",
            Kind::Computer => "computer",
            Kind::Mouse => "mouse",
            Kind::Keyboard => "keyboard",
            Kind::Gamepad => "sports_esports",
            Kind::Watch => "watch",
            Kind::Printer => "print",
            Kind::Camera => "photo_camera",
            Kind::Display => "tv",
            Kind::Tablet => "tablet",
            Kind::Other => "bluetooth",
        }
    }

    /// From BlueZ's `Icon` (an icon-theme name) and, when that says nothing, the Bluetooth class of device.
    pub fn from(icon: &str, class: u32) -> Kind {
        match icon {
            "audio-headset" | "audio-headphones" => return Kind::Headphones,
            "audio-card" | "audio-speakers" => return Kind::Speaker,
            "phone" | "modem" => return Kind::Phone,
            "computer" => return Kind::Computer,
            "input-mouse" => return Kind::Mouse,
            "input-keyboard" => return Kind::Keyboard,
            "input-gaming" => return Kind::Gamepad,
            "input-tablet" => return Kind::Tablet,
            "printer" => return Kind::Printer,
            "camera-photo" | "camera-video" => return Kind::Camera,
            "video-display" => return Kind::Display,
            _ => {}
        }
        let major = (class >> 8) & 0x1f;
        let minor = (class >> 2) & 0x3f;
        match major {
            1 => Kind::Computer,
            2 => Kind::Phone,
            4 => match minor {
                1 | 2 | 6 => Kind::Headphones,
                5 | 8 => Kind::Speaker,
                _ => Kind::Other,
            },
            5 => match (class >> 6) & 3 {
                1 => Kind::Keyboard,
                2 => Kind::Mouse,
                _ => Kind::Other,
            },
            7 => Kind::Watch,
            6 if minor == 0 => Kind::Other,
            _ => Kind::Other,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Adapter {
    pub path: String,
    pub address: String,
    pub alias: String,
    pub powered: bool,
    pub discovering: bool,
    pub discoverable: bool,
    pub pairable: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub path: String,
    pub address: String,
    pub alias: String,
    pub icon: String,
    pub kind: Kind,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub blocked: bool,
    pub rssi: Option<i16>,
    pub battery: Option<u8>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BtState {
    /// BlueZ is on the bus.
    pub bluez: bool,
    pub adapter: Option<Adapter>,
    pub devices: Vec<Device>,
}

pub fn yn(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

pub fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

/// Connected first, then paired, then the nearest, then by name.
pub fn sort_devices(devs: &mut [Device]) {
    devs.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then(b.paired.cmp(&a.paired))
            .then(b.rssi.unwrap_or(i16::MIN).cmp(&a.rssi.unwrap_or(i16::MIN)))
            .then_with(|| a.alias.to_lowercase().cmp(&b.alias.to_lowercase()))
    });
}

impl BtState {
    pub fn powered(&self) -> bool {
        self.adapter.as_ref().is_some_and(|a| a.powered)
    }
    pub fn find(&self, address: &str) -> Option<&Device> {
        let want = address.to_ascii_uppercase();
        self.devices.iter().find(|d| d.address.to_ascii_uppercase() == want)
    }
    pub fn paired_count(&self) -> usize {
        self.devices.iter().filter(|d| d.paired).count()
    }
    pub fn connected_count(&self) -> usize {
        self.devices.iter().filter(|d| d.connected).count()
    }

    /// What a new watcher is told first.
    pub fn snapshot_events(&self) -> Vec<Vec<String>> {
        let a = self.adapter.clone().unwrap_or_default();
        let mut v = vec![
            event("available", &[yn(self.bluez && self.adapter.is_some())]),
            event("powered", &[on_off(a.powered)]),
            event("discovering", &[on_off(a.discovering)]),
            event("discoverable", &[on_off(a.discoverable)]),
            event("devices", &[&self.paired_count().to_string(), &self.connected_count().to_string()]),
        ];
        for d in self.devices.iter().filter(|d| d.connected) {
            v.push(event("connected", &[&d.address, &d.alias]));
        }
        v
    }
}

/// The events a watcher needs to go from `old` to `new`.
pub fn diff(old: &BtState, new: &BtState) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let (oa, na) = (old.adapter.clone().unwrap_or_default(), new.adapter.clone().unwrap_or_default());
    if (old.bluez && old.adapter.is_some()) != (new.bluez && new.adapter.is_some()) {
        out.push(event("available", &[yn(new.bluez && new.adapter.is_some())]));
    }
    if oa.powered != na.powered {
        out.push(event("powered", &[on_off(na.powered)]));
    }
    if oa.discovering != na.discovering {
        out.push(event("discovering", &[on_off(na.discovering)]));
    }
    if oa.discoverable != na.discoverable {
        out.push(event("discoverable", &[on_off(na.discoverable)]));
    }
    for n in &new.devices {
        match old.devices.iter().find(|o| o.address == n.address) {
            None => out.push(event("device-added", &[&n.address, &n.alias])),
            Some(o) => {
                if o.alias != n.alias {
                    out.push(event("renamed", &[&n.address, &n.alias]));
                }
                if !o.paired && n.paired {
                    out.push(event("paired", &[&n.address, &n.alias]));
                }
                if o.paired && !n.paired {
                    out.push(event("unpaired", &[&n.address, &n.alias]));
                }
                if !o.connected && n.connected {
                    out.push(event("connected", &[&n.address, &n.alias]));
                }
                if o.connected && !n.connected {
                    out.push(event("disconnected", &[&n.address, &n.alias]));
                }
                if o.battery != n.battery {
                    if let Some(b) = n.battery {
                        out.push(event("battery", &[&n.address, &b.to_string()]));
                    }
                }
            }
        }
    }
    for o in &old.devices {
        if !new.devices.iter().any(|n| n.address == o.address) {
            out.push(event("device-removed", &[&o.address]));
        }
    }
    if (old.paired_count(), old.connected_count()) != (new.paired_count(), new.connected_count()) {
        out.push(event("devices", &[&new.paired_count().to_string(), &new.connected_count().to_string()]));
    }
    out
}

// ------------------------------------------------------------------------------------------------------------------ prompts

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    /// "Does this code match the one on the other device?"
    Confirm,
    /// Type the PIN of the other device.
    Pin,
    /// Type the passkey the other device shows.
    Passkey,
    /// A device asks to pair with us.
    Authorize,
    /// A device asks to use a service.
    AuthorizeService,
    /// Show this passkey; the person types it on the other device. Nothing to answer.
    DisplayPasskey,
    /// Show this PIN. Nothing to answer.
    DisplayPin,
}

impl PromptKind {
    pub fn name(self) -> &'static str {
        match self {
            PromptKind::Confirm => "confirm",
            PromptKind::Pin => "pin",
            PromptKind::Passkey => "passkey",
            PromptKind::Authorize => "authorize",
            PromptKind::AuthorizeService => "authorize-service",
            PromptKind::DisplayPasskey => "display-passkey",
            PromptKind::DisplayPin => "display-pin",
        }
    }

    /// Whether the person has to answer (the display kinds are only shown).
    pub fn needs_answer(self) -> bool {
        !matches!(self, PromptKind::DisplayPasskey | PromptKind::DisplayPin)
    }
}

/// A question BlueZ put to us that a person has to answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub id: u32,
    pub kind: PromptKind,
    pub address: String,
    pub alias: String,
    /// The passkey or PIN to compare or show, or the service the device wants; empty when there is none.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Text(String),
    Number(u32),
}

/// A passkey is six digits.
pub fn format_passkey(n: u32) -> String {
    format!("{:06}", n % 1_000_000)
}

/// Reads what the person answered to a prompt of `kind`.
pub fn parse_answer(kind: PromptKind, text: &str) -> Result<Answer, String> {
    let t = text.trim();
    match kind {
        PromptKind::Confirm | PromptKind::Authorize | PromptKind::AuthorizeService => match t.to_ascii_lowercase().as_str() {
            "yes" | "y" | "true" | "1" | "accept" | "allow" | "ok" => Ok(Answer::Yes),
            "no" | "n" | "false" | "0" | "reject" | "deny" | "cancel" => Ok(Answer::No),
            _ => Err("answer yes or no".into()),
        },
        PromptKind::Pin => {
            if t.is_empty() || t.len() > 16 {
                Err("a PIN is 1 to 16 characters".into())
            } else {
                Ok(Answer::Text(t.to_string()))
            }
        }
        PromptKind::Passkey => {
            if t.is_empty() || t.len() > 6 || !t.bytes().all(|b| b.is_ascii_digit()) {
                Err("a passkey is up to 6 digits".into())
            } else {
                Ok(Answer::Number(t.parse().unwrap_or(0)))
            }
        }
        PromptKind::DisplayPasskey | PromptKind::DisplayPin => Err("this code is only shown, there is nothing to answer".into()),
    }
}

/// The device address in a BlueZ object path: `/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF` is `AA:BB:CC:DD:EE:FF`.
pub fn address_from_path(path: &str) -> String {
    path.rsplit('/').next().and_then(|leaf| leaf.strip_prefix("dev_")).map(|a| a.replace('_', ":")).unwrap_or_else(|| path.to_string())
}

/// A BlueZ error (`org.bluez.Error.AuthenticationFailed: ...`) in words a person can act on.
pub fn bluez_error(text: &str) -> String {
    let has = |n: &str| text.contains(n);
    if has("AuthenticationFailed") {
        "wrong PIN or the device refused to pair".into()
    } else if has("AuthenticationCanceled") {
        "pairing was cancelled".into()
    } else if has("AuthenticationRejected") {
        "the device turned pairing down".into()
    } else if has("AuthenticationTimeout") {
        "the device did not answer in time".into()
    } else if has("ConnectionAttemptFailed") {
        "could not reach the device (is it on and in range?)".into()
    } else if has("AlreadyExists") {
        "already paired".into()
    } else if has("rfkill") || has("Blocked") {
        "Bluetooth is blocked (airplane mode or a hardware switch)".into()
    } else if has("NotReady") || has("NotPowered") {
        "Bluetooth is off".into()
    } else if has("DoesNotExist") || has("UnknownObject") {
        "the device is gone (scan again)".into()
    } else if has("InProgress") {
        "another Bluetooth operation is in progress".into()
    } else {
        text.rsplit(": ").next().unwrap_or(text).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(addr: &str, alias: &str) -> Device {
        Device { path: format!("/d/{addr}"), address: addr.into(), alias: alias.into(), ..Device::default() }
    }

    fn base() -> BtState {
        BtState { bluez: true, adapter: Some(Adapter { powered: true, pairable: true, alias: "me".into(), ..Adapter::default() }), devices: Vec::new() }
    }

    #[test]
    fn kinds_come_from_the_icon_then_the_class() {
        assert_eq!(Kind::from("audio-headset", 0), Kind::Headphones);
        assert_eq!(Kind::from("input-keyboard", 0), Kind::Keyboard);
        assert_eq!(Kind::from("phone", 0), Kind::Phone);
        // no icon: major class 4 (audio/video), minor 6 = headphones; major 5 peripheral, bit 6 = keyboard, bit 7 = mouse
        assert_eq!(Kind::from("", 0x0000_0418), Kind::Headphones);
        assert_eq!(Kind::from("", 0x0000_0540), Kind::Keyboard);
        assert_eq!(Kind::from("", 0x0000_0580), Kind::Mouse);
        assert_eq!(Kind::from("", 0x0000_0200), Kind::Phone);
        assert_eq!(Kind::from("", 0x0000_0704), Kind::Watch);
        assert_eq!(Kind::from("", 0), Kind::Other);
        assert_eq!(Kind::Other.glyph(), "bluetooth");
        assert_eq!(Kind::Phone.glyph(), "smartphone");
        assert_eq!(Kind::Gamepad.name(), "gamepad");
    }

    #[test]
    fn the_list_puts_connected_first_then_paired_then_the_nearest() {
        let mut a = dev("A", "zebra");
        a.connected = true;
        a.paired = true;
        let mut b = dev("B", "Mouse");
        b.paired = true;
        let mut c = dev("C", "far");
        c.rssi = Some(-90);
        let mut d = dev("D", "near");
        d.rssi = Some(-40);
        let e = dev("E", "unknown");
        let mut v = vec![e.clone(), c.clone(), d.clone(), b.clone(), a.clone()];
        sort_devices(&mut v);
        let order: Vec<_> = v.iter().map(|x| x.address.as_str()).collect();
        assert_eq!(order, ["A", "B", "D", "C", "E"]);
    }

    #[test]
    fn nothing_changed_nothing_said() {
        assert!(diff(&base(), &base()).is_empty());
    }

    #[test]
    fn device_life_is_said_event_by_event() {
        let old = base();
        let mut new = base();
        new.devices.push(dev("AA", "Buds"));
        assert_eq!(diff(&old, &new), vec![event("device-added", &["AA", "Buds"])]);

        let mut paired = new.clone();
        paired.devices[0].paired = true;
        let ev = diff(&new, &paired);
        assert_eq!(ev, vec![event("paired", &["AA", "Buds"]), event("devices", &["1", "0"])]);

        let mut conn = paired.clone();
        conn.devices[0].connected = true;
        conn.devices[0].battery = Some(70);
        let ev = diff(&paired, &conn);
        assert!(ev.contains(&event("connected", &["AA", "Buds"])));
        assert!(ev.contains(&event("battery", &["AA", "70"])));
        assert!(ev.contains(&event("devices", &["1", "1"])));

        let mut gone = conn.clone();
        gone.devices.clear();
        let ev = diff(&conn, &gone);
        assert!(ev.contains(&event("device-removed", &["AA"])));
        assert!(ev.contains(&event("devices", &["0", "0"])));

        let mut named = conn.clone();
        named.devices[0].alias = "Work buds".into();
        assert_eq!(diff(&conn, &named), vec![event("renamed", &["AA", "Work buds"])]);
    }

    #[test]
    fn the_adapter_going_off_and_scanning_are_events() {
        let old = base();
        let mut new = base();
        new.adapter.as_mut().unwrap().powered = false;
        assert_eq!(diff(&old, &new), vec![event("powered", &["off"])]);
        let mut scan = base();
        scan.adapter.as_mut().unwrap().discovering = true;
        assert_eq!(diff(&old, &scan), vec![event("discovering", &["on"])]);
        let mut gone = base();
        gone.bluez = false;
        assert_eq!(diff(&old, &gone), vec![event("available", &["no"])]);
    }

    #[test]
    fn a_new_watcher_hears_the_basics_and_who_is_connected() {
        let mut s = base();
        let mut d = dev("AA", "Buds");
        d.connected = true;
        d.paired = true;
        s.devices.push(d);
        let ev = s.snapshot_events();
        let names: Vec<_> = ev.iter().map(|e| e[0].as_str()).collect();
        assert_eq!(names, ["available", "powered", "discovering", "discoverable", "devices", "connected"]);
        assert_eq!(ev[4], ["devices", "1", "1"]);
        assert_eq!(ev[5], ["connected", "AA", "Buds"]);
    }

    #[test]
    fn answers_are_read_by_the_kind_of_question() {
        assert_eq!(parse_answer(PromptKind::Confirm, " Yes "), Ok(Answer::Yes));
        assert_eq!(parse_answer(PromptKind::Confirm, "no"), Ok(Answer::No));
        assert!(parse_answer(PromptKind::Confirm, "maybe").is_err());
        assert_eq!(parse_answer(PromptKind::Authorize, "allow"), Ok(Answer::Yes));
        assert_eq!(parse_answer(PromptKind::Pin, "0000"), Ok(Answer::Text("0000".into())));
        assert!(parse_answer(PromptKind::Pin, "").is_err());
        assert!(parse_answer(PromptKind::Pin, &"1".repeat(17)).is_err());
        assert_eq!(parse_answer(PromptKind::Passkey, "012345"), Ok(Answer::Number(12345)));
        assert!(parse_answer(PromptKind::Passkey, "1234567").is_err());
        assert!(parse_answer(PromptKind::Passkey, "12a").is_err());
        assert!(parse_answer(PromptKind::DisplayPasskey, "1").is_err());
        assert!(PromptKind::Confirm.needs_answer() && !PromptKind::DisplayPin.needs_answer());
        assert_eq!(format_passkey(42), "000042");
        assert_eq!(format_passkey(123456), "123456");
    }

    #[test]
    fn bluez_errors_are_said_in_words() {
        assert_eq!(bluez_error("org.bluez.Error.AuthenticationFailed: Authentication Failed"), "wrong PIN or the device refused to pair");
        assert_eq!(bluez_error("org.bluez.Error.AuthenticationCanceled"), "pairing was cancelled");
        assert!(bluez_error("org.bluez.Error.ConnectionAttemptFailed: Host is down").contains("could not reach"));
        assert_eq!(bluez_error("org.bluez.Error.NotReady: Resource Not Ready"), "Bluetooth is off");
        assert_eq!(bluez_error("org.bluez.Error.Failed: something odd"), "something odd");
        assert!(bluez_error("org.bluez.Error.Failed: Blocked through rfkill").contains("blocked"));
    }

    #[test]
    fn a_device_address_is_read_from_its_object_path() {
        assert_eq!(address_from_path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"), "AA:BB:CC:DD:EE:FF");
        assert_eq!(address_from_path("/org/bluez/hci0"), "/org/bluez/hci0");
    }
}
