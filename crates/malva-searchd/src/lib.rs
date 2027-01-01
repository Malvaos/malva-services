//! `malva-searchd`: a file-name index (names, sizes and times, never contents) with ranked search, for the launcher and the
//! Files app. It starts from the index it saved last time and only looks again at folders whose own time changed, with a
//! full rescan now and then to catch what a folder time cannot show (a file written in place keeps its folder's time).
//!
//! The setting `privacy.search-index` is a hard switch: while it is off nothing is indexed, the index in memory and the saved
//! one are deleted, and `search` says so. It is read every few seconds and on SIGHUP.
//!
//! `malva-ctl` verbs: `status`, `search WORDS... [limit:N]`, `rescan`. A query is words that must all match (`report 2026`),
//! plus `ext:pdf`, `type:dir|file` and `in:/absolute/folder`.
//!
//! Configuration (`<config>/malva/searchd.conf`): `root` (repeated; default your home folder), `exclude` (repeated: a name or
//! `*pattern`, or an absolute folder), `include-hidden` (false), `max-items` (2000000), `refresh-seconds` (30),
//! `full-rescan-minutes` (60), `index-file` (default `<cache>/malva/searchd.index`). Changes need a restart except through
//! the setting above.

pub mod index;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use malva_core::conf::Conf;
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::signals::Wake;
use malva_core::timefmt::{format_iso, unix_now};
use malva_core::{log_info, log_warn};

use index::{Index, Query, Rules};

pub static SPEC: Spec = Spec {
    name: "searchd",
    about: "The Malva search service: a file-name index with ranked search, off when the privacy setting says so.",
    options: &[],
    flags: &[],
};

const MAX_RESULTS: usize = 500;

#[derive(Default)]
struct Status {
    last_full: Option<String>,
    last_refresh: Option<String>,
    dirty: bool,
}

struct Daemon {
    index: RwLock<Index>,
    status: Mutex<Status>,
    enabled: AtomicBool,
    busy: AtomicBool,
    queries: AtomicU64,
    stop: Arc<AtomicBool>,
    job: Mutex<Option<JoinHandle<()>>>,
    roots: Vec<PathBuf>,
    rules: Rules,
    max_items: usize,
    file: PathBuf,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Full,
    Refresh,
}

impl Daemon {
    fn fresh_index(&self) -> Index {
        let mut i = Index::new(self.roots.clone(), self.rules.clone(), self.max_items);
        i.stop = self.stop.clone();
        i
    }

    /// Starts a scan on its own thread unless one is already running.
    fn start(self: &Arc<Self>, job: Job) {
        if !self.enabled.load(Ordering::SeqCst) || self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let d = self.clone();
        let handle = std::thread::Builder::new().name("scan".into()).spawn(move || {
            d.run_job(job);
            d.busy.store(false, Ordering::SeqCst);
        });
        match handle {
            Ok(h) => {
                let mut slot = lock(&self.job);
                if let Some(old) = slot.replace(h) {
                    let _ = old.join();
                }
            }
            Err(e) => {
                log_warn!("cannot start a scan: {e}");
                self.busy.store(false, Ordering::SeqCst);
            }
        }
    }

    fn run_job(&self, job: Job) {
        let began = Instant::now();
        match job {
            Job::Full => {
                let mut fresh = self.fresh_index();
                fresh.scan_all();
                if self.stop.load(Ordering::Relaxed) || !self.enabled.load(Ordering::SeqCst) {
                    return;
                }
                let (n, folders, truncated) = (fresh.items.len(), fresh.dir_count(), fresh.truncated);
                *self.index.write().unwrap_or_else(|e| e.into_inner()) = fresh;
                let mut st = lock(&self.status);
                st.last_full = Some(format_iso(unix_now()) + "Z");
                st.dirty = true;
                drop(st);
                log_info!(
                    "scanned {n} items in {folders} folders in {:.1} s{}",
                    began.elapsed().as_secs_f32(),
                    if truncated { " (the item limit was reached)" } else { "" }
                );
            }
            Job::Refresh => {
                let plan = self.index.read().unwrap_or_else(|e| e.into_inner()).plan();
                if plan.is_empty() {
                    return;
                }
                let n = {
                    let mut w = self.index.write().unwrap_or_else(|e| e.into_inner());
                    w.apply(&plan)
                };
                let mut st = lock(&self.status);
                st.last_refresh = Some(format_iso(unix_now()) + "Z");
                st.dirty = true;
                drop(st);
                log_info!("refreshed {} folders; {n} items", plan.changed.len() + plan.gone.len());
            }
        }
    }

    fn save_if_dirty(&self) {
        if self.stop.load(Ordering::Relaxed) || !self.enabled.load(Ordering::SeqCst) {
            return;
        }
        let mut st = lock(&self.status);
        if !st.dirty {
            return;
        }
        st.dirty = false;
        drop(st);
        let idx = self.index.read().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = index::save(&idx, &self.file) {
            log_warn!("cannot save {}: {e}", self.file.display());
        }
    }

    /// Switches indexing on or off to follow the privacy setting. True when it changed.
    fn follow_setting(self: &Arc<Self>, on: bool) -> bool {
        if self.enabled.swap(on, Ordering::SeqCst) == on {
            return false;
        }
        if on {
            log_info!("indexing switched on");
            self.start(Job::Full);
        } else {
            log_info!("indexing switched off: the index is deleted");
            *self.index.write().unwrap_or_else(|e| e.into_inner()) = self.fresh_index();
            let _ = std::fs::remove_file(&self.file);
            let mut st = lock(&self.status);
            *st = Status::default();
        }
        true
    }

    fn finish(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = lock(&self.job).take() {
            let _ = h.join();
        }
    }
}

/// What the control socket talks to.
struct Ctl(Arc<Daemon>);

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let this = &*self.0;
        match req.verb.as_str() {
            "status" => {
                let idx = this.index.read().unwrap_or_else(|e| e.into_inner());
                let st = lock(&this.status);
                let on = this.enabled.load(Ordering::SeqCst);
                for (k, v) in [
                    ("indexing", if on { "on" } else { "off" }.to_string()),
                    ("items", idx.items.len().to_string()),
                    ("folders", idx.dir_count().to_string()),
                    ("scanning", this.busy.load(Ordering::SeqCst).to_string()),
                    ("truncated", idx.truncated.to_string()),
                    ("last-full-scan", st.last_full.clone().unwrap_or_else(|| "never".into())),
                    ("last-refresh", st.last_refresh.clone().unwrap_or_else(|| "never".into())),
                    ("queries", this.queries.load(Ordering::Relaxed).to_string()),
                    ("index-file", this.file.display().to_string()),
                ] {
                    reply.row(&[k, &v]);
                }
                for r in &idx.roots {
                    reply.row(&["root".to_string(), r.display().to_string()]);
                }
                Ok(())
            }
            "search" => {
                if !this.enabled.load(Ordering::SeqCst) {
                    return Err("search indexing is switched off in the privacy settings".into());
                }
                let mut limit = 20;
                let mut words = Vec::new();
                for a in &req.args {
                    match a.strip_prefix("limit:") {
                        Some(n) => limit = n.parse::<usize>().map_err(|_| "limit: needs a number".to_string())?.clamp(1, MAX_RESULTS),
                        None => words.push(a.as_str()),
                    }
                }
                let q = Query::parse(&words.join(" "))?;
                this.queries.fetch_add(1, Ordering::Relaxed);
                let now = unix_now();
                for h in this.index.read().unwrap_or_else(|e| e.into_inner()).search(&q, limit, now) {
                    reply.row(&[
                        h.path.to_string_lossy().into_owned(),
                        if h.item.dir { "dir" } else { "file" }.to_string(),
                        h.item.size.to_string(),
                        format_iso(h.item.mtime) + "Z",
                        h.score.to_string(),
                    ]);
                }
                Ok(())
            }
            "rescan" => {
                if !this.enabled.load(Ordering::SeqCst) {
                    return Err("search indexing is switched off in the privacy settings".into());
                }
                if this.busy.load(Ordering::SeqCst) {
                    reply.row(&["already scanning"]);
                    return Ok(());
                }
                self.0.start(Job::Full);
                reply.row(&["started"]);
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }
}

fn rules_from(conf: &Conf) -> Rules {
    let mut r = Rules { hidden: conf.bool("include-hidden", false), ..Rules::default() };
    for e in conf.get_all("exclude") {
        if e.starts_with('/') {
            r.paths.push(PathBuf::from(e.trim_end_matches('/')));
        } else if !e.is_empty() {
            r.names.push(e.to_string());
        }
    }
    r
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let mut roots: Vec<PathBuf> =
        ctx.conf.get_all("root").into_iter().filter(|r| r.starts_with('/')).map(|r| PathBuf::from(r.trim_end_matches('/'))).collect();
    if roots.is_empty() {
        roots.push(ctx.dirs.home.clone());
    }
    let rules = rules_from(&ctx.conf);
    let max_items = ctx.conf.u64("max-items", 2_000_000).clamp(1000, 50_000_000) as usize;
    let file = ctx
        .conf
        .get("index-file")
        .filter(|v| v.starts_with('/'))
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.dirs.cache.join("malva").join("searchd.index"));
    let enabled = Snapshot::from_dirs(&ctx.dirs).bool("privacy.search-index");

    let stop = Arc::new(AtomicBool::new(false));
    let mut start_index = Index::new(roots.clone(), rules.clone(), max_items);
    start_index.stop = stop.clone();
    let mut loaded = false;
    if enabled {
        if let Ok(text) = std::fs::read_to_string(&file) {
            if let Some(mut i) = Index::from_text(&text, &roots, rules.clone(), max_items) {
                i.stop = stop.clone();
                log_info!("loaded {} items from {}", i.items.len(), file.display());
                start_index = i;
                loaded = true;
            } else {
                log_warn!("{} is for other folders or damaged; scanning again", file.display());
            }
        }
    } else {
        let _ = std::fs::remove_file(&file);
    }
    let daemon = Arc::new(Daemon {
        index: RwLock::new(start_index),
        status: Mutex::new(Status::default()),
        enabled: AtomicBool::new(enabled),
        busy: AtomicBool::new(false),
        queries: AtomicU64::new(0),
        stop,
        job: Mutex::new(None),
        roots,
        rules,
        max_items,
        file,
    });
    let server = ctx.serve(Arc::new(Ctl(daemon.clone()))).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready(&format!("indexing {}", if enabled { "on" } else { "off (privacy setting)" }));
    daemon.start(if loaded { Job::Refresh } else { Job::Full });

    let refresh_every = Duration::from_secs(ctx.conf.u64("refresh-seconds", 30).clamp(2, 3600));
    let full_every = Duration::from_secs(ctx.conf.u64("full-rescan-minutes", 60).clamp(5, 24 * 60) * 60);
    let (mut since_refresh, mut since_full, mut since_save, mut since_setting) =
        (Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let tick = Duration::from_secs(1);
    loop {
        let wake = ctx.waker.wait(tick);
        if wake == Wake::Shutdown {
            break;
        }
        since_refresh += tick;
        since_full += tick;
        since_save += tick;
        since_setting += tick;
        if wake == Wake::Reload || since_setting >= Duration::from_secs(3) {
            since_setting = Duration::ZERO;
            daemon.follow_setting(Snapshot::from_dirs(&ctx.dirs).bool("privacy.search-index"));
        }
        if since_full >= full_every {
            since_full = Duration::ZERO;
            since_refresh = Duration::ZERO;
            daemon.start(Job::Full);
        } else if since_refresh >= refresh_every {
            since_refresh = Duration::ZERO;
            daemon.start(Job::Refresh);
        }
        if since_save >= Duration::from_secs(300) {
            since_save = Duration::ZERO;
            daemon.save_if_dirty();
        }
    }
    // let a scan that is running finish its step, then keep what was learned unless it was cut short
    let was_complete = !daemon.busy.load(Ordering::SeqCst);
    daemon.finish();
    if was_complete {
        daemon.stop.store(false, Ordering::SeqCst);
        daemon.save_if_dirty();
    }
    server.join();
    Ok(())
}
