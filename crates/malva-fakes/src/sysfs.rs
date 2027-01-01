//! A fake `/sys`: backlights under `class/backlight/<name>` and keyboard LEDs under `class/leds/<name>`, with the files
//! the kernel makes (`type`, `max_brightness`, `brightness`). Like the real `brightness` file, `brightness` is the level
//! that was asked for; the fake has no `actual_brightness`.

use std::path::{Path, PathBuf};

pub struct Sysfs {
    root: PathBuf,
}

impl Sysfs {
    pub fn new(root: &Path) -> Sysfs {
        std::fs::create_dir_all(root.join("class/backlight")).expect("cannot make the fake sysfs");
        std::fs::create_dir_all(root.join("class/leds")).expect("cannot make the fake sysfs");
        Sysfs { root: root.to_path_buf() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn dir(&self, subsystem: &str, name: &str) -> PathBuf {
        self.root.join("class").join(subsystem).join(name)
    }

    fn make(&self, subsystem: &str, name: &str, kind: Option<&str>, max: u32, cur: u32) {
        let d = self.dir(subsystem, name);
        std::fs::create_dir_all(&d).expect("cannot make the fake device");
        if let Some(k) = kind {
            std::fs::write(d.join("type"), format!("{k}\n")).unwrap();
        }
        std::fs::write(d.join("max_brightness"), format!("{max}\n")).unwrap();
        std::fs::write(d.join("brightness"), format!("{cur}\n")).unwrap();
    }

    /// A screen backlight; `kind` is `firmware`, `platform` or `raw`.
    pub fn add_backlight(&self, name: &str, kind: &str, max: u32, cur: u32) {
        self.make("backlight", name, Some(kind), max, cur);
    }

    /// A keyboard backlight (`tpacpi::kbd_backlight`).
    pub fn add_kbd(&self, name: &str, max: u32, cur: u32) {
        self.make("leds", name, None, max, cur);
    }

    /// An LED that is not a keyboard backlight (it must be left alone).
    pub fn add_led(&self, name: &str, max: u32, cur: u32) {
        self.make("leds", name, None, max, cur);
    }

    pub fn remove(&self, subsystem: &str, name: &str) {
        let _ = std::fs::remove_dir_all(self.dir(subsystem, name));
    }

    pub fn raw(&self, subsystem: &str, name: &str) -> u32 {
        std::fs::read_to_string(self.dir(subsystem, name).join("brightness")).ok().and_then(|t| t.trim().parse().ok()).expect("no such fake device")
    }

    /// What a hardware brightness key does: the level changes with nobody asking the daemon.
    pub fn press_key(&self, subsystem: &str, name: &str, value: u32) {
        std::fs::write(self.dir(subsystem, name).join("brightness"), format!("{value}\n")).unwrap();
    }
}
