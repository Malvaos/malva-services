//! The clipboard history itself: what is kept, in what order, and what is forgotten. No I/O except saving and loading text.

use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: u64,
    pub text: String,
    /// Unix seconds of the latest copy.
    pub at: i64,
    pub copies: u32,
    pub pinned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Unpinned entries kept.
    pub max_entries: usize,
    /// One entry's size in bytes; a bigger copy is not remembered.
    pub max_entry_bytes: usize,
    /// All unpinned text together.
    pub max_total_bytes: usize,
    /// Unpinned entries older than this many seconds are dropped; 0 keeps them for ever.
    pub keep_secs: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { max_entries: 200, max_entry_bytes: 1 << 20, max_total_bytes: 8 << 20, keep_secs: 7 * 86_400 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Added {
    /// A new entry with this id.
    New(u64),
    /// The same text was already there; it moved to the top.
    Again(u64),
    Ignored(&'static str),
}

#[derive(Default, Debug)]
pub struct History {
    /// Newest first.
    pub entries: VecDeque<Entry>,
    pub next_id: u64,
    pub limits: Limits,
}

impl History {
    pub fn new(limits: Limits) -> History {
        History { entries: VecDeque::new(), next_id: 1, limits }
    }

    pub fn add(&mut self, text: &str, now: i64) -> Added {
        if text.trim().is_empty() {
            return Added::Ignored("blank");
        }
        if text.len() > self.limits.max_entry_bytes {
            return Added::Ignored("too big");
        }
        if let Some(pos) = self.entries.iter().position(|e| e.text == text) {
            let mut e = self.entries.remove(pos).expect("position is in range");
            e.at = now;
            e.copies = e.copies.saturating_add(1);
            let id = e.id;
            self.entries.push_front(e);
            return Added::Again(id);
        }
        let id = self.next_id.max(1);
        self.next_id = id + 1;
        self.entries.push_front(Entry { id, text: text.to_string(), at: now, copies: 1, pinned: false });
        self.trim(now);
        Added::New(id)
    }

    /// Drops what the limits no longer allow, oldest first. Pinned entries are never dropped. The number dropped.
    pub fn trim(&mut self, now: i64) -> usize {
        let before = self.entries.len();
        let keep = self.limits.keep_secs;
        self.entries.retain(|e| e.pinned || keep == 0 || now - e.at <= keep);
        let mut unpinned = 0;
        let mut bytes = 0;
        let mut drop_ids = Vec::new();
        for e in self.entries.iter().filter(|e| !e.pinned) {
            unpinned += 1;
            bytes += e.text.len();
            if unpinned > self.limits.max_entries || bytes > self.limits.max_total_bytes {
                drop_ids.push(e.id);
            }
        }
        self.entries.retain(|e| !drop_ids.contains(&e.id));
        before - self.entries.len()
    }

    pub fn get(&self, id: u64) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    pub fn pin(&mut self, id: u64, pinned: bool) -> bool {
        self.entries.iter_mut().find(|e| e.id == id).map(|e| e.pinned = pinned).is_some()
    }

    pub fn delete(&mut self, id: u64) -> bool {
        let n = self.entries.len();
        self.entries.retain(|e| e.id != id);
        self.entries.len() != n
    }

    /// Forgets everything except pinned entries (or those too when `all`). The number forgotten.
    pub fn clear(&mut self, all: bool) -> usize {
        let n = self.entries.len();
        self.entries.retain(|e| e.pinned && !all);
        n - self.entries.len()
    }

    /// Entries containing every word (ignoring case), newest first.
    pub fn search(&self, words: &[String]) -> Vec<&Entry> {
        let words: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        self.entries
            .iter()
            .filter(|e| {
                let t = e.text.to_lowercase();
                words.iter().all(|w| t.contains(w.as_str()))
            })
            .collect()
    }

    pub fn total_bytes(&self) -> usize {
        self.entries.iter().map(|e| e.text.len()).sum()
    }

    // ---- saving ------------------------------------------------------------------------------------------------------

    const MAGIC: &'static str = "malva-clipd-history/1";

    pub fn to_text(&self) -> String {
        let mut o = format!("{}\nnext\t{}\n", Self::MAGIC, self.next_id);
        for e in self.entries.iter().rev() {
            o.push_str(&format!("e\t{}\t{}\t{}\t{}\t{}\n", e.id, e.at, e.copies, u8::from(e.pinned), esc(&e.text)));
        }
        o
    }

    pub fn from_text(text: &str, limits: Limits) -> Option<History> {
        let mut lines = text.lines();
        if lines.next()? != Self::MAGIC {
            return None;
        }
        let mut h = History::new(limits);
        for l in lines {
            let mut f = l.splitn(6, '\t');
            match f.next()? {
                "next" => h.next_id = f.next()?.parse().ok()?,
                "e" => {
                    let e = Entry {
                        id: f.next()?.parse().ok()?,
                        at: f.next()?.parse().ok()?,
                        copies: f.next()?.parse().ok()?,
                        pinned: f.next()? == "1",
                        text: unesc(f.next()?),
                    };
                    h.next_id = h.next_id.max(e.id + 1);
                    h.entries.push_front(e);
                }
                _ => return None,
            }
        }
        Some(h)
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n").replace('\t', "\\t").replace('\r', "\\r")
}

fn unesc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => o.push('\n'),
                Some('t') => o.push('\t'),
                Some('r') => o.push('\r'),
                Some(x) => o.push(x),
                None => o.push('\\'),
            }
        } else {
            o.push(c);
        }
    }
    o
}

/// A one-line preview: line breaks and tabs shown as symbols, cut at `max` characters.
pub fn preview(text: &str, max: usize) -> String {
    let flat: String = text
        .trim()
        .chars()
        .map(|c| match c {
            '\n' | '\r' => '⏎',
            '\t' => '→',
            c if c.is_control() => '·',
            c => c,
        })
        .collect();
    if flat.chars().count() > max {
        let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h() -> History {
        History::new(Limits::default())
    }

    #[test]
    fn new_text_goes_on_top_and_ids_count_up() {
        let mut h = h();
        assert_eq!(h.add("one", 10), Added::New(1));
        assert_eq!(h.add("two", 11), Added::New(2));
        assert_eq!(h.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), ["two", "one"]);
    }

    #[test]
    fn copying_the_same_text_again_moves_it_up_and_counts() {
        let mut h = h();
        h.add("one", 10);
        h.add("two", 11);
        assert_eq!(h.add("one", 20), Added::Again(1));
        assert_eq!(h.entries.len(), 2);
        let top = &h.entries[0];
        assert_eq!((top.id, top.at, top.copies), (1, 20, 2));
    }

    #[test]
    fn blank_and_huge_copies_are_not_kept() {
        let mut h = History::new(Limits { max_entry_bytes: 10, ..Limits::default() });
        assert_eq!(h.add("", 1), Added::Ignored("blank"));
        assert_eq!(h.add(" \n\t ", 1), Added::Ignored("blank"));
        assert_eq!(h.add("01234567890", 1), Added::Ignored("too big"));
        assert_eq!(h.add("0123456789", 1), Added::New(1));
        assert_eq!(h.add("  padded  ", 1), Added::New(2), "text is kept exactly as copied");
        assert_eq!(h.get(2).unwrap().text, "  padded  ");
    }

    #[test]
    fn the_oldest_unpinned_entries_go_first_when_there_are_too_many() {
        let mut h = History::new(Limits { max_entries: 3, ..Limits::default() });
        for (i, t) in ["a", "b", "c"].into_iter().enumerate() {
            h.add(t, i as i64);
        }
        h.pin(1, true); // "a" is the oldest, but pinned
        h.add("d", 10);
        h.add("e", 11);
        let left: Vec<_> = h.entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(left, ["e", "d", "c", "a"], "three unpinned and the pinned one");
    }

    #[test]
    fn old_entries_expire_but_pinned_and_forever_do_not() {
        let mut h = History::new(Limits { keep_secs: 100, ..Limits::default() });
        h.add("old", 0);
        h.add("pinned-old", 1);
        h.pin(2, true);
        h.add("fresh", 150);
        assert_eq!(h.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), ["fresh", "pinned-old"]);
        let mut f = History::new(Limits { keep_secs: 0, ..Limits::default() });
        f.add("ancient", 0);
        f.trim(10_000_000_000);
        assert_eq!(f.entries.len(), 1);
    }

    #[test]
    fn the_total_size_is_limited_too() {
        let mut h = History::new(Limits { max_total_bytes: 25, ..Limits::default() });
        h.add(&"a".repeat(10), 1);
        h.add(&"b".repeat(10), 2);
        h.add(&"c".repeat(10), 3);
        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.total_bytes(), 20);
        assert!(h.entries.iter().all(|e| !e.text.starts_with('a')));
    }

    #[test]
    fn pin_delete_clear_and_search() {
        let mut h = h();
        h.add("Hello World", 1);
        h.add("hello there", 2);
        h.add("other", 3);
        assert!(h.pin(1, true) && !h.pin(99, true));
        assert_eq!(h.search(&["HELLO".into()]).len(), 2);
        assert_eq!(h.search(&["hello".into(), "world".into()]).len(), 1);
        assert!(h.search(&["nothing".into()]).is_empty());
        assert!(h.delete(3) && !h.delete(3));
        assert_eq!(h.clear(false), 1, "pinned survive a plain clear");
        assert_eq!(h.entries.len(), 1);
        assert_eq!(h.clear(true), 1);
        assert!(h.entries.is_empty());
        assert_eq!(h.add("next", 5), Added::New(4), "ids are never reused");
    }

    #[test]
    fn the_saved_text_loads_back_exactly_even_with_odd_characters() {
        let mut h = h();
        h.add("line1\nline2\ttab\r\nback\\slash", 5);
        h.add("plain ünïcode ✓", 6);
        h.pin(1, true);
        h.add("plain ünïcode ✓", 9);
        let back = History::from_text(&h.to_text(), Limits::default()).unwrap();
        assert_eq!(back.entries, h.entries);
        assert_eq!(back.next_id, h.next_id);
        assert!(History::from_text("nonsense", Limits::default()).is_none());
        assert!(History::from_text("malva-clipd-history/1\nbad\tline\n", Limits::default()).is_none());
        let mut again = back;
        assert_eq!(again.add("fresh", 10), Added::New(3));
    }

    #[test]
    fn previews_are_one_short_line() {
        assert_eq!(preview("  a\nb\tc  ", 80), "a⏎b→c");
        assert_eq!(preview("abcdefghij", 5), "abcd…");
        assert_eq!(preview("ünï", 5), "ünï");
        assert_eq!(preview("x\u{7}y", 5), "x·y");
    }
}
