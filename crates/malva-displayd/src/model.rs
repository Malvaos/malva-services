//! The parts of the display service that are only arithmetic and comparison: which backlight to use, percent against raw
//! levels, what a dimmed screen is restored to, what the compositor should be told for the night light, the pointer settings
//! file, which saved screen layout to put back, and what changed between two readings.

pub use malva_comp::{NightHave, Output};
use malva_core::settings::Snapshot;

/// The lowest brightness the `brightness` verb will set, in percent: a screen that is turned fully black by a slip cannot be
/// turned up again by someone who cannot see it. Dimming and blanking are separate, and are undone by `restore`.
pub const MIN_PERCENT: u32 = 1;

// ---------------------------------------------------------------------------------------------------------------- lights

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BlKind {
    /// ACPI's own control, the one the firmware means for the user.
    Firmware,
    Platform,
    /// The raw hardware register (`intel_backlight`, `amdgpu_bl0`).
    Raw,
}

impl BlKind {
    /// The `type` file of a backlight; anything unknown counts as raw.
    pub fn parse(s: &str) -> BlKind {
        match s.trim() {
            "firmware" => BlKind::Firmware,
            "platform" => BlKind::Platform,
            _ => BlKind::Raw,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            BlKind::Firmware => "firmware",
            BlKind::Platform => "platform",
            BlKind::Raw => "raw",
        }
    }
}

/// A screen backlight or a keyboard backlight, as sysfs shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Light {
    /// `backlight` or `leds`.
    pub subsystem: String,
    pub name: String,
    pub kind: BlKind,
    pub max: u32,
    pub raw: u32,
}

impl Light {
    pub fn percent(&self) -> u32 {
        percent_of(self.raw, self.max)
    }
}

/// The backlight a machine's brightness keys mean: firmware, then platform, then raw (what systemd's `systemd-backlight` does
/// too); the first by name among equals. A device that cannot change (`max_brightness` 0) is never chosen.
pub fn pick_backlight(devs: &[Light]) -> Option<&Light> {
    devs.iter().filter(|d| d.max > 0).min_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)))
}

/// Percent of the range: 0 only for a raw level of 0, otherwise at least 1 (a dim but lit screen is not "0 percent").
pub fn percent_of(raw: u32, max: u32) -> u32 {
    if max == 0 || raw == 0 {
        return 0;
    }
    ((u64::from(raw.min(max)) * 100 + u64::from(max) / 2) / u64::from(max)).clamp(1, 100) as u32
}

/// The raw level for a percent: 0 for 0, otherwise at least 1 and at most `max`.
pub fn raw_for(percent: u32, max: u32) -> u32 {
    if percent == 0 || max == 0 {
        return 0;
    }
    ((u64::from(percent.min(100)) * u64::from(max) + 50) / 100).clamp(1, u64::from(max)) as u32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Set(u32),
    Up(u32),
    Down(u32),
}

/// `N`, `+N` or `-N` (whole percent).
pub fn parse_change(arg: &str) -> Result<Change, String> {
    let bad = || format!("`{arg}` is not a percent: use 40, +10 or -10");
    let (sign, digits) = match arg.as_bytes().first() {
        Some(b'+') => (1, &arg[1..]),
        Some(b'-') => (-1, &arg[1..]),
        _ => (0, arg),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.len() > 4 {
        return Err(bad());
    }
    let n: u32 = digits.parse().map_err(|_| bad())?;
    Ok(match sign {
        1 => Change::Up(n),
        -1 => Change::Down(n),
        _ => Change::Set(n),
    })
}

/// The raw level `change` leads to. `floor` is the lowest percent allowed (1 for the screen, 0 for a keyboard light).
///
/// A step always moves at least one level when it can, so a 5 percent step on a keyboard light with three levels is not a
/// step that does nothing.
pub fn target_raw(light: &Light, change: Change, floor: u32) -> Result<u32, String> {
    let max = light.max;
    let lowest = raw_for(floor, max);
    match change {
        Change::Set(p) => {
            if p > 100 {
                return Err("the highest brightness is 100 percent".into());
            }
            if p < floor {
                return Err(format!("the lowest brightness is {floor} percent, so the screen is never turned black by a slip"));
            }
            Ok(raw_for(p, max))
        }
        Change::Up(n) | Change::Down(n) => {
            let up = matches!(change, Change::Up(_));
            let cur = percent_of(light.raw, max);
            let p = if up { cur.saturating_add(n).min(100) } else { cur.saturating_sub(n).max(floor) };
            let mut raw = raw_for(p, max).max(lowest);
            if n > 0 && raw == light.raw {
                if up && light.raw < max {
                    raw = light.raw + 1;
                } else if !up && light.raw > lowest {
                    raw = light.raw - 1;
                }
            }
            Ok(raw)
        }
    }
}

/// The message when neither logind nor a direct write could set the level.
pub fn explain_write_failure(device: &str, logind: &str, direct: &str) -> String {
    format!("cannot change the brightness of {device}: the login service said \"{logind}\", and writing the level directly failed too ({direct})")
}

// ----------------------------------------------------------------------------------------------------------------- dimming

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dimmed {
    #[default]
    No,
    Dim,
    Blank,
}

impl Dimmed {
    pub fn name(self) -> &'static str {
        match self {
            Dimmed::No => "no",
            Dimmed::Dim => "dim",
            Dimmed::Blank => "blank",
        }
    }
}

/// What `dim` or `blank` changed, kept so `restore` can put it back (and so can a restarted daemon).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub device: String,
    /// The level before.
    pub raw: u32,
    /// The level the daemon set; if the screen is at some other level when it is restored, somebody changed it meanwhile.
    pub set: u32,
    pub blank: bool,
}

impl Saved {
    pub fn render(&self) -> String {
        format!("device={}\nraw={}\nset={}\nblank={}\n", self.device, self.raw, self.set, self.blank)
    }

    pub fn parse(text: &str) -> Option<Saved> {
        let c = malva_core::conf::Conf::parse(text);
        Some(Saved {
            device: c.get("device").filter(|d| !d.is_empty() && !d.contains('/'))?.to_string(),
            raw: c.get("raw")?.parse().ok()?,
            set: c.get("set")?.parse().ok()?,
            blank: c.get("blank")? == "true",
        })
    }

    pub fn dimmed(&self) -> Dimmed {
        if self.blank {
            Dimmed::Blank
        } else {
            Dimmed::Dim
        }
    }
}

/// The level of a dimmed screen: `level` percent of what it was, never fully dark (that is what `blank` is for).
pub fn dim_raw(raw: u32, level: u32) -> u32 {
    ((u64::from(raw) * u64::from(level.min(100)) + 50) / 100).max(1) as u32
}

/// Whether `restore` puts the saved level back: only when the screen is still where the daemon left it. A person who changed
/// the brightness (with a key, or the slider) while the screen was dim keeps what they chose.
pub fn restore_to(saved: &Saved, current_raw: u32) -> Option<u32> {
    (current_raw == saved.set).then_some(saved.raw)
}

// ------------------------------------------------------------------------------------------------------------ night light

/// The colour temperature for a warmth setting: 0 percent is a faint warmth (5500 K), 100 percent a strong one (2700 K).
pub fn kelvin_for_warmth(warmth: i64) -> u32 {
    (5500 - warmth.clamp(0, 100) * 28) as u32
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NightWant {
    pub on: bool,
    pub kelvin: u32,
    pub from: String,
    pub to: String,
}

pub fn night_want(s: &Snapshot) -> NightWant {
    NightWant {
        on: s.bool("display.night-light"),
        kelvin: kelvin_for_warmth(s.int("display.night-light-warmth")),
        from: s.get("display.night-light-from").unwrap_or("21:00").to_string(),
        to: s.get("display.night-light-to").unwrap_or("07:00").to_string(),
    }
}

/// The commands that make the compositor's night light what the settings say; none when it already is. The temperature and
/// the hours come first and the mode last, so the screen never turns warm with the old values.
pub fn night_commands(want: &NightWant, have: &NightHave) -> Vec<String> {
    if !want.on {
        return if have.mode == "off" { Vec::new() } else { vec!["night-light mode off".into()] };
    }
    let mut v = Vec::new();
    if have.kelvin != want.kelvin {
        v.push(format!("night-light kelvin {}", want.kelvin));
    }
    if have.start != want.from || have.end != want.to {
        v.push(format!("night-light schedule {} {}", want.from, want.to));
    }
    if have.mode != "scheduled" {
        v.push("night-light mode scheduled".into());
    }
    v
}

// ------------------------------------------------------------------------------------------------------- pointer, keyboard

/// The compositor's drop-in file for the pointer settings. The compositor reads `compositor.d/*.toml` in the person's
/// configuration folder and loads changes by itself.
pub fn input_dropin(s: &Snapshot) -> String {
    let speed = s.float("input.pointer-speed").clamp(-1.0, 1.0);
    format!(
        "# Written by malva-displayd from the Malva settings (Settings > Mouse and touchpad). Change the settings, not this file.\n\
         [input]\n\
         natural_scroll = {}\n\
         tap = {}\n\
         left_handed = {}\n\
         pointer_speed = {:.2}\n",
        s.bool("input.natural-scrolling"),
        s.bool("input.tap-to-click"),
        s.bool("input.left-handed"),
        if speed == 0.0 { 0.0 } else { speed },
    )
}

/// A layout name the compositor's `keymap` command may be given: letters, digits, `_`, `-` and `,` (for several layouts). The
/// command line is split at spaces, so anything else could become a second command.
pub fn valid_layout(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b','))
}

// ------------------------------------------------------------------------------------------------------------------ outputs

/// `1920x1080`.
pub fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let bad = || format!("`{s}` is not a size like 1920x1080");
    let (w, h) = s.split_once('x').ok_or_else(bad)?;
    let (w, h): (u32, u32) = (w.parse().map_err(|_| bad())?, h.parse().map_err(|_| bad())?);
    if !(1..=16_384).contains(&w) || !(1..=16_384).contains(&h) {
        return Err(bad());
    }
    Ok((w, h))
}

/// A scale from 0.5 to 8, as the compositor allows.
pub fn parse_scale(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| format!("`{s}` is not a scale like 1, 1.25 or 2"))?;
    if !(0.5..=8.0).contains(&v) {
        return Err(format!("the scale must be between 0.5 and 8, not {s}"));
    }
    Ok(v)
}

/// A refresh rate in hertz (`60`, `59.94`) as the millihertz the compositor takes.
pub fn parse_refresh(s: &str) -> Result<u32, String> {
    let v: f64 = s.parse().map_err(|_| format!("`{s}` is not a refresh rate in hertz, such as 60 or 59.94"))?;
    if !(1.0..=1000.0).contains(&v) {
        return Err(format!("a refresh rate of {s} Hz is out of range"));
    }
    Ok((v * 1000.0).round() as u32)
}

/// One output's saved screen settings, kept between runs so a display that is plugged in again gets its settings back.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedOutput {
    pub name: String,
    pub w: u32,
    pub h: u32,
    pub scale: f64,
    pub refresh_mhz: u32,
    pub x: i32,
    pub y: i32,
}

impl SavedOutput {
    pub fn from(o: &Output) -> SavedOutput {
        SavedOutput { name: o.name.clone(), w: o.w, h: o.h, scale: o.scale, refresh_mhz: o.refresh_mhz, x: o.x, y: o.y }
    }

    fn line(&self) -> String {
        format!("{} {} {} {} {} {} {}", self.name, self.w, self.h, self.scale, self.refresh_mhz, self.x, self.y)
    }

    fn parse(line: &str) -> Option<SavedOutput> {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() != 7 {
            return None;
        }
        Some(SavedOutput { name: f[0].to_string(), w: f[1].parse().ok()?, h: f[2].parse().ok()?, scale: f[3].parse().ok()?, refresh_mhz: f[4].parse().ok()?, x: f[5].parse().ok()?, y: f[6].parse().ok()? })
    }
}

/// At most this many displays are remembered (the oldest are forgotten first).
pub const MAX_SAVED_OUTPUTS: usize = 32;

pub fn render_saved_outputs(v: &[SavedOutput]) -> String {
    let skip = v.len().saturating_sub(MAX_SAVED_OUTPUTS);
    v.iter().skip(skip).map(|o| o.line() + "\n").collect()
}

/// Reads the file back; a line that is not understood (or a name that could hide a command) is dropped.
pub fn parse_saved_outputs(text: &str) -> Vec<SavedOutput> {
    text.lines().filter_map(SavedOutput::parse).filter(|o| valid_output_name(&o.name)).collect()
}

fn valid_output_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_graphic())
}

/// Replaces (or adds) the entry for `o`, last.
pub fn remember(saved: &mut Vec<SavedOutput>, o: &Output) {
    saved.retain(|s| s.name != o.name);
    saved.push(SavedOutput::from(o));
}

/// The commands that put a display that has just appeared back the way it was. Only a display that was not there in the last
/// reading is touched, and only where it differs: a person who changes a setting afterwards is not fought.
pub fn restore_plan(saved: &[SavedOutput], before: &[Output], now: &[Output]) -> Vec<String> {
    let mut v = Vec::new();
    for o in now.iter().filter(|o| !before.iter().any(|b| b.name == o.name)) {
        let Some(s) = saved.iter().find(|s| s.name == o.name) else { continue };
        if !SavedOutput::from(o).same_mode(s) {
            v.push(format!("output-mode {} {} {} {} {}", o.name, s.w, s.h, s.scale, s.refresh_mhz));
        }
        if (o.x, o.y) != (s.x, s.y) {
            v.push(format!("output-move {} {} {}", o.name, s.x, s.y));
        }
    }
    v
}

impl SavedOutput {
    fn same_mode(&self, s: &SavedOutput) -> bool {
        self.w == s.w && self.h == s.h && (self.scale - s.scale).abs() < 0.001 && self.refresh_mhz == s.refresh_mhz
    }
}

// ------------------------------------------------------------------------------------------------------------------ state

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplayState {
    pub backlight: Option<Light>,
    pub dimmed: Dimmed,
    pub kbd: Option<Light>,
    /// The compositor answered on its control socket.
    pub comp: bool,
    pub outputs: Vec<Output>,
    pub layout: String,
    pub night: Option<NightHave>,
}

fn pct(l: &Option<Light>) -> String {
    l.as_ref().map(|l| l.percent().to_string()).unwrap_or_else(|| "none".into())
}

impl DisplayState {
    fn night_fields(&self) -> (String, String) {
        match &self.night {
            Some(n) => (if n.mode == "off" { "off" } else { "on" }.into(), n.kelvin.to_string()),
            None => ("off".into(), "-".into()),
        }
    }

    /// What a new watcher is told first.
    pub fn snapshot_events(&self) -> Vec<Vec<String>> {
        use malva_bus::event;
        let (on, k) = self.night_fields();
        let mut v = vec![
            event("brightness", &[&pct(&self.backlight)]),
            event("dimmed", &[self.dimmed.name()]),
            event("kbd", &[&pct(&self.kbd)]),
            event("compositor", &[if self.comp { "yes" } else { "no" }]),
        ];
        if self.comp {
            v.push(event("layout", &[&self.layout]));
            v.push(event("night-light", &[&on, &k]));
            v.push(event("outputs", &[&self.outputs.len().to_string()]));
        }
        v
    }
}

/// What changed from `old` to `new`, as `watch` events. While the compositor is away there is one `compositor no` and nothing
/// about its outputs (they did not "leave one by one").
pub fn diff(old: &DisplayState, new: &DisplayState) -> Vec<Vec<String>> {
    use malva_bus::event;
    let mut v = Vec::new();
    if pct(&old.backlight) != pct(&new.backlight) {
        v.push(event("brightness", &[&pct(&new.backlight)]));
    }
    if old.dimmed != new.dimmed {
        v.push(event("dimmed", &[new.dimmed.name()]));
    }
    if pct(&old.kbd) != pct(&new.kbd) {
        v.push(event("kbd", &[&pct(&new.kbd)]));
    }
    if old.comp != new.comp {
        v.push(event("compositor", &[if new.comp { "yes" } else { "no" }]));
    }
    if !new.comp {
        return v;
    }
    if !old.comp {
        // it just came back: say how it stands, once
        v.push(event("layout", &[&new.layout]));
        let (on, k) = new.night_fields();
        v.push(event("night-light", &[&on, &k]));
        v.push(event("outputs", &[&new.outputs.len().to_string()]));
        return v;
    }
    if old.layout != new.layout {
        v.push(event("layout", &[&new.layout]));
    }
    if old.night_fields() != new.night_fields() {
        let (on, k) = new.night_fields();
        v.push(event("night-light", &[&on, &k]));
    }
    for o in &new.outputs {
        match old.outputs.iter().find(|p| p.name == o.name) {
            None => v.push(event("output-added", &[&o.name])),
            Some(p) if p != o => v.push(event("output-changed", &[&o.name])),
            Some(_) => {}
        }
    }
    for p in &old.outputs {
        if !new.outputs.iter().any(|o| o.name == p.name) {
            v.push(event("output-removed", &[&p.name]));
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn light(kind: BlKind, name: &str, max: u32, raw: u32) -> Light {
        Light { subsystem: "backlight".into(), name: name.into(), kind, max, raw }
    }

    fn snap(pairs: &[(&str, &str)]) -> Snapshot {
        Snapshot::parse(&pairs.iter().map(|(k, v)| format!("{k} = {v}\n")).collect::<String>())
    }

    #[test]
    fn the_firmware_backlight_wins_then_platform_then_raw() {
        let devs = vec![light(BlKind::Raw, "intel_backlight", 1000, 500), light(BlKind::Platform, "acpi_video0", 10, 5), light(BlKind::Firmware, "acpi_video1", 10, 5)];
        assert_eq!(pick_backlight(&devs).unwrap().name, "acpi_video1");
        assert_eq!(pick_backlight(&devs[..2]).unwrap().name, "acpi_video0");
        assert_eq!(pick_backlight(&devs[..1]).unwrap().name, "intel_backlight");
        assert!(pick_backlight(&[]).is_none());
        // among equals the name decides, and a device with nothing to change is skipped
        let tie = vec![light(BlKind::Raw, "b", 100, 1), light(BlKind::Raw, "a", 100, 1), light(BlKind::Firmware, "dead", 0, 0)];
        assert_eq!(pick_backlight(&tie).unwrap().name, "a");
        assert_eq!(BlKind::parse("firmware\n"), BlKind::Firmware);
        assert_eq!(BlKind::parse("what"), BlKind::Raw);
    }

    #[test]
    fn percent_and_raw_round_trip_and_never_show_a_lit_screen_as_zero() {
        assert_eq!(percent_of(0, 255), 0);
        assert_eq!(percent_of(1, 1000), 1, "lit is at least 1 percent");
        assert_eq!(percent_of(255, 255), 100);
        assert_eq!(percent_of(128, 255), 50);
        assert_eq!(percent_of(999, 100), 100, "a raw level above max is max");
        assert_eq!(raw_for(0, 255), 0);
        assert_eq!(raw_for(1, 7), 1, "1 percent of a 7-level light is still lit");
        assert_eq!(raw_for(100, 255), 255);
        assert_eq!(raw_for(50, 255), 128);
        for max in [3u32, 7, 10, 100, 255, 937, 96_000] {
            for p in 1..=100u32 {
                let raw = raw_for(p, max);
                assert!((1..=max).contains(&raw), "max {max} percent {p}");
                assert!(percent_of(raw, max).abs_diff(p) <= 100 / max.max(1) + 1, "max {max} percent {p} raw {raw}");
            }
        }
    }

    #[test]
    fn changes_parse_and_refuse_nonsense() {
        assert_eq!(parse_change("40"), Ok(Change::Set(40)));
        assert_eq!(parse_change("+10"), Ok(Change::Up(10)));
        assert_eq!(parse_change("-5"), Ok(Change::Down(5)));
        for bad in ["", "+", "-", "4.5", "1e2", "abc", "++5", "--5", " 5", "5 ", "100000", "+-3"] {
            assert!(parse_change(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_screen_never_goes_black_by_a_brightness_command() {
        let l = light(BlKind::Raw, "bl", 1000, 500);
        assert!(target_raw(&l, Change::Set(0), MIN_PERCENT).is_err());
        assert_eq!(target_raw(&l, Change::Set(1), MIN_PERCENT), Ok(10));
        assert!(target_raw(&l, Change::Set(101), MIN_PERCENT).is_err());
        assert_eq!(target_raw(&l, Change::Down(500), MIN_PERCENT), Ok(10), "stepping down stops at 1 percent");
        assert_eq!(target_raw(&l, Change::Up(500), MIN_PERCENT), Ok(1000));
        // a keyboard light may go off
        let k = light(BlKind::Raw, "kbd", 3, 1);
        assert_eq!(target_raw(&k, Change::Set(0), 0), Ok(0));
        assert_eq!(target_raw(&k, Change::Down(100), 0), Ok(0));
    }

    #[test]
    fn a_step_moves_at_least_one_level_when_it_can() {
        // three levels: a 5 percent step would round to where it is
        let k = light(BlKind::Raw, "kbd", 3, 1);
        assert_eq!(target_raw(&k, Change::Up(5), 0), Ok(2));
        assert_eq!(target_raw(&k, Change::Down(5), 0), Ok(0));
        let top = light(BlKind::Raw, "kbd", 3, 3);
        assert_eq!(target_raw(&top, Change::Up(5), 0), Ok(3), "nowhere to go");
        let off = light(BlKind::Raw, "kbd", 3, 0);
        assert_eq!(target_raw(&off, Change::Down(5), 0), Ok(0));
        // the screen: a 10-level backlight at the lowest level still goes up by a step
        let s = light(BlKind::Platform, "bl", 10, 1);
        assert_eq!(target_raw(&s, Change::Up(1), MIN_PERCENT), Ok(2));
        assert_eq!(target_raw(&s, Change::Down(10), MIN_PERCENT), Ok(1), "and does not go below its lowest lit level");
        // a step of 0 changes nothing
        assert_eq!(target_raw(&s, Change::Up(0), MIN_PERCENT), Ok(1));
        // the raw level 0 of a blanked screen goes up to a lit level
        let blank = light(BlKind::Raw, "bl", 1000, 0);
        assert_eq!(target_raw(&blank, Change::Up(5), MIN_PERCENT), Ok(50));
    }

    #[test]
    fn a_failed_write_says_both_reasons() {
        let m = explain_write_failure("intel_backlight", "Access denied", "Permission denied (os error 13)");
        assert!(m.contains("intel_backlight") && m.contains("Access denied") && m.contains("Permission denied"), "{m}");
    }

    #[test]
    fn dimming_is_a_share_of_the_level_and_never_dark() {
        assert_eq!(dim_raw(200, 30), 60);
        assert_eq!(dim_raw(200, 0), 1, "0 percent still leaves the screen lit");
        assert_eq!(dim_raw(1, 30), 1);
        assert_eq!(dim_raw(200, 100), 200);
        assert_eq!(dim_raw(200, 250), 200, "a level above 100 is 100");
    }

    #[test]
    fn restore_puts_back_only_what_the_daemon_changed() {
        let s = Saved { device: "bl".into(), raw: 200, set: 60, blank: false };
        assert_eq!(restore_to(&s, 60), Some(200));
        assert_eq!(restore_to(&s, 90), None, "the person turned it up while it was dim");
        assert_eq!(restore_to(&s, 200), None);
    }

    #[test]
    fn the_saved_dim_state_survives_a_restart_and_refuses_garbage() {
        let s = Saved { device: "intel_backlight".into(), raw: 480, set: 144, blank: true };
        assert_eq!(Saved::parse(&s.render()), Some(s.clone()));
        assert_eq!(s.dimmed(), Dimmed::Blank);
        assert_eq!(Saved { blank: false, ..s.clone() }.dimmed(), Dimmed::Dim);
        for bad in ["", "device=x\nraw=1\n", "device=\nraw=1\nset=1\nblank=false\n", "device=../x\nraw=1\nset=1\nblank=false\n", "device=x\nraw=a\nset=1\nblank=false\n"] {
            assert_eq!(Saved::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn warmth_maps_into_the_range_the_compositor_accepts_and_gets_warmer() {
        assert_eq!(kelvin_for_warmth(0), 5500);
        assert_eq!(kelvin_for_warmth(100), 2700);
        assert_eq!(kelvin_for_warmth(40), 4380);
        assert_eq!(kelvin_for_warmth(-50), 5500);
        assert_eq!(kelvin_for_warmth(900), 2700);
        let mut last = u32::MAX;
        for w in 0..=100 {
            let k = kelvin_for_warmth(w);
            assert!((1900..=6500).contains(&k));
            assert!(k < last, "warmer is a lower temperature");
            last = k;
        }
    }

    fn want(on: bool) -> NightWant {
        NightWant { on, kelvin: 4380, from: "21:00".into(), to: "07:00".into() }
    }

    fn have(mode: &str, kelvin: u32, a: &str, b: &str) -> NightHave {
        NightHave { mode: mode.into(), kelvin, start: a.into(), end: b.into(), active_kelvin: None }
    }

    #[test]
    fn night_light_commands_only_say_what_differs() {
        assert!(night_commands(&want(true), &have("scheduled", 4380, "21:00", "07:00")).is_empty());
        assert!(night_commands(&want(false), &have("off", 4380, "21:00", "07:00")).is_empty());
        assert_eq!(night_commands(&want(false), &have("scheduled", 4000, "20:00", "06:00")), vec!["night-light mode off"]);
        assert_eq!(night_commands(&want(false), &have("manual", 4000, "21:00", "07:00")), vec!["night-light mode off"]);
        assert_eq!(
            night_commands(&want(true), &have("off", 4000, "20:00", "06:30")),
            vec!["night-light kelvin 4380", "night-light schedule 21:00 07:00", "night-light mode scheduled"],
            "values first, the mode last"
        );
        assert_eq!(night_commands(&want(true), &have("scheduled", 4000, "21:00", "07:00")), vec!["night-light kelvin 4380"]);
        assert_eq!(night_commands(&want(true), &have("manual", 4380, "21:00", "07:00")), vec!["night-light mode scheduled"]);
    }

    #[test]
    fn the_pointer_file_follows_the_settings_and_stays_in_range() {
        let s = snap(&[("input.natural-scrolling", "true"), ("input.tap-to-click", "false"), ("input.left-handed", "true"), ("input.pointer-speed", "0.25")]);
        let t = input_dropin(&s);
        assert!(t.contains("[input]\n"));
        assert!(t.contains("natural_scroll = true\n"));
        assert!(t.contains("tap = false\n"));
        assert!(t.contains("left_handed = true\n"));
        assert!(t.contains("pointer_speed = 0.25\n"));
        let d = input_dropin(&snap(&[]));
        assert!(d.contains("natural_scroll = false\n") && d.contains("tap = true\n") && d.contains("pointer_speed = 0.00\n"), "{d}");
        // a value outside the range is not a setting (the snapshot drops it), so the default stays
        assert!(input_dropin(&snap(&[("input.pointer-speed", "7")])).contains("pointer_speed = 0.00\n"));
        assert!(input_dropin(&snap(&[("input.pointer-speed", "-1")])).contains("pointer_speed = -1.00\n"));
        assert!(!input_dropin(&snap(&[("input.pointer-speed", "-0.0")])).contains("-0.00"));
    }

    #[test]
    fn a_layout_name_cannot_carry_a_second_command() {
        for ok in ["us", "de", "us,de", "in_hi", "ara", "gb-x"] {
            assert!(valid_layout(ok), "{ok}");
        }
        for bad in ["", "us de", "us\nquit", "us;quit", "x".repeat(33).as_str(), "../us", "us\t"] {
            assert!(!valid_layout(bad), "{bad:?}");
        }
    }

    #[test]
    fn sizes_scales_and_refresh_rates_are_checked_before_they_are_sent() {
        assert_eq!(parse_size("1920x1080"), Ok((1920, 1080)));
        for bad in ["1920", "0x10", "axb", "1920x", "99999x10", "1920X1080", "-1x5"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_scale("1.25"), Ok(1.25));
        assert!(parse_scale("0.1").is_err() && parse_scale("9").is_err() && parse_scale("x").is_err() && parse_scale("nan").is_err());
        assert_eq!(parse_refresh("60"), Ok(60_000));
        assert_eq!(parse_refresh("59.94"), Ok(59_940));
        assert!(parse_refresh("0").is_err() && parse_refresh("5000").is_err() && parse_refresh("inf").is_err());
    }

    fn out(name: &str, w: u32, h: u32, scale: f64, x: i32) -> Output {
        Output { name: name.into(), make: "M".into(), model: "V".into(), x, y: 0, w, h, scale, refresh_mhz: 60_000, primary: x == 0 }
    }

    #[test]
    fn a_display_that_comes_back_gets_its_settings_and_one_that_stays_is_left_alone() {
        let mut saved = Vec::new();
        remember(&mut saved, &out("DP-1", 2560, 1440, 1.5, 1280));
        // appears with another mode and place
        let before = vec![out("HEADLESS-1", 1280, 720, 1.0, 0)];
        let now = vec![out("HEADLESS-1", 1280, 720, 1.0, 0), out("DP-1", 1920, 1080, 1.0, 1280 + 640)];
        assert_eq!(restore_plan(&saved, &before, &now), vec!["output-mode DP-1 2560 1440 1.5 60000", "output-move DP-1 1280 0"]);
        // already there in the last reading: not touched, even if different
        assert!(restore_plan(&saved, &now, &now).is_empty());
        // appears exactly as saved: nothing to do
        let same = vec![out("HEADLESS-1", 1280, 720, 1.0, 0), out("DP-1", 2560, 1440, 1.5, 1280)];
        assert!(restore_plan(&saved, &before, &same).is_empty());
        // only the place differs
        let moved = vec![out("HEADLESS-1", 1280, 720, 1.0, 0), out("DP-1", 2560, 1440, 1.5, 0)];
        assert_eq!(restore_plan(&saved, &before, &moved), vec!["output-move DP-1 1280 0"]);
        // unknown display: nothing saved, nothing done
        assert!(restore_plan(&[], &before, &now).is_empty());
        // the compositor was away (nothing before): everything is new
        assert_eq!(restore_plan(&saved, &[], &now).len(), 2);
    }

    #[test]
    fn saved_layouts_round_trip_cap_their_size_and_drop_bad_lines() {
        let mut v = Vec::new();
        remember(&mut v, &out("A", 1280, 720, 1.0, 0));
        remember(&mut v, &out("B", 1920, 1080, 1.25, 1280));
        remember(&mut v, &out("A", 1024, 768, 2.0, 0));
        assert_eq!(v.len(), 2, "remembering a display again replaces it");
        assert_eq!(v[1].name, "A");
        assert_eq!(parse_saved_outputs(&render_saved_outputs(&v)), v);
        assert_eq!(parse_saved_outputs("junk\nA 1 2 3\nA 10 20 1 60000 0 0 extra\nOK 10 20 1 60000 0 0\n"), vec![SavedOutput { name: "OK".into(), w: 10, h: 20, scale: 1.0, refresh_mhz: 60_000, x: 0, y: 0 }]);
        let many: Vec<SavedOutput> = (0..40).map(|i| SavedOutput::from(&out(&format!("D{i}"), 10, 10, 1.0, i))).collect();
        let text = render_saved_outputs(&many);
        let back = parse_saved_outputs(&text);
        assert_eq!(back.len(), MAX_SAVED_OUTPUTS);
        assert_eq!(back.last().unwrap().name, "D39", "the newest are kept");
    }

    #[test]
    fn refresh_rates_print_the_way_people_say_them() {
        assert_eq!(Output { refresh_mhz: 60_000, ..out("A", 1, 1, 1.0, 0) }.hz(), "60");
        assert_eq!(Output { refresh_mhz: 59_940, ..out("A", 1, 1, 1.0, 0) }.hz(), "59.94");
        assert_eq!(Output { refresh_mhz: 143_998, ..out("A", 1, 1, 1.0, 0) }.hz(), "144");
    }

    fn st() -> DisplayState {
        DisplayState { backlight: Some(light(BlKind::Raw, "bl", 100, 50)), comp: true, layout: "us".into(), outputs: vec![out("A", 1280, 720, 1.0, 0)], night: Some(have("off", 4000, "21:00", "07:00")), ..DisplayState::default() }
    }

    #[test]
    fn the_diff_names_each_thing_that_changed_and_nothing_else() {
        assert!(diff(&st(), &st()).is_empty());
        let mut n = st();
        n.backlight.as_mut().unwrap().raw = 80;
        n.dimmed = Dimmed::Dim;
        n.layout = "de".into();
        n.night = Some(have("scheduled", 4380, "21:00", "07:00"));
        n.outputs.push(out("B", 10, 10, 1.0, 1280));
        n.outputs[0].scale = 2.0;
        let d = diff(&st(), &n);
        assert_eq!(
            d,
            vec![
                vec!["brightness", "80"],
                vec!["dimmed", "dim"],
                vec!["layout", "de"],
                vec!["night-light", "on", "4380"],
                vec!["output-changed", "A"],
                vec!["output-added", "B"],
            ]
        );
        let mut gone = st();
        gone.outputs.clear();
        assert_eq!(diff(&st(), &gone), vec![vec!["output-removed", "A"]]);
        // a bare brightness change inside the same percent is not news
        let mut tiny = st();
        tiny.backlight.as_mut().unwrap().raw = 50;
        assert!(diff(&st(), &tiny).is_empty());
    }

    #[test]
    fn a_compositor_outage_is_one_event_and_its_return_says_how_it_stands() {
        let mut away = st();
        away.comp = false;
        away.outputs.clear();
        away.layout.clear();
        away.night = None;
        assert_eq!(diff(&st(), &away), vec![vec!["compositor", "no"]]);
        assert!(diff(&away, &away).is_empty());
        assert_eq!(diff(&away, &st()), vec![vec!["compositor", "yes"], vec!["layout", "us"], vec!["night-light", "off", "4000"], vec!["outputs", "1"]]);
    }

    #[test]
    fn a_new_watcher_is_told_how_things_stand() {
        let e = st().snapshot_events();
        assert_eq!(e[0], vec!["brightness", "50"]);
        assert_eq!(e.len(), 7);
        let mut away = st();
        away.comp = false;
        away.backlight = None;
        let e = away.snapshot_events();
        assert_eq!(e, vec![vec!["brightness", "none"], vec!["dimmed", "no"], vec!["kbd", "none"], vec!["compositor", "no"]]);
    }
}
