//! The control socket of `malva-compositor` (`--control-socket PATH`, mode 0600, same user only): one command per line, one
//! reply per command, `ok ...` or `err ...`. The Malva session starts the compositor with the socket at
//! `<runtime>/malva/compositor.ctl`.
//!
//! Every call opens a new connection, so a compositor that restarted is simply reached again on the next call.
//!
//! Replies are parsed with what the real compositor sends (v5.6, checked against its headless backend): `info` and `outputs`
//! are JSON after `ok `, and `night-light status` too.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompError {
    /// Nobody answers on the socket (the compositor is not running, or is starting, or hung).
    Away(String),
    /// The compositor answered `err ...`.
    Refused(String),
}

impl std::fmt::Display for CompError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompError::Away(s) | CompError::Refused(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for CompError {}

impl CompError {
    pub fn is_away(&self) -> bool {
        matches!(self, CompError::Away(_))
    }
}

#[derive(Clone, Debug)]
pub struct Comp {
    path: PathBuf,
    timeout: Duration,
}

/// The longest reply read (a screen with many outputs is a few kilobytes).
const MAX_REPLY: u64 = 1 << 20;

impl Comp {
    pub fn new(path: impl Into<PathBuf>) -> Comp {
        Comp { path: path.into(), timeout: Duration::from_secs(2) }
    }

    pub fn with_timeout(mut self, t: Duration) -> Comp {
        self.timeout = t;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sends one command and returns what follows `ok ` (empty for a bare `ok`).
    pub fn call(&self, command: &str) -> Result<String, CompError> {
        // the protocol is one command per line: a line break in the text would be a second command
        if command.contains(['\n', '\r']) {
            return Err(CompError::Refused("a command cannot contain a line break".into()));
        }
        let away = |e: &dyn std::fmt::Display| CompError::Away(format!("the compositor does not answer on {}: {e}", self.path.display()));
        let mut s = UnixStream::connect(&self.path).map_err(|e| away(&e))?;
        s.set_read_timeout(Some(self.timeout)).map_err(|e| away(&e))?;
        s.set_write_timeout(Some(self.timeout)).map_err(|e| away(&e))?;
        s.write_all(command.as_bytes()).and_then(|_| s.write_all(b"\n")).map_err(|e| away(&e))?;
        let mut line = String::new();
        BufReader::new(s.take(MAX_REPLY)).read_line(&mut line).map_err(|e| away(&e))?;
        if line.is_empty() {
            return Err(away(&"the connection closed without a reply"));
        }
        let line = line.trim_end();
        if line == "ok" {
            Ok(String::new())
        } else if let Some(rest) = line.strip_prefix("ok ") {
            Ok(rest.to_string())
        } else if let Some(rest) = line.strip_prefix("err") {
            Err(CompError::Refused(rest.trim().to_string()))
        } else {
            Err(CompError::Refused(format!("unexpected reply: {line}")))
        }
    }

    pub fn info(&self) -> Result<Info, CompError> {
        parse_info(&self.call("info")?).map_err(|e| CompError::Refused(format!("cannot read the compositor's `info`: {e}")))
    }

    pub fn night(&self) -> Result<NightHave, CompError> {
        parse_night(&self.call("night-light status")?).map_err(|e| CompError::Refused(format!("cannot read the compositor's night light: {e}")))
    }
}

/// Asks the compositor to read its configuration files again, over its JSON socket (`--ipc-socket`), and returns the options
/// that changed. The compositor watches its `compositor.d` folders by itself, but only the ones that existed when it started, so
/// a service that has just written a file there says so.
///
/// An answer that lists `errors` (the compositor did not like a file) is an error with those messages.
pub fn reload_config(ipc: &Path, timeout: Duration) -> Result<Vec<String>, CompError> {
    let away = |e: &dyn std::fmt::Display| CompError::Away(format!("the compositor does not answer on {}: {e}", ipc.display()));
    let mut s = UnixStream::connect(ipc).map_err(|e| away(&e))?;
    s.set_read_timeout(Some(timeout)).map_err(|e| away(&e))?;
    s.set_write_timeout(Some(timeout)).map_err(|e| away(&e))?;
    s.write_all(b"{\"id\":1,\"cmd\":\"reload-config\",\"args\":{}}\n").map_err(|e| away(&e))?;
    let mut line = String::new();
    BufReader::new(s.take(MAX_REPLY)).read_line(&mut line).map_err(|e| away(&e))?;
    parse_reload(&line).map_err(CompError::Refused)
}

pub fn parse_reload(line: &str) -> Result<Vec<String>, String> {
    let v: Value = serde_json::from_str(line.trim()).map_err(|e| format!("unexpected reply to reload-config: {e}"))?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        let m = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("refused");
        return Err(m.to_string());
    }
    let list = |k: &str| -> Vec<String> { v.pointer(&format!("/result/{k}")).and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default() };
    let errors = list("errors");
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(list("changed"))
}

/// One screen as the compositor lists it (the primary one first).
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub name: String,
    pub make: String,
    pub model: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub scale: f64,
    pub refresh_mhz: u32,
    pub primary: bool,
}

impl Output {
    /// `60`, `59.94`: the refresh rate the way people say it.
    pub fn hz(&self) -> String {
        let hz = f64::from(self.refresh_mhz) / 1000.0;
        if (hz - hz.round()).abs() < 0.005 {
            format!("{}", hz.round() as u32)
        } else {
            format!("{hz:.2}")
        }
    }
}

/// What the compositor says about its night light (`night-light status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NightHave {
    pub mode: String,
    pub kelvin: u32,
    pub start: String,
    pub end: String,
    /// The temperature in effect right now (`None` outside the hours).
    pub active_kelvin: Option<u32>,
}

/// The parts of `info` the services use.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    /// No input for the idle timeout set with `idle-timeout`.
    pub idled: bool,
    /// A lock screen holds the session (`ext-session-lock`).
    pub locked: bool,
    /// An app that is showing something asked for the screen to stay awake.
    pub idle_inhibited: bool,
    pub layout: String,
    pub outputs: Vec<Output>,
}

fn field<'a>(v: &'a Value, k: &str) -> Result<&'a Value, String> {
    v.get(k).ok_or_else(|| format!("no `{k}`"))
}

fn text(v: &Value, k: &str) -> Result<String, String> {
    field(v, k)?.as_str().map(str::to_string).ok_or_else(|| format!("`{k}` is not text"))
}

fn flag(v: &Value, k: &str) -> Result<bool, String> {
    field(v, k)?.as_bool().ok_or_else(|| format!("`{k}` is not true or false"))
}

fn int(v: &Value, k: &str) -> Result<i64, String> {
    field(v, k)?.as_i64().ok_or_else(|| format!("`{k}` is not a whole number"))
}

pub fn parse_outputs(v: &Value) -> Result<Vec<Output>, String> {
    let list = v.as_array().ok_or("the outputs are not a list")?;
    list.iter()
        .enumerate()
        .map(|(i, o)| {
            Ok(Output {
                name: text(o, "name")?,
                make: text(o, "make").unwrap_or_default(),
                model: text(o, "model").unwrap_or_default(),
                x: int(o, "x")? as i32,
                y: int(o, "y")? as i32,
                w: int(o, "width")?.clamp(0, i64::from(u32::MAX)) as u32,
                h: int(o, "height")?.clamp(0, i64::from(u32::MAX)) as u32,
                scale: field(o, "scale")?.as_f64().ok_or("`scale` is not a number")?,
                refresh_mhz: int(o, "refresh_mhz")?.clamp(0, i64::from(u32::MAX)) as u32,
                primary: i == 0,
            })
        })
        .collect()
}

pub fn parse_info(json: &str) -> Result<Info, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(Info {
        idled: flag(&v, "idled")?,
        locked: flag(&v, "locked")?,
        idle_inhibited: flag(&v, "idle_inhibited")?,
        layout: text(&v, "keymap_layout")?,
        outputs: parse_outputs(field(&v, "outputs")?)?,
    })
}

pub fn parse_night(json: &str) -> Result<NightHave, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(NightHave {
        mode: text(&v, "mode")?,
        kelvin: int(&v, "target_kelvin")?.clamp(0, i64::from(u32::MAX)) as u32,
        start: text(&v, "start")?,
        end: text(&v, "end")?,
        active_kelvin: v.get("kelvin").and_then(Value::as_u64).map(|k| k as u32),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use malva_fakes::compositor::FakeCompositor;

    // Captured from the real compositor (headless, v5.6).
    const INFO: &str = r#"{"width":1280,"height":720,"scale":1,"pointer":[640.00,360.00],"pointer_logical":[640.00,360.00],"clients":0,"surfaces":0,"windows":0,"popups":0,"buffers":0,"clipboard":false,"primary":false,"layers":0,"locked":false,"idle_inhibited":false,"idle_inhibitors":0,"active_idle_inhibitors":0,"idled":true,"pointer_constraint":"none","keymap_layout":"us","keymap_generation":1,"keymap_groups":1,"repeat_rate":25,"repeat_delay":600,"work_area":[0,0,1280,720],"output":{"name":"HEADLESS-1","make":"Malva","model":"Virtual output","description":"Malva Virtual output (HEADLESS-1)","mm":[0,0]},"outputs":[{"id":0,"name":"HEADLESS-1","make":"Malva","model":"Virtual output","description":"Malva Virtual output (HEADLESS-1)","x":0,"y":0,"width":1280,"height":720,"logical_width":1280,"logical_height":720,"scale":1,"refresh_mhz":60000,"transform":0,"vrr":false,"mm":[0,0],"work_area":[0,0,1280,720]},{"id":1,"name":"DP-1","make":"Malva","model":"Virtual output","description":"Malva Virtual output (DP-1)","x":1280,"y":0,"width":1280,"height":720,"logical_width":853,"logical_height":480,"scale":1.5,"refresh_mhz":75000,"transform":0,"vrr":false,"mm":[0,0],"work_area":[1280,0,853,480]}],"socket":"wayland-0"}"#;
    const NIGHT: &str = r#"{"mode":"scheduled","target_kelvin":4380,"start":"21:00","end":"07:00","ramp_minutes":30,"clock":"real","time":"10:29","active":false,"kelvin":null}"#;

    #[test]
    fn the_real_info_reply_is_understood() {
        let i = parse_info(INFO).unwrap();
        assert!(i.idled && !i.locked && !i.idle_inhibited);
        assert_eq!(i.layout, "us");
        assert_eq!(i.outputs.len(), 2);
        assert!(i.outputs[0].primary && !i.outputs[1].primary);
        let dp = &i.outputs[1];
        assert_eq!((dp.name.as_str(), dp.x, dp.w, dp.h, dp.scale, dp.refresh_mhz), ("DP-1", 1280, 1280, 720, 1.5, 75_000));
        assert_eq!(i.outputs[0].scale, 1.0, "a whole scale arrives as the number 1");
        assert_eq!(dp.hz(), "75");
    }

    #[test]
    fn the_real_night_light_reply_is_understood() {
        let n = parse_night(NIGHT).unwrap();
        assert_eq!((n.mode.as_str(), n.kelvin, n.start.as_str(), n.end.as_str(), n.active_kelvin), ("scheduled", 4380, "21:00", "07:00", None));
        let on = parse_night(&NIGHT.replace("\"kelvin\":null", "\"kelvin\":3900")).unwrap();
        assert_eq!(on.active_kelvin, Some(3900));
    }

    #[test]
    fn a_reply_that_is_not_what_was_promised_is_an_error_not_a_panic() {
        for bad in ["", "null", "[]", "{}", r#"{"idled":1}"#, r#"{"idled":true,"locked":false,"idle_inhibited":false,"keymap_layout":"us","outputs":[{"name":"x"}]}"#] {
            assert!(parse_info(bad).is_err(), "{bad}");
        }
        assert!(parse_night("{}").is_err());
        assert!(parse_night("nope").is_err());
    }

    #[test]
    fn calls_split_ok_and_err_and_say_when_nobody_answers() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("c.sock");
        let comp = Comp::new(&path);
        assert!(comp.call("ping").unwrap_err().is_away(), "no socket yet");
        let mut fake = FakeCompositor::start(&path);
        assert_eq!(comp.call("ping"), Ok("pong".into()));
        assert_eq!(comp.call("output-remove HEADLESS-1").unwrap_err(), CompError::Refused("invalid output configuration: the last output cannot be removed".into()));
        assert_eq!(comp.call("bogus").unwrap_err(), CompError::Refused("unknown command \"bogus\"".into()));
        assert_eq!(comp.call("output-move HEADLESS-1 0 0"), Ok(String::new()), "a bare ok is an empty answer");
        let i = comp.info().unwrap();
        assert_eq!(i.outputs[0].name, "HEADLESS-1");
        assert_eq!(comp.night().unwrap().mode, "off");
        fake.stop();
        assert!(comp.call("ping").unwrap_err().is_away(), "a crashed compositor is away, not refusing");
    }

    #[test]
    fn the_real_reload_reply_is_understood() {
        // captured from the real compositor
        assert_eq!(parse_reload(r#"{"id":1,"ok":true,"result":{"ok":true,"changed":["input.natural_scroll"],"pending_restart":[],"errors":[]}}"#), Ok(vec!["input.natural_scroll".to_string()]));
        assert_eq!(parse_reload(r#"{"id":1,"ok":true,"result":{"ok":true,"changed":[],"pending_restart":[],"errors":[]}}"#), Ok(vec![]));
        assert_eq!(parse_reload(r#"{"id":1,"ok":true,"result":{"ok":false,"changed":[],"pending_restart":[],"errors":["a.toml:2:1: bad value","b.toml: worse"]}}"#), Err("a.toml:2:1: bad value; b.toml: worse".to_string()));
        assert_eq!(parse_reload(r#"{"id":1,"ok":false,"error":{"code":"denied","message":"not allowed"}}"#), Err("not allowed".to_string()));
        assert!(parse_reload("").is_err() && parse_reload("ok").is_err());
    }

    #[test]
    fn a_reload_goes_over_the_json_socket() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("i.sock");
        assert!(reload_config(&path, Duration::from_secs(1)).unwrap_err().is_away());
        let ipc = malva_fakes::compositor::FakeIpc::start(&path);
        assert_eq!(reload_config(&path, Duration::from_secs(1)), Ok(vec![]));
        assert_eq!(reload_config(&path, Duration::from_secs(1)), Ok(vec![]));
        assert_eq!(ipc.reloads(), 2);
    }

    #[test]
    fn a_line_break_never_reaches_the_socket() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("c.sock");
        let fake = FakeCompositor::start(&path);
        let comp = Comp::new(&path);
        let e = comp.call("keymap us\nquit").unwrap_err();
        assert!(matches!(e, CompError::Refused(_)));
        assert!(fake.commands().is_empty(), "nothing was sent: {:?}", fake.commands());
        assert!(comp.call("a\rb").is_err());
    }
}
