//! `malva-clipd`: the Malva clipboard history. It watches the clipboard through the usual command-line tools
//! (`wl-paste`/`wl-copy`, `xclip` or `xsel`; or whatever the conf names), keeps what was copied as text, and lets the panel or
//! a launcher list it, search it, pin entries and put one back on the clipboard.
//!
//! * The setting `privacy.clipboard-history` is a hard switch: while it is off nothing is read, the history in memory and the
//!   saved one are deleted, and `add` and `copy` refuse. It is read every couple of seconds and on SIGHUP.
//! * Copies a password manager marked secret (the clipboard offers the `x-kde-passwordManagerHint` type, or another type from
//!   `secret-type`) are never recorded, nor are copies starting with an `ignore-prefix`.
//! * Only text is kept (not images or files), up to 1 MiB per entry, 200 entries, 8 MiB in all and 7 days; pinned entries are
//!   exempt from the limits.
//! * The history is saved to `<state>/malva/clipd.history`, readable only by you (`persist = false` keeps it in memory only).
//!
//! `malva-ctl` verbs: `status`, `list [LIMIT]`, `get ID`, `search WORDS...`, `copy ID`, `add TEXT`, `pin ID`, `unpin ID`,
//! `delete ID`, `clear [all]`, `watch` (an event `added ID PREVIEW` for each new copy).
//!
//! Configuration (`<config>/malva/clipd.conf`): `paste-command`, `copy-command`, `types-command`, `poll-ms` (750),
//! `max-entries`, `max-entry-kb`, `max-total-mb`, `keep-hours` (0 = for ever), `persist`, `history-file`, `secret-type`
//! (repeated), `ignore-prefix` (repeated).
//!
//! The clipboard is polled, not watched: the paste tool runs every `poll-ms` while recording is on.

pub mod history;
pub mod tools;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use malva_core::conf::Conf;
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::signals::Wake;
use malva_core::timefmt::{format_iso, unix_now};
use malva_core::{fsutil, log_info, log_warn};

use history::{preview, Added, History, Limits};
use tools::Tools;

pub static SPEC: Spec = Spec {
    name: "clipd",
    about:
        "The Malva clipboard history service: text only, never what a password manager marked secret, off when the privacy setting says so.",
    options: &[],
    flags: &[],
};

const TOOL_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_SECRET_TYPES: [&str; 2] = ["x-kde-passwordManagerHint", "org.nspasteboard.ConcealedType"];

struct Inner {
    history: History,
    enabled: bool,
    dirty_since: Option<Instant>,
    last_hash: Option<u64>,
    last_copy: Option<i64>,
    skipped_secret: u64,
    watchers: Vec<Sender<Vec<String>>>,
}

struct Daemon {
    inner: Mutex<Inner>,
    tools: Tools,
    secret_types: Vec<String>,
    ignore_prefix: Vec<String>,
    file: PathBuf,
    persist: bool,
    max_entry: usize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn hash_of(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

impl Daemon {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    fn record(&self, text: &str) -> Added {
        let mut g = self.inner();
        if !g.enabled {
            return Added::Ignored("off");
        }
        let now = unix_now();
        let r = g.history.add(text, now);
        if let Added::New(id) | Added::Again(id) = r {
            g.last_copy = Some(now);
            g.dirty_since.get_or_insert_with(Instant::now);
            if matches!(r, Added::New(_)) {
                let ev = vec!["added".to_string(), id.to_string(), preview(text, 80)];
                g.watchers.retain(|tx| tx.send(ev.clone()).is_ok());
            }
        }
        r
    }

    /// One look at the clipboard.
    fn poll(&self) {
        if self.tools.paste.is_empty() || !self.inner().enabled {
            return;
        }
        let bytes = match tools::run(&self.tools.paste, None, TOOL_TIMEOUT, self.max_entry) {
            Ok(b) => b,
            Err(_) => {
                self.inner().last_hash = None; // empty, an image, or too big: the next text is new
                return;
            }
        };
        let Ok(text) = String::from_utf8(bytes) else {
            self.inner().last_hash = None;
            return;
        };
        let h = hash_of(&text);
        if self.inner().last_hash == Some(h) {
            return;
        }
        self.inner().last_hash = Some(h);
        if text.trim().is_empty() {
            return;
        }
        if self.ignore_prefix.iter().any(|p| text.starts_with(p.as_str())) {
            return;
        }
        if !self.tools.types.is_empty() {
            if let Ok(out) = tools::run(&self.tools.types, None, TOOL_TIMEOUT, 64 * 1024) {
                let types = String::from_utf8_lossy(&out);
                if self.secret_types.iter().any(|s| types.contains(s.as_str())) {
                    self.inner().skipped_secret += 1;
                    return;
                }
            }
        }
        self.record(&text);
    }

    /// Notes what is on the clipboard now without recording it: what was copied while recording was off must not turn up in
    /// the history the moment it is switched back on.
    fn prime(&self) {
        let h = if self.tools.paste.is_empty() {
            None
        } else {
            tools::run(&self.tools.paste, None, TOOL_TIMEOUT, self.max_entry)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .map(|t| hash_of(&t))
        };
        self.inner().last_hash = h;
    }

    /// Follows the privacy setting. True when it changed.
    fn follow_setting(&self, on: bool) -> bool {
        if self.inner().enabled == on {
            return false;
        }
        if on {
            // look at the clipboard first, then start recording: a copy made while it was off must not turn up
            self.prime();
            self.inner().enabled = true;
            log_info!("recording switched on");
        } else {
            let mut g = self.inner();
            g.enabled = false;
            g.history.entries.clear();
            g.last_hash = None;
            g.dirty_since = None;
            drop(g);
            let _ = std::fs::remove_file(&self.file);
            log_info!("recording switched off: the history is deleted");
        }
        true
    }

    /// Saves when something changed at least `after` ago (or `force`).
    fn save(&self, after: Duration, force: bool) {
        if !self.persist {
            return;
        }
        let mut g = self.inner();
        let due = g.dirty_since.is_some_and(|t| force || t.elapsed() >= after);
        if !due || !g.enabled {
            return;
        }
        g.dirty_since = None;
        let text = g.history.to_text();
        drop(g);
        if let Err(e) = fsutil::write_atomic(&self.file, text.as_bytes(), 0o600) {
            log_warn!("cannot save {}: {e}", self.file.display());
        }
    }

    fn expire(&self) {
        let mut g = self.inner();
        if g.history.trim(unix_now()) > 0 {
            g.dirty_since.get_or_insert_with(Instant::now);
        }
    }
}

fn id_arg(req: &Request) -> Result<u64, String> {
    req.need(0, "an entry number from `list`")?.parse().map_err(|_| "the entry number is a whole number".to_string())
}

struct Ctl(Arc<Daemon>);

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let d = &*self.0;
        let off = || "the clipboard history is switched off in the privacy settings".to_string();
        match req.verb.as_str() {
            "status" => {
                let g = d.inner();
                for (k, v) in [
                    ("recording", if g.enabled { "on" } else { "off" }.to_string()),
                    ("entries", g.history.entries.len().to_string()),
                    ("pinned", g.history.entries.iter().filter(|e| e.pinned).count().to_string()),
                    ("bytes", g.history.total_bytes().to_string()),
                    ("last-copy", g.last_copy.map_or_else(|| "never".to_string(), |t| format_iso(t) + "Z")),
                    ("skipped-secret", g.skipped_secret.to_string()),
                    ("paste-tool", d.tools.paste.first().cloned().unwrap_or_else(|| "none".into())),
                    ("copy-tool", d.tools.copy.first().cloned().unwrap_or_else(|| "none".into())),
                    ("secret-check", if d.tools.types.is_empty() { "off" } else { "on" }.to_string()),
                    ("saved-to-disk", if d.persist { d.file.display().to_string() } else { "no".into() }),
                ] {
                    reply.row(&[k, &v]);
                }
                Ok(())
            }
            "list" | "search" => {
                let g = d.inner();
                if !g.enabled {
                    return Err(off());
                }
                let (found, limit): (Vec<_>, usize) = if req.verb == "list" {
                    let n = req.arg(0).map_or(Ok(usize::MAX), |a| a.parse().map_err(|_| "list needs a number".to_string()))?;
                    (g.history.entries.iter().collect(), n)
                } else {
                    if req.args.is_empty() {
                        return Err("search needs at least one word".into());
                    }
                    (g.history.search(&req.args), usize::MAX)
                };
                for e in found.into_iter().take(limit) {
                    reply.row(&[
                        e.id.to_string(),
                        format_iso(e.at) + "Z",
                        u8::from(e.pinned).to_string(),
                        e.text.len().to_string(),
                        preview(&e.text, 80),
                    ]);
                }
                Ok(())
            }
            "get" => {
                let g = d.inner();
                if !g.enabled {
                    return Err(off());
                }
                let e = g.history.get(id_arg(req)?).ok_or("no such entry")?;
                reply.row(&[&e.text]);
                Ok(())
            }
            "add" => {
                let text = req.args.join(" ");
                match d.record(&text) {
                    Added::New(id) => reply.row(&["added".to_string(), id.to_string()]),
                    Added::Again(id) => reply.row(&["again".to_string(), id.to_string()]),
                    Added::Ignored("off") => return Err(off()),
                    Added::Ignored(why) => return Err(format!("not kept: {why}")),
                }
                Ok(())
            }
            "copy" => {
                let id = id_arg(req)?;
                let text = {
                    let g = d.inner();
                    if !g.enabled {
                        return Err(off());
                    }
                    g.history.get(id).ok_or("no such entry")?.text.clone()
                };
                if d.tools.copy.is_empty() {
                    return Err("no clipboard tool found to put it back with (install wl-clipboard or xclip, or set copy-command)".into());
                }
                tools::run(&d.tools.copy, Some(text.as_bytes()), TOOL_TIMEOUT, 1024)
                    .map_err(|e| format!("cannot set the clipboard: {e}"))?;
                d.inner().last_hash = Some(hash_of(&text));
                d.record(&text);
                reply.row(&["copied".to_string(), id.to_string()]);
                Ok(())
            }
            "pin" | "unpin" => {
                let id = id_arg(req)?;
                let mut g = d.inner();
                if !g.history.pin(id, req.verb == "pin") {
                    return Err("no such entry".into());
                }
                g.dirty_since.get_or_insert_with(Instant::now);
                Ok(())
            }
            "delete" => {
                let id = id_arg(req)?;
                let mut g = d.inner();
                if !g.history.delete(id) {
                    return Err("no such entry".into());
                }
                g.dirty_since.get_or_insert_with(Instant::now);
                Ok(())
            }
            "clear" => {
                let all = match req.arg(0) {
                    None => false,
                    Some("all") => true,
                    Some(o) => return Err(format!("clear takes `all` or nothing, not `{o}`")),
                };
                let mut g = d.inner();
                let n = g.history.clear(all);
                g.last_hash = None;
                g.dirty_since.get_or_insert_with(Instant::now);
                reply.row(&["cleared".to_string(), n.to_string()]);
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
        lock(&self.0.inner).watchers.push(tx);
        Some(Ok(rx))
    }
}

fn limits_from(conf: &Conf) -> Limits {
    let d = Limits::default();
    Limits {
        max_entries: conf.u64("max-entries", d.max_entries as u64).clamp(1, 100_000) as usize,
        max_entry_bytes: (conf.u64("max-entry-kb", (d.max_entry_bytes / 1024) as u64).clamp(1, 64 * 1024) * 1024) as usize,
        max_total_bytes: (conf.u64("max-total-mb", (d.max_total_bytes >> 20) as u64).clamp(1, 1024) << 20) as usize,
        keep_secs: (conf.u64("keep-hours", (d.keep_secs / 3600) as u64).min(24 * 365 * 10) * 3600) as i64,
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let conf = &ctx.conf;
    let limits = limits_from(conf);
    let file = conf
        .get("history-file")
        .filter(|v| v.starts_with('/'))
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.dirs.state.join("malva").join("clipd.history"));
    let persist = conf.bool("persist", true);
    let enabled = Snapshot::from_dirs(&ctx.dirs).bool("privacy.clipboard-history");
    let path = std::env::var("PATH").unwrap_or_default();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let tools = Tools::detect(conf.get("paste-command"), conf.get("copy-command"), conf.get("types-command"), wayland, &path);
    let mut secret_types: Vec<String> = conf.get_all("secret-type").into_iter().map(str::to_string).collect();
    if secret_types.is_empty() {
        secret_types = DEFAULT_SECRET_TYPES.map(String::from).to_vec();
    }

    let mut history = History::new(limits);
    if enabled && persist {
        if let Ok(text) = std::fs::read_to_string(&file) {
            match History::from_text(&text, limits) {
                Some(h) => {
                    log_info!("loaded {} entries from {}", h.entries.len(), file.display());
                    history = h;
                }
                None => log_warn!("{} is damaged; starting with an empty history", file.display()),
            }
        }
    } else {
        let _ = std::fs::remove_file(&file);
    }
    let daemon = Arc::new(Daemon {
        inner: Mutex::new(Inner {
            history,
            enabled,
            dirty_since: None,
            last_hash: None,
            last_copy: None,
            skipped_secret: 0,
            watchers: Vec::new(),
        }),
        tools,
        secret_types,
        ignore_prefix: conf.get_all("ignore-prefix").into_iter().filter(|p| !p.is_empty()).map(str::to_string).collect(),
        file,
        persist,
        max_entry: limits.max_entry_bytes,
    });
    daemon.expire();
    let server = ctx.serve(Arc::new(Ctl(daemon.clone()))).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready(&format!(
        "recording {}; clipboard tool: {}",
        if enabled { "on" } else { "off (privacy setting)" },
        daemon.tools.paste.first().map_or("none found", String::as_str)
    ));
    if daemon.tools.paste.is_empty() {
        log_warn!("no clipboard tool found (wl-paste, xclip, xsel): nothing will be recorded except through `add`");
    }

    let poll = Duration::from_millis(conf.u64("poll-ms", 750).clamp(100, 10_000));
    let mut since_setting = Duration::ZERO;
    let mut since_expire = Duration::ZERO;
    loop {
        let wake = ctx.waker.wait(poll);
        if wake == Wake::Shutdown {
            break;
        }
        since_setting += poll;
        since_expire += poll;
        if wake == Wake::Reload || since_setting >= Duration::from_secs(2) {
            since_setting = Duration::ZERO;
            daemon.follow_setting(Snapshot::from_dirs(&ctx.dirs).bool("privacy.clipboard-history"));
        }
        daemon.poll();
        if since_expire >= Duration::from_secs(600) {
            since_expire = Duration::ZERO;
            daemon.expire();
        }
        daemon.save(Duration::from_secs(3), false);
    }
    daemon.save(Duration::ZERO, true);
    server.join();
    Ok(())
}
