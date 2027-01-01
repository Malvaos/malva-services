//! A small command-line parser: `--flag`, `--option value` and `--option=value`, then positional words.

use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    flags: Vec<String>,
    options: HashMap<String, Vec<String>>,
    pub positional: Vec<String>,
}

impl Args {
    /// `flags` take no value, `options` take one. Anything else starting with `--` is an error, and so is a missing value.
    /// `--` ends the options. A lone `-v` is read as `--verbose` and `-h` as `--help` when those are known.
    pub fn parse<I: IntoIterator<Item = String>>(args: I, flags: &[&str], options: &[&str]) -> Result<Args, String> {
        let mut out = Args::default();
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            if a == "--" {
                out.positional.extend(it.by_ref());
                break;
            }
            let a = match a.as_str() {
                "-v" if flags.contains(&"verbose") => "--verbose".to_string(),
                "-h" if flags.contains(&"help") => "--help".to_string(),
                _ => a,
            };
            let Some(rest) = a.strip_prefix("--") else {
                out.positional.push(a);
                continue;
            };
            let (name, inline) = match rest.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (rest, None),
            };
            if flags.contains(&name) {
                if inline.is_some() {
                    return Err(format!("--{name} takes no value"));
                }
                out.flags.push(name.to_string());
            } else if options.contains(&name) {
                let v = match inline {
                    Some(v) => v,
                    None => it.next().ok_or_else(|| format!("--{name} needs a value"))?,
                };
                out.options.entry(name.to_string()).or_default().push(v);
            } else {
                return Err(format!("unknown option --{name}"));
            }
        }
        Ok(out)
    }

    pub fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    /// The last value given for `name`.
    pub fn option(&self, name: &str) -> Option<&str> {
        self.options.get(name).and_then(|v| v.last()).map(String::as_str)
    }

    /// Every value given for `name`, in order.
    pub fn options(&self, name: &str) -> &[String] {
        self.options.get(name).map(Vec::as_slice).unwrap_or(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Args, String> {
        Args::parse(a.iter().map(|s| s.to_string()), &["verbose", "help"], &["config", "root"])
    }

    #[test]
    fn flags_options_and_words() {
        let a = p(&["-v", "--config", "a.conf", "--root=/x", "word", "--root", "/y"]).unwrap();
        assert!(a.flag("verbose"));
        assert_eq!(a.option("config"), Some("a.conf"));
        assert_eq!(a.option("root"), Some("/y"));
        assert_eq!(a.options("root"), ["/x", "/y"]);
        assert_eq!(a.positional, ["word"]);
        assert!(!a.flag("help"));
    }

    #[test]
    fn mistakes_are_reported() {
        assert_eq!(p(&["--nope"]), Err("unknown option --nope".into()));
        assert_eq!(p(&["--config"]), Err("--config needs a value".into()));
        assert_eq!(p(&["--verbose=1"]), Err("--verbose takes no value".into()));
    }

    #[test]
    fn double_dash_ends_options() {
        let a = p(&["--", "--config", "x"]).unwrap();
        assert_eq!(a.positional, ["--config", "x"]);
        assert_eq!(a.option("config"), None);
    }
}
