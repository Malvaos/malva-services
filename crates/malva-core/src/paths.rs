//! Where things live. Every service takes a [`Dirs`], so a test can put all of them under one temporary folder.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirs {
    pub home: PathBuf,
    /// `$XDG_RUNTIME_DIR`, or `/tmp/malva-<uid>` when the session sets none (the same fallback the panel uses).
    pub runtime: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub state: PathBuf,
    pub cache: PathBuf,
}

/// The user's numeric id.
pub fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// An environment variable as a path, only when it is set, not empty and absolute (the XDG rule).
fn env_abs(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute())
}

impl Dirs {
    pub fn from_env() -> Dirs {
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
        let pick = |var: &str, rel: &str| env_abs(var).unwrap_or_else(|| home.join(rel));
        Dirs {
            runtime: env_abs("XDG_RUNTIME_DIR").unwrap_or_else(|| PathBuf::from(format!("/tmp/malva-{}", uid()))),
            config: pick("XDG_CONFIG_HOME", ".config"),
            data: pick("XDG_DATA_HOME", ".local/share"),
            state: pick("XDG_STATE_HOME", ".local/state"),
            cache: pick("XDG_CACHE_HOME", ".cache"),
            home,
        }
    }

    /// Every folder under `root`: `home`, `run`, `config`, `data`, `state`, `cache`. For tests and containers.
    pub fn under(root: &Path) -> Dirs {
        Dirs {
            home: root.join("home"),
            runtime: root.join("run"),
            config: root.join("config"),
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
        }
    }

    /// `<runtime>/malva`, where the sockets are.
    pub fn socket_dir(&self) -> PathBuf {
        self.runtime.join("malva")
    }

    /// The control socket of the service called `name`.
    pub fn socket(&self, name: &str) -> PathBuf {
        self.socket_dir().join(format!("{name}.sock"))
    }

    /// The compositor's control socket (`malva-compositor --control-socket`), which the session starts it with. The idle,
    /// display and portal services talk to it.
    pub fn compositor_socket(&self) -> PathBuf {
        self.socket_dir().join("compositor.ctl")
    }

    /// The compositor's JSON event socket (`--ipc-socket`).
    pub fn compositor_ipc(&self) -> PathBuf {
        self.socket_dir().join("compositor.ipc")
    }

    /// The lock screen holds a `flock` on this file for as long as it runs, so that a restarted idle service can tell that one is
    /// running that it did not start itself.
    pub fn lock_screen_lock(&self) -> PathBuf {
        self.socket_dir().join("lock-screen.lock")
    }

    /// Where the panel listens for `malva-notify/1` datagrams.
    pub fn panel_socket(&self) -> PathBuf {
        self.socket_dir().join("notify.sock")
    }

    /// `<config>/malva/<file>`: the services' own configuration.
    pub fn config_file(&self, file: &str) -> PathBuf {
        self.config.join("malva").join(file)
    }

    /// `<state>/malva/<file>`: what a service remembers between runs.
    pub fn state_file(&self, file: &str) -> PathBuf {
        self.state.join("malva").join(file)
    }

    /// The folder a Malva app keeps its data in: `<data>/<app>` (`malva-clock`, `malva-calendar`).
    pub fn app_data(&self, app: &str) -> PathBuf {
        self.data.join(app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_puts_everything_in_one_place() {
        let d = Dirs::under(Path::new("/x"));
        assert_eq!(d.socket("settingsd"), Path::new("/x/run/malva/settingsd.sock"));
        assert_eq!(d.panel_socket(), Path::new("/x/run/malva/notify.sock"));
        assert_eq!(d.compositor_socket(), Path::new("/x/run/malva/compositor.ctl"));
        assert_eq!(d.compositor_ipc(), Path::new("/x/run/malva/compositor.ipc"));
        assert_eq!(d.lock_screen_lock(), Path::new("/x/run/malva/lock-screen.lock"));
        assert_eq!(d.config_file("a.conf"), Path::new("/x/config/malva/a.conf"));
        assert_eq!(d.state_file("s"), Path::new("/x/state/malva/s"));
        assert_eq!(d.app_data("malva-clock"), Path::new("/x/data/malva-clock"));
    }

    #[test]
    fn a_relative_xdg_variable_is_ignored() {
        // not touching the real environment: env_abs is the rule under test
        std::env::set_var("MALVA_TEST_REL", "relative/dir");
        assert_eq!(env_abs("MALVA_TEST_REL"), None);
        std::env::set_var("MALVA_TEST_REL", "/abs/dir");
        assert_eq!(env_abs("MALVA_TEST_REL"), Some(PathBuf::from("/abs/dir")));
        std::env::set_var("MALVA_TEST_REL", "");
        assert_eq!(env_abs("MALVA_TEST_REL"), None);
        std::env::remove_var("MALVA_TEST_REL");
    }
}
