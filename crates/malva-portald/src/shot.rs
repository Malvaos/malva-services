//! Taking the picture: who may, the lock check, the compositor's `shot` command, and putting the file where the person keeps
//! screenshots.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use malva_comp::Comp;
use malva_core::timefmt::unix_now;
use malva_core::{log_info, log_warn};

use crate::consent::{self, Asked};
use crate::model::{file_uri, path_is_plain, policy_for, shot_name, Consent, Policy, PNG_MAGIC};
use crate::Portal;

/// A screenshot of a 8K output is a few tens of megabytes at most; more than this is not a picture the compositor made.
const MAX_PNG: u64 = 256 * 1024 * 1024;

pub enum Shot {
    Done(String),
    /// The person said no, or the request was closed.
    Cancelled,
    Failed(String),
}

impl Shot {
    /// The portal's response code: 0 done, 1 the person cancelled, 2 anything else.
    pub fn response(&self) -> u32 {
        match self {
            Shot::Done(_) => 0,
            Shot::Cancelled => 1,
            Shot::Failed(_) => 2,
        }
    }
}

/// Removes the compositor's temporary file whatever happens next.
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `XDG_PICTURES_DIR` from `user-dirs.dirs` (`"$HOME/Pictures"`), or `~/Pictures`.
fn pictures_dir(config_home: &Path, home: &Path) -> PathBuf {
    if let Ok(text) = fs::read_to_string(config_home.join("user-dirs.dirs")) {
        for line in text.lines() {
            let Some(v) = line.trim().strip_prefix("XDG_PICTURES_DIR=") else { continue };
            let v = v.trim().trim_matches('"');
            let path = match v.strip_prefix("$HOME") {
                Some(rest) => format!("{}{rest}", home.display()),
                None => v.to_string(),
            };
            if path.starts_with('/') && Path::new(&path) != home {
                return PathBuf::from(path);
            }
        }
    }
    home.join("Pictures")
}

impl Portal {
    fn shot_dir(&self) -> Result<PathBuf, String> {
        if let Some(d) = &self.cfg.shot_dir {
            return Ok(d.clone());
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()).ok_or("there is no home directory to keep the screenshot in")?;
        let config_home = self.dirs.config_file("x").parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_else(|| home.join(".config"));
        Ok(pictures_dir(&config_home, &home).join("Screenshots"))
    }

    fn compositor(&self, timeout: Duration) -> Comp {
        Comp::new(self.cfg.compositor_socket.clone()).with_timeout(timeout)
    }

    /// `Err` with the reason when the screen must not be photographed right now.
    fn screen_free(&self) -> Result<(), String> {
        match self.compositor(Duration::from_secs(2)).info() {
            Ok(i) if i.locked => Err("the screen is locked".into()),
            Ok(_) => Ok(()),
            Err(e) => Err(format!("cannot ask the compositor whether the screen is locked ({e}), so no picture is taken")),
        }
    }

    /// The whole procedure for one `Screenshot` request. `cancel` is set when the request is closed.
    pub fn take_screenshot(&self, app_id: &str, cancel: &AtomicBool) -> Shot {
        // one at a time: the second waits, and finds the first's file name taken
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.load(Ordering::SeqCst) {
            return Shot::Cancelled;
        }
        let policy = policy_for(app_id, self.cfg.host_policy, self.cfg.sandboxed_policy);
        match policy {
            Policy::Deny => {
                log_warn!("a screenshot for {app_id:?} is refused by the settings");
                return Shot::Failed("screenshots are not allowed for this program".into());
            }
            Policy::Ask => {
                // do not even ask about a picture of a screen that cannot be taken
                if let Err(e) = self.screen_free() {
                    log_warn!("no screenshot for {app_id:?}: {e}");
                    return Shot::Failed(e);
                }
                let Some(cmd) = self.cfg.consent_command.as_deref() else {
                    log_warn!("a screenshot for {app_id:?} needs the person's consent and no consent-command is set: refused");
                    return Shot::Failed("no way to ask for permission is set up".into());
                };
                match consent::ask(cmd, "screenshot", app_id, self.cfg.consent_timeout, cancel) {
                    Asked::Cancelled => return Shot::Cancelled,
                    Asked::Answer(Consent::Allowed) => {}
                    Asked::Answer(Consent::Refused) => return Shot::Cancelled,
                    Asked::Answer(Consent::Failed) => return Shot::Failed("permission was not given".into()),
                }
            }
            Policy::Allow => {}
        }
        // checked again right before the picture: a lock can come while the person is being asked
        if let Err(e) = self.screen_free() {
            log_warn!("no screenshot for {app_id:?}: {e}");
            return Shot::Failed(e);
        }
        match self.capture() {
            Ok(path) => {
                log_info!("screenshot for {:?} saved as {}", app_id, path.display());
                Shot::Done(file_uri(&path.to_string_lossy()))
            }
            Err(e) => {
                log_warn!("screenshot failed: {e}");
                Shot::Failed(e)
            }
        }
    }

    fn capture(&self) -> Result<PathBuf, String> {
        let work = self.dirs.socket_dir().join("portald");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&work).map_err(|e| format!("cannot make {}: {e}", work.display()))?;
        let n = self.shot_n.fetch_add(1, Ordering::SeqCst);
        let tmp = work.join(format!("shot-{}-{n}.png", std::process::id()));
        let tmp_text = tmp.to_string_lossy().to_string();
        if !path_is_plain(&tmp_text) {
            return Err(format!("the runtime directory {} has white space in its name, which the compositor's command cannot carry", work.display()));
        }
        let _temp = Temp(tmp.clone());
        // `shot` writes with a plain `write`, so the name must not exist (a link there would be followed)
        if fs::symlink_metadata(&tmp).is_ok() {
            return Err("the temporary file name is taken".into());
        }
        self.compositor(Duration::from_secs(20)).call(&format!("shot {tmp_text}")).map_err(|e| format!("the compositor could not take the picture: {e}"))?;
        let meta = fs::symlink_metadata(&tmp).map_err(|e| format!("the compositor reported success but there is no picture: {e}"))?;
        if !meta.is_file() || meta.len() > MAX_PNG || meta.len() < PNG_MAGIC.len() as u64 {
            return Err("the compositor's picture is not a usable file".into());
        }
        let bytes = fs::read(&tmp).map_err(|e| format!("cannot read the picture: {e}"))?;
        if !bytes.starts_with(&PNG_MAGIC) {
            return Err("the compositor's picture is not a PNG".into());
        }
        self.save(&bytes)
    }

    fn save(&self, bytes: &[u8]) -> Result<PathBuf, String> {
        let dir = self.shot_dir()?;
        fs::DirBuilder::new().recursive(true).create(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let now = unix_now();
        let mut n = 0;
        let target = loop {
            let t = dir.join(shot_name(now, n));
            if fs::symlink_metadata(&t).is_err() {
                break t;
            }
            n += 1;
            if n > 999 {
                return Err(format!("there are too many screenshots from the same second in {}", dir.display()));
            }
        };
        let part = dir.join(format!(".{}.part", target.file_name().and_then(|s| s.to_str()).unwrap_or("shot")));
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part).map_err(|e| format!("cannot write in {}: {e}", dir.display()))?;
        if let Err(e) = f.write_all(bytes).and_then(|()| f.flush()) {
            let _ = fs::remove_file(&part);
            return Err(format!("cannot write {}: {e}", part.display()));
        }
        drop(f);
        fs::rename(&part, &target).map_err(|e| {
            let _ = fs::remove_file(&part);
            format!("cannot put the screenshot at {}: {e}", target.display())
        })?;
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pictures_folder_comes_from_user_dirs_or_is_pictures_in_home() {
        let d = tempfile::tempdir().unwrap();
        let home = Path::new("/home/ana");
        assert_eq!(pictures_dir(d.path(), home), PathBuf::from("/home/ana/Pictures"));
        std::fs::write(d.path().join("user-dirs.dirs"), "XDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_PICTURES_DIR=\"$HOME/Bilder\"\n").unwrap();
        assert_eq!(pictures_dir(d.path(), home), PathBuf::from("/home/ana/Bilder"));
        std::fs::write(d.path().join("user-dirs.dirs"), "XDG_PICTURES_DIR=\"/data/pics\"\n").unwrap();
        assert_eq!(pictures_dir(d.path(), home), PathBuf::from("/data/pics"));
        // the "disabled" setting of the tool that writes this file is HOME itself, and a relative path is no path
        std::fs::write(d.path().join("user-dirs.dirs"), "XDG_PICTURES_DIR=\"$HOME/\"\n").unwrap();
        assert_eq!(pictures_dir(d.path(), home), PathBuf::from("/home/ana/Pictures"));
        std::fs::write(d.path().join("user-dirs.dirs"), "XDG_PICTURES_DIR=\"pics\"\n").unwrap();
        assert_eq!(pictures_dir(d.path(), home), PathBuf::from("/home/ana/Pictures"));
    }

    #[test]
    fn response_codes_follow_the_portal() {
        assert_eq!(Shot::Done("x".into()).response(), 0);
        assert_eq!(Shot::Cancelled.response(), 1);
        assert_eq!(Shot::Failed("x".into()).response(), 2);
    }
}
