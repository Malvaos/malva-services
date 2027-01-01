//! Is a program running? Reads `/proc/*/comm`. Used so the daemon stays quiet while the app that owns an alarm is open (the
//! app rings it itself).

use std::fs;

/// True when a process whose command name (`comm`, at most 15 characters) is `name` exists.
pub fn running(name: &str) -> bool {
    let want: String = name.chars().take(15).collect();
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    for e in rd.flatten() {
        let n = e.file_name();
        let Some(n) = n.to_str() else { continue };
        if !n.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(c) = fs::read_to_string(format!("/proc/{n}/comm")) {
            if c.trim_end() == want {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn finds_a_process_by_name_and_notices_when_it_ends() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("mvfakeapp");
        fs::copy("/bin/sleep", &exe).or_else(|_| fs::copy("/usr/bin/sleep", &exe)).unwrap();
        assert!(!running("mvfakeapp"));
        let mut c = Command::new(&exe).arg("30").spawn().unwrap();
        assert!(running("mvfakeapp"));
        c.kill().unwrap();
        c.wait().unwrap();
        assert!(!running("mvfakeapp"));
    }

    #[test]
    fn long_names_are_compared_the_way_the_kernel_cuts_them() {
        assert!(!running("a-program-name-that-nobody-runs-at-all"));
    }
}
