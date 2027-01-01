//! What the Malva session services share.
//!
//! Standard library plus `libc`, nothing else, so an app can depend on this crate to talk to the services without
//! pulling in a D-Bus or async stack.
//!
//! * [`paths`]: where the runtime, config, data, state and cache folders are, and where each service's socket lives.
//! * [`ctl`]: the `malva-ctl/1` control protocol (a server for the daemons, a client for apps and `malvactl`).
//! * [`notify`]: the `malva-notify/1` notification wire format the panel listens for.
//! * [`sdnotify`]: systemd readiness and watchdog messages.
//! * [`signals`]: SIGTERM, SIGINT and SIGHUP as a [`signals::Waker`] a sleeping loop can wait on.
//! * [`settings`]: the known settings (type, range, default) and the client for `malva-settingsd`.
//! * [`service`]: the `main` every daemon shares (arguments, logging, signals, exit code).
//! * [`conf`], [`escape`], [`fsutil`], [`log`], [`args`], [`timefmt`]: small helpers.

pub mod args;
pub mod conf;
pub mod ctl;
pub mod escape;
pub mod fsutil;
pub mod log;
pub mod notify;
pub mod paths;
pub mod sdnotify;
pub mod service;
pub mod settings;
pub mod signals;
pub mod timefmt;

/// The version every service and `malvactl` report.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
