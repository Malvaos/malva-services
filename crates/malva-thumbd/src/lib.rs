//! `malva-thumbd`: makes and caches thumbnails of pictures for the Files app and any other program, the freedesktop.org way
//! (so GNOME's and KDE's file managers share them): `<cache>/thumbnails/<size>/<md5 of the URI>.png`.
//!
//! * Reads PNG, JPEG, GIF (first frame) and WebP, judging by what the file is, not by its name; JPEGs are turned upright by
//!   their EXIF orientation. Nothing else (no video, PDF or SVG).
//! * Never trusts the picture: files over `max-source-mb` (128) and pictures over `max-megapixels` (100) are refused before
//!   they are unpacked, and at most `jobs` (2) pictures are decoded at once.
//! * A file that cannot be decoded is remembered in `thumbnails/fail/malva-thumbd/` until it changes, so a folder of broken
//!   pictures is not decoded again on every visit.
//! * Thumbnails of pictures that were deleted or changed are removed at start-up and every `clean-hours` (24; 0 = never);
//!   `keep-days` (default 0 = no limit) also drops thumbnails older than that.
//! * The setting `files.thumbnails` switches it off (`get` then refuses; what is cached stays until cleaned).
//!
//! `malva-ctl` verbs: `status`, `get PATH [SIZE]` (SIZE is `normal` 128 px, `large` 256, `x-large` 512 or `xx-large` 1024;
//! answers one row, the thumbnail's path and `cached` or `new`), `forget PATH...` (answers one row per path, `forgot` and the
//! number of files removed), `clean`.
//!
//! Configuration (`<config>/malva/thumbd.conf`): `jobs`, `max-source-mb`, `max-megapixels`, `clean-hours`, `keep-days`.

pub mod md5;
pub mod thumb;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::signals::Wake;
use malva_core::timefmt::unix_now;
use malva_core::{log_info, log_warn};

use thumb::{Caps, Fail, Size, Store};

pub static SPEC: Spec = Spec {
    name: "thumbd",
    about: "The Malva thumbnail service: freedesktop.org thumbnails of PNG, JPEG, GIF and WebP pictures, cached and cleaned.",
    options: &[],
    flags: &[],
};

/// At most `n` pictures being decoded at once.
struct Gate {
    free: Mutex<usize>,
    cv: Condvar,
}

impl Gate {
    fn new(n: usize) -> Gate {
        Gate { free: Mutex::new(n.max(1)), cv: Condvar::new() }
    }
    fn enter(&self) -> GateGuard<'_> {
        let mut f = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *f == 0 {
            f = self.cv.wait(f).unwrap_or_else(|e| e.into_inner());
        }
        *f -= 1;
        GateGuard(self)
    }
}

struct GateGuard<'a>(&'a Gate);

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.cv.notify_one();
    }
}

struct Daemon {
    store: Store,
    dirs: Dirs,
    gate: Gate,
    jobs: usize,
    made: AtomicU64,
    cached: AtomicU64,
    failed: AtomicU64,
    cleaned: AtomicU64,
    keep_days: u64,
}

impl Daemon {
    fn enabled(&self) -> bool {
        Snapshot::from_dirs(&self.dirs).bool("files.thumbnails")
    }
}

struct Ctl(Arc<Daemon>);

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let d = &*self.0;
        match req.verb.as_str() {
            "status" => {
                let (n, bytes, fails) = d.store.usage();
                for (k, v) in [
                    ("enabled", if d.enabled() { "yes" } else { "no (setting files.thumbnails)" }.to_string()),
                    ("folder", d.store.root.display().to_string()),
                    ("thumbnails", n.to_string()),
                    ("bytes", bytes.to_string()),
                    ("fail-markers", fails.to_string()),
                    ("made", d.made.load(Ordering::Relaxed).to_string()),
                    ("cached", d.cached.load(Ordering::Relaxed).to_string()),
                    ("failed", d.failed.load(Ordering::Relaxed).to_string()),
                    ("cleaned", d.cleaned.load(Ordering::Relaxed).to_string()),
                    ("jobs", d.jobs.to_string()),
                ] {
                    reply.row(&[k, &v]);
                }
                Ok(())
            }
            "get" => {
                if !d.enabled() {
                    return Err("thumbnails are switched off in the settings (files.thumbnails)".into());
                }
                let path = req.need(0, "a path")?;
                let size = match req.arg(1) {
                    None => Size::Normal,
                    Some(s) => Size::parse(s).ok_or_else(|| format!("`{s}` is not a size: use normal, large, x-large or xx-large"))?,
                };
                let r = {
                    let _slot = d.gate.enter();
                    d.store.get(Path::new(path), size)
                };
                match r {
                    Ok((p, how)) => {
                        let c = if how == thumb::Outcome::Made { &d.made } else { &d.cached };
                        c.fetch_add(1, Ordering::Relaxed);
                        reply.row(&[p.display().to_string(), how.word().to_string()]);
                        Ok(())
                    }
                    Err(e) => {
                        if !matches!(e, Fail::BrokenBefore) {
                            d.failed.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e.to_string())
                    }
                }
            }
            "forget" => {
                if req.args.is_empty() {
                    return Err("forget needs at least one path".into());
                }
                for a in &req.args {
                    if !a.starts_with('/') {
                        reply.row(&["failed", a, "the path must be absolute"]);
                    } else {
                        reply.row(&["forgot".to_string(), a.clone(), d.store.forget(Path::new(a)).to_string()]);
                    }
                }
                Ok(())
            }
            "clean" => {
                let (removed, kept) = d.store.clean(unix_now(), d.keep_days, &|| false);
                d.cleaned.fetch_add(removed as u64, Ordering::Relaxed);
                reply.row(&["removed".to_string(), removed.to_string()]);
                reply.row(&["kept".to_string(), kept.to_string()]);
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let conf = &ctx.conf;
    let caps = Caps {
        max_source_bytes: conf.u64("max-source-mb", 128).clamp(1, 4096) << 20,
        max_pixels: conf.u64("max-megapixels", 100).clamp(1, 1000) * 1_000_000,
    };
    let jobs = conf.u64("jobs", 2).clamp(1, 16) as usize;
    let root: PathBuf = ctx.dirs.cache.join("thumbnails");
    let daemon = Arc::new(Daemon {
        store: Store::new(root, caps),
        dirs: ctx.dirs.clone(),
        gate: Gate::new(jobs),
        jobs,
        made: AtomicU64::new(0),
        cached: AtomicU64::new(0),
        failed: AtomicU64::new(0),
        cleaned: AtomicU64::new(0),
        keep_days: conf.u64("keep-days", 0),
    });
    let server = ctx.serve(Arc::new(Ctl(daemon.clone()))).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready(&format!("thumbnails in {}", daemon.store.root.display()));
    let every = Duration::from_secs(conf.u64("clean-hours", 24).min(24 * 365) * 3600);
    let mut since_clean = every; // clean once at start
    loop {
        if !every.is_zero() && since_clean >= every {
            since_clean = Duration::ZERO;
            let (removed, kept) = daemon.store.clean(unix_now(), daemon.keep_days, &|| ctx.waker.is_shutdown());
            daemon.cleaned.fetch_add(removed as u64, Ordering::Relaxed);
            log_info!("cleaned the thumbnail cache: {removed} removed, {kept} kept");
        }
        let step = Duration::from_secs(30);
        match ctx.waker.wait(step) {
            Wake::Shutdown => break,
            Wake::Reload => log_warn!("thumbd reads malva settings on every request; the options in thumbd.conf need a restart"),
            Wake::Timeout => since_clean += step,
        }
    }
    server.join();
    Ok(())
}
