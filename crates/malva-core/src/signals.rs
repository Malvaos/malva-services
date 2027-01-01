//! Shutting down and reloading. A [`Waker`] is what every loop in a service sleeps on: it wakes early when the service is told
//! to stop (SIGTERM or SIGINT) or to look at its files again (SIGHUP, or the `reload` verb).

use std::io;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// The time ran out.
    Timeout,
    /// Somebody asked for a reload (it is consumed by this return).
    Reload,
    /// The service must stop. Sticky: every later wait returns it at once.
    Shutdown,
}

#[derive(Default)]
struct State {
    shutdown: bool,
    reloads: u32,
}

#[derive(Default)]
pub struct Waker {
    state: Mutex<State>,
    cv: Condvar,
}

impl Waker {
    pub fn new() -> Arc<Waker> {
        Arc::new(Waker::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn shutdown(&self) {
        self.lock().shutdown = true;
        self.cv.notify_all();
    }

    pub fn reload(&self) {
        let mut s = self.lock();
        s.reloads = s.reloads.saturating_add(1);
        drop(s);
        self.cv.notify_all();
    }

    pub fn is_shutdown(&self) -> bool {
        self.lock().shutdown
    }

    /// Sleeps up to `timeout` and says whether the service is to stop. Unlike [`Waker::wait`] it never takes a reload request:
    /// helper threads (the watchdog, the "stopping" message) use this one, so the reload is left for the main loop.
    pub fn wait_shutdown(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut s = self.lock();
        loop {
            if s.shutdown {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            s = self.cv.wait_timeout(s, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Sleeps up to `timeout`; returns early on shutdown or reload. Only the main loop of a service should call this: a
    /// reload request is handed to whoever asks first.
    pub fn wait(&self, timeout: Duration) -> Wake {
        let deadline = Instant::now() + timeout;
        let mut s = self.lock();
        loop {
            if s.shutdown {
                return Wake::Shutdown;
            }
            if s.reloads > 0 {
                s.reloads = 0;
                return Wake::Reload;
            }
            let now = Instant::now();
            if now >= deadline {
                return Wake::Timeout;
            }
            s = self.cv.wait_timeout(s, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// The write end of the pipe the signal handler uses (a handler may only call async-signal-safe functions).
static PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = PIPE_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = sig as u8;
        // SAFETY: write(2) is async-signal-safe and `b` outlives the call.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

/// Turns SIGTERM and SIGINT into `waker.shutdown()` and SIGHUP into `waker.reload()`; SIGPIPE is ignored (a client that
/// went away must not kill the service). Call once, early.
pub fn install(waker: Arc<Waker>) -> io::Result<()> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    PIPE_WRITE.store(fds[1], Ordering::Relaxed);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the sigaction struct is zeroed and then filled with a valid handler; `on_signal` only calls write(2).
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            act.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut act.sa_mask);
            if libc::sigaction(sig, &act, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    // SAFETY: SIG_IGN is a valid disposition for SIGPIPE.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let read_fd = fds[0];
    std::thread::Builder::new().name("signals".into()).spawn(move || loop {
        let mut b = 0u8;
        // SAFETY: reads one byte into a valid buffer from a descriptor this thread owns.
        let n = unsafe { libc::read(read_fd, (&mut b as *mut u8).cast(), 1) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if n == 0 {
            return;
        }
        match b as libc::c_int {
            libc::SIGHUP => waker.reload(),
            _ => waker.shutdown(),
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_out() {
        let w = Waker::new();
        let t = Instant::now();
        assert_eq!(w.wait(Duration::from_millis(30)), Wake::Timeout);
        assert!(t.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn shutdown_wakes_a_sleeper_and_sticks() {
        let w = Waker::new();
        let w2 = w.clone();
        let h = std::thread::spawn(move || w2.wait(Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(30));
        w.shutdown();
        assert_eq!(h.join().unwrap(), Wake::Shutdown);
        assert_eq!(w.wait(Duration::from_secs(30)), Wake::Shutdown);
        assert!(w.is_shutdown());
    }

    #[test]
    fn a_helper_thread_does_not_eat_a_reload() {
        let w = Waker::new();
        let helper = {
            let w = w.clone();
            std::thread::spawn(move || w.wait_shutdown(Duration::from_secs(30)))
        };
        std::thread::sleep(Duration::from_millis(30));
        for _ in 0..20 {
            w.reload();
            assert_eq!(w.wait(Duration::from_secs(5)), Wake::Reload, "every reload reaches the main loop");
        }
        w.shutdown();
        assert!(helper.join().unwrap());
        assert!(w.wait_shutdown(Duration::from_secs(5)), "sticky");
        assert!(!Waker::new().wait_shutdown(Duration::from_millis(20)));
    }

    #[test]
    fn a_reload_is_delivered_once() {
        let w = Waker::new();
        w.reload();
        w.reload();
        assert_eq!(w.wait(Duration::from_secs(5)), Wake::Reload);
        assert_eq!(w.wait(Duration::from_millis(10)), Wake::Timeout);
    }

    #[test]
    fn shutdown_beats_a_pending_reload() {
        let w = Waker::new();
        w.reload();
        w.shutdown();
        assert_eq!(w.wait(Duration::from_secs(5)), Wake::Shutdown);
    }
}
