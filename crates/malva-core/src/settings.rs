//! The Malva settings: the list of known keys (their type, range and default) and a client for `malva-settingsd`.
//!
//! The list lives here, not in the daemon, so an app can check a value, read a default or show a settings page without the
//! daemon running. [`Snapshot::from_file`] reads `<config>/malva/settings.conf` directly for the same reason: an app that
//! starts before the daemon (or on a system without it) still gets the person's choices.

use std::collections::BTreeMap;
use std::path::Path;

use crate::conf::Conf;
use crate::ctl::{Client, CtlError, Watch};
use crate::paths::Dirs;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Bool,
    /// One of these words.
    Choice(&'static [&'static str]),
    Int {
        min: i64,
        max: i64,
    },
    Float {
        min: f64,
        max: f64,
    },
    /// `#rrggbb`, or empty for "the default accent".
    Color,
    /// Free text up to this many characters.
    Text(usize),
    /// A time of day, `HH:MM` (24-hour).
    Time,
}

#[derive(Clone, Copy, Debug)]
pub struct Def {
    pub key: &'static str,
    pub kind: Kind,
    pub default: &'static str,
    pub about: &'static str,
}

/// Every setting the Malva apps and services know, grouped by the first part of the key.
pub const SCHEMA: &[Def] = &[
    Def {
        key: "appearance.theme",
        kind: Kind::Choice(&["system", "light", "dark"]),
        default: "system",
        about: "Light or dark; system follows the time of day setting of the session",
    },
    Def { key: "appearance.accent", kind: Kind::Color, default: "", about: "Accent colour as #rrggbb; empty keeps the Malva colour" },
    Def { key: "a11y.reduce-motion", kind: Kind::Bool, default: "false", about: "Fewer and shorter animations" },
    Def { key: "a11y.high-contrast", kind: Kind::Bool, default: "false", about: "Stronger edges and text colours" },
    Def { key: "a11y.reduce-transparency", kind: Kind::Bool, default: "false", about: "Opaque instead of translucent surfaces" },
    Def { key: "a11y.text-scale", kind: Kind::Float { min: 0.75, max: 2.0 }, default: "1", about: "Text size multiplier" },
    Def { key: "locale.clock-24h", kind: Kind::Bool, default: "true", about: "24-hour clock instead of AM/PM" },
    Def {
        key: "locale.first-weekday",
        kind: Kind::Choice(&["mon", "sun", "sat"]),
        default: "mon",
        about: "First day of the week in calendars",
    },
    Def { key: "locale.temperature-unit", kind: Kind::Choice(&["c", "f"]), default: "c", about: "Celsius or Fahrenheit" },
    Def {
        key: "notifications.do-not-disturb",
        kind: Kind::Bool,
        default: "false",
        about: "Hold notifications back (critical ones excepted)",
    },
    Def { key: "notifications.sound", kind: Kind::Bool, default: "true", about: "Play a sound for a new notification" },
    Def {
        key: "session.idle-dim-seconds",
        kind: Kind::Int { min: 0, max: 86_400 },
        default: "300",
        about: "Dim the screen after this many idle seconds; 0 never",
    },
    Def {
        key: "session.idle-lock-seconds",
        kind: Kind::Int { min: 0, max: 86_400 },
        default: "600",
        about: "Lock the screen after this many idle seconds; 0 never",
    },
    Def { key: "session.lock-on-suspend", kind: Kind::Bool, default: "true", about: "Lock when the computer goes to sleep" },
    Def { key: "input.natural-scrolling", kind: Kind::Bool, default: "false", about: "Content follows the fingers" },
    Def { key: "input.tap-to-click", kind: Kind::Bool, default: "true", about: "Tap the touchpad to click" },
    Def { key: "display.night-light", kind: Kind::Bool, default: "false", about: "Warmer colours in the evening" },
    Def {
        key: "display.night-light-warmth",
        kind: Kind::Int { min: 0, max: 100 },
        default: "40",
        about: "How warm night light is, in percent",
    },
    Def {
        key: "session.idle-blank-seconds",
        kind: Kind::Int { min: 0, max: 86_400 },
        default: "0",
        about: "Turn the screen off after this many idle seconds; 0 never",
    },
    Def {
        key: "display.idle-dim-level",
        kind: Kind::Int { min: 0, max: 100 },
        default: "30",
        about: "Backlight while the screen is dimmed, in percent of what it was",
    },
    Def { key: "display.night-light-from", kind: Kind::Time, default: "21:00", about: "Night light starts at this time" },
    Def { key: "display.night-light-to", kind: Kind::Time, default: "07:00", about: "Night light ends at this time" },
    Def { key: "media.automount", kind: Kind::Bool, default: "true", about: "Mount USB drives and memory cards when they are plugged in (malva-mountd)" },
    Def {
        key: "power.profile",
        kind: Kind::Choice(&["power-saver", "balanced", "performance"]),
        default: "balanced",
        about: "Power mode (malva-powerd, through power-profiles-daemon)",
    },
    Def {
        key: "power.low-battery-percent",
        kind: Kind::Int { min: 5, max: 50 },
        default: "15",
        about: "Warn when the battery falls to this percent",
    },
    Def {
        key: "power.critical-percent",
        kind: Kind::Int { min: 1, max: 20 },
        default: "5",
        about: "Take the critical action when the battery falls to this percent",
    },
    Def {
        key: "power.critical-action",
        kind: Kind::Choice(&["none", "suspend", "hibernate", "poweroff"]),
        default: "hibernate",
        about: "What to do at the critical battery level (poweroff when hibernate is not possible)",
    },
    Def {
        key: "power.lid-close-action",
        kind: Kind::Choice(&["none", "lock", "suspend", "hibernate"]),
        default: "suspend",
        about: "Closing the lid on battery",
    },
    Def {
        key: "power.lid-close-action-ac",
        kind: Kind::Choice(&["none", "lock", "suspend", "hibernate"]),
        default: "suspend",
        about: "Closing the lid on mains power",
    },
    Def {
        key: "power.sleep-on-battery-minutes",
        kind: Kind::Int { min: 0, max: 1440 },
        default: "15",
        about: "Suspend after this many idle minutes on battery; 0 never",
    },
    Def {
        key: "power.sleep-on-ac-minutes",
        kind: Kind::Int { min: 0, max: 1440 },
        default: "0",
        about: "Suspend after this many idle minutes on mains power; 0 never",
    },
    Def { key: "sound.overamplification", kind: Kind::Bool, default: "false", about: "Let the volume go above 100 percent" },
    Def {
        key: "input.pointer-speed",
        kind: Kind::Float { min: -1.0, max: 1.0 },
        default: "0",
        about: "Pointer speed, -1 slowest to 1 fastest",
    },
    Def { key: "input.left-handed", kind: Kind::Bool, default: "false", about: "Swap the primary and secondary mouse buttons" },
    Def {
        key: "input.keyboard-layout",
        kind: Kind::Text(32),
        default: "us",
        about: "Keyboard layout (an xkb layout name such as us, gb, de, fr)",
    },
    Def {
        key: "sound.alarm-sound",
        kind: Kind::Text(512),
        default: "",
        about: "Sound file for alarms and timers; empty uses the built-in one",
    },
    Def { key: "privacy.clipboard-history", kind: Kind::Bool, default: "true", about: "Keep a history of copied text (malva-clipd)" },
    Def { key: "privacy.search-index", kind: Kind::Bool, default: "true", about: "Index file names for search (malva-searchd)" },
    Def {
        key: "files.trash-retention-days",
        kind: Kind::Int { min: 0, max: 3650 },
        default: "30",
        about: "Delete trashed items after this many days; 0 keeps them",
    },
    Def {
        key: "files.trash-max-mb",
        kind: Kind::Int { min: 0, max: 10_000_000 },
        default: "0",
        about: "Keep the trash under this size; 0 for no limit",
    },
    Def {
        key: "files.thumbnails",
        kind: Kind::Bool,
        default: "true",
        about: "Make thumbnails of pictures for the Files app (malva-thumbd)",
    },
];

/// The longest value of a free-form `x.` key.
pub const FREEFORM_MAX: usize = 4096;

pub fn lookup(key: &str) -> Option<&'static Def> {
    SCHEMA.iter().find(|d| d.key == key)
}

/// A key is lower-case words joined by dots: `appearance.theme`, `x.malva-clock.last-city`.
pub fn valid_key(key: &str) -> bool {
    if key.is_empty() || key.len() > 64 || !key.contains('.') {
        return false;
    }
    key.split('.').all(|part| {
        let mut c = part.chars();
        c.next().is_some_and(|f| f.is_ascii_lowercase() || f.is_ascii_digit())
            && part.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    })
}

/// `x.<app>.<name>`: a key an app can keep for itself without a place in [`SCHEMA`].
pub fn is_freeform(key: &str) -> bool {
    key.starts_with("x.") && key.matches('.').count() >= 2 && valid_key(key)
}

fn truth(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// `H:MM` or `HH:MM` as (hour, minute).
pub fn parse_time(v: &str) -> Option<(u32, u32)> {
    let (h, m) = v.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 || !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

impl Kind {
    /// The value in its one standard spelling, or what is wrong with it.
    pub fn normalise(&self, raw: &str) -> Result<String, String> {
        let v = raw.trim();
        match *self {
            Kind::Bool => truth(v).map(|b| b.to_string()).ok_or_else(|| format!("`{v}` is not true or false")),
            Kind::Choice(words) => {
                let l = v.to_ascii_lowercase();
                words.contains(&l.as_str()).then_some(l).ok_or_else(|| format!("`{v}` is not one of {}", words.join(", ")))
            }
            Kind::Int { min, max } => {
                let n: i64 = v.parse().map_err(|_| format!("`{v}` is not a whole number"))?;
                if (min..=max).contains(&n) {
                    Ok(n.to_string())
                } else {
                    Err(format!("{n} is outside {min}..{max}"))
                }
            }
            Kind::Float { min, max } => {
                let n: f64 = v.parse().map_err(|_| format!("`{v}` is not a number"))?;
                if !n.is_finite() || n < min || n > max {
                    return Err(format!("{v} is outside {min}..{max}"));
                }
                Ok(format!("{n}"))
            }
            Kind::Color => {
                if v.is_empty() {
                    return Ok(String::new());
                }
                let hex = v.strip_prefix('#').unwrap_or(v);
                if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    Ok(format!("#{}", hex.to_ascii_lowercase()))
                } else {
                    Err(format!("`{v}` is not a colour like #aa3388"))
                }
            }
            Kind::Time => parse_time(v).map(|(h, m)| format!("{h:02}:{m:02}")).ok_or_else(|| format!("`{v}` is not a time like 21:30")),
            Kind::Text(max) => {
                if v.chars().any(char::is_control) {
                    return Err("text cannot contain control characters".into());
                }
                if v.chars().count() > max {
                    return Err(format!("text is longer than {max} characters"));
                }
                Ok(v.to_string())
            }
        }
    }

    /// `bool`, `choice:a|b`, `int:0..10`, `float:0.5..2`, `color`, `text:512`: how `schema` shows a type.
    pub fn describe(&self) -> String {
        match *self {
            Kind::Bool => "bool".into(),
            Kind::Choice(w) => format!("choice:{}", w.join("|")),
            Kind::Int { min, max } => format!("int:{min}..{max}"),
            Kind::Float { min, max } => format!("float:{min}..{max}"),
            Kind::Color => "color".into(),
            Kind::Text(n) => format!("text:{n}"),
            Kind::Time => "time".into(),
        }
    }
}

/// Checks `value` for `key`: known keys by their type, `x.` keys as text. Returns the value to store.
pub fn check(key: &str, value: &str) -> Result<String, String> {
    if let Some(d) = lookup(key) {
        return d.kind.normalise(value);
    }
    if is_freeform(key) {
        return Kind::Text(FREEFORM_MAX).normalise(value);
    }
    if valid_key(key) {
        Err(format!("unknown setting `{key}` (app settings must start with `x.<app>.`)"))
    } else {
        Err(format!("`{key}` is not a setting name"))
    }
}

/// The standard default of `key`.
pub fn default_of(key: &str) -> Option<&'static str> {
    lookup(key).map(|d| d.default)
}

/// Every setting with the person's choices applied over the defaults, read from the file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    values: BTreeMap<String, String>,
}

impl Snapshot {
    /// Reads `settings.conf` under `dirs` (a missing file gives the defaults). Values that do not check are ignored.
    pub fn from_file(path: &Path) -> Snapshot {
        Snapshot::from_conf(&Conf::load(path))
    }

    /// The same from the text of a settings file.
    pub fn parse(text: &str) -> Snapshot {
        Snapshot::from_conf(&Conf::parse(text))
    }

    fn from_conf(conf: &Conf) -> Snapshot {
        let mut values: BTreeMap<String, String> = SCHEMA.iter().map(|d| (d.key.to_string(), d.default.to_string())).collect();
        for key in conf.keys() {
            if let Some(Ok(v)) = conf.get(key).map(|v| check(key, v)) {
                values.insert(key.to_string(), v);
            }
        }
        Snapshot { values }
    }

    pub fn from_dirs(dirs: &Dirs) -> Snapshot {
        Snapshot::from_file(&settings_file(dirs))
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    pub fn bool(&self, key: &str) -> bool {
        self.get(key).and_then(truth).unwrap_or(false)
    }

    pub fn int(&self, key: &str) -> i64 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    pub fn float(&self, key: &str) -> f64 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(0.0)
    }
}

/// `<config>/malva/settings.conf`.
pub fn settings_file(dirs: &Dirs) -> std::path::PathBuf {
    dirs.config_file("settings.conf")
}

/// The client for `malva-settingsd`.
#[derive(Clone, Debug)]
pub struct Settings {
    ctl: Client,
}

impl Settings {
    pub fn connect(dirs: &Dirs) -> Settings {
        Settings { ctl: Client::at(dirs, "settingsd") }
    }

    pub fn get(&self, key: &str) -> Result<String, CtlError> {
        self.ctl.call_one("get", &[key])
    }

    pub fn get_bool(&self, key: &str) -> Result<bool, CtlError> {
        self.get(key).map(|v| v == "true")
    }

    /// Stores `value` (checked by the daemon) and returns what was stored.
    pub fn set(&self, key: &str, value: &str) -> Result<String, CtlError> {
        self.ctl.call_one("set", &[key, value])
    }

    pub fn reset(&self, key: &str) -> Result<(), CtlError> {
        self.ctl.call("reset", &[key]).map(|_| ())
    }

    /// `(key, value)` for every setting whose key starts with `prefix`.
    pub fn list(&self, prefix: &str) -> Result<Vec<(String, String)>, CtlError> {
        Ok(self
            .ctl
            .call("list", &[prefix])?
            .into_iter()
            .filter_map(|r| match r.as_slice() {
                [k, v, ..] => Some((k.clone(), v.clone())),
                _ => None,
            })
            .collect())
    }

    /// An event stream: first the current value of every matching key, then every change, as `[key, value]`.
    pub fn watch(&self, prefix: &str) -> Result<Watch, CtlError> {
        self.ctl.watch("watch", &[prefix])
    }
}

/// Sends on `poke` each time a setting under one of `prefixes` changes (one thread per prefix, following settingsd's `watch`).
/// While settingsd is not running the threads try again every three seconds; a daemon that also polls `settings.conf` keeps
/// working in the meantime. The threads end when the receiving side of `poke` is gone.
pub fn follow(dirs: &Dirs, prefixes: &[&str], poke: std::sync::mpsc::Sender<()>) -> std::io::Result<()> {
    for prefix in prefixes {
        let (dirs, prefix, poke) = (dirs.clone(), prefix.to_string(), poke.clone());
        std::thread::Builder::new().name(format!("settings-watch-{prefix}")).spawn(move || loop {
            if let Ok(mut w) = Settings::connect(&dirs).watch(&prefix) {
                while let Ok(Some(_)) = w.next_event(None) {
                    if poke.send(()).is_err() {
                        return;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(3));
            if poke.send(()).is_err() {
                return;
            }
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_passes_its_own_check_and_keys_are_unique() {
        let mut seen = Vec::new();
        for d in SCHEMA {
            assert!(valid_key(d.key), "{}", d.key);
            assert_eq!(d.kind.normalise(d.default).as_deref(), Ok(d.default), "{}", d.key);
            assert!(!seen.contains(&d.key), "duplicate {}", d.key);
            seen.push(d.key);
        }
    }

    #[test]
    fn values_are_checked_and_normalised() {
        assert_eq!(check("a11y.reduce-motion", " Yes "), Ok("true".into()));
        assert_eq!(check("appearance.theme", "DARK"), Ok("dark".into()));
        assert!(check("appearance.theme", "blue").unwrap_err().contains("not one of"));
        assert_eq!(check("session.idle-dim-seconds", "120"), Ok("120".into()));
        assert!(check("session.idle-dim-seconds", "-1").is_err());
        assert!(check("session.idle-dim-seconds", "9999999").is_err());
        assert!(check("session.idle-dim-seconds", "1.5").is_err());
        assert_eq!(check("a11y.text-scale", "1.50"), Ok("1.5".into()));
        assert!(check("a11y.text-scale", "NaN").is_err());
        assert!(check("a11y.text-scale", "3").is_err());
        assert_eq!(check("appearance.accent", "AA3388"), Ok("#aa3388".into()));
        assert_eq!(check("appearance.accent", ""), Ok(String::new()));
        assert!(check("appearance.accent", "#12345").is_err());
        assert!(check("sound.alarm-sound", "a\nb").is_err());
    }

    #[test]
    fn app_keys_need_the_x_namespace() {
        assert_eq!(check("x.malva-clock.last-city", "Oslo"), Ok("Oslo".into()));
        assert!(check("x.malva-clock", "v").unwrap_err().contains("unknown setting"));
        assert!(check("nope.key", "v").unwrap_err().contains("unknown setting"));
        assert!(check("Bad Key", "v").unwrap_err().contains("not a setting name"));
        assert!(!valid_key("a..b") && !valid_key(".a") && !valid_key("nodot") && !valid_key("a.B"));
        assert!(!valid_key(&format!("a.{}", "b".repeat(70))));
    }

    #[test]
    fn the_snapshot_applies_the_file_over_the_defaults() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("settings.conf");
        std::fs::write(&p, "a11y.reduce-motion = on\nappearance.theme = purple\nx.app.note = hi\nlocale.first-weekday = sun\n").unwrap();
        let s = Snapshot::from_file(&p);
        assert!(s.bool("a11y.reduce-motion"));
        assert_eq!(s.get("appearance.theme"), Some("system"), "a bad value falls back");
        assert_eq!(s.get("x.app.note"), Some("hi"));
        assert_eq!(s.get("locale.first-weekday"), Some("sun"));
        assert_eq!(s.int("session.idle-dim-seconds"), 300);
        assert!((s.float("a11y.text-scale") - 1.0).abs() < 1e-9);
        let none = Snapshot::from_file(&d.path().join("missing.conf"));
        assert_eq!(none.get("appearance.theme"), Some("system"));
    }
}

#[cfg(test)]
mod time_tests {
    use super::*;

    #[test]
    fn times_are_normalised() {
        assert_eq!(check("display.night-light-from", "7:05"), Ok("07:05".into()));
        assert_eq!(check("display.night-light-to", " 21:30 "), Ok("21:30".into()));
        for bad in ["24:00", "12:60", "12", "12:5", "ab:cd", "", "1:2:3", "-1:00"] {
            assert!(check("display.night-light-from", bad).is_err(), "{bad}");
        }
        assert_eq!(parse_time("0:00"), Some((0, 0)));
        assert_eq!(parse_time("23:59"), Some((23, 59)));
    }
}
