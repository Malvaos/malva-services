//! Asking the person before an app is given something private (a picture of the screen). The question itself is a separate
//! program (`consent-command`): it is run as `<command> <what> <app id>` with no shell, and its exit status is the answer.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use malva_core::log_warn;

use crate::model::{consent_from_exit, Consent};

pub enum Asked {
    Answer(Consent),
    /// The request was closed while the question was open.
    Cancelled,
}

/// Runs the consent program and waits for it, up to `timeout`; a program that does not start, does not answer in time or ends
/// in any way but exit status 0 or 1 is a failure (never consent). `cancel` ends the question early and stops the program.
pub fn ask(command: &str, what: &str, app_id: &str, timeout: Duration, cancel: &AtomicBool) -> Asked {
    let mut words = command.split_whitespace();
    let Some(program) = words.next() else {
        log_warn!("no consent-command is set: the request of {app_id:?} for {what} is refused");
        return Asked::Answer(Consent::Failed);
    };
    let mut child = match Command::new(program).args(words).arg(what).arg(app_id).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(c) => c,
        Err(e) => {
            log_warn!("cannot run the consent program {program}: {e}: the request of {app_id:?} for {what} is refused");
            return Asked::Answer(Consent::Failed);
        }
    };
    let end = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Asked::Answer(consent_from_exit(status.code())),
            Ok(None) => {}
            Err(e) => {
                log_warn!("cannot wait for the consent program: {e}");
                let _ = child.kill();
                let _ = child.wait();
                return Asked::Answer(Consent::Failed);
            }
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Asked::Cancelled;
        }
        if Instant::now() >= end {
            log_warn!("the person did not answer within {} seconds: the request of {app_id:?} for {what} is refused", timeout.as_secs());
            let _ = child.kill();
            let _ = child.wait();
            return Asked::Answer(Consent::Failed);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &std::path::Path, body: &str) -> String {
        let p = dir.join("ask.sh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.display().to_string()
    }

    fn run(command: &str, timeout_ms: u64) -> Consent {
        match ask(command, "screenshot", "org.example.App", Duration::from_millis(timeout_ms), &AtomicBool::new(false)) {
            Asked::Answer(c) => c,
            Asked::Cancelled => panic!("cancelled"),
        }
    }

    #[test]
    fn the_exit_status_is_the_answer() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(run(&script(d.path(), "exit 0"), 5000), Consent::Allowed);
        assert_eq!(run(&script(d.path(), "exit 1"), 5000), Consent::Refused);
        assert_eq!(run(&script(d.path(), "exit 3"), 5000), Consent::Failed);
    }

    #[test]
    fn the_program_gets_what_and_who_as_separate_arguments_without_a_shell() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("args");
        let cmd = script(d.path(), &format!("printf '%s|%s|%s' \"$#\" \"$1\" \"$2\" > {}; exit 0", out.display()));
        let c = ask(&cmd, "screenshot", "a b; touch /tmp/x $(id)", Duration::from_secs(5), &AtomicBool::new(false));
        assert!(matches!(c, Asked::Answer(Consent::Allowed)));
        assert_eq!(std::fs::read_to_string(out).unwrap(), "2|screenshot|a b; touch /tmp/x $(id)");
    }

    #[test]
    fn a_command_may_have_fixed_arguments_in_front() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("args");
        let cmd = format!("{} --dark", script(d.path(), &format!("printf '%s|%s|%s' \"$1\" \"$2\" \"$3\" > {}; exit 0", out.display())));
        assert_eq!(run(&cmd, 5000), Consent::Allowed);
        assert_eq!(std::fs::read_to_string(out).unwrap(), "--dark|screenshot|org.example.App");
    }

    #[test]
    fn no_program_a_missing_program_and_a_slow_person_are_all_a_refusal() {
        assert_eq!(run("", 100), Consent::Failed);
        assert_eq!(run("   ", 100), Consent::Failed);
        assert_eq!(run("/nonexistent/ask-program", 100), Consent::Failed);
        let d = tempfile::tempdir().unwrap();
        let t = Instant::now();
        assert_eq!(run(&script(d.path(), "sleep 30"), 300), Consent::Failed);
        assert!(t.elapsed() < Duration::from_secs(5), "the program is stopped at the time limit");
    }

    #[test]
    fn closing_the_request_stops_the_question() {
        let d = tempfile::tempdir().unwrap();
        let cmd = script(d.path(), "sleep 30");
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            c2.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        let r = ask(&cmd, "screenshot", "x", Duration::from_secs(30), &cancel);
        t.join().unwrap();
        assert!(matches!(r, Asked::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
