//! The services' configuration files: plain `key = value` lines, `#` starts a comment line, a key can repeat
//! (`root = /home/a`, `root = /srv`). A missing file is an empty one, so every setting has a default in code.

use std::fs;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Conf {
    pairs: Vec<(String, String)>,
}

fn truth(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

impl Conf {
    pub fn parse(text: &str) -> Conf {
        let mut pairs = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                if !k.is_empty() {
                    pairs.push((k.to_string(), v.trim().to_string()));
                }
            }
        }
        Conf { pairs }
    }

    /// The file, or an empty configuration when it is missing or unreadable.
    pub fn load(path: &Path) -> Conf {
        fs::read_to_string(path).map(|t| Conf::parse(&t)).unwrap_or_default()
    }

    /// The last value of `key` (a later line wins).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// Every key in the file, in order (a repeated key appears each time).
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.pairs.iter().map(|(k, _)| k.as_str())
    }

    pub fn get_all(&self, key: &str) -> Vec<&str> {
        self.pairs.iter().filter(|(k, _)| k == key).map(|(_, v)| v.as_str()).collect()
    }

    pub fn string(&self, key: &str, default: &str) -> String {
        self.get(key).unwrap_or(default).to_string()
    }

    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.get(key).and_then(truth).unwrap_or(default)
    }

    pub fn u64(&self, key: &str, default: u64) -> u64 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pairs_and_repeats() {
        let c = Conf::parse("# hi\n\nroot = /a\nroot=/b\n flag = Yes \nn = 7\nbad line\n= nokey\ncmd = echo a=b # not a comment\n");
        assert_eq!(c.get_all("root"), ["/a", "/b"]);
        assert_eq!(c.get("root"), Some("/b"));
        assert!(c.bool("flag", false));
        assert_eq!(c.u64("n", 1), 7);
        assert_eq!(c.u64("missing", 3), 3);
        assert_eq!(c.get("cmd"), Some("echo a=b # not a comment"));
        assert_eq!(c.get(""), None);
    }

    #[test]
    fn bad_values_fall_back() {
        let c = Conf::parse("n = lots\nb = maybe\n");
        assert_eq!(c.u64("n", 9), 9);
        assert!(c.bool("b", true));
        assert!(!c.bool("b", false));
    }

    #[test]
    fn a_missing_file_is_empty() {
        assert!(Conf::load(Path::new("/nonexistent/malva.conf")).is_empty());
    }
}
