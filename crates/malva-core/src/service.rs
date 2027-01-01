//! The `main` every daemon shares: read the command line, start logging, catch SIGTERM and SIGHUP, keep the systemd watchdog
//! fed, run the service, turn its result into an exit code.
//!
//! A daemon is a library function `run(&Ctx) -> Result<(), String>` (so a test can run it on a thread with its own
//! folders and stop it with `ctx.waker.shutdown()`) and a three-line `main` that calls [`main`].

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use crate::args::Args;
use crate::conf::Conf;
use crate::ctl::{self, Handler, Server, ServerInfo};
use crate::paths::Dirs;
use crate::signals::{self, Waker};
use crate::{log, sdnotify};

/// What a daemon is, for `--help`.
pub struct Spec {
    /// `settingsd`, `notifyd`, ...: the socket is `<runtime>/malva/<name>.sock`, the config `<config>/malva/<name>.conf`.
    pub name: &'static str,
    pub about: &'static str,
    /// `(name, value placeholder, help)` for each `--name VALUE` the daemon adds to the common ones.
    pub options: &'static [(&'static str, &'static str, &'static str)],
    /// `(name, help)` for each `--name` switch the daemon adds.
    pub flags: &'static [(&'static str, &'static str)],
}

/// What a running daemon is handed.
pub struct Ctx {
    pub name: &'static str,
    pub dirs: Dirs,
    pub waker: Arc<Waker>,
    pub args: Args,
    pub conf: Conf,
}

impl Ctx {
    pub fn new(name: &'static str, dirs: Dirs, args: Args, conf: Conf) -> Ctx {
        Ctx { name, dirs, waker: Waker::new(), args, conf }
    }

    /// `--config FILE`, or `<config>/malva/<name>.conf`.
    pub fn conf_path(&self) -> PathBuf {
        match self.args.option("config") {
            Some(p) => PathBuf::from(p),
            None => self.dirs.config_file(&format!("{}.conf", self.name)),
        }
    }

    /// Reads the configuration file again (for SIGHUP).
    pub fn load_conf(&self) -> Conf {
        Conf::load(&self.conf_path())
    }

    pub fn socket(&self) -> PathBuf {
        self.dirs.socket(self.name)
    }

    pub fn info(&self) -> ServerInfo {
        ServerInfo { name: self.name.to_string(), version: crate::VERSION.to_string() }
    }

    /// Starts answering `malva-ctl/1` on this service's socket.
    pub fn serve(&self, handler: Arc<dyn Handler>) -> io::Result<Server> {
        ctl::serve(&self.socket(), self.info(), handler, self.waker.clone())
    }

    /// Start-up is over: say so to the log and to systemd.
    pub fn ready(&self, status: &str) {
        crate::log_info!("{} {} ready: {status}", self.name, crate::VERSION);
        sdnotify::ready(status);
    }
}

fn help(spec: &Spec) -> String {
    let mut s = format!(
        "malva-{name} {ver}\n{about}\n\nUsage: malva-{name} [options]\n\nOptions:\n",
        name = spec.name,
        ver = crate::VERSION,
        about = spec.about
    );
    let mut line = |left: String, right: &str| s.push_str(&format!("  {left:<26}{right}\n"));
    line("--config FILE".into(), "read this file instead of <config>/malva/<name>.conf");
    for (n, meta, h) in spec.options {
        line(format!("--{n} {meta}"), h);
    }
    for (n, h) in spec.flags {
        line(format!("--{n}"), h);
    }
    line("-v, --verbose".into(), "also log debug lines");
    line("-h, --help".into(), "show this text");
    line("--version".into(), "show the version");
    s.push_str(
        "\nFolders come from the XDG variables (XDG_RUNTIME_DIR, XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_STATE_HOME, XDG_CACHE_HOME).\n",
    );
    s
}

/// The `main` of a daemon.
pub fn main(spec: &Spec, run: fn(&Ctx) -> Result<(), String>) -> ExitCode {
    let mut flags = vec!["help", "version", "verbose"];
    flags.extend(spec.flags.iter().map(|(n, _)| *n));
    let mut options = vec!["config"];
    options.extend(spec.options.iter().map(|(n, _, _)| *n));
    let args = match Args::parse(std::env::args().skip(1), &flags, &options) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("malva-{}: {e}\nTry --help.", spec.name);
            return ExitCode::from(2);
        }
    };
    if args.flag("help") {
        print!("{}", help(spec));
        return ExitCode::SUCCESS;
    }
    if args.flag("version") {
        println!("malva-{} {}", spec.name, crate::VERSION);
        return ExitCode::SUCCESS;
    }
    log::init(&format!("malva-{}", spec.name), args.flag("verbose"));
    let dirs = Dirs::from_env();
    let waker = Waker::new();
    if let Err(e) = signals::install(waker.clone()) {
        crate::log_error!("cannot install signal handlers: {e}");
        return ExitCode::FAILURE;
    }
    sdnotify::spawn_watchdog(waker.clone());
    {
        let w = waker.clone();
        let _ = std::thread::Builder::new().name("stopping".into()).spawn(move || {
            while !w.wait_shutdown(std::time::Duration::from_secs(3600)) {}
            sdnotify::stopping();
        });
    }
    let mut ctx = Ctx::new(spec.name, dirs, args, Conf::default());
    ctx.waker = waker;
    ctx.conf = ctx.load_conf();
    match run(&ctx) {
        Ok(()) => {
            crate::log_info!("stopped");
            ExitCode::SUCCESS
        }
        Err(e) => {
            crate::log_error!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static SPEC: Spec = Spec { name: "testd", about: "A test.", options: &[("root", "DIR", "where")], flags: &[("once", "run once")] };

    #[test]
    fn help_lists_common_and_own_options() {
        let h = help(&SPEC);
        for want in ["malva-testd", "--config FILE", "--root DIR", "--once", "--verbose", "--version"] {
            assert!(h.contains(want), "missing {want} in\n{h}");
        }
    }

    #[test]
    fn ctx_paths() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new("testd", Dirs::under(d.path()), Args::default(), Conf::default());
        assert_eq!(ctx.socket(), d.path().join("run/malva/testd.sock"));
        assert_eq!(ctx.conf_path(), d.path().join("config/malva/testd.conf"));
        assert!(ctx.load_conf().is_empty());
    }
}
