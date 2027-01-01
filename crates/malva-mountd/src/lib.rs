//! `malva-mountd`: the disks on the computer, on top of UDisks2 (on the **system** bus).
//!
//! What it does:
//!
//! * It lists the volumes (filesystems on internal disks, USB drives and memory cards; encrypted volumes show as `locked`) with
//!   a name a person would use, the size, whether they are mounted and where, and whether they are on a removable drive.
//! * It **mounts removable volumes when they are plugged in** (and the ones that are already there when it starts), if the
//!   setting `media.automount` is on. A volume it has dealt with once is not mounted again, so a drive that was unmounted by
//!   hand stays unmounted until it is taken out and plugged in again. Only plain, unmounted filesystems on removable drives
//!   that UDisks2 marks for automounting are touched, and always with UDisks2's default options.
//! * `eject ID` unmounts everything on the drive, ejects or powers it off, and says that it is safe to remove.
//! * The panel is told (a notification) when a drive was mounted, when it is safe to remove, when a mount fails, and when a
//!   drive that was mounted is **pulled out without being ejected**.
//!
//! `malva-ctl` verbs: `status`, `list [all|removable]`, `mount ID`, `unmount ID`, `eject ID`, `refresh`, and `watch`. Events:
//! `service yes|no`, `added ID NAME`, `mounted ID PATH`, `unmounted ID`, `removed ID NAME` (a new watcher gets what is there).
//! `list` rows: `ID NAME FSTYPE SIZE-BYTES STATE MOUNTPOINT REMOVABLE READONLY DEVICE`, with the state `mounted`, `unmounted` or
//! `locked`. IDs are the device names (`sdb1`) and are only looked up in what UDisks2 listed.
//!
//! Configuration (`<config>/malva/mountd.conf`): `bus-address` (a bus other than the system bus, for tests), `panel-socket`,
//! `poll-seconds` (30), `refresh-gap-ms` (200). The setting `media.automount` (`settings.conf`) is followed live.
//!
//! Not done: unlocking encrypted volumes (it needs a passphrase prompt), mounting disk images, formatting, and options such
//! as read-only or a filesystem type (UDisks2's defaults are used). Loop and RAM devices are not listed.
//!
//! The D-Bus calls follow UDisks2's documented API; they were tested against a fake that implements that API (`malva-fakes`),
//! not against a real udisksd. Permission to mount is UDisks2's and polkit's decision (for a person at the active local
//! session it is granted), not this service's.

pub mod model;
pub mod read;

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use malva_bus::zbus::blocking::Connection;
use malva_bus::zbus::zvariant::Value;
use malva_bus::{call_ret, connect, managed_objects, poke_on, pump, run_loop_with, signal_rule, BusKind, Error, Hub, Target, Tick};
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::notify::{send_to, Notification, Urgency};
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::{log_info, log_warn};

use model::*;

pub static SPEC: Spec = Spec {
    name: "mountd",
    about: "The Malva disks service: lists drives and volumes, mounts and ejects them, and mounts removable drives when they are plugged in (UDisks2).",
    options: &[],
    flags: &[],
};

const UDISKS: &str = "org.freedesktop.UDisks2";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
struct Cfg {
    panel_socket: Option<String>,
    poll: Duration,
    gap: Duration,
}

impl Cfg {
    fn from_conf(c: &malva_core::conf::Conf) -> Cfg {
        Cfg {
            panel_socket: c.get("panel-socket").map(str::to_string),
            poll: Duration::from_secs(c.u64("poll-seconds", 30).clamp(1, 3600)),
            gap: Duration::from_millis(c.u64("refresh-gap-ms", 200).clamp(0, 10_000)),
        }
    }
}

struct Core {
    conn: Connection,
    hub: Arc<Hub<MountState>>,
    dirs: Dirs,
    cfg: Mutex<Cfg>,
    /// The last full reading (drives too).
    disks: Mutex<Disks>,
    prev: Mutex<MountState>,
    /// Volumes automounting has dealt with (mounted, or tried, or found mounted) while they have been there.
    handled: Mutex<HashSet<String>>,
    /// Volumes whose going away is the person's doing (an eject).
    expected: Mutex<HashSet<String>>,
    reported: Mutex<HashSet<String>>,
    /// One change to the disks at a time, and the look after it.
    op: Mutex<()>,
}

fn target(path: &str, iface: &str) -> Target {
    Target::new(UDISKS, path, iface)
}

fn volume_path(id: &str) -> String {
    format!("{}/block_devices/{id}", read::ROOT)
}

fn drive_path(id: &str) -> String {
    format!("{}/drives/{id}", read::ROOT)
}

fn no_options() -> HashMap<&'static str, Value<'static>> {
    HashMap::new()
}

impl Core {
    fn cfg(&self) -> Cfg {
        lock(&self.cfg).clone()
    }

    fn report(&self, key: &str, msg: &str) {
        if lock(&self.reported).insert(key.to_string()) {
            log_warn!("{msg}");
        }
    }

    fn ok(&self, key: &str) {
        lock(&self.reported).remove(key);
    }

    fn notify(&self, n: &Note) {
        let mut note = Notification::new("Disks", &n.title, &n.body);
        note.icon = n.icon.to_string();
        note.urgency = if n.critical { Urgency::Critical } else { Urgency::Normal };
        note.id = Some(n.id.clone());
        let sock = self.cfg().panel_socket.map(std::path::PathBuf::from).unwrap_or_else(|| self.dirs.panel_socket());
        match send_to(&sock, &note) {
            Ok(()) => self.ok("panel"),
            Err(e) => self.report("panel", &format!("cannot hand a notification to the panel ({}): {e}", sock.display())),
        }
    }

    /// UDisks2's volumes and drives as they are now.
    fn read(&self) -> Result<Disks, Error> {
        managed_objects(&self.conn, UDISKS, read::ROOT).map(|m| read::parse(&m))
    }

    /// One look at the disks: what changed is published, new removable volumes are mounted, and a drive that was pulled out
    /// is said.
    fn tick(&self) {
        let _g = lock(&self.op);
        self.look();
    }

    fn look(&self) {
        let snap = Snapshot::from_dirs(&self.dirs);
        let (disks, service) = match self.read() {
            Ok(d) => {
                self.ok("udisks");
                (d, true)
            }
            Err(e) => {
                let why = if e.is_absent() { "udisks2 is not running".to_string() } else { format!("cannot read the disks from udisks2 ({e})") };
                self.report("udisks", &format!("{why}: no drives are listed"));
                (Disks::default(), false)
            }
        };
        let state = MountState { service, volumes: disks.volumes.clone() };
        *lock(&self.disks) = disks.clone();

        // what disappeared without the person ejecting it
        let before = lock(&self.prev).clone();
        if service && before.service {
            let expected = lock(&self.expected).clone();
            for v in pulled_out(&before, &state, &expected) {
                self.notify(&note_pulled_out(v));
            }
        }
        lock(&self.expected).retain(|id| state.volumes.iter().any(|v| v.id == *id));

        // publish before mounting: a mount changes the state again and is seen at the next look
        let events = diff(&before, &state);
        self.hub.publish(state.clone(), events);
        *lock(&self.prev) = state.clone();

        // automounting
        let on = snap.bool("media.automount");
        let mut todo = Vec::new();
        {
            let mut handled = lock(&self.handled);
            handled.retain(|id| state.volumes.iter().any(|v| v.id == *id));
            todo.extend(state.volumes.iter().filter(|v| wants_automount(v, on, &handled)).cloned());
            // Whatever is there has been seen now. A volume that someone else had mounted, or that was there while automounting
            // was off, is not mounted behind the person's back after they unmount it, or when automounting is switched on.
            handled.extend(state.volumes.iter().map(|v| v.id.clone()));
        }
        let attempted = !todo.is_empty();
        for v in todo {
            match self.mount_volume(&v) {
                Ok(path) => {
                    log_info!("mounted {} at {path}", v.device);
                    self.notify(&note_mounted(&v, &path));
                }
                Err(why) => {
                    log_warn!("cannot mount {}: {why}", v.device);
                    self.notify(&note_failed(&v.id, &v.name, &why));
                }
            }
        }
        if attempted {
            // what the mounts changed is read back now, so that `list` and watchers are not a look behind
            if let Ok(d) = self.read() {
                let state = MountState { service: true, volumes: d.volumes.clone() };
                let prev = lock(&self.prev).clone();
                if state != prev {
                    self.hub.publish(state.clone(), diff(&prev, &state));
                    *lock(&self.prev) = state;
                    *lock(&self.disks) = d;
                }
            }
        }
    }

    /// Mounts through UDisks2 with its default options. An error is in words for a person.
    fn mount_volume(&self, v: &Volume) -> Result<String, String> {
        let t = target(&volume_path(&v.id), "org.freedesktop.UDisks2.Filesystem");
        match call_ret::<_, String>(&self.conn, &t, "Mount", &(no_options(),)) {
            Ok(path) => Ok(path),
            Err(e) => {
                let (kind, text) = split_error(&e.to_string());
                if kind == "AlreadyMounted" {
                    // somebody else was first; where it is mounted is read back
                    return self.read().ok().and_then(|d| d.volume(&v.id).and_then(|x| x.mount_point.clone())).ok_or_else(|| friendly_error(Op::Mount, &v.name, &kind, &text));
                }
                if e.is_absent() {
                    return Err("udisks2 is not running".into());
                }
                Err(friendly_error(Op::Mount, &v.name, &kind, &text))
            }
        }
    }

    fn unmount_volume(&self, v: &Volume) -> Result<(), String> {
        let t = target(&volume_path(&v.id), "org.freedesktop.UDisks2.Filesystem");
        match call_ret::<_, ()>(&self.conn, &t, "Unmount", &(no_options(),)) {
            Ok(()) => Ok(()),
            Err(e) => {
                let (kind, text) = split_error(&e.to_string());
                if kind == "NotMounted" {
                    return Ok(());
                }
                if e.is_absent() {
                    return Err("udisks2 is not running".into());
                }
                Err(friendly_error(Op::Unmount, &v.name, &kind, &text))
            }
        }
    }

    /// The volume named `id` in a fresh reading (verbs never act on a stale list).
    fn find(&self, id: &str) -> Result<(Disks, Volume), String> {
        let disks = self.read().map_err(|e| if e.is_absent() { "udisks2 is not running".to_string() } else { format!("cannot read the disks ({e})") })?;
        let v = disks.volume(id).cloned().ok_or_else(|| format!("no such volume: {}", clean_text(id, 40)))?;
        Ok((disks, v))
    }

    fn mount(&self, id: &str) -> Result<String, String> {
        let _g = lock(&self.op);
        let (_, v) = self.find(id)?;
        if v.locked {
            return Err(format!("{} is encrypted: it has to be unlocked first, and unlocking is not done here", v.name));
        }
        // asking for it is dealing with it: automounting leaves it alone from now on
        lock(&self.handled).insert(v.id.clone());
        let result = match &v.mount_point {
            Some(m) => Ok(m.clone()),
            None => self.mount_volume(&v),
        };
        self.look();
        result
    }

    fn unmount(&self, id: &str) -> Result<(), String> {
        let _g = lock(&self.op);
        let (_, v) = self.find(id)?;
        lock(&self.handled).insert(v.id.clone());
        let result = self.unmount_volume(&v);
        self.look();
        result
    }

    /// Unmounts everything on the drive, then ejects it or powers it off. What it says is what a person is to be told.
    fn eject(&self, id: &str) -> Result<String, String> {
        let _g = lock(&self.op);
        let (disks, v) = self.find(id)?;
        let family: Vec<Volume> = disks.on_drive_of(&v).into_iter().cloned().collect();
        lock(&self.expected).extend(family.iter().map(|f| f.id.clone()));
        let undo = |s: &Self| {
            let mut e = lock(&s.expected);
            for f in &family {
                e.remove(&f.id);
            }
        };
        for f in family.iter().filter(|f| f.mount_point.is_some()) {
            if let Err(e) = self.unmount_volume(f) {
                undo(self);
                self.look();
                return Err(e);
            }
        }
        let drive = v.drive.as_deref().and_then(|d| disks.drive(d)).cloned();
        let name = match (&drive, family.len()) {
            (Some(d), n) if n > 1 => d.name.clone(),
            _ => v.name.clone(),
        };
        let result = match &drive {
            Some(d) if v.removable && (d.ejectable || d.can_power_off) => {
                let method = if d.ejectable { "Eject" } else { "PowerOff" };
                let t = target(&drive_path(&d.id), "org.freedesktop.UDisks2.Drive");
                match call_ret::<_, ()>(&self.conn, &t, method, &(no_options(),)) {
                    Ok(()) => {
                        self.notify(&note_safe_to_remove(&name, &v.id));
                        Ok("safe to remove".to_string())
                    }
                    Err(e) => {
                        undo(self);
                        let (kind, text) = split_error(&e.to_string());
                        Err(friendly_error(Op::Eject, &name, &kind, &text))
                    }
                }
            }
            // nothing to eject or power off: it is unmounted, and for a removable one that is all there is to do
            _ if v.removable => {
                self.notify(&note_safe_to_remove(&name, &v.id));
                Ok("safe to remove".to_string())
            }
            _ => {
                undo(self);
                Ok("unmounted".to_string())
            }
        };
        self.look();
        result
    }
}

struct Ctl {
    core: Arc<Core>,
}

fn row(v: &Volume) -> Vec<String> {
    vec![
        v.id.clone(),
        v.name.clone(),
        v.fstype.clone(),
        v.size.to_string(),
        v.state().to_string(),
        v.mount_point.clone().unwrap_or_default(),
        yn(v.removable).into(),
        yn(v.read_only).into(),
        v.device.clone(),
    ]
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let core = &self.core;
        match req.verb.as_str() {
            "status" => {
                let s = core.hub.get();
                let on = Snapshot::from_dirs(&core.dirs).bool("media.automount");
                reply.row(&["service", yn(s.service)]);
                reply.row(&["volumes".to_string(), s.volumes.len().to_string()]);
                reply.row(&["removable".to_string(), s.volumes.iter().filter(|v| v.removable).count().to_string()]);
                reply.row(&["mounted".to_string(), s.volumes.iter().filter(|v| v.mount_point.is_some()).count().to_string()]);
                reply.row(&["automount", yn(on)]);
                Ok(())
            }
            "list" => {
                let which = req.arg(0).unwrap_or("all");
                if !matches!(which, "all" | "removable") {
                    return Err(format!("list takes all or removable, not {}", clean_text(which, 20)));
                }
                for v in core.hub.get().volumes.iter().filter(|v| which == "all" || v.removable) {
                    reply.row(&row(v));
                }
                Ok(())
            }
            "mount" => core.mount(req.need(0, "a volume (see list)")?).map(|p| reply.one(p)),
            "unmount" => core.unmount(req.need(0, "a volume (see list)")?).map(|()| reply.one("unmounted")),
            "eject" => core.eject(req.need(0, "a volume (see list)")?).map(|m| reply.one(m)),
            "refresh" => {
                core.tick();
                reply.one("ok");
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<std::sync::mpsc::Receiver<Vec<String>>, String>> {
        (req.verb == "watch").then(|| Ok(self.core.hub.subscribe(snapshot_events)))
    }
}

/// UDisks2's own signals (drives and volumes appearing and going, mount points changing) only say "look again".
fn follow_udisks(conn: &Connection, poke: Sender<()>) -> Result<(), String> {
    let rule = signal_rule(Some(UDISKS), None, None, None)?;
    let p = poke.clone();
    pump(conn, rule, move |_| p.send(()).is_ok())?;
    // and the service itself starting or stopping
    poke_on(conn, "org.freedesktop.DBus", Some("org.freedesktop.DBus"), poke)
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let cfg = Cfg::from_conf(&ctx.conf);
    let conn = connect(BusKind::System, ctx.conf.get("bus-address"))?;
    let (hub, rx) = Hub::new(MountState::default());
    let core = Arc::new(Core {
        conn: conn.clone(),
        hub: hub.clone(),
        dirs: ctx.dirs.clone(),
        cfg: Mutex::new(cfg.clone()),
        disks: Mutex::new(Disks::default()),
        prev: Mutex::new(MountState::default()),
        handled: Mutex::new(HashSet::new()),
        expected: Mutex::new(HashSet::new()),
        reported: Mutex::new(HashSet::new()),
        op: Mutex::new(()),
    });
    follow_udisks(&conn, hub.trigger())?;
    malva_core::settings::follow(&ctx.dirs, &["media."], hub.trigger()).map_err(|e| e.to_string())?;

    // the first reading (and the mounting of what is plugged in already) comes before the first client can ask
    core.tick();

    let handler = Arc::new(Ctl { core: core.clone() });
    let server = ctx.serve(handler).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready("watching UDisks2");

    run_loop_with(&ctx.waker, &rx, cfg.poll, cfg.gap, |tick| {
        if tick == Tick::Reload {
            *lock(&core.cfg) = Cfg::from_conf(&ctx.load_conf());
            log_info!("configuration reloaded");
        }
        core.tick();
    });
    drop(server);
    Ok(())
}
