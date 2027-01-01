//! Field escaping for the control protocol: a request or a row is one line of tab-separated fields, so a tab, a newline,
//! a carriage return and a backslash inside a field are written `\t`, `\n`, `\r` and `\\`.

pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\t' => o.push_str("\\t"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            c => o.push(c),
        }
    }
    o
}

pub fn unescape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            o.push(c);
            continue;
        }
        match it.next() {
            Some('t') => o.push('\t'),
            Some('n') => o.push('\n'),
            Some('r') => o.push('\r'),
            Some('\\') => o.push('\\'),
            Some(other) => {
                o.push('\\');
                o.push(other);
            }
            None => o.push('\\'),
        }
    }
    o
}

/// One line: the fields escaped and joined with tabs.
pub fn join<S: AsRef<str>>(fields: &[S]) -> String {
    let mut o = String::new();
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            o.push('\t');
        }
        o.push_str(&escape(f.as_ref()));
    }
    o
}

/// The inverse of [`join`]. An empty line is one empty field.
pub fn split(line: &str) -> Vec<String> {
    line.split('\t').map(unescape).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_awkward_text() {
        let t = "a\tb\nc\\d\r e \\n literal";
        assert_eq!(unescape(&escape(t)), t);
        assert!(!escape(t).contains('\t') && !escape(t).contains('\n'));
    }

    #[test]
    fn join_and_split_keep_empty_fields() {
        let f = vec!["x".to_string(), String::new(), "y\tz".to_string()];
        let line = join(&f);
        assert_eq!(line, "x\t\ty\\tz");
        assert_eq!(split(&line), f);
        assert_eq!(split(""), vec![String::new()]);
    }

    #[test]
    fn an_unknown_escape_is_left_alone() {
        assert_eq!(unescape("a\\qb"), "a\\qb");
        assert_eq!(unescape("end\\"), "end\\");
    }
}
