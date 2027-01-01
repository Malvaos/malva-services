//! `malva-trashd`: the Malva trash. A freedesktop.org home trash (`$XDG_DATA_HOME/Trash/{files,info}`, the same layout the
//! Files app uses) that other programs can use through `malva-ctl`, and that keeps itself within the limits the user chose:
//! `files.trash-retention-days` (30) and `files.trash-max-mb` (0 = no limit) from the settings, checked at start, on SIGHUP
//! and every `purge-interval-minutes` (60).
//!
//! `malva-ctl` verbs: `status`, `list [LIMIT]`, `trash PATH...`, `restore NAME [DEST]`, `delete NAME...`, `empty`, `purge`,
//! and `watch` (an event `changed ITEMS BYTES` now and whenever the trash changes, for an empty/full trash icon). `trash`,
//! `delete` and `empty` answer one row per item (`trashed`/`deleted` or `failed` with the reason) and succeed as a whole, so a
//! caller sees which ones worked.
//!
//! Configuration (`<config>/malva/trashd.conf`): `trash-dir` (default `<data>/Trash`), `purge-interval-minutes`.
//!
//! Only the home trash is handled: a file on another disk is copied into it (and removed from the old place), not put in a
//! `.Trash-UID` folder on that disk. Item sizes are counted by walking the tree each time; there is no `directorysizes` cache.

pub mod trash;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::signals::Wake;
use malva_core::timefmt::{format_iso, local_offset, unix_now};
use malva_core::{fsutil, log_info, log_warn};

use trash::{Trash, Why};

pub static SPEC: Spec = Spec {
    name: "trashd",
    about: "The Malva trash service: trash, restore and empty, and automatic purge by age and size.",
    options: &[],
    flags: &[],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    days: u64,
    max_bytes: u64,
}

fn limits(s: &Snapshot) -> Limits {
    Limits {
        days: s.get("files.trash-retention-days").and_then(|v| v.parse().ok()).unwrap_or(30),
        max_bytes: s.get("files.trash-max-mb").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).saturating_mul(1024 * 1024),
    }
}

#[derive(Default)]
struct Stats {
    last_purge: Option<String>,
    purged_items: u64,
    purged_bytes: u64,
    last_change: Option<(i128, u64, i128, u64)>,
    last_event: Option<(usize, u64)>,
}

struct Daemon {
    trash: Trash,
    dirs: malva_core::paths::Dirs,
    stats: Mutex<Stats>,
    watchers: Mutex<Vec<Sender<Vec<String>>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Daemon {
    fn offset(&self) -> i32 {
        local_offset(unix_now())
    }

    fn limits(&self) -> Limits {
        limits(&Snapshot::from_dirs(&self.dirs))
    }

    /// Tells the watchers when the number of items or their size is different from what they last heard.
    fn announce(&self, force: bool) {
        let (n, bytes) = self.trash.usage(self.offset());
        let mut st = lock(&self.stats);
        if !force && st.last_event == Some((n, bytes)) {
            return;
        }
        st.last_event = Some((n, bytes));
        drop(st);
        let ev = vec!["changed".to_string(), n.to_string(), bytes.to_string()];
        lock(&self.watchers).retain(|tx| tx.send(ev.clone()).is_ok());
    }

    /// Looks at the folders' times and announces if they moved: a cheap check, run every couple of seconds.
    fn poll(&self) {
        let now = (fsutil::stamp(&self.trash.files()), fsutil::stamp(&self.trash.info()));
        let key = |s: Option<(i128, u64)>| s.unwrap_or((0, 0));
        let cur = (key(now.0).0, key(now.0).1, key(now.1).0, key(now.1).1);
        let mut st = lock(&self.stats);
        if st.last_change == Some(cur) {
            return;
        }
        st.last_change = Some(cur);
        drop(st);
        self.announce(false);
    }

    fn purge(&self) -> (usize, u64) {
        let lim = self.limits();
        let offset = self.offset();
        let now_local = unix_now() + i64::from(offset);
        let gone = self.trash.purge(now_local, lim.days, lim.max_bytes, offset);
        let bytes: u64 = gone.iter().map(|g| g.1).sum();
        let mut st = lock(&self.stats);
        st.last_purge = Some(format_iso(now_local));
        st.purged_items += gone.len() as u64;
        st.purged_bytes += bytes;
        drop(st);
        if !gone.is_empty() {
            let old = gone.iter().filter(|g| g.2 == Why::Old).count();
            log_info!("purged {} items ({} bytes): {old} too old, {} over the size limit", gone.len(), bytes, gone.len() - old);
            self.announce(false);
        }
        (gone.len(), bytes)
    }
}

impl Handler for Daemon {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let offset = self.offset();
        match req.verb.as_str() {
            "status" => {
                let (n, bytes) = self.trash.usage(offset);
                let (dangling, loose) = self.trash.orphans();
                let lim = self.limits();
                let st = lock(&self.stats);
                for (k, v) in [
                    ("dir", self.trash.dir.display().to_string()),
                    ("items", n.to_string()),
                    ("bytes", bytes.to_string()),
                    ("dangling-info", dangling.len().to_string()),
                    ("items-without-info", loose.len().to_string()),
                    ("retention-days", lim.days.to_string()),
                    ("max-bytes", lim.max_bytes.to_string()),
                    ("last-purge", st.last_purge.clone().unwrap_or_else(|| "never".into())),
                    ("purged-items", st.purged_items.to_string()),
                    ("purged-bytes", st.purged_bytes.to_string()),
                ] {
                    reply.row(&[k, &v]);
                }
                Ok(())
            }
            "list" => {
                let limit: usize = req.arg(0).map_or(Ok(usize::MAX), |a| a.parse().map_err(|_| "list needs a number".to_string()))?;
                for e in self.trash.list(offset).into_iter().take(limit) {
                    reply.row(&[
                        e.name,
                        e.original.to_string_lossy().into_owned(),
                        format_iso(e.deleted),
                        e.size.to_string(),
                        e.kind.name().to_string(),
                    ]);
                }
                Ok(())
            }
            "trash" => {
                if req.args.is_empty() {
                    return Err("trash needs at least one path".into());
                }
                for a in &req.args {
                    match self.trash.trash(Path::new(a), unix_now(), offset) {
                        Ok(e) => reply.row(&["trashed", &e.name, a]),
                        Err(err) => reply.row(&["failed", a, &err.to_string()]),
                    }
                }
                self.announce(false);
                Ok(())
            }
            "restore" => {
                let name = req.need(0, "a name from `list`")?;
                let to = self.trash.restore(name, req.arg(1).map(Path::new), offset).map_err(|e| e.to_string())?;
                reply.row(&["restored".to_string(), to.to_string_lossy().into_owned()]);
                self.announce(false);
                Ok(())
            }
            "delete" => {
                if req.args.is_empty() {
                    return Err("delete needs at least one name".into());
                }
                for a in &req.args {
                    match self.trash.delete(a) {
                        Ok(b) => reply.row(&["deleted", a, &b.to_string()]),
                        Err(err) => reply.row(&["failed", a, &err.to_string()]),
                    }
                }
                self.announce(false);
                Ok(())
            }
            "empty" => {
                let (n, bytes, failed) = self.trash.empty(offset);
                reply.row(&["emptied".to_string(), n.to_string(), bytes.to_string()]);
                for (name, why) in &failed {
                    reply.row(&["failed", name, why]);
                }
                self.announce(false);
                Ok(())
            }
            "purge" => {
                let (n, bytes) = self.purge();
                reply.row(&["purged".to_string(), n.to_string(), bytes.to_string()]);
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<Receiver<Vec<String>>, String>> {
        if req.verb != "watch" {
            return None;
        }
        let (tx, rx) = channel();
        let (n, bytes) = self.trash.usage(self.offset());
        let _ = tx.send(vec!["changed".to_string(), n.to_string(), bytes.to_string()]);
        lock(&self.watchers).push(tx);
        Some(Ok(rx))
    }
}

fn conf_path(conf: &malva_core::conf::Conf, key: &str) -> Option<PathBuf> {
    conf.get(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let dir = conf_path(&ctx.conf, "trash-dir").unwrap_or_else(|| ctx.dirs.data.join("Trash"));
    let trash = Trash::new(dir);
    trash.ensure().map_err(|e| format!("cannot use {} as the trash: {e}", trash.dir.display()))?;
    let daemon = Arc::new(Daemon { trash, dirs: ctx.dirs.clone(), stats: Mutex::new(Stats::default()), watchers: Mutex::new(Vec::new()) });
    let server = ctx.serve(daemon.clone()).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    let every = Duration::from_secs(ctx.conf.u64("purge-interval-minutes", 60).clamp(1, 24 * 60) * 60);
    let (items, bytes) = daemon.trash.usage(daemon.offset());
    ctx.ready(&format!("{} holds {items} items, {bytes} bytes", daemon.trash.dir.display()));
    daemon.purge();
    daemon.poll();

    let mut since_purge = Duration::ZERO;
    let tick = Duration::from_secs(2);
    loop {
        match ctx.waker.wait(tick) {
            Wake::Shutdown => break,
            Wake::Reload => {
                log_info!("looking at the limits again");
                daemon.purge();
                since_purge = Duration::ZERO;
            }
            Wake::Timeout => {
                since_purge += tick;
                if since_purge >= every {
                    daemon.purge();
                    since_purge = Duration::ZERO;
                }
                daemon.poll();
            }
        }
    }
    if let Err(e) = std::fs::metadata(&daemon.trash.dir) {
        log_warn!("the trash folder is gone: {e}");
    }
    server.join();
    Ok(())
}
