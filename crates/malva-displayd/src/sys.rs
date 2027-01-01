//! The backlights in `/sys/class`: reading them, and the direct write that is the fallback when logind will not do it.

use std::io;
use std::path::Path;

use crate::model::{BlKind, Light};

fn read_u32(p: &Path) -> Option<u32> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

fn lights(root: &Path, subsystem: &str, keep: impl Fn(&str) -> bool) -> Vec<Light> {
    let Ok(rd) = std::fs::read_dir(root.join("class").join(subsystem)) else { return Vec::new() };
    let mut v: Vec<Light> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if !keep(&name) {
                return None;
            }
            let d = e.path();
            let max = read_u32(&d.join("max_brightness"))?;
            let raw = read_u32(&d.join("brightness"))?;
            let kind = std::fs::read_to_string(d.join("type")).map(|t| BlKind::parse(&t)).unwrap_or(BlKind::Raw);
            Some(Light { subsystem: subsystem.to_string(), name, kind, max, raw })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// Every screen backlight.
pub fn backlights(root: &Path) -> Vec<Light> {
    lights(root, "backlight", |_| true)
}

/// Keyboard backlights: the LEDs whose name says so (`tpacpi::kbd_backlight`, `asus::kbd_backlight`).
pub fn kbd_lights(root: &Path) -> Vec<Light> {
    lights(root, "leds", |n| n.contains("kbd_backlight"))
}

/// Writes the level into the device's `brightness` file (works for a person with the right to; logind is the usual way).
pub fn write_direct(root: &Path, l: &Light, value: u32) -> io::Result<()> {
    let f = root.join("class").join(&l.subsystem).join(&l.name).join("brightness");
    std::fs::write(f, format!("{value}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use malva_fakes::sysfs::Sysfs;

    #[test]
    fn it_reads_backlights_and_keyboard_lights_and_ignores_other_leds() {
        let d = tempfile::tempdir().unwrap();
        let fs = Sysfs::new(d.path());
        fs.add_backlight("intel_backlight", "raw", 96_000, 48_000);
        fs.add_backlight("acpi_video0", "firmware", 15, 7);
        fs.add_kbd("tpacpi::kbd_backlight", 2, 1);
        fs.add_led("input3::capslock", 1, 0);
        let b = backlights(d.path());
        assert_eq!(b.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["acpi_video0", "intel_backlight"]);
        assert_eq!((b[0].kind, b[0].max, b[0].raw), (BlKind::Firmware, 15, 7));
        assert_eq!(b[1].kind, BlKind::Raw);
        let k = kbd_lights(d.path());
        assert_eq!(k.len(), 1);
        assert_eq!((k[0].subsystem.as_str(), k[0].name.as_str(), k[0].max, k[0].raw), ("leds", "tpacpi::kbd_backlight", 2, 1));
        write_direct(d.path(), &b[1], 1234).unwrap();
        assert_eq!(fs.raw("backlight", "intel_backlight"), 1234);
    }

    #[test]
    fn a_missing_sysfs_or_a_half_made_device_is_just_nothing() {
        let d = tempfile::tempdir().unwrap();
        assert!(backlights(&d.path().join("nowhere")).is_empty());
        let half = d.path().join("class/backlight/broken");
        std::fs::create_dir_all(&half).unwrap();
        std::fs::write(half.join("max_brightness"), "100\n").unwrap();
        assert!(backlights(d.path()).is_empty(), "no brightness file: not usable");
        std::fs::write(half.join("brightness"), "not a number\n").unwrap();
        assert!(backlights(d.path()).is_empty());
    }
}
