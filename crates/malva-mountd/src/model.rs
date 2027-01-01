//! What the disks service knows, as plain data and plain functions: which volumes there are, which of them are mounted
//! automatically, what changed, what is said to the person, and how UDisks2's errors are put into words.

use std::collections::HashSet;

/// A filesystem on a drive (or one that is locked: encrypted and not unlocked).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Volume {
    /// The device name, e.g. `sdb1`: what the verbs take.
    pub id: String,
    /// `/dev/sdb1`
    pub device: String,
    /// What a person calls it: the label, or "32 GB Volume".
    pub name: String,
    pub fstype: String,
    pub size: u64,
    pub read_only: bool,
    /// On a removable drive (and not a system volume).
    pub removable: bool,
    /// UDisks2 says it belongs to the computer (an internal disk).
    pub system: bool,
    /// UDisks2 says it is for automounting.
    pub auto: bool,
    /// Encrypted and not unlocked: it cannot be mounted from here.
    pub locked: bool,
    /// The id of its drive.
    pub drive: Option<String>,
    pub mount_point: Option<String>,
}

impl Volume {
    pub fn state(&self) -> &'static str {
        if self.locked {
            "locked"
        } else if self.mount_point.is_some() {
            "mounted"
        } else {
            "unmounted"
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Drive {
    pub id: String,
    pub name: String,
    pub removable: bool,
    pub ejectable: bool,
    pub can_power_off: bool,
    pub optical: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Disks {
    pub volumes: Vec<Volume>,
    pub drives: Vec<Drive>,
}

impl Disks {
    pub fn volume(&self, id: &str) -> Option<&Volume> {
        self.volumes.iter().find(|v| v.id == id)
    }

    pub fn drive(&self, id: &str) -> Option<&Drive> {
        self.drives.iter().find(|d| d.id == id)
    }

    /// The volumes on the same drive as `v` (itself included).
    pub fn on_drive_of<'a>(&'a self, v: &'a Volume) -> Vec<&'a Volume> {
        match &v.drive {
            Some(d) => self.volumes.iter().filter(|o| o.drive.as_deref() == Some(d.as_str())).collect(),
            None => vec![v],
        }
    }

    /// Removable volumes first, then by name.
    pub fn sorted(mut self) -> Disks {
        self.volumes.sort_by(|a, b| (!a.removable, a.name.to_lowercase(), &a.id).cmp(&(!b.removable, b.name.to_lowercase(), &b.id)));
        self
    }
}

/// What the service shows and watchers follow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MountState {
    /// UDisks2 is running.
    pub service: bool,
    pub volumes: Vec<Volume>,
}

// ------------------------------------------------------------------------------------------------------------------ text

/// Text from a disk (a label, a vendor name) or from an error, made safe to show: no control characters, cut to `max`
/// characters.
pub fn clean_text(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(max).collect()
}

/// "32 GB", "1.5 GB", "512 MB" (decimal units, as the drive's label says).
pub fn format_size(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [("TB", 1_000_000_000_000), ("GB", 1_000_000_000), ("MB", 1_000_000), ("kB", 1_000)];
    for (unit, factor) in UNITS {
        if bytes >= factor {
            let v = bytes as f64 / factor as f64;
            return if v >= 9.95 || (v - v.round()).abs() < 0.05 { format!("{} {unit}", v.round() as u64) } else { format!("{v:.1} {unit}") };
        }
    }
    format!("{bytes} bytes")
}

/// The label if there is one, else the hint UDisks2 gives, else "32 GB Volume".
pub fn display_name(label: &str, hint: &str, size: u64) -> String {
    let label = clean_text(label, 64);
    if !label.is_empty() {
        return label;
    }
    let hint = clean_text(hint, 64);
    if !hint.is_empty() {
        return hint;
    }
    if size == 0 {
        "Volume".into()
    } else {
        format!("{} Volume", format_size(size))
    }
}

/// "Vendor Model" of a drive, without the doubled blanks the firmware pads them with.
pub fn drive_name(vendor: &str, model: &str) -> String {
    let joined = format!("{} {}", clean_text(vendor, 40), clean_text(model, 60));
    let words: Vec<&str> = joined.split_whitespace().collect();
    if words.is_empty() {
        "Drive".into()
    } else {
        words.join(" ")
    }
}

// ----------------------------------------------------------------------------------------------------------- automounting

/// Whether a volume that is there should be mounted now: automounting is on, it is on a removable drive, it is meant to be
/// automounted, it is a plain filesystem that is not mounted, and it was not dealt with before (so a drive the person
/// unmounted is not mounted again behind their back).
pub fn wants_automount(v: &Volume, on: bool, handled: &HashSet<String>) -> bool {
    on && !handled.contains(&v.id) && v.removable && !v.system && v.auto && !v.locked && v.mount_point.is_none() && !v.fstype.is_empty()
}

// ---------------------------------------------------------------------------------------------------------------- changes

/// The events a watcher gets for the change from `prev` to `now`.
pub fn diff(prev: &MountState, now: &MountState) -> Vec<Vec<String>> {
    let mut ev = Vec::new();
    if prev.service != now.service {
        ev.push(vec!["service".into(), yn(now.service).into()]);
    }
    for v in &now.volumes {
        match prev.volumes.iter().find(|p| p.id == v.id) {
            None => {
                ev.push(vec!["added".into(), v.id.clone(), v.name.clone()]);
                if let Some(m) = &v.mount_point {
                    ev.push(vec!["mounted".into(), v.id.clone(), m.clone()]);
                }
            }
            Some(p) => {
                if p.mount_point != v.mount_point {
                    match &v.mount_point {
                        Some(m) => ev.push(vec!["mounted".into(), v.id.clone(), m.clone()]),
                        None => ev.push(vec!["unmounted".into(), v.id.clone()]),
                    }
                }
            }
        }
    }
    for p in &prev.volumes {
        if !now.volumes.iter().any(|v| v.id == p.id) {
            ev.push(vec!["removed".into(), p.id.clone(), p.name.clone()]);
        }
    }
    ev
}

/// What a new watcher is told first: the state as it is.
pub fn snapshot_events(s: &MountState) -> Vec<Vec<String>> {
    diff(&MountState { service: false, volumes: Vec::new() }, s)
        .into_iter()
        // `service no` is the starting point of the comparison and not news
        .filter(|e| !(e[0] == "service" && e[1] == "no"))
        .collect()
}

pub fn yn(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// Volumes that were mounted and have vanished (without the person asking for an eject): the drive was pulled out.
pub fn pulled_out<'a>(prev: &'a MountState, now: &MountState, expected: &HashSet<String>) -> Vec<&'a Volume> {
    prev.volumes.iter().filter(|p| p.mount_point.is_some() && !expected.contains(&p.id) && !now.volumes.iter().any(|v| v.id == p.id)).collect()
}

// ------------------------------------------------------------------------------------------------------- notifications

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// The same id again replaces the card.
    pub id: String,
    pub title: String,
    pub body: String,
    pub icon: &'static str,
    pub critical: bool,
}

fn icon(v: &Volume) -> &'static str {
    if v.removable {
        "usb"
    } else {
        "drive"
    }
}

pub fn note_mounted(v: &Volume, path: &str) -> Note {
    Note { id: format!("disk.{}", v.id), title: v.name.clone(), body: format!("Mounted at {}", clean_text(path, 200)), icon: icon(v), critical: false }
}

pub fn note_safe_to_remove(name: &str, id: &str) -> Note {
    Note { id: format!("disk.{id}"), title: name.to_string(), body: "It is safe to remove this drive now.".into(), icon: "usb", critical: false }
}

pub fn note_pulled_out(v: &Volume) -> Note {
    Note { id: format!("disk.{}", v.id), title: format!("{} was removed", v.name), body: "It was taken out without being ejected first. Files that were being copied may be incomplete.".into(), icon: "usb", critical: true }
}

pub fn note_failed(id: &str, name: &str, why: &str) -> Note {
    Note { id: format!("disk.{id}"), title: name.to_string(), body: why.to_string(), icon: "usb", critical: false }
}

// -------------------------------------------------------------------------------------------------------------- errors

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Mount,
    Unmount,
    Eject,
}

/// Splits what the bus layer says (`org.freedesktop.UDisks2.Error.DeviceBusy: text`) into (`DeviceBusy`, `text`). Anything else
/// has the kind `""`.
pub fn split_error(s: &str) -> (String, String) {
    const PREFIX: &str = "org.freedesktop.UDisks2.Error.";
    match s.strip_prefix(PREFIX) {
        Some(rest) => match rest.split_once(':') {
            Some((k, t)) => (k.trim().to_string(), t.trim().to_string()),
            None => (rest.trim().to_string(), String::new()),
        },
        None => (String::new(), s.trim().to_string()),
    }
}

/// An error of UDisks2 in words for a person.
pub fn friendly_error(op: Op, name: &str, kind: &str, text: &str) -> String {
    let text = clean_text(text.lines().next().unwrap_or(""), 160);
    let verb = match op {
        Op::Mount => "mounted",
        Op::Unmount => "unmounted",
        Op::Eject => "ejected",
    };
    match kind {
        "NotAuthorized" | "NotAuthorizedCanObtain" | "NotAuthorizedDismissed" => format!("You are not allowed to do that with {name}. An administrator has to allow it."),
        "DeviceBusy" => format!("{name} is in use. Close the programs that use it and try again."),
        "OptionNotPermitted" => format!("{name} cannot be mounted like that."),
        "NotSupported" => format!("{name} cannot be {verb}: this drive does not support it."),
        "Cancelled" => format!("{name} was not {verb}: the request was cancelled."),
        _ if text.is_empty() => format!("{name} could not be {verb}."),
        _ => format!("{name} could not be {verb}: {text}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vol(id: &str) -> Volume {
        Volume { id: id.into(), device: format!("/dev/{id}"), name: id.to_uppercase(), fstype: "vfat".into(), size: 32_000_000_000, removable: true, auto: true, drive: Some("stick".into()), ..Volume::default() }
    }

    #[test]
    fn sizes_are_written_the_way_a_drive_is_sold() {
        assert_eq!(format_size(32_000_000_000), "32 GB");
        assert_eq!(format_size(1_500_000_000), "1.5 GB");
        assert_eq!(format_size(512_000_000), "512 MB");
        assert_eq!(format_size(15_930_000_000), "16 GB");
        assert_eq!(format_size(2_000_000_000_000), "2 TB");
        assert_eq!(format_size(7_800_000_000), "7.8 GB");
        assert_eq!(format_size(999), "999 bytes");
        assert_eq!(format_size(4_000), "4 kB");
    }

    #[test]
    fn a_volume_is_called_by_its_label_then_the_hint_then_its_size() {
        assert_eq!(display_name("PHOTOS", "hint", 1), "PHOTOS");
        assert_eq!(display_name("  ", "Backup", 1), "Backup");
        assert_eq!(display_name("", "", 32_000_000_000), "32 GB Volume");
        assert_eq!(display_name("", "", 0), "Volume");
        // a label cannot carry control characters into a notification or a list row
        assert_eq!(display_name("A\nB\u{1b}[31m", "", 1), "AB[31m");
        assert_eq!(display_name(&"x".repeat(300), "", 1).chars().count(), 64);
    }

    #[test]
    fn a_drive_is_called_by_vendor_and_model_without_padding() {
        assert_eq!(drive_name("Kingston ", "  DataTraveler 3.0   "), "Kingston DataTraveler 3.0");
        assert_eq!(drive_name("", ""), "Drive");
    }

    #[test]
    fn only_a_plain_unmounted_removable_volume_that_was_not_dealt_with_is_automounted() {
        let none = HashSet::new();
        let v = vol("sdb1");
        assert!(wants_automount(&v, true, &none));
        assert!(!wants_automount(&v, false, &none), "switched off");
        assert!(!wants_automount(&Volume { mount_point: Some("/mnt".into()), ..v.clone() }, true, &none), "already mounted");
        assert!(!wants_automount(&Volume { removable: false, ..v.clone() }, true, &none), "an internal disk");
        assert!(!wants_automount(&Volume { system: true, ..v.clone() }, true, &none), "a system volume");
        assert!(!wants_automount(&Volume { auto: false, ..v.clone() }, true, &none), "udisks says not to");
        assert!(!wants_automount(&Volume { locked: true, ..v.clone() }, true, &none), "encrypted");
        assert!(!wants_automount(&Volume { fstype: String::new(), ..v.clone() }, true, &none), "no filesystem");
        let handled: HashSet<String> = ["sdb1".to_string()].into();
        assert!(!wants_automount(&v, true, &handled), "the person unmounted it");
    }

    #[test]
    fn changes_become_events_in_a_fixed_order() {
        let a = vol("sdb1");
        let mounted = Volume { mount_point: Some("/run/media/me/SDB1".into()), ..a.clone() };
        let empty = MountState { service: true, volumes: vec![] };
        let with = MountState { service: true, volumes: vec![a.clone()] };
        let with_mounted = MountState { service: true, volumes: vec![mounted.clone()] };
        assert_eq!(diff(&empty, &with), [["added", "sdb1", "SDB1"]]);
        assert_eq!(diff(&with, &with_mounted), [["mounted", "sdb1", "/run/media/me/SDB1"]]);
        assert_eq!(diff(&with_mounted, &with), [["unmounted", "sdb1"]]);
        assert_eq!(diff(&with_mounted, &empty), [["removed", "sdb1", "SDB1"]]);
        assert_eq!(diff(&empty, &with_mounted), vec![vec!["added", "sdb1", "SDB1"], vec!["mounted", "sdb1", "/run/media/me/SDB1"]]);
        assert!(diff(&with, &with).is_empty());
        let off = MountState { service: false, volumes: vec![] };
        assert_eq!(diff(&with, &off), vec![vec!["service", "no"], vec!["removed", "sdb1", "SDB1"]]);
        assert_eq!(diff(&off, &empty), vec![vec!["service", "yes"]]);
    }

    #[test]
    fn a_new_watcher_is_told_what_is_there() {
        let m = Volume { mount_point: Some("/m".into()), ..vol("sdb1") };
        let s = MountState { service: true, volumes: vec![m, vol("sdc1")] };
        assert_eq!(snapshot_events(&s), vec![vec!["service", "yes"], vec!["added", "sdb1", "SDB1"], vec!["mounted", "sdb1", "/m"], vec!["added", "sdc1", "SDC1"]]);
        assert_eq!(snapshot_events(&MountState::default()), Vec::<Vec<String>>::new(), "no service and nothing to say");
    }

    #[test]
    fn a_mounted_volume_that_vanished_was_pulled_out_unless_the_person_ejected_it() {
        let m = Volume { mount_point: Some("/m".into()), ..vol("sdb1") };
        let prev = MountState { service: true, volumes: vec![m.clone(), vol("sdc1")] };
        let now = MountState { service: true, volumes: vec![] };
        let none = HashSet::new();
        let got = pulled_out(&prev, &now, &none);
        assert_eq!(got.len(), 1, "only the one that was mounted: nothing was open on the other");
        assert_eq!(got[0].id, "sdb1");
        let expected: HashSet<String> = ["sdb1".to_string()].into();
        assert!(pulled_out(&prev, &now, &expected).is_empty());
        // it is still there
        assert!(pulled_out(&prev, &prev, &none).is_empty());
    }

    #[test]
    fn errors_are_split_and_put_into_words() {
        assert_eq!(split_error("org.freedesktop.UDisks2.Error.DeviceBusy: target is busy"), ("DeviceBusy".into(), "target is busy".into()));
        assert_eq!(split_error("org.freedesktop.UDisks2.Error.Failed"), ("Failed".into(), String::new()));
        assert_eq!(split_error("something else: x"), (String::new(), "something else: x".into()));
        let busy = friendly_error(Op::Unmount, "PHOTOS", "DeviceBusy", "Error unmounting /dev/sdb1: target is busy");
        assert!(busy.contains("PHOTOS is in use") && !busy.contains("/dev/"), "{busy}");
        let auth = friendly_error(Op::Mount, "PHOTOS", "NotAuthorizedCanObtain", "Not authorized to perform operation");
        assert!(auth.contains("not allowed") && auth.contains("administrator"), "{auth}");
        assert_eq!(friendly_error(Op::Mount, "X", "Failed", "wrong fs type, bad option\nsecond line"), "X could not be mounted: wrong fs type, bad option");
        assert_eq!(friendly_error(Op::Eject, "X", "", ""), "X could not be ejected.");
        assert!(friendly_error(Op::Eject, "X", "NotSupported", "").contains("does not support"));
    }

    #[test]
    fn notes_do_not_carry_what_a_label_could_hide() {
        let n = note_mounted(&Volume { name: "Photos".into(), ..vol("sdb1") }, "/run/media/me/Photos");
        assert_eq!((n.title.as_str(), n.body.as_str(), n.icon, n.critical), ("Photos", "Mounted at /run/media/me/Photos", "usb", false));
        assert!(note_pulled_out(&vol("sdb1")).critical);
        assert_eq!(note_mounted(&Volume { removable: false, ..vol("sda2") }, "/mnt").icon, "drive");
        assert_eq!(note_safe_to_remove("Photos", "sdb1").id, "disk.sdb1");
    }

    #[test]
    fn the_list_has_removable_drives_first_then_by_name() {
        let d = Disks { volumes: vec![Volume { removable: false, name: "Data".into(), id: "sda2".into(), ..vol("sda2") }, Volume { name: "zeta".into(), ..vol("sdc1") }, Volume { name: "Alpha".into(), ..vol("sdb1") }], drives: vec![] }.sorted();
        let ids: Vec<&str> = d.volumes.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["sdb1", "sdc1", "sda2"]);
    }

    #[test]
    fn the_volumes_of_one_drive_are_found_together() {
        let a = vol("sdb1");
        let b = vol("sdb2");
        let other = Volume { drive: Some("other".into()), ..vol("sdc1") };
        let d = Disks { volumes: vec![a.clone(), b, other], drives: vec![] };
        assert_eq!(d.on_drive_of(&a).len(), 2);
        let loose = Volume { drive: None, ..vol("loop0") };
        assert_eq!(d.on_drive_of(&loose).len(), 1);
    }
}
