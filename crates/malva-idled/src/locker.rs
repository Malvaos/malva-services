//! Starting the lock screen program and noticing that it ran.

use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};

#[derive(Debug, PartialEq, Eq)]
pub enum Started {
    /// A new lock screen was started.
    Spawned,
    /// One that was started earlier is still running.
    Running,
}

pub struct Locker {
    child: Mutex<Option<Child>>,
    /// How the most recent one ended, until the next one is started.
    last: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Locker {
    pub fn new() -> Locker {
        Locker { child: Mutex::new(None), last: Mutex::new(None) }
    }

    /// Starts `command` (program and arguments, no shell) unless the one started before is still running.
    pub fn start(&self, command: &[String]) -> Result<Started, String> {
        let mut slot = lock(&self.child);
        if let Some(c) = slot.as_mut() {
            if matches!(c.try_wait(), Ok(None)) {
                return Ok(Started::Running);
            }
        }
        let (program, args) = command.split_first().ok_or("the lock command is empty")?;
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // its own process group: a signal for this daemon's group does not reach the lock screen
            .process_group(0)
            .spawn()
            .map_err(|e| format!("cannot start `{program}`: {e} (is the lock screen installed?)"))?;
        *slot = Some(child);
        *lock(&self.last) = None;
        Ok(Started::Spawned)
    }

    /// `Some(status text)` when the program that was started has ended (and forgets it), `None` while it runs or when none was
    /// started.
    pub fn ended(&self) -> Option<String> {
        let mut slot = lock(&self.child);
        let st = slot.as_mut()?.try_wait().ok().flatten()?.to_string();
        *slot = None;
        *lock(&self.last) = Some(st.clone());
        Some(st)
    }

    /// How the last one that was started ended, also after [`Locker::ended`] has told (`None` while it runs, or when none was
    /// started).
    pub fn last_end(&self) -> Option<String> {
        lock(&self.last).clone()
    }

    pub fn running(&self) -> bool {
        lock(&self.child).as_mut().map(|c| matches!(c.try_wait(), Ok(None))).unwrap_or(false)
    }
}

/// True when another process holds a `flock` on `path` (what the lock screen does while it runs). A missing file is "no".
pub fn held_by_another(path: &std::path::Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = std::fs::File::open(path) else { return false };
    // a shared lock is refused exactly when somebody holds an exclusive one; it is let go of again at once
    let refused = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0;
    refused && std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

impl Default for Locker {
    fn default() -> Locker {
        Locker::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn a_held_lock_file_means_a_lock_screen_is_running() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock-screen.lock");
        assert!(!held_by_another(&path), "no file");
        let f = std::fs::File::create(&path).unwrap();
        assert!(!held_by_another(&path), "a file nobody holds");
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        assert!(held_by_another(&path));
        assert!(held_by_another(&path), "looking does not take it");
        drop(f);
        assert!(!held_by_another(&path), "released when the program ends");
    }

    #[test]
    fn how_it_ended_can_be_asked_again_until_the_next_one_starts() {
        let l = Locker::new();
        assert_eq!(l.last_end(), None);
        l.start(&cmd("false")).unwrap();
        let first = wait_ended(&l);
        assert!(first.contains('1'), "{first}");
        assert_eq!(l.ended(), None, "told once");
        assert_eq!(l.last_end(), Some(first));
        l.start(&cmd("sleep 30")).unwrap();
        assert_eq!(l.last_end(), None);
        assert!(l.running());
        let pid = lock(&l.child).as_ref().unwrap().id();
        std::process::Command::new("kill").arg(pid.to_string()).status().unwrap();
    }

    fn wait_ended(l: &Locker) -> String {
        for _ in 0..200 {
            if let Some(s) = l.ended() {
                return s;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("it did not end");
    }

    #[test]
    fn it_starts_one_at_a_time_and_notices_when_it_ends() {
        let l = Locker::new();
        assert_eq!(l.ended(), None);
        assert_eq!(l.start(&cmd("sleep 30")), Ok(Started::Spawned));
        assert!(l.running());
        assert_eq!(l.start(&cmd("sleep 30")), Ok(Started::Running), "not a second one");
        assert_eq!(l.ended(), None);
        // end it
        let pid = lock(&l.child).as_ref().unwrap().id();
        std::process::Command::new("kill").arg(pid.to_string()).status().unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let said = loop {
            if let Some(s) = l.ended() {
                break s;
            }
            assert!(std::time::Instant::now() < end, "the end was never noticed");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(said.contains("signal"), "{said}");
        assert!(!l.running());
        assert_eq!(l.start(&cmd("sleep 30")), Ok(Started::Spawned), "after it ended a new one can start");
        let pid = lock(&l.child).as_ref().unwrap().id();
        std::process::Command::new("kill").arg(pid.to_string()).status().unwrap();
    }

    #[test]
    fn a_missing_program_is_an_error_that_says_what_to_do() {
        let e = Locker::new().start(&cmd("/nonexistent/malva-lock")).unwrap_err();
        assert!(e.contains("cannot start") && e.contains("installed"), "{e}");
        assert!(Locker::new().start(&[]).is_err());
    }

    #[test]
    fn a_program_that_quits_at_once_is_reported_as_ended() {
        let l = Locker::new();
        assert_eq!(l.start(&cmd("false")), Ok(Started::Spawned));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(s) = l.ended() {
                assert!(s.contains("exit status: 1"), "{s}");
                break;
            }
            assert!(std::time::Instant::now() < end);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
