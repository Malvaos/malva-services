//! What `malva-audiod` knows about sound, and the rules that need no sound server: device kinds and glyphs, volume arguments,
//! what changed between two readings.

use malva_bus::event;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Kind {
    Speaker,
    Headphones,
    Hdmi,
    Bluetooth,
    Microphone,
    Webcam,
    #[default]
    Other,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Speaker => "speaker",
            Kind::Headphones => "headphones",
            Kind::Hdmi => "hdmi",
            Kind::Bluetooth => "bluetooth",
            Kind::Microphone => "microphone",
            Kind::Webcam => "webcam",
            Kind::Other => "other",
        }
    }

    /// The Google Material Symbols (Rounded) glyph for it; `input` tells a plain "other" microphone from a plain "other" output.
    pub fn glyph(self, input: bool) -> &'static str {
        match self {
            Kind::Speaker => "speaker",
            Kind::Headphones => "headphones",
            Kind::Hdmi => "tv",
            Kind::Bluetooth => "bluetooth_audio",
            Kind::Microphone => "mic",
            Kind::Webcam => "videocam",
            Kind::Other if input => "mic",
            Kind::Other => "volume_up",
        }
    }

    /// From what the sound server says about a device.
    pub fn detect(name: &str, form_factor: &str, bus: &str, port_type: &str) -> Kind {
        let (name, ff, bus, pt) = (name.to_ascii_lowercase(), form_factor.to_ascii_lowercase(), bus.to_ascii_lowercase(), port_type.to_ascii_lowercase());
        if bus == "bluetooth" || name.starts_with("bluez_") {
            return Kind::Bluetooth;
        }
        match ff.as_str() {
            "headphone" | "headset" | "handset" | "hands-free" | "handsfree" => return Kind::Headphones,
            "speaker" | "computer" | "portable" | "car" | "hifi" | "tv" => return Kind::Speaker,
            "microphone" => return Kind::Microphone,
            "webcam" => return Kind::Webcam,
            _ => {}
        }
        match pt.as_str() {
            "headphones" | "headset" => Kind::Headphones,
            "speaker" => Kind::Speaker,
            "hdmi" | "displayport" => Kind::Hdmi,
            "mic" | "microphone" => Kind::Microphone,
            _ if name.contains("hdmi") || name.contains("displayport") => Kind::Hdmi,
            _ => Kind::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Avail {
    Yes,
    No,
    #[default]
    Unknown,
}

impl Avail {
    pub fn name(self) -> &'static str {
        match self {
            Avail::Yes => "yes",
            Avail::No => "no",
            Avail::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Port {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub available: Avail,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dev {
    pub index: u32,
    pub name: String,
    pub description: String,
    /// Percent, 100 is "no gain" (can be more with over-amplification).
    pub volume: u32,
    pub muted: bool,
    pub ports: Vec<Port>,
    pub active_port: String,
    pub kind: Kind,
    pub input: bool,
    pub state: String,
}

impl Dev {
    pub fn port(&self) -> Option<&Port> {
        self.ports.iter().find(|p| p.name == self.active_port)
    }
}

/// An app that plays (or records) sound.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stream {
    pub index: u32,
    pub app: String,
    pub binary: String,
    pub icon: String,
    pub media: String,
    /// The index of the output it plays on.
    pub device: u32,
    pub volume: u32,
    pub muted: bool,
    pub corked: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioState {
    pub available: bool,
    /// Why not, when it is not.
    pub error: String,
    pub server: String,
    pub default_sink: String,
    pub default_source: String,
    pub sinks: Vec<Dev>,
    pub sources: Vec<Dev>,
    pub streams: Vec<Stream>,
}

pub fn yn(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

impl AudioState {
    pub fn sink(&self) -> Option<&Dev> {
        self.sinks.iter().find(|d| d.name == self.default_sink)
    }
    pub fn source(&self) -> Option<&Dev> {
        self.sources.iter().find(|d| d.name == self.default_source)
    }

    /// An output by name, by description or by index (a number).
    pub fn find_sink(&self, key: &str) -> Option<&Dev> {
        find_dev(&self.sinks, key)
    }
    pub fn find_source(&self, key: &str) -> Option<&Dev> {
        find_dev(&self.sources, key)
    }

    pub fn snapshot_events(&self) -> Vec<Vec<String>> {
        let mut v = vec![event("available", &[yn(self.available)])];
        match self.sink() {
            Some(s) => {
                v.push(event("default-sink", &[&s.name, &s.description]));
                v.push(event("volume", &[&s.volume.to_string(), yn(s.muted)]));
                if let Some(p) = s.port() {
                    v.push(event("port", &[&p.name, &p.description]));
                }
            }
            None => v.push(event("default-sink", &["-", "-"])),
        }
        match self.source() {
            Some(s) => {
                v.push(event("default-source", &[&s.name, &s.description]));
                v.push(event("mic", &[&s.volume.to_string(), yn(s.muted)]));
            }
            None => v.push(event("default-source", &["-", "-"])),
        }
        v
    }
}

fn find_dev<'a>(devs: &'a [Dev], key: &str) -> Option<&'a Dev> {
    devs.iter().find(|d| d.name == key).or_else(|| devs.iter().find(|d| d.description == key)).or_else(|| key.parse::<u32>().ok().and_then(|i| devs.iter().find(|d| d.index == i)))
}

/// The highest volume: 100, or 150 when over-amplification is allowed.
pub fn max_volume(over_amplification: bool) -> u32 {
    if over_amplification { 150 } else { 100 }
}

/// A volume argument against the current volume: `40` sets, `+5` and `-5` change. Steps stop at 0 and at `max`; a number above
/// `max` that is asked for outright is refused.
pub fn parse_volume_arg(current: u32, arg: &str, max: u32) -> Result<u32, String> {
    let a = arg.trim().trim_end_matches('%');
    let bad = || format!("`{arg}` is not a volume (a number from 0 to {max}, or +N or -N)");
    if let Some(step) = a.strip_prefix('+') {
        let n: u32 = step.parse().map_err(|_| bad())?;
        return Ok(current.saturating_add(n).min(max));
    }
    if let Some(step) = a.strip_prefix('-') {
        let n: u32 = step.parse().map_err(|_| bad())?;
        return Ok(current.saturating_sub(n));
    }
    let n: u32 = a.parse().map_err(|_| bad())?;
    if n > max {
        return Err(format!("the volume goes up to {max}"));
    }
    Ok(n)
}

/// The events a watcher needs to go from `old` to `new`.
pub fn diff(old: &AudioState, new: &AudioState) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    if old.available != new.available {
        out.push(event("available", &[yn(new.available)]));
    }
    if old.default_sink != new.default_sink {
        let d = new.sink();
        out.push(event("default-sink", &[d.map(|d| d.name.as_str()).unwrap_or("-"), d.map(|d| d.description.as_str()).unwrap_or("-")]));
    }
    let (os, ns) = (old.sink(), new.sink());
    if let Some(n) = ns {
        if os.map(|o| (o.volume, o.muted)) != Some((n.volume, n.muted)) {
            out.push(event("volume", &[&n.volume.to_string(), yn(n.muted)]));
        }
        let (op, np) = (os.map(|o| o.active_port.as_str()), n.active_port.as_str());
        if op != Some(np) && !np.is_empty() {
            out.push(event("port", &[np, n.port().map(|p| p.description.as_str()).unwrap_or(np)]));
        }
    }
    if old.default_source != new.default_source {
        let d = new.source();
        out.push(event("default-source", &[d.map(|d| d.name.as_str()).unwrap_or("-"), d.map(|d| d.description.as_str()).unwrap_or("-")]));
    }
    if let Some(n) = new.source() {
        if old.source().map(|o| (o.volume, o.muted)) != Some((n.volume, n.muted)) {
            out.push(event("mic", &[&n.volume.to_string(), yn(n.muted)]));
        }
    }
    for (kind, olds, news) in [("sink", &old.sinks, &new.sinks), ("source", &old.sources, &new.sources)] {
        for n in news.iter().filter(|n| !olds.iter().any(|o| o.name == n.name)) {
            out.push(event(&format!("{kind}-added"), &[&n.name, &n.description]));
        }
        for o in olds.iter().filter(|o| !news.iter().any(|n| n.name == o.name)) {
            out.push(event(&format!("{kind}-removed"), &[&o.name]));
        }
    }
    for n in new.streams.iter().filter(|n| !old.streams.iter().any(|o| o.index == n.index)) {
        out.push(event("stream-added", &[&n.index.to_string(), &n.app]));
    }
    for o in old.streams.iter().filter(|o| !new.streams.iter().any(|n| n.index == o.index)) {
        out.push(event("stream-removed", &[&o.index.to_string()]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, vol: u32) -> Dev {
        Dev { index: 1, name: name.into(), description: format!("{name} desc"), volume: vol, ..Dev::default() }
    }

    fn base() -> AudioState {
        AudioState { available: true, default_sink: "out".into(), default_source: "mic".into(), sinks: vec![dev("out", 50)], sources: vec![dev("mic", 80)], ..AudioState::default() }
    }

    #[test]
    fn volume_arguments() {
        assert_eq!(parse_volume_arg(30, "40", 100), Ok(40));
        assert_eq!(parse_volume_arg(30, "40%", 100), Ok(40));
        assert_eq!(parse_volume_arg(30, "+5", 100), Ok(35));
        assert_eq!(parse_volume_arg(98, "+5", 100), Ok(100), "steps stop at the top");
        assert_eq!(parse_volume_arg(3, "-5", 100), Ok(0), "and at zero");
        assert_eq!(parse_volume_arg(100, "+5", 150), Ok(105));
        assert_eq!(parse_volume_arg(0, "0", 100), Ok(0));
        assert!(parse_volume_arg(0, "101", 100).unwrap_err().contains("up to 100"));
        assert_eq!(parse_volume_arg(0, "150", 150), Ok(150));
        for bad in ["", "loud", "+", "-x", "1.5", "--5"] {
            assert!(parse_volume_arg(50, bad, 100).is_err(), "{bad:?}");
        }
        assert_eq!(max_volume(false), 100);
        assert_eq!(max_volume(true), 150);
    }

    #[test]
    fn kinds_come_from_what_the_server_says() {
        assert_eq!(Kind::detect("bluez_output.AA", "", "", ""), Kind::Bluetooth);
        assert_eq!(Kind::detect("x", "headphone", "", ""), Kind::Headphones);
        assert_eq!(Kind::detect("x", "speaker", "pci", ""), Kind::Speaker);
        assert_eq!(Kind::detect("x", "microphone", "", ""), Kind::Microphone);
        assert_eq!(Kind::detect("x", "webcam", "usb", ""), Kind::Webcam);
        assert_eq!(Kind::detect("alsa_output.pci.hdmi-stereo", "", "pci", ""), Kind::Hdmi);
        assert_eq!(Kind::detect("x", "", "", "Headphones"), Kind::Headphones);
        assert_eq!(Kind::detect("x", "", "", ""), Kind::Other);
        assert_eq!(Kind::Other.glyph(true), "mic");
        assert_eq!(Kind::Other.glyph(false), "volume_up");
        assert_eq!(Kind::Bluetooth.glyph(false), "bluetooth_audio");
    }

    #[test]
    fn devices_are_found_by_name_description_or_index() {
        let mut s = base();
        s.sinks.push(Dev { index: 7, name: "hdmi".into(), description: "HDMI / DisplayPort".into(), ..Dev::default() });
        assert_eq!(s.find_sink("hdmi").unwrap().index, 7);
        assert_eq!(s.find_sink("HDMI / DisplayPort").unwrap().index, 7);
        assert_eq!(s.find_sink("7").unwrap().name, "hdmi");
        assert!(s.find_sink("nope").is_none());
    }

    #[test]
    fn nothing_changed_nothing_said() {
        assert!(diff(&base(), &base()).is_empty());
    }

    #[test]
    fn volume_mute_and_the_default_device_are_events() {
        let old = base();
        let mut new = base();
        new.sinks[0].volume = 60;
        assert_eq!(diff(&old, &new), vec![event("volume", &["60", "no"])]);
        new.sinks[0].muted = true;
        assert_eq!(diff(&old, &new), vec![event("volume", &["60", "yes"])]);

        let mut new = base();
        new.sources[0].volume = 10;
        assert_eq!(diff(&old, &new), vec![event("mic", &["10", "no"])]);

        let mut new = base();
        new.sinks.push(dev("hp", 30));
        new.default_sink = "hp".into();
        let ev = diff(&old, &new);
        assert!(ev.contains(&event("default-sink", &["hp", "hp desc"])));
        assert!(ev.contains(&event("sink-added", &["hp", "hp desc"])));
        assert!(ev.contains(&event("volume", &["30", "no"])), "the volume shown is the new device's: {ev:?}");
    }

    #[test]
    fn plugging_headphones_in_is_a_port_event() {
        let mut old = base();
        old.sinks[0].ports = vec![Port { name: "spk".into(), description: "Speakers".into(), ..Port::default() }, Port { name: "hp".into(), description: "Headphones".into(), ..Port::default() }];
        old.sinks[0].active_port = "spk".into();
        let mut new = old.clone();
        new.sinks[0].active_port = "hp".into();
        assert_eq!(diff(&old, &new), vec![event("port", &["hp", "Headphones"])]);
    }

    #[test]
    fn apps_starting_and_stopping_sound() {
        let old = base();
        let mut new = base();
        new.streams.push(Stream { index: 57, app: "Firefox".into(), ..Stream::default() });
        assert_eq!(diff(&old, &new), vec![event("stream-added", &["57", "Firefox"])]);
        assert_eq!(diff(&new, &old), vec![event("stream-removed", &["57"])]);
    }

    #[test]
    fn the_server_going_away_is_available_no() {
        let old = base();
        let mut new = base();
        new.available = false;
        assert_eq!(diff(&old, &new), vec![event("available", &["no"])]);
    }

    #[test]
    fn a_new_watcher_hears_the_state_of_play() {
        let names: Vec<_> = base().snapshot_events().iter().map(|e| e[0].clone()).collect();
        assert_eq!(names, ["available", "default-sink", "volume", "default-source", "mic"]);
        let none = AudioState::default().snapshot_events();
        assert_eq!(none[1], ["default-sink", "-", "-"]);
    }
}
