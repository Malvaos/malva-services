//! Turning what D-Bus clients send into what the panel shows: markup in the body, icon names, urgency.

/// The glyph names of the Malva icon set: an icon name that is already one of these is passed through.
pub const GLYPHS: &[&str] = &[
    "airplane",
    "alert",
    "arrow-down",
    "arrow-left",
    "arrow-right",
    "arrow-up",
    "attach",
    "back",
    "ban",
    "battery-half",
    "battery",
    "bell-off",
    "bell",
    "blank",
    "bluetooth",
    "bold",
    "bookmark",
    "bug",
    "calculator",
    "calendar",
    "camera",
    "chart",
    "chat",
    "check-double",
    "check",
    "checkbox-checked",
    "checkbox",
    "checklist",
    "chevron-down",
    "chevron-left",
    "chevron-right",
    "chevron-up",
    "circle-close",
    "clear",
    "clipboard",
    "clock",
    "close",
    "cloud",
    "compose",
    "compress",
    "copy",
    "cpu",
    "cursor",
    "dark-mode",
    "desktop",
    "divider",
    "download",
    "drive",
    "edit",
    "eject",
    "encrypted",
    "error",
    "external",
    "eye-off",
    "eye",
    "file-archive",
    "file-audio",
    "file-code",
    "file-document",
    "file-image",
    "file-pdf",
    "file-spreadsheet",
    "file-text",
    "file-video",
    "file",
    "filter",
    "fingerprint",
    "folder-open",
    "folder-plus",
    "folder",
    "forward",
    "fullscreen",
    "gauge",
    "gear",
    "globe",
    "grid",
    "grip",
    "h1",
    "h2",
    "h3",
    "headphones",
    "heart",
    "help",
    "home",
    "image",
    "indent",
    "info",
    "italic",
    "key-backspace",
    "key-command",
    "key-control",
    "key-option",
    "key-return",
    "key-shift-fill",
    "key-shift",
    "key-tab",
    "key",
    "keyboard",
    "layers",
    "leaf",
    "lightbulb",
    "lightning",
    "link",
    "list",
    "location",
    "lock",
    "logout",
    "mail",
    "malva",
    "maximize",
    "memory",
    "menu",
    "mic",
    "minimize",
    "minus",
    "moon",
    "more-vertical",
    "more",
    "mouse",
    "move",
    "music",
    "network",
    "next",
    "night-light",
    "note",
    "number-list",
    "outdent",
    "palette",
    "paragraph",
    "pause",
    "phone",
    "pin",
    "play",
    "plug",
    "plus-circle",
    "plus",
    "power",
    "previous",
    "printer",
    "quote",
    "recent",
    "record",
    "redo",
    "refresh",
    "restart",
    "restore",
    "rocket",
    "save",
    "screenshot",
    "search",
    "server",
    "share",
    "shield",
    "sidebar",
    "signal",
    "sliders",
    "sort-new",
    "sort",
    "sparkle",
    "speaker",
    "star-fill",
    "star",
    "stop",
    "strike",
    "success",
    "sun",
    "table",
    "tag",
    "terminal",
    "trash",
    "undo",
    "upload",
    "usb",
    "user",
    "users",
    "video",
    "view-list",
    "volume-1",
    "volume-2",
    "volume-3",
    "volume-mute",
    "wifi-1",
    "wifi-2",
    "wifi-3",
    "wifi-off",
    "wifi",
    "wind",
    "window",
    "zoom-in",
    "zoom-out",
];

/// Removes the markup the notification spec allows (`<b> <i> <u> <a href> <img alt>`) and unescapes the entities, so the
/// panel, which draws plain text, never shows a tag. A link becomes `text (url)`, an image its `alt` text, `<br>` a newline.
pub fn strip_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    let mut href: Option<String> = None;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after = &rest[lt + 1..];
        // a tag is `<` + letters or `/` + ... + `>`; anything else (`a < b`) is plain text
        let looks_like_tag = after.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '/');
        let Some(gt) = after.find('>').filter(|_| looks_like_tag) else {
            out.push('<');
            rest = after;
            continue;
        };
        let tag = &after[..gt];
        rest = &after[gt + 1..];
        let (closing, body) = match tag.strip_prefix('/') {
            Some(b) => (true, b),
            None => (false, tag),
        };
        let name = body.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("").to_ascii_lowercase();
        match (name.as_str(), closing) {
            ("br", _) => out.push('\n'),
            ("a", false) => href = attr(body, "href"),
            ("a", true) => {
                if let Some(h) = href.take() {
                    if !h.is_empty() {
                        out.push_str(&format!(" ({h})"));
                    }
                }
            }
            ("img", false) => {
                if let Some(alt) = attr(body, "alt") {
                    out.push_str(&alt);
                }
            }
            _ => {} // b, i, u, span and anything unknown: the tag goes, the text stays
        }
    }
    out.push_str(rest);
    unescape_entities(&out)
}

/// The value of `name="..."` (or `'...'`) inside a tag.
fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let at = from + i;
        let before_ok = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let after = tag[at + name.len()..].trim_start();
        if before_ok {
            if let Some(v) = after.strip_prefix('=') {
                let v = v.trim_start();
                let q = v.chars().next()?;
                if q == '"' || q == '\'' {
                    let inner = &v[1..];
                    return inner.find(q).map(|e| inner[..e].to_string());
                }
                return Some(v.split_whitespace().next().unwrap_or("").to_string());
            }
        }
        from = at + name.len();
    }
    None
}

pub fn unescape_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';').filter(|&i| i <= 10) else {
            out.push('&');
            rest = after;
            continue;
        };
        let ent = &after[..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix('#')
                .and_then(|n| n.strip_prefix(['x', 'X']).map(|h| u32::from_str_radix(h, 16).ok()).unwrap_or_else(|| n.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &after[semi + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The Malva glyph for a freedesktop icon name (`dialog-warning`, `mail-unread`, ...), or "" when there is no good match
/// (a file path, or a name nobody mapped): the panel then shows the application's own icon.
pub fn icon_for(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase();
    if n.is_empty() || n.contains('/') {
        return String::new();
    }
    if GLYPHS.contains(&n.as_str()) {
        return n;
    }
    let n = n.strip_suffix("-symbolic").unwrap_or(&n);
    let exact: &[(&str, &str)] = &[
        ("dialog-information", "info"),
        ("dialog-warning", "alert"),
        ("dialog-error", "error"),
        ("dialog-question", "help"),
        ("dialog-password", "key"),
        ("emblem-important", "alert"),
        ("emblem-default", "success"),
        ("emblem-ok", "success"),
        ("emblem-downloads", "download"),
        ("alarm-clock", "clock"),
        ("alarm", "clock"),
        ("appointment-soon", "calendar"),
        ("appointment-missed", "calendar"),
        ("appointment-new", "calendar"),
        ("x-office-calendar", "calendar"),
        ("preferences-system-time", "clock"),
        ("audio-volume-muted", "volume-mute"),
        ("audio-input-microphone", "mic"),
        ("microphone-sensitivity-high", "mic"),
        ("battery-caution", "battery-half"),
        ("battery-low", "battery-half"),
        ("battery-empty", "battery-half"),
        ("network-wireless-offline", "wifi-off"),
        ("network-offline", "wifi-off"),
        ("airplane-mode", "airplane"),
        ("system-lock-screen", "lock"),
        ("changes-prevent", "lock"),
        ("system-reboot", "restart"),
        ("system-shutdown", "power"),
        ("system-software-update", "download"),
        ("software-update-available", "download"),
        ("software-update-urgent", "alert"),
        ("im-message-new", "chat"),
        ("message-new", "chat"),
        ("camera-photo", "camera"),
        ("camera-web", "camera"),
        ("applets-screenshooter", "screenshot"),
        ("input-keyboard", "keyboard"),
        ("input-mouse", "mouse"),
        ("media-removable", "usb"),
        ("drive-removable-media", "usb"),
        ("drive-removable-media-usb", "usb"),
        ("drive-harddisk", "drive"),
        ("user-trash", "trash"),
        ("user-trash-full", "trash"),
        ("folder-download", "download"),
        ("document-save", "save"),
        ("edit-copy", "copy"),
        ("edit-delete", "trash"),
        ("view-refresh", "refresh"),
        ("process-stop", "stop"),
    ];
    if let Some((_, g)) = exact.iter().find(|(k, _)| *k == n) {
        return g.to_string();
    }
    let prefixes: &[(&str, &str)] = &[
        ("mail-", "mail"),
        ("battery", "battery"),
        ("network-wireless", "wifi"),
        ("nm-signal", "wifi"),
        ("network-", "network"),
        ("audio-volume", "volume-2"),
        ("audio-", "music"),
        ("multimedia-", "music"),
        ("bluetooth", "bluetooth"),
        ("security-", "shield"),
        ("call-", "phone"),
        ("camera", "camera"),
        ("printer", "printer"),
        ("appointment", "calendar"),
        ("weather-", "sun"),
        ("dialog-", "info"),
    ];
    for (p, g) in prefixes {
        if n.starts_with(p) {
            return g.to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_goes_and_text_stays() {
        assert_eq!(strip_markup("plain"), "plain");
        assert_eq!(strip_markup("<b>Bold</b> and <i>italic</i> and <u>u</u>"), "Bold and italic and u");
        assert_eq!(
            strip_markup("see <a href=\"https://x.org/a?b=1&amp;c=2\">the page</a> now"),
            "see the page (https://x.org/a?b=1&c=2) now"
        );
        assert_eq!(strip_markup("a<br>b<br/>c"), "a\nb\nc");
        assert_eq!(strip_markup("<img src=\"/x.png\" alt=\"a cat\"/> hi"), "a cat hi");
        assert_eq!(strip_markup("5 < 6 and 7 > 3"), "5 < 6 and 7 > 3");
        assert_eq!(strip_markup("a &lt;b&gt; &amp; &quot;c&quot; &#39;d&#39; &#x41;"), "a <b> & \"c\" 'd' A");
        assert_eq!(strip_markup("fish & chips; tea"), "fish & chips; tea");
        assert_eq!(strip_markup("<unknown>kept</unknown>"), "kept");
        assert_eq!(strip_markup("broken <b"), "broken <b");
        assert_eq!(strip_markup("&bogus; &#xZZ; &"), "&bogus; &#xZZ; &");
    }

    #[test]
    fn an_escaped_tag_is_text_not_a_tag() {
        // &lt;b&gt; is the literal text <b>, and must come out as that text
        assert_eq!(strip_markup("&lt;b&gt;not bold&lt;/b&gt;"), "<b>not bold</b>");
    }

    #[test]
    fn icons() {
        assert_eq!(icon_for("calendar"), "calendar");
        assert_eq!(icon_for("Dialog-Warning"), "alert");
        assert_eq!(icon_for("dialog-information-symbolic"), "info");
        assert_eq!(icon_for("mail-unread"), "mail");
        assert_eq!(icon_for("battery-level-20-symbolic"), "battery");
        assert_eq!(icon_for("battery-low"), "battery-half");
        assert_eq!(icon_for("network-wireless-signal-good"), "wifi");
        assert_eq!(icon_for("network-offline"), "wifi-off");
        assert_eq!(icon_for("audio-volume-muted"), "volume-mute");
        assert_eq!(icon_for("audio-volume-high"), "volume-2");
        assert_eq!(icon_for("/usr/share/icons/x.png"), "");
        assert_eq!(icon_for("some-unknown-app"), "");
        assert_eq!(icon_for(""), "");
    }

    #[test]
    fn every_mapped_glyph_exists_in_the_icon_set() {
        for name in [
            "dialog-information",
            "dialog-warning",
            "dialog-error",
            "dialog-question",
            "dialog-password",
            "emblem-important",
            "emblem-default",
            "emblem-downloads",
            "alarm-clock",
            "appointment-soon",
            "audio-volume-muted",
            "audio-input-microphone",
            "battery-low",
            "battery-full",
            "network-wireless-offline",
            "network-wireless",
            "network-wired",
            "airplane-mode",
            "system-lock-screen",
            "system-reboot",
            "system-shutdown",
            "system-software-update",
            "software-update-urgent",
            "im-message-new",
            "camera-photo",
            "applets-screenshooter",
            "input-keyboard",
            "input-mouse",
            "media-removable",
            "drive-harddisk",
            "user-trash",
            "folder-download",
            "document-save",
            "edit-copy",
            "edit-delete",
            "view-refresh",
            "process-stop",
            "mail-unread",
            "audio-volume-high",
            "audio-x-generic",
            "bluetooth-active",
            "security-high",
            "call-start",
            "printer-error",
            "weather-clear",
        ] {
            let g = icon_for(name);
            assert!(!g.is_empty(), "{name} has no glyph");
            assert!(GLYPHS.contains(&g.as_str()), "{name} -> {g} is not a Malva glyph");
        }
    }
}
