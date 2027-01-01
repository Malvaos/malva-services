//! The programs that read and write the clipboard (`wl-paste`/`wl-copy`, `xclip`, `xsel`, or whatever the conf names), run
//! without a shell, with a time limit and a size limit.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tools {
    pub paste: Vec<String>,
    pub copy: Vec<String>,
    /// Prints the types (MIME types or targets) the clipboard holds, one per line.
    pub types: Vec<String>,
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

pub fn which(name: &str, path: &str) -> Option<PathBuf> {
    std::env::split_paths(path).map(|d| d.join(name)).find(|p| {
        use std::os::unix::fs::PermissionsExt;
        p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    })
}

impl Tools {
    /// What the conf names, else what is installed: `wl-clipboard` under Wayland, `xclip` or `xsel` under X11.
    pub fn detect(paste: Option<&str>, copy: Option<&str>, types: Option<&str>, wayland: bool, path: &str) -> Tools {
        let has = |n: &str| which(n, path).is_some();
        let (mut p, mut c, mut t) = (Vec::new(), Vec::new(), Vec::new());
        if wayland && has("wl-paste") {
            p = words("wl-paste --no-newline --type text");
            t = words("wl-paste --list-types");
            if has("wl-copy") {
                c = words("wl-copy");
            }
        } else if has("xclip") {
            p = words("xclip -selection clipboard -out");
            t = words("xclip -selection clipboard -target TARGETS -out");
            c = words("xclip -selection clipboard -in");
        } else if has("xsel") {
            p = words("xsel --clipboard --output");
            c = words("xsel --clipboard --input");
        }
        if let Some(v) = paste {
            p = words(v);
        }
        if let Some(v) = copy {
            c = words(v);
        }
        if let Some(v) = types {
            t = words(v);
        }
        Tools { paste: p, copy: c, types: t }
    }
}

/// Stops the program and anything it started (it has a process group of its own).
fn kill_group(child: &mut Child) {
    // SAFETY: kill(2) on the process group of a child this function started; no memory is touched.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs `argv`, feeding it `input`, and returns its output if it succeeded within `timeout` and printed at most `max_out`
/// bytes. `Err` says why not (the clipboard being empty or not text is an ordinary failure for the paste tools).
pub fn run(argv: &[String], input: Option<&[u8]>, timeout: Duration, max_out: usize) -> Result<Vec<u8>, String> {
    let Some(prog) = argv.first() else { return Err("no command".into()) };
    let mut child = Command::new(prog)
        .args(&argv[1..])
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {prog}: {e}"))?;
    let writer = input.map(|data| {
        let mut stdin = child.stdin.take().expect("piped");
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        })
    });
    let mut stdout = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut too_big = false;
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() + n > max_out {
                        too_big = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
        }
        (buf, too_big)
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) if Instant::now() >= deadline => {
                kill_group(&mut child);
                break Err(format!("{prog} took too long"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => break Err(e.to_string()),
        }
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    let (buf, too_big) = reader.join().unwrap_or_default();
    if too_big {
        kill_group(&mut child);
        return Err("too big".into());
    }
    match status {
        Ok(s) if s.success() => Ok(buf),
        Ok(s) => Err(format!("{prog} failed: {s}")),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    const T: Duration = Duration::from_secs(5);

    #[test]
    fn output_is_captured_and_input_is_fed() {
        assert_eq!(run(&sh("printf hello"), None, T, 100).unwrap(), b"hello");
        assert_eq!(run(&sh("cat"), Some(b"round trip"), T, 100).unwrap(), b"round trip");
        assert_eq!(run(&sh("printf ''"), None, T, 100).unwrap(), b"");
    }

    #[test]
    fn failures_slow_programs_and_big_output_are_errors() {
        assert!(run(&sh("exit 1"), None, T, 100).unwrap_err().contains("failed"));
        assert!(run(&["/nonexistent/prog".into()], None, T, 100).unwrap_err().contains("cannot run"));
        let t0 = Instant::now();
        assert!(run(&sh("sleep 5"), None, Duration::from_millis(150), 100).unwrap_err().contains("too long"));
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(run(&sh("head -c 100000 /dev/zero"), None, T, 1000).unwrap_err(), "too big");
        assert!(run(&[], None, T, 1).is_err());
    }

    #[test]
    fn detection_prefers_what_the_conf_says_then_wayland_then_x11() {
        let d = tempfile::tempdir().unwrap();
        let mk = |n: &str| {
            use std::os::unix::fs::PermissionsExt;
            let p = d.path().join(n);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let path = d.path().to_str().unwrap();
        assert_eq!(Tools::detect(None, None, None, true, path), Tools::default(), "nothing installed");
        mk("xclip");
        let x = Tools::detect(None, None, None, false, path);
        assert_eq!(x.paste[0], "xclip");
        assert!(!x.types.is_empty() && !x.copy.is_empty());
        mk("wl-paste");
        assert_eq!(Tools::detect(None, None, None, false, path).paste[0], "xclip", "wl-paste needs a Wayland session");
        assert_eq!(Tools::detect(None, None, None, true, path).paste[0], "wl-paste");
        assert!(Tools::detect(None, None, None, true, path).copy.is_empty(), "wl-copy is missing");
        let custom = Tools::detect(Some("my-paste --flag"), Some("my-copy"), Some(""), true, path);
        assert_eq!(
            (custom.paste, custom.copy, custom.types),
            (vec!["my-paste".to_string(), "--flag".into()], vec!["my-copy".to_string()], vec![])
        );
    }
}
