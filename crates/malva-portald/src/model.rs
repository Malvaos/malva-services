//! What the portal backend decides without talking to anything: setting values, name filters, inhibit flags, the text of
//! notifications, screenshot file names and the consent rules. No I/O, so every rule here has a unit test.

use malva_core::settings::Snapshot;
use malva_core::timefmt::{civil_from_days, local_offset};

/// The Malva accent for light surfaces (plum) and for dark ones (orchid), as in the UI toolkit's `light.toml` and `dark.toml`.
pub const ACCENT_LIGHT: &str = "#8C3274";
pub const ACCENT_DARK: &str = "#B84F9F";

pub const NS_APPEARANCE: &str = "org.freedesktop.appearance";
pub const NS_GNOME: &str = "org.gnome.desktop.interface";

pub const MAX_NAME: usize = 120;
pub const MAX_TITLE: usize = 200;
pub const MAX_BODY: usize = 1000;

/// Text from a program: control characters dropped, white space at both ends removed, cut to `max` characters.
pub fn tidy(s: &str, max: usize) -> String {
    let clean: String = s.chars().filter(|c| !c.is_control()).collect();
    clean.trim().chars().take(max).collect()
}

/// One value of a setting, before it becomes a D-Bus variant.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    U32(u32),
    F64(f64),
    Bool(bool),
    Str(String),
    Rgb(f64, f64, f64),
}

pub type Entry = (&'static str, &'static str, Val);

/// `#rrggbb` as three numbers from 0 to 1.
pub fn parse_hex(s: &str) -> Option<(f64, f64, f64)> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let b = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).map(|v| f64::from(v) / 255.0).ok();
    Some((b(0)?, b(2)?, b(4)?))
}

/// What apps can read, from the Malva settings.
///
/// `org.freedesktop.appearance` is what GTK 4, libadwaita, Qt and browsers follow; the four `org.gnome.desktop.interface` keys are
/// the ones GTK apps ask for. `appearance.theme = system` is reported as "no preference": the portal has no way to say "follows the
/// time of day".
pub fn settings_of(snap: &Snapshot) -> Vec<Entry> {
    let theme = snap.get("appearance.theme").unwrap_or("system");
    let (scheme, gnome) = match theme {
        "dark" => (1, "prefer-dark"),
        "light" => (2, "prefer-light"),
        _ => (0, "default"),
    };
    let accent = snap
        .get("appearance.accent")
        .and_then(parse_hex)
        .or_else(|| parse_hex(if scheme == 1 { ACCENT_DARK } else { ACCENT_LIGHT }))
        .unwrap_or((0.55, 0.2, 0.45));
    let scale = {
        let s = snap.float("a11y.text-scale");
        if s.is_finite() && s > 0.0 {
            s
        } else {
            1.0
        }
    };
    vec![
        (NS_APPEARANCE, "color-scheme", Val::U32(scheme)),
        (NS_APPEARANCE, "accent-color", Val::Rgb(accent.0, accent.1, accent.2)),
        (NS_APPEARANCE, "contrast", Val::U32(u32::from(snap.bool("a11y.high-contrast")))),
        (NS_APPEARANCE, "reduced-motion", Val::U32(u32::from(snap.bool("a11y.reduce-motion")))),
        (NS_GNOME, "color-scheme", Val::Str(gnome.into())),
        (NS_GNOME, "text-scaling-factor", Val::F64(scale)),
        (NS_GNOME, "enable-animations", Val::Bool(!snap.bool("a11y.reduce-motion"))),
        (NS_GNOME, "clock-format", Val::Str(if snap.bool("locale.clock-24h") { "24h" } else { "12h" }.into())),
    ]
}

/// The entries of `new` that are not the same in `old` (new ones count).
pub fn changed(old: &[Entry], new: &[Entry]) -> Vec<Entry> {
    new.iter().filter(|n| !old.iter().any(|o| o == *n)).cloned().collect()
}

/// `ReadAll`'s filter: an empty list (or an empty pattern) is everything, `org.example.*` is a prefix, anything else must be equal.
pub fn namespace_matches(patterns: &[String], ns: &str) -> bool {
    patterns.is_empty()
        || patterns.iter().any(|p| match p.strip_suffix('*') {
            _ if p.is_empty() => true,
            Some(prefix) => ns.starts_with(prefix),
            None => p == ns,
        })
}

/// What `Inhibit` can do with the flags: logind knows `sleep` and `idle`; logging out and switching users are not something a
/// system service can hold back, so those bits are reported as not honoured.
#[derive(Debug, PartialEq)]
pub struct Wanted {
    pub what: Vec<&'static str>,
    pub ignored: bool,
}

pub const FLAG_LOGOUT: u32 = 1;
pub const FLAG_SWITCH: u32 = 2;
pub const FLAG_SUSPEND: u32 = 4;
pub const FLAG_IDLE: u32 = 8;

pub fn wanted(flags: u32) -> Wanted {
    let mut what = Vec::new();
    if flags & FLAG_SUSPEND != 0 {
        what.push("sleep");
    }
    if flags & FLAG_IDLE != 0 {
        what.push("idle");
    }
    Wanted { what, ignored: flags & (FLAG_LOGOUT | FLAG_SWITCH) != 0 }
}

const REQUEST_TREE: &str = "/org/freedesktop/portal/desktop/request/";
const SESSION_TREE: &str = "/org/freedesktop/portal/desktop/session/";

fn in_tree(path: &str, tree: &str) -> bool {
    path.strip_prefix(tree).is_some_and(|rest| !rest.is_empty())
        && path.split('/').skip(1).all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// A request handle is an object path under the portal's own request tree; nothing else may be exported as a request.
pub fn valid_request_handle(path: &str) -> bool {
    in_tree(path, REQUEST_TREE)
}

/// A session handle is an object path under the portal's own session tree.
pub fn valid_session_handle(path: &str) -> bool {
    in_tree(path, SESSION_TREE)
}

/// The name logind shows for an inhibitor.
pub fn who(app_id: &str) -> String {
    let a = tidy(app_id, MAX_NAME);
    if a.is_empty() {
        "an application".into()
    } else {
        a
    }
}

pub fn why(reason: Option<&str>) -> String {
    match reason.map(|r| tidy(r, MAX_NAME)) {
        Some(r) if !r.is_empty() => r,
        _ => "asked to keep the computer awake".into(),
    }
}

/// What a notification from a portal client becomes for `org.freedesktop.Notifications`.
#[derive(Debug, PartialEq)]
pub struct Note {
    pub app: String,
    pub title: String,
    pub body: String,
    pub icon: String,
    /// 0 low, 1 normal, 2 critical (the freedesktop numbers)
    pub urgency: u8,
}

pub fn priority_to_urgency(p: &str) -> u8 {
    match p {
        "low" => 0,
        "urgent" => 2,
        _ => 1,
    }
}

pub fn note(app_id: &str, title: &str, body: &str, icon: &str, priority: &str) -> Note {
    Note {
        app: who(app_id).replace("an application", "Application"),
        title: tidy(title, MAX_TITLE),
        body: tidy(body, MAX_BODY),
        icon: if icon.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c)) { icon.chars().take(MAX_NAME * 2).collect() } else { String::new() },
        urgency: priority_to_urgency(priority),
    }
}

/// Who may take a screenshot without being asked, from the settings (`host`: programs that are not sandboxed, `sandboxed`: the rest).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Policy {
    Allow,
    Ask,
    Deny,
}

impl Policy {
    pub fn parse(s: &str, default: Policy) -> Policy {
        match s.trim() {
            "allow" => Policy::Allow,
            "ask" => Policy::Ask,
            "deny" => Policy::Deny,
            _ => default,
        }
    }
}

/// A program outside a sandbox reaches the portal with an empty `app_id`.
pub fn policy_for(app_id: &str, host: Policy, sandboxed: Policy) -> Policy {
    if app_id.is_empty() {
        host
    } else {
        sandboxed
    }
}

/// How the consent program ended: 0 allow, 1 the person said no, anything else (or no answer) is a failure.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Consent {
    Allowed,
    Refused,
    Failed,
}

pub fn consent_from_exit(code: Option<i32>) -> Consent {
    match code {
        Some(0) => Consent::Allowed,
        Some(1) => Consent::Refused,
        _ => Consent::Failed,
    }
}

/// `Screenshot-2026-12-23_19-54-02.png` for a local time of `unix + offset`; `n > 0` adds `-n` before the dot.
pub fn shot_name(unix_secs: i64, n: u32) -> String {
    let t = unix_secs + i64::from(local_offset(unix_secs));
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let tod = t.rem_euclid(86_400);
    let suffix = if n == 0 { String::new() } else { format!("-{n}") };
    format!("Screenshot-{y:04}-{m:02}-{d:02}_{:02}-{:02}-{:02}{suffix}.png", tod / 3600, tod / 60 % 60, tod % 60)
}

/// `file:///home/a%20b/x.png`: every byte outside the unreserved set and `/` is percent-encoded.
pub fn file_uri(path: &str) -> String {
    let mut out = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The compositor splits a command at white space, so the file it writes must have none in its path.
pub fn path_is_plain(path: &str) -> bool {
    !path.is_empty() && !path.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(text: &str) -> Snapshot {
        Snapshot::parse(text)
    }

    fn get(e: &[Entry], ns: &str, key: &str) -> Val {
        e.iter().find(|(n, k, _)| *n == ns && *k == key).map(|e| e.2.clone()).unwrap_or_else(|| panic!("no {ns} {key}"))
    }

    #[test]
    fn the_theme_becomes_the_color_scheme_apps_follow() {
        for (theme, n, gnome) in [("dark", 1, "prefer-dark"), ("light", 2, "prefer-light"), ("system", 0, "default")] {
            let e = settings_of(&snap(&format!("appearance.theme = {theme}\n")));
            assert_eq!(get(&e, NS_APPEARANCE, "color-scheme"), Val::U32(n), "{theme}");
            assert_eq!(get(&e, NS_GNOME, "color-scheme"), Val::Str(gnome.into()), "{theme}");
        }
        assert_eq!(get(&settings_of(&snap("")), NS_APPEARANCE, "color-scheme"), Val::U32(0), "unset is system");
    }

    #[test]
    fn the_accent_is_the_chosen_colour_or_the_malva_one_for_the_scheme() {
        let Val::Rgb(r, g, b) = get(&settings_of(&snap("appearance.accent = #ff8000\n")), NS_APPEARANCE, "accent-color") else { panic!() };
        assert!((r - 1.0).abs() < 1e-9 && (g - 128.0 / 255.0).abs() < 1e-9 && b == 0.0, "{r} {g} {b}");
        let plum = parse_hex(ACCENT_LIGHT).unwrap();
        let orchid = parse_hex(ACCENT_DARK).unwrap();
        assert_eq!(get(&settings_of(&snap("")), NS_APPEARANCE, "accent-color"), Val::Rgb(plum.0, plum.1, plum.2));
        assert_eq!(get(&settings_of(&snap("appearance.theme = light\n")), NS_APPEARANCE, "accent-color"), Val::Rgb(plum.0, plum.1, plum.2));
        assert_eq!(get(&settings_of(&snap("appearance.theme = dark\n")), NS_APPEARANCE, "accent-color"), Val::Rgb(orchid.0, orchid.1, orchid.2));
        // an invalid colour is dropped by the settings, and the default stays
        assert_eq!(get(&settings_of(&snap("appearance.accent = blue\n")), NS_APPEARANCE, "accent-color"), Val::Rgb(plum.0, plum.1, plum.2));
    }

    #[test]
    fn accessibility_settings_are_passed_on() {
        let e = settings_of(&snap("a11y.high-contrast = true\na11y.reduce-motion = true\na11y.text-scale = 1.5\nlocale.clock-24h = false\n"));
        assert_eq!(get(&e, NS_APPEARANCE, "contrast"), Val::U32(1));
        assert_eq!(get(&e, NS_APPEARANCE, "reduced-motion"), Val::U32(1));
        assert_eq!(get(&e, NS_GNOME, "enable-animations"), Val::Bool(false));
        assert_eq!(get(&e, NS_GNOME, "text-scaling-factor"), Val::F64(1.5));
        assert_eq!(get(&e, NS_GNOME, "clock-format"), Val::Str("12h".into()));
        let e = settings_of(&snap(""));
        assert_eq!(get(&e, NS_APPEARANCE, "contrast"), Val::U32(0));
        assert_eq!(get(&e, NS_APPEARANCE, "reduced-motion"), Val::U32(0));
        assert_eq!(get(&e, NS_GNOME, "enable-animations"), Val::Bool(true));
        assert_eq!(get(&e, NS_GNOME, "text-scaling-factor"), Val::F64(1.0));
        assert_eq!(get(&e, NS_GNOME, "clock-format"), Val::Str("24h".into()));
    }

    #[test]
    fn only_what_differs_is_reported_as_changed() {
        let a = settings_of(&snap("appearance.theme = light\n"));
        assert!(changed(&a, &a).is_empty());
        let b = settings_of(&snap("appearance.theme = dark\n"));
        let keys: Vec<_> = changed(&a, &b).iter().map(|(n, k, _)| format!("{n} {k}")).collect();
        // the accent follows the scheme when none is chosen, so it changes with the theme
        assert_eq!(keys, ["org.freedesktop.appearance color-scheme", "org.freedesktop.appearance accent-color", "org.gnome.desktop.interface color-scheme"]);
        assert_eq!(changed(&[], &a).len(), a.len(), "everything is new for a reader that has nothing");
    }

    #[test]
    fn namespace_filters_follow_the_portal_rules() {
        let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(namespace_matches(&[], "org.freedesktop.appearance"));
        assert!(namespace_matches(&p(&[""]), "anything"));
        assert!(namespace_matches(&p(&["org.freedesktop.*"]), "org.freedesktop.appearance"));
        assert!(!namespace_matches(&p(&["org.freedesktop.*"]), "org.gnome.desktop.interface"));
        assert!(namespace_matches(&p(&["org.gnome.desktop.interface"]), "org.gnome.desktop.interface"));
        assert!(!namespace_matches(&p(&["org.gnome.desktop"]), "org.gnome.desktop.interface"), "no prefix match without a star");
        assert!(namespace_matches(&p(&["x", "org.gnome.*"]), "org.gnome.desktop.interface"));
        assert!(namespace_matches(&p(&["*"]), "whatever"));
    }

    #[test]
    fn inhibit_flags_map_to_what_logind_can_hold() {
        assert_eq!(wanted(FLAG_SUSPEND), Wanted { what: vec!["sleep"], ignored: false });
        assert_eq!(wanted(FLAG_IDLE), Wanted { what: vec!["idle"], ignored: false });
        assert_eq!(wanted(12), Wanted { what: vec!["sleep", "idle"], ignored: false });
        assert_eq!(wanted(FLAG_LOGOUT), Wanted { what: vec![], ignored: true });
        assert_eq!(wanted(FLAG_LOGOUT | FLAG_SWITCH | FLAG_IDLE), Wanted { what: vec!["idle"], ignored: true });
        assert_eq!(wanted(0), Wanted { what: vec![], ignored: false });
        assert_eq!(wanted(16 | 32), Wanted { what: vec![], ignored: false }, "unknown bits mean nothing");
    }

    #[test]
    fn only_request_and_session_paths_can_be_exported() {
        assert!(valid_request_handle("/org/freedesktop/portal/desktop/request/1_42/malva_1"));
        assert!(valid_session_handle("/org/freedesktop/portal/desktop/session/1_42/t"));
        assert!(!valid_request_handle("/org/freedesktop/portal/desktop/session/1_42/t"), "a session path is not a request");
        assert!(!valid_session_handle("/org/freedesktop/portal/desktop/request/1_42/malva_1"), "a request path is not a session");
        for bad in [
            "",
            "/",
            "/org/freedesktop/portal/desktop",
            "/org/freedesktop/portal/desktop/",
            "/org/freedesktop/portal/desktop/request/",
            "/org/freedesktop/portal/desktop/request//x",
            "/org/freedesktop/portal/desktop/request/x/",
            "/org/freedesktop/portal/desktop/other/1",
            "/org/freedesktop/portal/desktop/request/../../x",
            "/org/freedesktop/DBus",
            "/org/freedesktop/portal/desktop/request/a b",
        ] {
            assert!(!valid_request_handle(bad), "{bad:?}");
            assert!(!valid_session_handle(bad), "{bad:?}");
        }
    }

    #[test]
    fn who_and_why_are_cleaned_and_never_empty() {
        assert_eq!(who(""), "an application");
        assert_eq!(who("org.mpv.Mpv"), "org.mpv.Mpv");
        assert_eq!(who("a\u{1b}[31mb\n"), "a[31mb");
        assert_eq!(who(&"x".repeat(500)).chars().count(), MAX_NAME);
        assert_eq!(why(None), "asked to keep the computer awake");
        assert_eq!(why(Some("  \u{7} ")), "asked to keep the computer awake");
        assert_eq!(why(Some("Playing a video")), "Playing a video");
    }

    #[test]
    fn notifications_are_cut_cleaned_and_given_an_urgency() {
        let n = note("org.example.App", "Hello\u{0}\n", "Body\u{1b}", "mail-unread", "high");
        assert_eq!(n, Note { app: "org.example.App".into(), title: "Hello".into(), body: "Body".into(), icon: "mail-unread".into(), urgency: 1 });
        assert_eq!(note("", "t", "b", "", "normal").app, "Application");
        assert_eq!(note("a", "t", "b", "", "urgent").urgency, 2);
        assert_eq!(note("a", "t", "b", "", "low").urgency, 0);
        assert_eq!(note("a", "t", "b", "", "bogus").urgency, 1);
        assert_eq!(note("a", &"t".repeat(900), &"b".repeat(5000), "", "low").title.chars().count(), MAX_TITLE);
        assert_eq!(note("a", "t", &"b".repeat(5000), "", "low").body.chars().count(), MAX_BODY);
        assert_eq!(note("a", "t", "b", "a b; rm", "low").icon, "", "an icon name with odd characters is not passed on");
        assert_eq!(note("a", "t", "b", "/usr/share/icons/x.png", "low").icon, "/usr/share/icons/x.png");
    }

    #[test]
    fn the_policy_depends_on_whether_the_program_is_sandboxed() {
        assert_eq!(policy_for("", Policy::Allow, Policy::Ask), Policy::Allow);
        assert_eq!(policy_for("org.example.App", Policy::Allow, Policy::Ask), Policy::Ask);
        assert_eq!(policy_for("org.example.App", Policy::Allow, Policy::Deny), Policy::Deny);
        assert_eq!(Policy::parse("allow", Policy::Deny), Policy::Allow);
        assert_eq!(Policy::parse(" ask ", Policy::Deny), Policy::Ask);
        assert_eq!(Policy::parse("sure", Policy::Deny), Policy::Deny, "an unknown word keeps the default");
    }

    #[test]
    fn only_a_clean_zero_exit_is_consent() {
        assert_eq!(consent_from_exit(Some(0)), Consent::Allowed);
        assert_eq!(consent_from_exit(Some(1)), Consent::Refused);
        assert_eq!(consent_from_exit(Some(2)), Consent::Failed);
        assert_eq!(consent_from_exit(Some(127)), Consent::Failed);
        assert_eq!(consent_from_exit(None), Consent::Failed, "killed by a signal or timed out");
    }

    #[test]
    fn screenshot_names_have_no_white_space_and_are_unique_per_number() {
        // 2026-12-23 14:24:02 UTC; whatever the local zone, the name has the shape and no spaces
        let n = shot_name(1_798_035_842, 0);
        assert!(n.starts_with("Screenshot-2026-12-2") && n.ends_with(".png"), "{n}");
        assert!(path_is_plain(&n));
        assert_eq!(n.len(), "Screenshot-2026-12-23_19-54-02.png".len());
        assert_ne!(shot_name(1_798_035_842, 0), shot_name(1_798_035_842, 1));
        assert!(shot_name(1_798_035_842, 3).ends_with("-3.png"));
        assert_ne!(shot_name(1_798_035_842, 0), shot_name(1_798_035_843, 0));
    }

    #[test]
    fn uris_are_percent_encoded() {
        assert_eq!(file_uri("/home/a/Pictures/x.png"), "file:///home/a/Pictures/x.png");
        assert_eq!(file_uri("/home/a b/ü#?.png"), "file:///home/a%20b/%C3%BC%23%3F.png");
        assert_eq!(file_uri("/a%b"), "file:///a%25b");
    }

    #[test]
    fn a_path_for_the_compositor_must_survive_being_split_at_white_space() {
        assert!(path_is_plain("/run/user/1000/malva/portald/shot-1.png"));
        assert!(!path_is_plain("/run/user/1000/my dir/x.png"));
        assert!(!path_is_plain("/tmp/x.png\nquit"));
        assert!(!path_is_plain(""));
    }

    #[test]
    fn hex_colours_are_exact_or_nothing() {
        assert_eq!(parse_hex("#000000"), Some((0.0, 0.0, 0.0)));
        assert_eq!(parse_hex("#FFFFFF"), Some((1.0, 1.0, 1.0)));
        for bad in ["", "#fff", "ffffff", "#gggggg", "#12345678", "#12345é"] {
            assert_eq!(parse_hex(bad), None, "{bad:?}");
        }
    }
}
