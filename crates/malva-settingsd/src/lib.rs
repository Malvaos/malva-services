//! `malva-settingsd`: the Malva settings in one place.
//!
//! Apps and services ask it for a setting (`get`), change one (`set`, `reset`) and ask to hear about changes (`watch`), so
//! the theme, the accessibility choices and the locale are the same everywhere and a change shows up at once in every
//! running app. The choices live in `<config>/malva/settings.conf` (plain `key = value` lines, only what differs from the
//! default); the daemon notices when somebody edits that file by hand and tells the watchers.
//!
//! Verbs: `get KEY`, `set KEY VALUE`, `reset KEY`, `list [PREFIX]`, `schema [PREFIX]`, `watch [PREFIX]`, `reload`, `status`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use malva_core::conf::Conf;
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::service::{Ctx, Spec};
use malva_core::settings::{self, SCHEMA};
use malva_core::signals::Wake;
use malva_core::{fsutil, log_info, log_warn};

pub static SPEC: Spec = Spec {
    name: "settingsd",
    about: "The Malva settings service: theme, accessibility, locale, power and privacy choices, with change notifications.",
    options: &[],
    flags: &[],
};

const HEADER: &str = "# Malva settings: only the choices that differ from the defaults. Edit freely; the settings service notices.\n";

/// The settings and the people listening for changes. No sockets in here, so it can be tested on its own.
pub struct Store {
    path: PathBuf,
    /// What differs from the default (known keys) or is set at all (`x.` keys).
    values: BTreeMap<String, String>,
    /// Lines of the file that are not understood (a newer version's keys): kept when the file is rewritten.
    foreign: Vec<(String, String)>,
    stamp: Option<(i128, u64)>,
    watchers: Vec<(String, Sender<Vec<String>>)>,
}

impl Store {
    pub fn open(path: PathBuf) -> Store {
        let mut s = Store { path, values: BTreeMap::new(), foreign: Vec::new(), stamp: None, watchers: Vec::new() };
        s.read_file();
        s
    }

    fn read_file(&mut self) {
        self.stamp = fsutil::stamp(&self.path);
        let conf = Conf::load(&self.path);
        self.values.clear();
        self.foreign.clear();
        for key in conf.keys() {
            let Some(raw) = conf.get(key) else { continue };
            match settings::check(key, raw) {
                Ok(v) => {
                    // a value equal to the default is the same as no line at all
                    if settings::default_of(key) != Some(v.as_str()) {
                        self.values.insert(key.to_string(), v);
                    }
                }
                Err(e) => {
                    if settings::valid_key(key) && settings::lookup(key).is_none() && !settings::is_freeform(key) {
                        // an unknown key: probably a newer version's; keep it untouched
                        if !self.foreign.iter().any(|(k, _)| k == key) {
                            self.foreign.push((key.to_string(), raw.to_string()));
                        }
                    } else {
                        log_warn!("{}: ignoring {key}: {e}", self.path.display());
                    }
                }
            }
        }
    }

    /// The value in force: the person's choice, else the default. `None` for an unset `x.` key.
    pub fn effective(&self, key: &str) -> Option<String> {
        self.values.get(key).cloned().or_else(|| settings::default_of(key).map(str::to_string))
    }

    pub fn get(&self, key: &str) -> Result<String, String> {
        self.effective(key).ok_or_else(|| {
            if settings::is_freeform(key) {
                format!("`{key}` is not set")
            } else {
                settings::check(key, "").err().unwrap_or_else(|| format!("unknown setting `{key}`"))
            }
        })
    }

    fn write_file(&mut self) -> Result<(), String> {
        let mut text = String::from(HEADER);
        for (k, v) in &self.values {
            text.push_str(&format!("{k} = {v}\n"));
        }
        for (k, v) in &self.foreign {
            text.push_str(&format!("{k} = {v}\n"));
        }
        fsutil::write_atomic(&self.path, text.as_bytes(), 0o600).map_err(|e| format!("cannot save {}: {e}", self.path.display()))?;
        self.stamp = fsutil::stamp(&self.path);
        Ok(())
    }

    /// Stores `value` for `key`. Returns the value as stored. Watchers hear about it when it changed.
    pub fn set(&mut self, key: &str, value: &str) -> Result<String, String> {
        let v = settings::check(key, value)?;
        let before = self.effective(key);
        let is_default = settings::default_of(key) == Some(v.as_str());
        let previous = self.values.clone();
        if is_default {
            self.values.remove(key);
        } else {
            self.values.insert(key.to_string(), v.clone());
        }
        if let Err(e) = self.write_file() {
            self.values = previous;
            return Err(e);
        }
        if before.as_deref() != Some(v.as_str()) {
            self.announce(key, &v);
        }
        Ok(v)
    }

    /// Back to the default (or removes an `x.` key).
    pub fn reset(&mut self, key: &str) -> Result<(), String> {
        if settings::lookup(key).is_none() && !settings::is_freeform(key) {
            return Err(settings::check(key, "").err().unwrap_or_else(|| format!("unknown setting `{key}`")));
        }
        let Some(old) = self.values.get(key).cloned() else {
            return Ok(());
        };
        self.values.remove(key);
        if let Err(e) = self.write_file() {
            self.values.insert(key.to_string(), old);
            return Err(e);
        }
        let now = self.effective(key).unwrap_or_default();
        self.announce(key, &now);
        Ok(())
    }

    /// `(key, value, is_default)` for every setting under `prefix`, sorted by key.
    pub fn list(&self, prefix: &str) -> Vec<(String, String, bool)> {
        let mut keys: Vec<&str> = SCHEMA.iter().map(|d| d.key).collect();
        keys.extend(self.values.keys().map(String::as_str).filter(|k| settings::lookup(k).is_none()));
        keys.sort_unstable();
        keys.dedup();
        keys.into_iter()
            .filter(|k| k.starts_with(prefix))
            .filter_map(|k| self.effective(k).map(|v| (k.to_string(), v, !self.values.contains_key(k))))
            .collect()
    }

    /// Starts a stream: the current value of every key under `prefix` first, then each change.
    pub fn watch(&mut self, prefix: &str) -> Receiver<Vec<String>> {
        let (tx, rx) = channel();
        for (k, v, _) in self.list(prefix) {
            let _ = tx.send(vec![k, v]);
        }
        self.watchers.push((prefix.to_string(), tx));
        rx
    }

    fn announce(&mut self, key: &str, value: &str) {
        self.watchers.retain(|(prefix, tx)| {
            if key.starts_with(prefix.as_str()) {
                tx.send(vec![key.to_string(), value.to_string()]).is_ok()
            } else {
                true
            }
        });
    }

    /// Reads the file again and announces what changed. The number of keys that changed.
    pub fn reload(&mut self) -> usize {
        let before: BTreeMap<String, Option<String>> = self.list("").into_iter().map(|(k, v, _)| (k, Some(v))).collect();
        self.read_file();
        let after: BTreeMap<String, String> = self.list("").into_iter().map(|(k, v, _)| (k, v)).collect();
        let mut changed = 0;
        for (k, v) in &after {
            if before.get(k).and_then(|x| x.as_deref()) != Some(v.as_str()) {
                self.announce(k, v);
                changed += 1;
            }
        }
        // an x. key that disappeared: its watchers hear an empty value
        for k in before.keys() {
            if !after.contains_key(k) {
                self.announce(k, "");
                changed += 1;
            }
        }
        changed
    }

    /// True when the file was replaced behind our back.
    pub fn file_changed(&self) -> bool {
        fsutil::stamp(&self.path) != self.stamp
    }
}

struct Daemon {
    store: Mutex<Store>,
}

impl Daemon {
    fn lock(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Handler for Daemon {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        match req.verb.as_str() {
            "get" => {
                reply.one(self.lock().get(req.need(0, "a setting name")?)?);
                Ok(())
            }
            "set" => {
                let key = req.need(0, "a setting name and a value")?;
                let value = req.need(1, "a value")?;
                reply.one(self.lock().set(key, value)?);
                Ok(())
            }
            "reset" => self.lock().reset(req.need(0, "a setting name")?),
            "list" => {
                for (k, v, is_default) in self.lock().list(req.arg(0).unwrap_or("")) {
                    reply.row(&[k, v, if is_default { "default".into() } else { "set".to_string() }]);
                }
                Ok(())
            }
            "schema" => {
                let prefix = req.arg(0).unwrap_or("");
                for d in SCHEMA.iter().filter(|d| d.key.starts_with(prefix)) {
                    reply.row(&[d.key, &d.kind.describe(), d.default, d.about]);
                }
                Ok(())
            }
            "reload" => {
                reply.one(self.lock().reload().to_string());
                Ok(())
            }
            "status" => {
                let s = self.lock();
                reply.row(&["file", &s.path.display().to_string()]);
                reply.row(&["choices", &s.values.len().to_string()]);
                reply.row(&["watchers", &s.watchers.len().to_string()]);
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<Receiver<Vec<String>>, String>> {
        (req.verb == "watch").then(|| Ok(self.lock().watch(req.arg(0).unwrap_or(""))))
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let path = settings::settings_file(&ctx.dirs);
    let daemon = Arc::new(Daemon { store: Mutex::new(Store::open(path.clone())) });
    let server = ctx.serve(daemon.clone()).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready(&format!("{} choices in {}", daemon.lock().values.len(), path.display()));
    loop {
        match ctx.waker.wait(Duration::from_secs(2)) {
            Wake::Shutdown => break,
            Wake::Reload => {
                let n = daemon.lock().reload();
                log_info!("reloaded: {n} changes");
            }
            Wake::Timeout => {
                let mut s = daemon.lock();
                if s.file_changed() {
                    let n = s.reload();
                    log_info!("the settings file changed: {n} settings differ now");
                }
            }
        }
    }
    server.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path().join("malva/settings.conf"));
        (d, s)
    }

    fn drain(rx: &Receiver<Vec<String>>) -> Vec<Vec<String>> {
        rx.try_iter().collect()
    }

    #[test]
    fn defaults_then_a_choice_then_back() {
        let (_d, mut s) = store();
        assert_eq!(s.get("appearance.theme").unwrap(), "system");
        assert_eq!(s.set("appearance.theme", "DARK").unwrap(), "dark");
        assert_eq!(s.get("appearance.theme").unwrap(), "dark");
        let text = fs::read_to_string(&s.path).unwrap();
        assert!(text.contains("appearance.theme = dark\n") && text.starts_with('#'));
        // setting the default removes the line
        s.set("appearance.theme", "system").unwrap();
        assert!(!fs::read_to_string(&s.path).unwrap().contains("appearance.theme"));
    }

    #[test]
    fn bad_values_and_unknown_keys_change_nothing() {
        let (_d, mut s) = store();
        assert!(s.set("a11y.text-scale", "9").is_err());
        assert!(s.set("nope.key", "1").is_err());
        assert!(s.get("nope.key").is_err());
        assert!(s.reset("nope.key").is_err());
        assert!(!s.path.exists(), "nothing was written");
        assert_eq!(s.get("x.app.k").unwrap_err(), "`x.app.k` is not set");
    }

    #[test]
    fn choices_survive_a_restart() {
        let (d, mut s) = store();
        s.set("session.idle-dim-seconds", "45").unwrap();
        s.set("x.malva-clock.city", "Oslo").unwrap();
        let again = Store::open(d.path().join("malva/settings.conf"));
        assert_eq!(again.get("session.idle-dim-seconds").unwrap(), "45");
        assert_eq!(again.get("x.malva-clock.city").unwrap(), "Oslo");
    }

    #[test]
    fn unknown_lines_from_a_newer_version_are_kept() {
        let (d, _) = store();
        let p = d.path().join("malva/settings.conf");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "future.feature = on\nappearance.theme = purple\na11y.high-contrast = yes\n").unwrap();
        let mut s = Store::open(p.clone());
        assert_eq!(s.get("a11y.high-contrast").unwrap(), "true");
        assert_eq!(s.get("appearance.theme").unwrap(), "system", "the bad value is ignored");
        s.set("locale.first-weekday", "sun").unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("future.feature = on"), "{text}");
        assert!(!text.contains("purple"));
    }

    #[test]
    fn watchers_get_the_snapshot_and_then_only_real_changes() {
        let (_d, mut s) = store();
        let rx = s.watch("a11y.");
        let first = drain(&rx);
        assert_eq!(first.len(), 4);
        assert!(first.contains(&vec!["a11y.reduce-motion".to_string(), "false".to_string()]));
        let other = s.watch("locale.");
        drain(&other);
        s.set("a11y.reduce-motion", "true").unwrap();
        s.set("a11y.reduce-motion", "yes").unwrap(); // same value again: no event
        s.set("locale.clock-24h", "false").unwrap();
        assert_eq!(drain(&rx), vec![vec!["a11y.reduce-motion".to_string(), "true".to_string()]]);
        assert_eq!(drain(&other), vec![vec!["locale.clock-24h".to_string(), "false".to_string()]]);
        s.reset("a11y.reduce-motion").unwrap();
        assert_eq!(drain(&rx), vec![vec!["a11y.reduce-motion".to_string(), "false".to_string()]]);
    }

    #[test]
    fn a_watcher_that_went_away_is_dropped() {
        let (_d, mut s) = store();
        drop(s.watch(""));
        assert_eq!(s.watchers.len(), 1);
        s.set("input.tap-to-click", "false").unwrap();
        assert_eq!(s.watchers.len(), 0);
    }

    #[test]
    fn a_hand_edit_is_noticed_and_announced() {
        let (_d, mut s) = store();
        s.set("a11y.reduce-motion", "true").unwrap();
        let rx = s.watch("a11y.");
        drain(&rx);
        assert!(!s.file_changed());
        let text = fs::read_to_string(&s.path).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&s.path, text.replace("true", "false") + "a11y.high-contrast = on\n").unwrap();
        assert!(s.file_changed());
        let n = s.reload();
        assert_eq!(n, 2);
        let got = drain(&rx);
        assert!(got.contains(&vec!["a11y.reduce-motion".to_string(), "false".to_string()]));
        assert!(got.contains(&vec!["a11y.high-contrast".to_string(), "true".to_string()]));
        assert!(!s.file_changed());
    }

    #[test]
    fn a_failed_write_rolls_back() {
        let d = tempfile::tempdir().unwrap();
        // the "file" is a directory, so the rename fails
        let p = d.path().join("settings.conf");
        fs::create_dir_all(&p).unwrap();
        let mut s = Store::open(p);
        let rx = s.watch("input.");
        drain(&rx);
        assert!(s.set("input.tap-to-click", "false").is_err());
        assert_eq!(s.get("input.tap-to-click").unwrap(), "true");
        assert!(drain(&rx).is_empty());
    }

    #[test]
    fn list_shows_defaults_choices_and_app_keys_in_order() {
        let (_d, mut s) = store();
        s.set("x.app.a", "1").unwrap();
        s.set("locale.temperature-unit", "f").unwrap();
        let l = s.list("locale.");
        let names: Vec<&str> = l.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(names, ["locale.clock-24h", "locale.first-weekday", "locale.temperature-unit"]);
        assert_eq!(l[2], ("locale.temperature-unit".into(), "f".into(), false));
        assert!(l[0].2);
        assert_eq!(s.list("x.").len(), 1);
    }
}
