//! Turning UDisks2's `GetManagedObjects` answer into [`Disks`].

use malva_bus::{v_array, v_bytes, Managed, Props};

use crate::model::*;

pub const ROOT: &str = "/org/freedesktop/UDisks2";
const BLOCK: &str = "org.freedesktop.UDisks2.Block";
const FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const ENCRYPTED: &str = "org.freedesktop.UDisks2.Encrypted";
const DRIVE: &str = "org.freedesktop.UDisks2.Drive";

fn last(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A byte string UDisks2 sends (`ay`, NUL-terminated) as text.
fn path_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes.split(|b| *b == 0).next().unwrap_or(&[])).into_owned()
}

fn mount_point(fs: &Props) -> Option<String> {
    let raw = fs.raw("MountPoints")?;
    v_array(raw).into_iter().filter_map(v_bytes).map(|b| path_text(&b)).find(|p| !p.is_empty())
}

/// Buses of drives that are taken away and plugged in: they count as removable even when the drive does not say so.
fn external_bus(bus: &str) -> bool {
    matches!(bus, "usb" | "ieee1394" | "sdio")
}

pub fn parse(managed: &Managed) -> Disks {
    let mut drives = Vec::new();
    for (path, ifaces) in managed {
        if !path.starts_with(&format!("{ROOT}/drives/")) {
            continue;
        }
        let Some(d) = ifaces.get(DRIVE) else { continue };
        let bus = d.str("ConnectionBus").unwrap_or_default();
        drives.push(Drive {
            id: last(path).to_string(),
            name: drive_name(&d.str("Vendor").unwrap_or_default(), &d.str("Model").unwrap_or_default()),
            removable: d.bool("Removable").unwrap_or(false) || external_bus(&bus),
            ejectable: d.bool("Ejectable").unwrap_or(false),
            can_power_off: d.bool("CanPowerOff").unwrap_or(false),
            optical: d.bool("Optical").unwrap_or(false),
        });
    }

    // a LUKS volume that has been unlocked is listed through the device that shows its contents, not through itself
    let backing: Vec<String> = managed.values().filter_map(|ifaces| ifaces.get(BLOCK)).filter_map(|b| b.str("CryptoBackingDevice")).filter(|p| p != "/" && !p.is_empty()).collect();

    let mut volumes = Vec::new();
    for (path, ifaces) in managed {
        if !path.starts_with(&format!("{ROOT}/block_devices/")) {
            continue;
        }
        let Some(b) = ifaces.get(BLOCK) else { continue };
        let id = last(path).to_string();
        if b.bool("HintIgnore").unwrap_or(false) || ["loop", "ram", "zram"].iter().any(|p| id.starts_with(p)) {
            continue;
        }
        let fs = ifaces.get(FILESYSTEM);
        let locked = fs.is_none() && ifaces.contains_key(ENCRYPTED) && !backing.iter().any(|p| p == path);
        if fs.is_none() && !locked {
            continue;
        }
        let drive = b.str("Drive").filter(|p| p.starts_with(&format!("{ROOT}/drives/"))).map(|p| last(&p).to_string()).filter(|d| drives.iter().any(|x| x.id == *d));
        let system = b.bool("HintSystem").unwrap_or(false);
        let removable = !system && drive.as_ref().and_then(|d| drives.iter().find(|x| x.id == *d)).map(|d| d.removable).unwrap_or(false);
        let size = b.u64("Size").unwrap_or(0);
        let device = b.bytes("Device").map(|d| path_text(&d)).filter(|d| !d.is_empty()).unwrap_or_else(|| format!("/dev/{id}"));
        volumes.push(Volume {
            device,
            name: display_name(&b.str("IdLabel").unwrap_or_default(), &b.str("HintName").unwrap_or_default(), size),
            fstype: clean_text(&b.str("IdType").unwrap_or_default(), 32),
            size,
            read_only: b.bool("ReadOnly").unwrap_or(false),
            removable,
            system,
            auto: b.bool("HintAuto").unwrap_or(false),
            locked,
            drive,
            mount_point: fs.and_then(mount_point),
            id,
        });
    }
    Disks { volumes, drives }.sorted()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use zbus::zvariant::{ObjectPath, OwnedValue, Value};

    fn ov(v: Value<'_>) -> OwnedValue {
        OwnedValue::try_from(v).unwrap()
    }

    fn props(items: Vec<(&str, OwnedValue)>) -> Props {
        Props(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    fn s(x: &str) -> OwnedValue {
        ov(Value::new(x))
    }

    fn b(x: bool) -> OwnedValue {
        ov(Value::new(x))
    }

    fn path(x: &str) -> OwnedValue {
        ov(Value::ObjectPath(ObjectPath::try_from(x.to_string()).unwrap()))
    }

    fn nul(x: &str) -> OwnedValue {
        let mut v = x.as_bytes().to_vec();
        v.push(0);
        ov(Value::new(v))
    }

    fn mounts(points: &[&str]) -> OwnedValue {
        let v: Vec<Vec<u8>> = points.iter().map(|p| nul_bytes(p)).collect();
        ov(Value::new(v))
    }

    fn nul_bytes(x: &str) -> Vec<u8> {
        let mut v = x.as_bytes().to_vec();
        v.push(0);
        v
    }

    fn block(id: &str, label: &str, fstype: &str, drive: &str, extra: Vec<(&str, OwnedValue)>) -> (String, HashMap<String, Props>) {
        let mut items = vec![
            ("Device", nul(&format!("/dev/{id}"))),
            ("IdLabel", s(label)),
            ("IdType", s(fstype)),
            ("Size", ov(Value::new(32_000_000_000u64))),
            ("ReadOnly", b(false)),
            ("HintAuto", b(true)),
            ("HintIgnore", b(false)),
            ("HintSystem", b(false)),
            ("HintName", s("")),
            ("Drive", path(drive)),
            ("CryptoBackingDevice", path("/")),
        ];
        items.extend(extra);
        let mut m = HashMap::new();
        m.insert(BLOCK.to_string(), props(items));
        (format!("{ROOT}/block_devices/{id}"), m)
    }

    fn with_fs(mut o: (String, HashMap<String, Props>), at: &[&str]) -> (String, HashMap<String, Props>) {
        o.1.insert(FILESYSTEM.to_string(), props(vec![("MountPoints", mounts(at))]));
        o
    }

    fn drive(id: &str, removable: bool, bus: &str) -> (String, HashMap<String, Props>) {
        let mut m = HashMap::new();
        m.insert(
            DRIVE.to_string(),
            props(vec![("Vendor", s("Kingston ")), ("Model", s("DataTraveler")), ("Removable", b(removable)), ("Ejectable", b(false)), ("CanPowerOff", b(true)), ("Optical", b(false)), ("ConnectionBus", s(bus))]),
        );
        (format!("{ROOT}/drives/{id}"), m)
    }

    fn managed(items: Vec<(String, HashMap<String, Props>)>) -> Managed {
        items.into_iter().collect()
    }

    #[test]
    fn a_usb_stick_is_a_removable_volume_with_its_label_and_mount_point() {
        let d = parse(&managed(vec![drive("Kingston", true, "usb"), with_fs(block("sdb1", "PHOTOS", "vfat", &format!("{ROOT}/drives/Kingston"), vec![]), &["/run/media/me/PHOTOS"])]));
        assert_eq!(d.drives.len(), 1);
        assert_eq!(d.drives[0].name, "Kingston DataTraveler");
        let v = &d.volumes[0];
        assert_eq!((v.id.as_str(), v.device.as_str(), v.name.as_str(), v.fstype.as_str()), ("sdb1", "/dev/sdb1", "PHOTOS", "vfat"));
        assert!(v.removable && v.auto && !v.system && !v.locked && !v.read_only);
        assert_eq!(v.mount_point.as_deref(), Some("/run/media/me/PHOTOS"));
        assert_eq!(v.drive.as_deref(), Some("Kingston"));
        assert_eq!(v.state(), "mounted");
    }

    #[test]
    fn an_external_disk_that_does_not_say_removable_still_counts_through_its_bus() {
        let d = parse(&managed(vec![drive("Seagate", false, "usb"), with_fs(block("sdc1", "Backup", "ext4", &format!("{ROOT}/drives/Seagate"), vec![]), &[])]));
        assert!(d.volumes[0].removable);
        let d = parse(&managed(vec![drive("Samsung", false, "ata"), with_fs(block("sda2", "Data", "ext4", &format!("{ROOT}/drives/Samsung"), vec![("HintSystem", b(true))]), &["/data"])]));
        assert!(!d.volumes[0].removable && d.volumes[0].system);
    }

    #[test]
    fn a_system_volume_on_a_removable_drive_is_not_removable() {
        let d = parse(&managed(vec![drive("K", true, "usb"), with_fs(block("sdb1", "X", "vfat", &format!("{ROOT}/drives/K"), vec![("HintSystem", b(true))]), &[])]));
        assert!(!d.volumes[0].removable);
    }

    #[test]
    fn what_is_not_a_filesystem_or_is_to_be_ignored_is_not_listed() {
        let k = format!("{ROOT}/drives/K");
        let d = parse(&managed(vec![
            drive("K", true, "usb"),
            // a whole disk with a partition table: no filesystem
            block("sdb", "", "", &k, vec![]),
            // told to be ignored
            with_fs(block("sdb2", "HIDDEN", "ext4", &k, vec![("HintIgnore", b(true))]), &[]),
            // a loop device
            with_fs(block("loop3", "snap", "squashfs", &k, vec![]), &["/snap/x"]),
            with_fs(block("sdb1", "OK", "vfat", &k, vec![]), &[]),
        ]));
        let ids: Vec<&str> = d.volumes.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["sdb1"]);
    }

    #[test]
    fn an_encrypted_volume_is_locked_until_its_contents_show_up_as_a_device() {
        let k = format!("{ROOT}/drives/K");
        let locked = || {
            let mut o = block("sdb1", "", "crypto_LUKS", &k, vec![]);
            o.1.insert(ENCRYPTED.to_string(), props(vec![]));
            o
        };
        let d = parse(&managed(vec![drive("K", true, "usb"), locked()]));
        assert_eq!(d.volumes.len(), 1);
        assert_eq!(d.volumes[0].state(), "locked");

        // unlocked: the contents are listed (and mounted through their own device), the encrypted one is not
        let clear = with_fs(block("dm-0", "Secret", "ext4", &k, vec![("CryptoBackingDevice", path(&format!("{ROOT}/block_devices/sdb1")))]), &[]);
        let d = parse(&managed(vec![drive("K", true, "usb"), locked(), clear]));
        let ids: Vec<&str> = d.volumes.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["dm-0"]);
    }

    #[test]
    fn a_volume_without_a_label_is_named_by_its_size_and_one_without_a_drive_still_works() {
        let d = parse(&managed(vec![with_fs(block("sdd1", "", "exfat", "/", vec![]), &[])]));
        assert_eq!(d.volumes[0].name, "32 GB Volume");
        assert_eq!(d.volumes[0].drive, None);
        assert!(!d.volumes[0].removable);
    }

    #[test]
    fn a_drive_that_is_not_there_is_not_claimed() {
        let d = parse(&managed(vec![with_fs(block("sdd1", "X", "vfat", &format!("{ROOT}/drives/Gone"), vec![]), &[])]));
        assert_eq!(d.volumes[0].drive, None);
    }

    #[test]
    fn several_mount_points_give_the_first_and_none_gives_none() {
        let k = format!("{ROOT}/drives/K");
        let d = parse(&managed(vec![drive("K", true, "usb"), with_fs(block("sdb1", "X", "vfat", &k, vec![]), &["/a", "/b"]), with_fs(block("sdb2", "Y", "vfat", &k, vec![]), &[])]));
        let by: HashMap<&str, Option<&str>> = d.volumes.iter().map(|v| (v.id.as_str(), v.mount_point.as_deref())).collect();
        assert_eq!(by["sdb1"], Some("/a"));
        assert_eq!(by["sdb2"], None);
    }
}
