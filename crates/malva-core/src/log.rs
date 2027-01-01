//! Logging to standard error. Under systemd (the journal sets `JOURNAL_STREAM`) a line starts with a syslog priority
//! (`<3>`), which the journal turns into a level; on a terminal it starts with a UTC time and the level name.

use std::fmt::Arguments;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error = 3,
    Warn = 4,
    Info = 6,
    Debug = 7,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
        }
    }
}

static MAX: AtomicU8 = AtomicU8::new(Level::Info as u8);
static NAME: OnceLock<String> = OnceLock::new();
static JOURNAL: OnceLock<bool> = OnceLock::new();

/// Sets the program name shown on terminal lines and whether `debug` lines are kept.
pub fn init(name: &str, verbose: bool) {
    let _ = NAME.set(name.to_string());
    let _ = JOURNAL.set(std::env::var_os("JOURNAL_STREAM").is_some());
    MAX.store(if verbose { Level::Debug } else { Level::Info } as u8, Ordering::Relaxed);
}

pub fn enabled(level: Level) -> bool {
    level as u8 <= MAX.load(Ordering::Relaxed)
}

/// Formats one line (without the newline). Public so the format can be tested.
pub fn format_line(level: Level, name: &str, journal: bool, now: i64, msg: &str) -> String {
    if journal {
        format!("<{}>{msg}", level as u8)
    } else {
        format!("{} {} {name}: {msg}", crate::timefmt::format_utc(now), level.name())
    }
}

pub fn write(level: Level, args: Arguments<'_>) {
    if !enabled(level) {
        return;
    }
    let name = NAME.get().map(String::as_str).unwrap_or("malva");
    let journal = JOURNAL.get().copied().unwrap_or(false);
    let line = format_line(level, name, journal, crate::timefmt::unix_now(), &args.to_string());
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

#[macro_export]
macro_rules! log_error { ($($t:tt)*) => { $crate::log::write($crate::log::Level::Error, format_args!($($t)*)) } }
#[macro_export]
macro_rules! log_warn { ($($t:tt)*) => { $crate::log::write($crate::log::Level::Warn, format_args!($($t)*)) } }
#[macro_export]
macro_rules! log_info { ($($t:tt)*) => { $crate::log::write($crate::log::Level::Info, format_args!($($t)*)) } }
#[macro_export]
macro_rules! log_debug { ($($t:tt)*) => { $crate::log::write($crate::log::Level::Debug, format_args!($($t)*)) } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_lines_carry_a_priority() {
        assert_eq!(format_line(Level::Error, "x", true, 0, "boom"), "<3>boom");
        assert_eq!(format_line(Level::Info, "x", true, 0, "hi"), "<6>hi");
    }

    #[test]
    fn terminal_lines_carry_time_and_name() {
        assert_eq!(format_line(Level::Warn, "alarmd", false, 0, "slow"), "1970-01-01 00:00:00 WARN  alarmd: slow");
    }
}
