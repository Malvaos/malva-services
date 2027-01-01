//! Talking to the sound server through `pactl` (PipeWire's `pipewire-pulse` and PulseAudio both answer it): reading its JSON
//! (`pactl --format=json`, PulseAudio 16 or newer) and running its commands with a time limit.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::model::*;

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn prop<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get("properties").and_then(|p| p.get(key)).and_then(Value::as_str).unwrap_or("")
}

/// The volume of a device or stream: pactl gives each channel as `{"value": 39322, "value_percent": "60%"}`; the loudest
/// channel is the one shown (balance is not handled).
pub fn volume_percent(v: &Value) -> u32 {
    let Some(map) = v.get("volume").and_then(Value::as_object) else { return 0 };
    map.values()
        .filter_map(|ch| {
            ch.get("value_percent")
                .and_then(Value::as_str)
                .and_then(|s| s.trim().trim_end_matches('%').parse::<u32>().ok())
                .or_else(|| ch.get("value").and_then(Value::as_f64).map(|n| (n * 100.0 / 65536.0).round() as u32))
        })
        .max()
        .unwrap_or(0)
}

fn avail(s: &str) -> Avail {
    match s {
        "not available" => Avail::No,
        "available" => Avail::Yes,
        _ => Avail::Unknown,
    }
}

fn parse_array(json: &str, what: &str) -> Result<Vec<Value>, String> {
    match serde_json::from_str::<Value>(json) {
        Ok(Value::Array(a)) => Ok(a),
        Ok(_) => Err(format!("pactl gave something other than a list for {what}")),
        Err(e) => Err(format!("cannot read the JSON pactl gave for {what}: {e}")),
    }
}

/// `pactl --format=json list sinks` (or `sources`).
pub fn parse_devices(json: &str, input: bool) -> Result<Vec<Dev>, String> {
    let mut out = Vec::new();
    for d in parse_array(json, if input { "sources" } else { "sinks" })? {
        let name = str_of(&d, "name").to_string();
        // the "monitor of ..." sources let a program record what a speaker plays: not a microphone
        if input && (name.ends_with(".monitor") || prop(&d, "device.class") == "monitor" || d.get("monitor_of_sink").is_some_and(|m| m.is_number())) {
            continue;
        }
        let active_port = str_of(&d, "active_port").to_string();
        let ports: Vec<Port> = d
            .get("ports")
            .and_then(Value::as_array)
            .map(|ps| ps.iter().map(|p| Port { name: str_of(p, "name").into(), description: str_of(p, "description").into(), kind: str_of(p, "type").into(), available: avail(str_of(p, "availability")) }).collect())
            .unwrap_or_default();
        let port_type = ports.iter().find(|p| p.name == active_port).map(|p| p.kind.as_str()).unwrap_or("");
        out.push(Dev {
            index: d.get("index").and_then(Value::as_u64).unwrap_or(0) as u32,
            kind: Kind::detect(&name, prop(&d, "device.form_factor"), prop(&d, "device.bus"), port_type),
            description: Some(str_of(&d, "description")).filter(|s| !s.is_empty()).unwrap_or(&name).to_string(),
            volume: volume_percent(&d),
            muted: d.get("mute").and_then(Value::as_bool).unwrap_or(false),
            state: str_of(&d, "state").to_ascii_lowercase(),
            name,
            ports,
            active_port,
            input,
        });
    }
    Ok(out)
}

/// `pactl --format=json list sink-inputs`.
pub fn parse_streams(json: &str) -> Result<Vec<Stream>, String> {
    let mut out = Vec::new();
    for s in parse_array(json, "sink inputs")? {
        let binary = prop(&s, "application.process.binary").to_string();
        let app = [prop(&s, "application.name"), binary.as_str(), prop(&s, "media.name")].into_iter().find(|n| !n.is_empty()).unwrap_or("Unknown app").to_string();
        out.push(Stream {
            index: s.get("index").and_then(Value::as_u64).unwrap_or(0) as u32,
            icon: prop(&s, "application.icon_name").to_string(),
            media: prop(&s, "media.name").to_string(),
            device: s.get("sink").and_then(Value::as_u64).unwrap_or(0) as u32,
            volume: volume_percent(&s),
            muted: s.get("mute").and_then(Value::as_bool).unwrap_or(false),
            corked: s.get("corked").and_then(Value::as_bool).unwrap_or(false),
            app,
            binary,
        });
    }
    Ok(out)
}

/// `pactl --format=json info`: (server name, default sink, default source).
pub fn parse_info(json: &str) -> Result<(String, String, String), String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("cannot read the JSON pactl gave for info: {e}"))?;
    Ok((str_of(&v, "server_name").to_string(), str_of(&v, "default_sink_name").to_string(), str_of(&v, "default_source_name").to_string()))
}

/// How to run `pactl`.
#[derive(Clone, Debug)]
pub struct Pactl {
    pub bin: String,
    pub server: Option<String>,
    pub timeout: Duration,
}

impl Pactl {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.bin);
        if let Some(s) = &self.server {
            c.arg("--server").arg(s);
        }
        c.args(args);
        c
    }

    /// Runs `pactl args` and returns its output, or what went wrong in words. A pactl that does not finish in time is killed.
    pub fn run(&self, args: &[&str]) -> Result<String, String> {
        let mut child = self.command(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("`{}` is not installed", self.bin)
            } else {
                format!("cannot run `{}`: {e}", self.bin)
            }
        })?;
        let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let reader = std::thread::spawn(move || {
            let (mut o, mut e) = (String::new(), String::new());
            let _ = out.read_to_string(&mut o);
            let _ = err.read_to_string(&mut e);
            (o, e)
        });
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("`{} {}` did not answer within {} seconds", self.bin, args.first().copied().unwrap_or(""), self.timeout.as_secs()));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(format!("cannot wait for `{}`: {e}", self.bin)),
            }
        };
        let (o, e) = reader.join().unwrap_or_default();
        if status.success() {
            Ok(o)
        } else {
            let why = e.trim();
            Err(if why.is_empty() { format!("`{} {}` failed", self.bin, args.join(" ")) } else { why.to_string() })
        }
    }

    fn json(&self, args: &[&str]) -> Result<String, String> {
        let mut a = vec!["--format=json"];
        a.extend_from_slice(args);
        self.run(&a)
    }

    /// Reads everything. An error means the server is not there (or `pactl` cannot speak JSON).
    pub fn read_state(&self) -> Result<AudioState, String> {
        let info = self.json(&["info"]).map_err(|e| {
            if e.contains("format") || e.contains("unrecognized") || e.contains("invalid option") {
                "this pactl is too old: it needs --format=json (PulseAudio 16 or newer, or pipewire-pulse)".to_string()
            } else {
                e
            }
        })?;
        let (server, default_sink, default_source) = parse_info(&info)?;
        Ok(AudioState {
            available: true,
            error: String::new(),
            server,
            default_sink,
            default_source,
            sinks: parse_devices(&self.json(&["list", "sinks"])?, false)?,
            sources: parse_devices(&self.json(&["list", "sources"])?, true)?,
            streams: parse_streams(&self.json(&["list", "sink-inputs"])?)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shaped like the output of `pactl --format=json list sinks` of PulseAudio 16 / pipewire-pulse 1.0, including its oddities:
    // the key "availability group" has a space, channels are an object, and percentages are strings.
    const SINKS: &str = r#"[
      {"index":50,"state":"RUNNING","name":"alsa_output.pci-0000_00_1f.3.analog-stereo","description":"Built-in Audio Analog Stereo",
       "driver":"PipeWire","mute":false,
       "volume":{"front-left":{"value":39322,"value_percent":"60%","db":"-13.30 dB"},"front-right":{"value":42598,"value_percent":"65%","db":"-11.80 dB"}},
       "balance":0.0,"properties":{"device.form_factor":"internal","device.bus":"pci","device.icon_name":"audio-card-analog-pci"},
       "ports":[{"name":"analog-output-speaker","description":"Speakers","type":"Speaker","priority":10000,"availability":"availability unknown"},
                {"name":"analog-output-headphones","description":"Headphones","type":"Headphones","priority":9900,"availability group":"Legacy 1","availability":"not available"}],
       "active_port":"analog-output-speaker"},
      {"index":51,"state":"SUSPENDED","name":"bluez_output.AA_BB_CC.1","description":"Buds","mute":true,
       "volume":{"mono":{"value":65536,"db":"0.00 dB"}},
       "properties":{"device.bus":"bluetooth","device.form_factor":"headset"},"ports":[],"active_port":""}
    ]"#;

    const SOURCES: &str = r#"[
      {"index":60,"state":"SUSPENDED","name":"alsa_output.pci.analog-stereo.monitor","description":"Monitor of Built-in Audio","mute":false,"volume":{},
       "monitor_of_sink":50,"properties":{"device.class":"monitor"},"ports":[],"active_port":""},
      {"index":61,"state":"RUNNING","name":"alsa_input.pci.analog-stereo","description":"Built-in Audio Analog Stereo","mute":true,
       "volume":{"front-left":{"value":58982,"value_percent":"90%"},"front-right":{"value":58982,"value_percent":"90%"}},
       "properties":{"device.form_factor":"internal","device.bus":"pci"},
       "ports":[{"name":"analog-input-mic","description":"Microphone","type":"Mic","availability":"available"}],"active_port":"analog-input-mic"}
    ]"#;

    const INPUTS: &str = r#"[
      {"index":57,"driver":"PipeWire","sink":50,"corked":false,"mute":false,
       "volume":{"front-left":{"value":65536,"value_percent":"100%"},"front-right":{"value":65536,"value_percent":"100%"}},
       "properties":{"application.name":"Firefox","application.process.binary":"firefox","application.icon_name":"firefox","media.name":"Playback"}},
      {"index":58,"sink":51,"corked":true,"mute":true,"volume":{"mono":{"value":32768}},
       "properties":{"application.process.binary":"mpv","media.name":"song.flac"}},
      {"index":59,"sink":50,"volume":{},"properties":{}}
    ]"#;

    #[test]
    fn sinks_are_read_with_their_ports_and_kinds() {
        let sinks = parse_devices(SINKS, false).unwrap();
        assert_eq!(sinks.len(), 2);
        let a = &sinks[0];
        assert_eq!((a.index, a.name.as_str(), a.description.as_str()), (50, "alsa_output.pci-0000_00_1f.3.analog-stereo", "Built-in Audio Analog Stereo"));
        assert_eq!(a.volume, 65, "the loudest channel");
        assert!(!a.muted && !a.input);
        assert_eq!(a.state, "running");
        assert_eq!(a.ports.len(), 2);
        assert_eq!(a.ports[0].available, Avail::Unknown);
        assert_eq!(a.ports[1].available, Avail::No, "the key with a space in it does not get in the way");
        assert_eq!(a.port().unwrap().description, "Speakers");
        assert_eq!(a.kind, Kind::Speaker, "the form factor says only `internal`; the active port is a Speaker");
        let mut plugged = SINKS.replace(r#""active_port":"analog-output-speaker""#, r#""active_port":"analog-output-headphones""#);
        plugged.push(' ');
        assert_eq!(parse_devices(&plugged, false).unwrap()[0].kind, Kind::Headphones, "plugging headphones in changes what the card is");
        let b = &sinks[1];
        assert_eq!(b.kind, Kind::Bluetooth);
        assert!(b.muted);
        assert_eq!(b.volume, 100, "a channel with only `value` is converted: 65536 is 100%");
        assert!(b.port().is_none());
    }

    #[test]
    fn the_monitor_of_a_speaker_is_not_a_microphone() {
        let sources = parse_devices(SOURCES, true).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].name, "alsa_input.pci.analog-stereo");
        assert!(sources[0].input && sources[0].muted);
        assert_eq!(sources[0].volume, 90);
        assert_eq!(sources[0].kind, Kind::Microphone, "the active port is a Mic");
        assert_eq!(sources[0].ports[0].available, Avail::Yes);
    }

    #[test]
    fn apps_playing_sound() {
        let s = parse_streams(INPUTS).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!((s[0].app.as_str(), s[0].binary.as_str(), s[0].icon.as_str(), s[0].device, s[0].volume), ("Firefox", "firefox", "firefox", 50, 100));
        assert_eq!((s[1].app.as_str(), s[1].volume, s[1].muted, s[1].corked, s[1].device), ("mpv", 50, true, true, 51), "no application.name: the program name stands in");
        assert_eq!(s[2].app, "Unknown app");
        assert_eq!(s[2].volume, 0);
    }

    #[test]
    fn the_server_info() {
        let (server, sink, source) = parse_info(r#"{"server_name":"PulseAudio (on PipeWire 1.0.0)","default_sink_name":"out","default_source_name":"in","cookie":1}"#).unwrap();
        assert_eq!((server.as_str(), sink.as_str(), source.as_str()), ("PulseAudio (on PipeWire 1.0.0)", "out", "in"));
    }

    #[test]
    fn broken_json_is_an_error_not_a_panic() {
        assert!(parse_devices("not json", false).unwrap_err().contains("cannot read the JSON"));
        assert!(parse_devices("{}", false).unwrap_err().contains("other than a list"));
        assert!(parse_streams("").is_err());
        assert!(parse_info("[").is_err());
        assert_eq!(parse_devices("[]", false).unwrap(), vec![]);
        // a device with nothing in it does not panic
        assert_eq!(parse_devices("[{}]", false).unwrap()[0].volume, 0);
    }

    #[test]
    fn running_a_program_that_is_missing_or_too_slow() {
        let missing = Pactl { bin: "/nonexistent/pactl".into(), server: None, timeout: Duration::from_secs(1) };
        assert!(missing.run(&["info"]).unwrap_err().contains("is not installed"));
        let slow = Pactl { bin: "/bin/sleep".into(), server: None, timeout: Duration::from_millis(300) };
        let began = Instant::now();
        assert!(slow.run(&["5"]).unwrap_err().contains("did not answer"));
        assert!(began.elapsed() < Duration::from_secs(3), "the slow program was killed, not waited for");
        let ok = Pactl { bin: "/bin/echo".into(), server: None, timeout: Duration::from_secs(2) };
        assert_eq!(ok.run(&["hi"]).unwrap().trim(), "hi");
        let fails = Pactl { bin: "/bin/false".into(), server: None, timeout: Duration::from_secs(2) };
        assert!(fails.run(&["x"]).unwrap_err().contains("failed"));
    }
}
