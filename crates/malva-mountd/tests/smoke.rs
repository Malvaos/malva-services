//! The real `malva-mountd` on a real (private) D-Bus, against a fake UDisks2, with the real `malva-settingsd` and a panel played
//! by a datagram socket.

use std::os::unix::net::UnixDatagram;
use std::time::Duration;

use malva_core::ctl::Client;
use malva_core::notify::{Notification, Urgency};
use malva_core::paths::Dirs;
use malva_core::settings::Settings;
use malva_fakes::udisks::{DriveData, FakeUdisks, VolData};
use malva_testkit::{eventually, tree, Bus, InProc, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-mountd");
const T: Duration = Duration::from_secs(10);
const GB32: u64 = 32_000_000_000;

struct World {
    rig: Rig,
    dirs: Dirs,
    ud: Option<FakeUdisks>,
    panel: UnixDatagram,
    bus: Bus,
    _settingsd: InProc,
}

/// `before` runs with the fake UDisks2 before the daemon starts (what is plugged in already).
fn start(settings: &str, conf: &str, with_udisks: bool, before: impl FnOnce(&FakeUdisks)) -> Option<World> {
    let bus = Bus::start()?;
    let ud = with_udisks.then(|| FakeUdisks::start(&bus.address));
    if let Some(u) = &ud {
        before(u);
    }
    let (root, dirs) = tree();
    std::fs::create_dir_all(dirs.config_file("x").parent().unwrap()).unwrap();
    std::fs::write(dirs.config_file("settings.conf"), settings).unwrap();
    let panel_path = dirs.panel_socket();
    std::fs::create_dir_all(panel_path.parent().unwrap()).unwrap();
    let panel = UnixDatagram::bind(&panel_path).unwrap();
    panel.set_read_timeout(Some(T)).unwrap();
    let sd = InProc::start("settingsd", &dirs, "", malva_settingsd::run);
    std::fs::write(dirs.config_file("mountd.conf"), format!("bus-address = {}\npoll-seconds = 1\nrefresh-gap-ms = 50\n{conf}\n", bus.address)).unwrap();
    let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
    rig.wait_ready(T);
    Some(World { rig, dirs, ud, panel, bus, _settingsd: sd })
}

macro_rules! world {
    ($settings:expr) => {
        world!($settings, true, |_u: &FakeUdisks| {})
    };
    ($settings:expr, conf $conf:expr) => {
        match start($settings, $conf, true, |_u: &FakeUdisks| {}) {
            Some(w) => w,
            None => {
                eprintln!("SKIPPED: dbus-daemon is not installed");
                return;
            }
        }
    };
    ($settings:expr, $with:expr, $before:expr) => {
        match start($settings, "", $with, $before) {
            Some(w) => w,
            None => {
                eprintln!("SKIPPED: dbus-daemon is not installed");
                return;
            }
        }
    };
}

fn stick(u: &FakeUdisks, drive: &str, vols: &[(&str, &str)]) {
    u.plug(
        DriveData::usb_stick(drive, "Kingston", "DataTraveler", GB32),
        vols.iter().map(|(id, label)| VolData::filesystem(id, drive, label, "vfat", GB32)).collect(),
    );
}

impl World {
    fn ud(&self) -> &FakeUdisks {
        self.ud.as_ref().expect("no fake udisks")
    }

    fn ctl(&self) -> Client {
        Client::at(&self.dirs, "mountd")
    }

    fn call(&self, verb: &str, args: &[&str]) -> Result<Vec<Vec<String>>, malva_core::ctl::CtlError> {
        self.ctl().call(verb, args)
    }

    fn one(&self, verb: &str, id: &str) -> Result<String, String> {
        self.ctl().call_one(verb, &[id]).map_err(|e| e.to_string())
    }

    fn status(&self, key: &str) -> String {
        self.call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
    }

    fn wait_status(&self, key: &str, want: &str) {
        assert!(eventually(T, || (self.status(key) == want).then_some(())).is_some(), "status {key} stayed {:?}, wanted {want}\n{}", self.status(key), self.rig.log());
    }

    fn wait_mounted(&self, id: &str) -> String {
        eventually(T, || self.ud().mounted(id)).unwrap_or_else(|| panic!("{id} was not mounted\n{}", self.rig.log()))
    }

    fn list(&self) -> Vec<Vec<String>> {
        self.call("list", &[]).unwrap()
    }

    fn row(&self, id: &str) -> Option<Vec<String>> {
        self.list().into_iter().find(|r| r[0] == id)
    }

    /// The next notification the panel gets, if one comes within `ms`.
    fn note_within(&self, ms: u64) -> Option<Notification> {
        self.panel.set_read_timeout(Some(Duration::from_millis(ms))).unwrap();
        let mut buf = vec![0u8; 70_000];
        let n = self.panel.recv(&mut buf).ok()?;
        Notification::from_wire(std::str::from_utf8(&buf[..n]).unwrap())
    }

    fn note(&self) -> Notification {
        self.note_within(10_000).unwrap_or_else(|| panic!("the panel got nothing\n{}", self.rig.log()))
    }

    fn mount_calls(&self, id: &str) -> usize {
        self.ud().calls().iter().filter(|c| c.starts_with(&format!("Mount({id},"))).count()
    }

    fn settle(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

// ---- automounting -----------------------------------------------------------------------------------------------------------

#[test]
fn a_usb_stick_that_is_plugged_in_is_mounted_and_the_panel_says_so() {
    let w = world!("");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
    assert_eq!(w.wait_mounted("sdb1"), "/run/media/tester/PHOTOS");
    let n = w.note();
    assert_eq!((n.title.as_str(), n.icon.as_str(), n.id.as_deref(), n.urgency), ("PHOTOS", "usb", Some("disk.sdb1"), Urgency::Normal));
    assert_eq!(n.body, "Mounted at /run/media/tester/PHOTOS");
    // mounted with UDisks2's own options: none are passed
    assert_eq!(w.mount_calls("sdb1"), 1);
    assert!(w.ud().calls().contains(&"Mount(sdb1,[])".to_string()), "{:?}", w.ud().calls());
    assert!(eventually(T, || w.row("sdb1").filter(|r| r[4] == "mounted").map(|_| ())).is_some());
    assert_eq!(w.row("sdb1").unwrap(), ["sdb1", "PHOTOS", "vfat", "32000000000", "mounted", "/run/media/tester/PHOTOS", "yes", "no", "/dev/sdb1"]);
}

#[test]
fn what_is_plugged_in_when_the_service_starts_is_mounted_too() {
    let w = world!("", true, |u: &FakeUdisks| stick(u, "Kingston", &[("sdb1", "PHOTOS"), ("sdb2", "")]));
    assert_eq!(w.wait_mounted("sdb1"), "/run/media/tester/PHOTOS");
    // no label: the mount point is named after the UUID, and the person sees the size
    assert_eq!(w.wait_mounted("sdb2"), "/run/media/tester/UUID-sdb2");
    assert_eq!(w.row("sdb2").unwrap()[1], "32 GB Volume");
}

#[test]
fn internal_disks_and_everything_that_says_no_are_left_alone() {
    let w = world!("", true, |u: &FakeUdisks| {
        u.plug(DriveData::internal("Samsung", 500_000_000_000), vec![VolData::filesystem("sda2", "Samsung", "Data", "ext4", 400_000_000_000).system()]);
        u.plug(
            DriveData::usb_stick("Odd", "No", "Auto", GB32),
            vec![
                VolData { hint_auto: false, ..VolData::filesystem("sdc1", "Odd", "NOAUTO", "vfat", GB32) },
                VolData { hint_ignore: true, ..VolData::filesystem("sdc2", "Odd", "HIDDEN", "vfat", GB32) },
                VolData { usage: "other".into(), ..VolData::filesystem("sdc3", "Odd", "SWAP", "swap", GB32) },
                VolData { fstype: "crypto_LUKS".into(), usage: "crypto".into(), ..VolData::filesystem("sdc4", "Odd", "", "crypto_LUKS", GB32) },
            ],
        );
        // the one that is mounted: read-only is fine
        u.plug(DriveData::usb_stick("Ro", "Read", "Only", GB32), vec![VolData { read_only: true, ..VolData::filesystem("sdd1", "Ro", "ROM", "iso9660", GB32) }]);
    });
    w.wait_mounted("sdd1");
    w.settle(1500);
    let mounts: Vec<String> = w.ud().calls().into_iter().filter(|c| c.starts_with("Mount(")).collect();
    assert_eq!(mounts, ["Mount(sdd1,[])"], "{mounts:?}");
    // the internal disk, the one that says no and the encrypted one are listed (hidden ones and swap are not)
    let ids: Vec<String> = w.list().into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, ["sdc4", "sdc1", "sdd1", "sda2"], "removable first, then by name (\"32 GB Volume\", NOAUTO, ROM): {ids:?}");
    assert_eq!(w.row("sdc4").unwrap()[4], "locked");
    assert_eq!(w.row("sda2").unwrap()[6], "no", "an internal disk is not removable");
    assert_eq!(w.status("volumes"), "4");
    assert_eq!(w.status("removable"), "3");
}

#[test]
fn a_volume_the_person_unmounted_is_not_mounted_behind_their_back() {
    let w = world!("");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
    w.wait_mounted("sdb1");
    assert_eq!(w.one("unmount", "sdb1").unwrap(), "unmounted");
    assert_eq!(w.ud().mounted("sdb1"), None);
    w.call("refresh", &[]).unwrap();
    w.settle(2500);
    assert_eq!(w.ud().mounted("sdb1"), None, "mounted again");
    assert_eq!(w.mount_calls("sdb1"), 1);

    // taken out and plugged in again, it is a new arrival
    w.ud().yank("Kingston");
    w.wait_status("volumes", "0");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
    w.wait_mounted("sdb1");
    assert_eq!(w.mount_calls("sdb1"), 2);
}

#[test]
fn a_volume_that_another_program_unmounts_is_not_mounted_again_either() {
    let w = world!("");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
    let at = w.wait_mounted("sdb1");
    w.ud().set_mounted_externally("sdb1", None);
    assert!(eventually(T, || w.row("sdb1").filter(|r| r[4] == "unmounted").map(|_| ())).is_some());
    w.settle(2200);
    assert_eq!(w.ud().mounted("sdb1"), None, "was at {at}");
    assert_eq!(w.mount_calls("sdb1"), 1);
}

#[test]
fn a_volume_somebody_else_had_mounted_is_not_mounted_again_after_they_unmount_it() {
    let w = world!("");
    // a drive that comes with a mount already (another program was first)
    w.ud().plug(DriveData::usb_stick("Kingston", "Kingston", "DataTraveler", GB32), vec![VolData { mounted: Some("/media/other/PHOTOS".into()), ..VolData::filesystem("sdb1", "Kingston", "PHOTOS", "vfat", GB32) }]);
    assert!(eventually(T, || w.row("sdb1").filter(|r| r[4] == "mounted").map(|_| ())).is_some());
    w.ud().set_mounted_externally("sdb1", None);
    assert!(eventually(T, || w.row("sdb1").filter(|r| r[4] == "unmounted").map(|_| ())).is_some());
    w.settle(2200);
    assert_eq!(w.ud().mounted("sdb1"), None, "mounted behind the back of the person who just unmounted it");
    assert_eq!(w.mount_calls("sdb1"), 0);
}

#[test]
fn with_automount_off_nothing_is_mounted_and_switching_it_on_later_leaves_what_is_there_alone() {
    let w = world!("media.automount = false\n");
    assert_eq!(w.status("automount"), "no");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
    assert!(eventually(T, || w.row("sdb1").map(|_| ())).is_some());
    w.settle(1800);
    assert_eq!(w.ud().mounted("sdb1"), None);

    Settings::connect(&w.dirs).set("media.automount", "true").unwrap();
    w.wait_status("automount", "yes");
    w.settle(2200);
    assert_eq!(w.ud().mounted("sdb1"), None, "it was there before automounting was switched on");
    // what is plugged in from now on is mounted
    stick(w.ud(), "Other", &[("sdc1", "VIDEOS")]);
    w.wait_mounted("sdc1");
    assert_eq!(w.mount_calls("sdb1"), 0);
}

#[test]
fn a_mount_that_fails_is_said_in_words_once_and_not_tried_again() {
    let w = world!("");
    w.ud().fail("Mount:sdb1", "Failed", "wrong fs type, bad option, bad superblock on /dev/sdb1\nsecond line");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
    let n = w.note();
    assert_eq!(n.title, "PHOTOS");
    assert_eq!(n.body, "PHOTOS could not be mounted: wrong fs type, bad option, bad superblock on /dev/sdb1");
    assert_eq!(n.urgency, Urgency::Normal);
    w.call("refresh", &[]).unwrap();
    w.settle(2200);
    assert_eq!(w.mount_calls("sdb1"), 1);
    assert!(w.note_within(300).is_none(), "said again");

    // permission: not the daemon's decision, and it says so
    w.ud().fail("Mount:sdc1", "NotAuthorizedCanObtain", "Not authorized to perform operation");
    stick(w.ud(), "Other", &[("sdc1", "VIDEOS")]);
    let n = w.note();
    assert!(n.body.contains("not allowed") && n.body.contains("administrator"), "{}", n.body);
}

// ---- the verbs --------------------------------------------------------------------------------------------------------------

#[test]
fn mount_and_unmount_by_hand_and_what_goes_wrong() {
    let w = world!("media.automount = false\n");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS"), ("sdb2", "VIDEOS")]);
    assert!(eventually(T, || w.row("sdb2").map(|_| ())).is_some());

    assert_eq!(w.one("mount", "sdb1").unwrap(), "/run/media/tester/PHOTOS");
    assert_eq!(w.ud().mounted("sdb1").as_deref(), Some("/run/media/tester/PHOTOS"));
    assert_eq!(w.row("sdb1").unwrap()[4], "mounted", "the list is up to date when the verb answers");
    // again: nothing is asked of UDisks2, the answer is where it is
    assert_eq!(w.one("mount", "sdb1").unwrap(), "/run/media/tester/PHOTOS");
    assert_eq!(w.mount_calls("sdb1"), 1);

    assert_eq!(w.one("unmount", "sdb1").unwrap(), "unmounted");
    assert_eq!(w.row("sdb1").unwrap()[4], "unmounted");
    // already unmounted is not an error
    assert_eq!(w.one("unmount", "sdb1").unwrap(), "unmounted");

    // in use
    w.one("mount", "sdb2").unwrap();
    w.ud().set_busy("sdb2", true);
    let e = w.one("unmount", "sdb2").unwrap_err();
    assert!(e.contains("VIDEOS is in use") && !e.contains("/dev/"), "{e}");
    w.ud().set_busy("sdb2", false);
    assert_eq!(w.one("unmount", "sdb2").unwrap(), "unmounted");

    // not allowed
    w.ud().fail("Mount:sdb1", "NotAuthorized", "no");
    let e = w.one("mount", "sdb1").unwrap_err();
    assert!(e.contains("not allowed"), "{e}");
    w.ud().stop_failing();

    // what is not a volume
    for bad in ["sdz9", "../../etc", "sdb1 sdb2", "x;reboot", ""] {
        let e = w.call("mount", &[bad]).unwrap_err().to_string();
        assert!(e.contains("no such volume") || e.contains("needs"), "{bad:?}: {e}");
    }
    assert!(w.ud().calls().iter().all(|c| !c.contains("..") && !c.contains(';')), "{:?}", w.ud().calls());
}

#[test]
fn an_encrypted_volume_cannot_be_mounted_from_here_and_says_why() {
    let w = world!("", true, |u: &FakeUdisks| {
        u.plug(DriveData::usb_stick("K", "K", "K", GB32), vec![VolData { usage: "crypto".into(), ..VolData::filesystem("sdb1", "K", "", "crypto_LUKS", GB32) }]);
    });
    assert_eq!(w.row("sdb1").unwrap()[4], "locked");
    let e = w.one("mount", "sdb1").unwrap_err();
    assert!(e.contains("encrypted") && e.contains("unlocked"), "{e}");
    assert_eq!(w.mount_calls("sdb1"), 0);
}

#[test]
fn eject_unmounts_everything_powers_the_drive_off_and_says_it_is_safe() {
    let w = world!("");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS"), ("sdb2", "VIDEOS")]);
    w.wait_mounted("sdb1");
    w.wait_mounted("sdb2");
    // two "mounted" notes
    w.note();
    w.note();
    assert_eq!(w.one("eject", "sdb1").unwrap(), "safe to remove");
    let calls = w.ud().calls();
    let at = |s: &str| calls.iter().position(|c| c == s).unwrap_or_else(|| panic!("{s} not in {calls:?}"));
    assert!(at("Unmount(sdb1)") < at("PowerOff(Kingston)") && at("Unmount(sdb2)") < at("PowerOff(Kingston)"), "{calls:?}");
    // with two volumes the drive is named, not one of the volumes
    let n = w.note();
    assert_eq!(n.title, "Kingston DataTraveler");
    assert!(n.body.contains("safe to remove"), "{}", n.body);
    assert!(eventually(T, || (!w.ud().has_drive("Kingston")).then_some(())).is_some());
    w.wait_status("volumes", "0");
    // it went because it was ejected: not "taken out without ejecting"
    assert!(w.note_within(1500).is_none());
}

/// UDisks2 takes a drive's objects away when the kernel has let go of it, which can be before the reply to the power-off has been
/// read. The look that follows the eject must not call that "taken out without ejecting".
#[test]
fn a_drive_that_goes_before_the_reply_is_read_was_still_ejected() {
    let w = world!("");
    w.ud().set_removal_delay(0);
    for round in 0..12 {
        stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
        w.wait_mounted("sdb1");
        assert_eq!(w.note().body, "Mounted at /run/media/tester/PHOTOS", "round {round}");
        assert_eq!(w.one("eject", "sdb1").unwrap(), "safe to remove");
        assert!(w.note().body.contains("safe to remove"));
        w.wait_status("volumes", "0");
        let extra = w.note_within(300);
        assert!(extra.is_none(), "round {round}: {:?}", extra.map(|n| (n.title, n.body)));
    }
}

/// What a mount changed is in `list` when the daemon is done with it, not at the next look (here the next look is seconds away).
#[test]
fn list_shows_a_mount_as_soon_as_it_is_done() {
    let w = world!("", conf "refresh-gap-ms = 4000\npoll-seconds = 60");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
    assert_eq!(w.note().title, "PHOTOS");
    assert!(
        eventually(Duration::from_millis(1500), || w.row("sdb1").filter(|r| r[4] == "mounted").map(|_| ())).is_some(),
        "still {:?}\n{}",
        w.row("sdb1"),
        w.rig.log()
    );
}

#[test]
fn a_card_reader_is_ejected_and_stays() {
    let w = world!("", true, |u: &FakeUdisks| {
        u.plug(DriveData::card_reader("Reader", GB32), vec![VolData::filesystem("mmcblk0p1", "Reader", "CARD", "exfat", GB32)]);
    });
    w.wait_mounted("mmcblk0p1");
    w.note();
    assert_eq!(w.one("eject", "mmcblk0p1").unwrap(), "safe to remove");
    assert!(w.ud().calls().contains(&"Eject(Reader)".to_string()), "{:?}", w.ud().calls());
    assert!(!w.ud().calls().iter().any(|c| c.starts_with("PowerOff")));
    assert!(w.ud().has_drive("Reader"));
    assert_eq!(w.note().title, "CARD");
    w.wait_status("volumes", "0");
    assert!(w.note_within(1200).is_none(), "the card was ejected, not pulled out");
}

#[test]
fn eject_of_a_busy_drive_stops_and_a_later_pull_is_then_reported() {
    let w = world!("");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS"), ("sdb2", "VIDEOS")]);
    w.wait_mounted("sdb1");
    w.wait_mounted("sdb2");
    w.note();
    w.note();
    w.ud().set_busy("sdb2", true);
    let e = w.one("eject", "sdb1").unwrap_err();
    assert!(e.contains("VIDEOS is in use"), "{e}");
    assert!(!w.ud().calls().iter().any(|c| c.starts_with("PowerOff")), "powered off with a volume in use");
    assert!(w.ud().has_drive("Kingston"));

    // the person pulls it out anyway: that is "taken out without ejecting" (the failed eject was not an announcement)
    w.ud().yank("Kingston");
    let n = w.note();
    assert_eq!(n.urgency, Urgency::Critical);
    assert!(n.title.contains("was removed") && n.body.contains("without being ejected"), "{n:?}");
}

#[test]
fn eject_of_an_internal_volume_only_unmounts_it() {
    let w = world!("", true, |u: &FakeUdisks| {
        u.plug(DriveData::internal("Samsung", 500_000_000_000), vec![VolData::filesystem("sda2", "Samsung", "Data", "ext4", 400_000_000_000).system()]);
    });
    w.one("mount", "sda2").unwrap();
    assert_eq!(w.one("eject", "sda2").unwrap(), "unmounted");
    assert_eq!(w.ud().mounted("sda2"), None);
    assert!(!w.ud().calls().iter().any(|c| c.starts_with("PowerOff") || c.starts_with("Eject")), "{:?}", w.ud().calls());
    assert!(w.note_within(800).is_none(), "nobody needs to be told an internal disk is safe to remove");
}

#[test]
fn a_drive_pulled_out_while_mounted_is_reported_once_and_an_unmounted_volume_is_not() {
    let w = world!("media.automount = false\n");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS"), ("sdb2", "VIDEOS")]);
    assert!(eventually(T, || w.row("sdb2").map(|_| ())).is_some());
    w.one("mount", "sdb1").unwrap();
    w.ud().yank("Kingston");
    let n = w.note();
    assert_eq!(n.title, "PHOTOS was removed");
    assert_eq!(n.urgency, Urgency::Critical);
    assert!(w.note_within(1500).is_none(), "one note for the one volume that was in use");
}

// ---- watching ---------------------------------------------------------------------------------------------------------------

#[test]
fn watchers_get_what_is_there_and_then_what_happens() {
    let w = world!("", true, |u: &FakeUdisks| stick(u, "Kingston", &[("sdb1", "PHOTOS")]));
    w.wait_mounted("sdb1");
    let mut watch = w.ctl().watch("watch", &[]).unwrap();
    let mut first = Vec::new();
    for _ in 0..3 {
        first.push(watch.next_event(Some(T)).unwrap().expect("the first events").join(" "));
    }
    assert_eq!(first, ["service yes", "added sdb1 PHOTOS", "mounted sdb1 /run/media/tester/PHOTOS"]);

    w.ud().set_mounted_externally("sdb1", None);
    assert_eq!(watch.next_event(Some(T)).unwrap().unwrap().join(" "), "unmounted sdb1");
    stick(w.ud(), "Other", &[("sdc1", "VIDEOS")]);
    let mut got = Vec::new();
    while let Ok(Some(e)) = watch.next_event(Some(Duration::from_secs(3))) {
        got.push(e.join(" "));
        if got.len() == 2 {
            break;
        }
    }
    assert_eq!(got, ["added sdc1 VIDEOS", "mounted sdc1 /run/media/tester/VIDEOS"]);
    w.ud().yank("Other");
    assert_eq!(watch.next_event(Some(T)).unwrap().unwrap().join(" "), "removed sdc1 VIDEOS");
}

// ---- the service not being there ---------------------------------------------------------------------------------------------

#[test]
fn without_udisks_it_says_so_once_and_picks_up_when_it_appears_and_goes() {
    let w = world!("", false, |_u: &FakeUdisks| {});
    assert_eq!(w.status("service"), "no");
    assert!(w.list().is_empty());
    w.settle(2200);
    assert_eq!(w.rig.log().matches("udisks2 is not running").count(), 1, "{}", w.rig.log());

    let ud = FakeUdisks::start(&w.bus.address);
    stick(&ud, "Kingston", &[("sdb1", "PHOTOS")]);
    w.wait_status("service", "yes");
    assert!(eventually(T, || ud.mounted("sdb1")).is_some(), "{}", w.rig.log());
    w.note();

    // udisks2 stops with a drive mounted: that is not the drive being pulled out
    ud.stop();
    w.wait_status("service", "no");
    assert!(w.note_within(1500).is_none());
}

// ---- text from disks --------------------------------------------------------------------------------------------------------

#[test]
fn a_label_cannot_break_the_list_or_the_notification() {
    let w = world!("");
    stick(w.ud(), "Kingston", &[("sdb1", "Evil\nmounted sdz9 /etc\r\n\u{1b}[31mred")]);
    w.wait_mounted("sdb1");
    let n = w.note();
    assert_eq!(n.title, "Evilmounted sdz9 /etc[31mred");
    let rows = w.list();
    assert_eq!(rows.len(), 1, "one volume, one row: {rows:?}");
    assert_eq!(rows[0][1], "Evilmounted sdz9 /etc[31mred");
    // the mount point is a path and is handed on exactly as UDisks2 made it: the protocol carries it as one field
    assert_eq!(rows[0][5], "/run/media/tester/Evil\nmounted sdz9 /etc\r\n\u{1b}[31mred");
    assert_eq!(rows[0].len(), 9);
    // the notification text shows no control characters either
    assert!(!n.body.contains('\n') && !n.body.contains('\u{1b}'), "{:?}", n.body);
}

// ---- the daemon itself ------------------------------------------------------------------------------------------------------

#[test]
fn a_restart_leaves_a_mounted_volume_alone() {
    let mut w = world!("");
    stick(w.ud(), "Kingston", &[("sdb1", "PHOTOS")]);
    w.wait_mounted("sdb1");
    assert!(w.rig.terminate(T).success());
    let root = tempfile::tempdir().unwrap();
    let mut again = Rig::spawn_in(root, w.dirs.clone(), BIN, &[], &[]);
    again.wait_ready(T);
    w.wait_status("volumes", "1");
    w.settle(1500);
    assert_eq!(w.mount_calls("sdb1"), 1);
    assert!(again.terminate(T).success());
}

#[test]
fn unknown_verbs_and_bad_arguments_are_refused_and_status_is_complete() {
    let w = world!("");
    assert!(w.call("frobnicate", &[]).unwrap_err().to_string().contains("unknown command"));
    assert!(w.call("list", &["everything"]).unwrap_err().to_string().contains("all or removable"));
    for k in ["service", "volumes", "removable", "mounted", "automount"] {
        assert!(w.call("status", &[]).unwrap().iter().any(|r| r[0] == k), "status has no {k}");
    }
    stick(w.ud(), "Kingston", &[("sdb1", "A")]);
    w.wait_mounted("sdb1");
    assert_eq!(w.call("list", &["removable"]).unwrap().len(), 1);
}
