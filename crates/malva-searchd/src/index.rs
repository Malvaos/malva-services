//! The file-name index: every file and folder under the roots (names, sizes and times, never contents), a ranked search over
//! it, and an incremental refresh that only looks again at folders whose own time changed.
//!
//! No symbolic link is followed, so a link cannot lead the index out of its roots or into a loop.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;

const MAX_DEPTH: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item {
    pub dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub mtime: i64,
}

/// What is left out of the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
    /// Names (or `*suffix` / `prefix*` patterns) skipped wherever they occur.
    pub names: Vec<String>,
    /// Folders skipped with everything in them.
    pub paths: Vec<PathBuf>,
    pub hidden: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            names: ["node_modules", "__pycache__", "lost+found", "*.tmp", "*~"].map(String::from).to_vec(),
            paths: Vec::new(),
            hidden: false,
        }
    }
}

fn glob(pattern: &str, name: &str) -> bool {
    match (pattern.strip_prefix('*'), pattern.strip_suffix('*')) {
        (Some(suffix), _) if !suffix.contains('*') => name.ends_with(suffix),
        (_, Some(prefix)) if !prefix.contains('*') => name.starts_with(prefix),
        _ => pattern == name,
    }
}

impl Rules {
    pub fn skips(&self, name: &str, path: &Path) -> bool {
        (!self.hidden && name.starts_with('.'))
            || self.names.iter().any(|p| glob(p, name))
            || self.paths.iter().any(|p| path.starts_with(p))
    }
}

type DirTime = (i64, i64);

fn dir_time(md: &fs::Metadata) -> DirTime {
    (md.mtime(), md.mtime_nsec())
}

#[derive(Default)]
pub struct Index {
    pub items: BTreeMap<PathBuf, Item>,
    /// The time each scanned folder had when it was read.
    pub dirs: HashMap<PathBuf, DirTime>,
    pub roots: Vec<PathBuf>,
    pub rules: Rules,
    pub max_items: usize,
    /// The item limit was reached: the index is incomplete.
    pub truncated: bool,
    /// Set to stop a scan that is running (the service is shutting down); the index is then incomplete and is not kept.
    pub stop: Arc<AtomicBool>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Folders to read again (their time changed or they are new roots).
    pub changed: Vec<PathBuf>,
    /// Folders that are gone.
    pub gone: Vec<PathBuf>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.gone.is_empty()
    }
}

fn item_of(md: &fs::Metadata) -> Item {
    Item { dir: md.is_dir(), size: if md.is_dir() { 0 } else { md.len() }, mtime: md.mtime() }
}

impl Index {
    pub fn new(roots: Vec<PathBuf>, rules: Rules, max_items: usize) -> Index {
        Index { roots, rules, max_items, ..Index::default() }
    }

    /// Reads everything under the roots from scratch.
    pub fn scan_all(&mut self) {
        self.items.clear();
        self.dirs.clear();
        self.truncated = false;
        for root in self.roots.clone() {
            if let Ok(md) = fs::symlink_metadata(&root) {
                if md.is_dir() {
                    self.scan_dir(&root, 0);
                }
            }
        }
    }

    fn scan_dir(&mut self, dir: &Path, depth: usize) {
        let Ok(md) = fs::metadata(dir) else { return };
        let time = dir_time(&md);
        let Ok(rd) = fs::read_dir(dir) else { return };
        self.dirs.insert(dir.to_path_buf(), time);
        for e in rd.flatten() {
            if self.items.len() >= self.max_items {
                self.truncated = true;
                return;
            }
            if self.stop.load(AtomicOrdering::Relaxed) {
                return;
            }
            let name = e.file_name();
            let path = e.path();
            if self.rules.skips(&name.to_string_lossy(), &path) {
                continue;
            }
            let Ok(md) = fs::symlink_metadata(&path) else { continue };
            self.items.insert(path.clone(), item_of(&md));
            if md.is_dir() && depth < MAX_DEPTH {
                self.scan_dir(&path, depth + 1);
            }
        }
    }

    /// Which folders changed since they were read. Only stats; safe to run while others search.
    pub fn plan(&self) -> Plan {
        let mut p = Plan::default();
        for root in &self.roots {
            if !self.dirs.contains_key(root) && fs::symlink_metadata(root).map(|m| m.is_dir()).unwrap_or(false) {
                p.changed.push(root.clone());
            }
        }
        for (dir, old) in &self.dirs {
            match fs::metadata(dir) {
                Err(_) => p.gone.push(dir.clone()),
                Ok(md) if dir_time(&md) != *old => p.changed.push(dir.clone()),
                Ok(_) => {}
            }
        }
        p.changed.sort();
        p.gone.sort();
        p
    }

    /// Applies a plan. The number of items now.
    pub fn apply(&mut self, plan: &Plan) -> usize {
        for g in &plan.gone {
            self.remove_subtree(g);
        }
        for c in &plan.changed {
            // a folder inside a folder that was re-read may already have been handled
            self.reread(c);
        }
        self.items.len()
    }

    fn remove_subtree(&mut self, path: &Path) {
        let doomed: Vec<PathBuf> =
            self.items.range(path.to_path_buf()..).take_while(|(p, _)| p.starts_with(path)).map(|(p, _)| p.clone()).collect();
        for p in doomed {
            self.items.remove(&p);
        }
        let dirs: Vec<PathBuf> = self.dirs.keys().filter(|d| d.starts_with(path)).cloned().collect();
        for d in dirs {
            self.dirs.remove(&d);
        }
    }

    fn children(&self, dir: &Path) -> Vec<PathBuf> {
        self.items
            .range(dir.to_path_buf()..)
            .take_while(|(p, _)| p.starts_with(dir))
            .filter(|(p, _)| p.parent() == Some(dir))
            .map(|(p, _)| p.clone())
            .collect()
    }

    /// Looks at one folder's entries again: what vanished is dropped, what is new is added (folders scanned fully).
    fn reread(&mut self, dir: &Path) {
        let Ok(md) = fs::metadata(dir) else {
            self.remove_subtree(dir);
            return;
        };
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut now: HashMap<PathBuf, fs::Metadata> = HashMap::new();
        for e in rd.flatten() {
            let path = e.path();
            if self.rules.skips(&e.file_name().to_string_lossy(), &path) {
                continue;
            }
            if let Ok(m) = fs::symlink_metadata(&path) {
                now.insert(path, m);
            }
        }
        for old in self.children(dir) {
            let was_dir = self.items.get(&old).map(|i| i.dir);
            match now.get(&old) {
                None => self.remove_subtree(&old),
                Some(m) if Some(m.is_dir()) != was_dir => self.remove_subtree(&old),
                Some(_) => {}
            }
        }
        let depth = dir.components().count();
        for (path, m) in now {
            let known = self.items.contains_key(&path);
            if self.items.len() >= self.max_items && !known {
                self.truncated = true;
                continue;
            }
            let fresh = item_of(&m);
            self.items.insert(path.clone(), fresh);
            if m.is_dir() && !known && depth < MAX_DEPTH {
                self.scan_dir(&path, depth + 1);
            }
        }
        self.dirs.insert(dir.to_path_buf(), dir_time(&md));
    }

    pub fn dir_count(&self) -> usize {
        self.dirs.len()
    }

    // ---- saving ----------------------------------------------------------------------------------------------------

    const MAGIC: &'static str = "malva-searchd-index/1";

    /// One line per item: `d|f TAB mtime TAB size TAB path`, then `T TAB sec TAB nsec TAB path` for each folder's time.
    pub fn to_text(&self) -> String {
        let mut o = format!("{}\n", Self::MAGIC);
        for r in &self.roots {
            o.push_str(&format!("root\t{}\n", esc(&r.to_string_lossy())));
        }
        for (p, i) in &self.items {
            o.push_str(&format!("{}\t{}\t{}\t{}\n", if i.dir { 'd' } else { 'f' }, i.mtime, i.size, esc(&p.to_string_lossy())));
        }
        for (p, t) in &self.dirs {
            o.push_str(&format!("T\t{}\t{}\t{}\n", t.0, t.1, esc(&p.to_string_lossy())));
        }
        o
    }

    /// The index saved by [`Index::to_text`], or None when it is for other roots or damaged.
    pub fn from_text(text: &str, roots: &[PathBuf], rules: Rules, max_items: usize) -> Option<Index> {
        let mut lines = text.lines();
        if lines.next()? != Self::MAGIC {
            return None;
        }
        let mut idx = Index::new(roots.to_vec(), rules, max_items);
        let mut saved_roots = Vec::new();
        for l in lines {
            let mut f = l.splitn(4, '\t');
            match f.next()? {
                "root" => saved_roots.push(PathBuf::from(unesc(f.next()?))),
                k @ ("d" | "f") => {
                    let mtime = f.next()?.parse().ok()?;
                    let size = f.next()?.parse().ok()?;
                    idx.items.insert(PathBuf::from(unesc(f.next()?)), Item { dir: k == "d", size, mtime });
                }
                "T" => {
                    let (s, n) = (f.next()?.parse().ok()?, f.next()?.parse().ok()?);
                    idx.dirs.insert(PathBuf::from(unesc(f.next()?)), (s, n));
                }
                _ => return None,
            }
        }
        (saved_roots == roots).then_some(idx)
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n").replace('\t', "\\t")
}

fn unesc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => o.push('\n'),
                Some('t') => o.push('\t'),
                Some(x) => o.push(x),
                None => o.push('\\'),
            }
        } else {
            o.push(c);
        }
    }
    o
}

// ---- searching -----------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// Lower-case words; every one must match.
    pub terms: Vec<String>,
    pub ext: Option<String>,
    pub only_dirs: Option<bool>,
    pub under: Option<PathBuf>,
}

impl Query {
    /// `report 2026 ext:pdf`, `type:dir photos`, `in:/home/u/work budget`. Words match names (and, if they contain a `/`, paths).
    pub fn parse(text: &str) -> Result<Query, String> {
        let mut q = Query::default();
        for w in text.split_whitespace() {
            if let Some(e) = w.strip_prefix("ext:") {
                q.ext = Some(e.trim_start_matches('.').to_lowercase());
            } else if let Some(t) = w.strip_prefix("type:") {
                q.only_dirs = Some(match t {
                    "dir" | "folder" | "directory" => true,
                    "file" => false,
                    _ => return Err(format!("type: is `file` or `dir`, not `{t}`")),
                });
            } else if let Some(p) = w.strip_prefix("in:") {
                if !p.starts_with('/') {
                    return Err("in: needs an absolute folder".into());
                }
                q.under = Some(PathBuf::from(p.trim_end_matches('/')));
            } else {
                q.terms.push(w.to_lowercase());
            }
        }
        if q.terms.is_empty() && q.ext.is_none() && q.only_dirs.is_none() && q.under.is_none() {
            return Err("nothing to search for".into());
        }
        Ok(q)
    }
}

/// ASCII-case-insensitive `contains` for a lower-case needle; non-ASCII needles fall back to lower-casing the haystack.
fn contains_ci(hay: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.is_ascii() {
        let (h, n) = (hay.as_bytes(), needle.as_bytes());
        if n.len() > h.len() {
            return None;
        }
        (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
    } else {
        hay.to_lowercase().find(needle)
    }
}

fn subsequence_ci(hay: &str, needle: &str) -> bool {
    let mut it = hay.chars().flat_map(char::to_lowercase);
    needle.chars().all(|c| it.any(|h| h == c))
}

/// How well one word matches a name: 0 for no match.
fn word_score(name: &str, stem: &str, t: &str) -> i32 {
    if name.eq_ignore_ascii_case(t) || stem.to_lowercase() == t {
        return 100;
    }
    match contains_ci(name, t) {
        Some(0) => 60,
        Some(i) => {
            let before = name[..i].chars().next_back();
            if before.is_some_and(|c| !c.is_alphanumeric()) {
                40
            } else {
                20
            }
        }
        None if t.chars().count() >= 3 && subsequence_ci(name, t) => 5,
        None => 0,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: PathBuf,
    pub item: Item,
    pub score: i32,
}

struct Ranked<'a>(i32, &'a Path, &'a Item);

impl PartialEq for Ranked<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Ranked<'_> {}
impl PartialOrd for Ranked<'_> {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Ranked<'_> {
    /// "Greater" is better: a higher score, then the shorter path, then the path in order.
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.cmp(&o.0).then_with(|| o.1.as_os_str().len().cmp(&self.1.as_os_str().len())).then_with(|| o.1.cmp(self.1))
    }
}

impl Index {
    /// The best `limit` matches, best first. `now` (Unix seconds) only matters for the small bonus for recent things.
    pub fn search(&self, q: &Query, limit: usize, now: i64) -> Vec<Hit> {
        let mut heap: BinaryHeap<Reverse<Ranked>> = BinaryHeap::new();
        let range: Box<dyn Iterator<Item = (&PathBuf, &Item)>> = match &q.under {
            Some(u) => Box::new(self.items.range(u.clone()..).take_while(move |(p, _)| p.starts_with(u))),
            None => Box::new(self.items.iter()),
        };
        for (path, item) in range {
            if q.only_dirs.is_some_and(|d| d != item.dir) {
                continue;
            }
            let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else { continue };
            if let Some(ext) = &q.ext {
                let ok = !item.dir && Path::new(name.as_ref()).extension().is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case(ext));
                if !ok {
                    continue;
                }
            }
            let stem = Path::new(name.as_ref()).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let mut score = 0;
            let mut all = true;
            for t in &q.terms {
                let s = if t.contains('/') {
                    if contains_ci(&path.to_string_lossy(), t).is_some() {
                        10
                    } else {
                        0
                    }
                } else {
                    let n = word_score(&name, &stem, t);
                    if n > 0 {
                        n
                    } else if contains_ci(&path.to_string_lossy(), t).is_some() {
                        3 // somewhere in the folders above
                    } else {
                        0
                    }
                };
                if s == 0 {
                    all = false;
                    break;
                }
                score += s;
            }
            if !all {
                continue;
            }
            if item.dir {
                score += 3;
            }
            let depth = path.components().count() as i32;
            score -= depth.min(30) / 2;
            score -= (name.chars().count() as i32) / 8;
            let age = now - item.mtime;
            if age < 7 * 86_400 {
                score += 4;
            } else if age < 30 * 86_400 {
                score += 2;
            }
            let r = Ranked(score, path, item);
            if heap.len() < limit {
                heap.push(Reverse(r));
            } else if heap.peek().is_some_and(|Reverse(worst)| r > *worst) {
                heap.pop();
                heap.push(Reverse(r));
            }
        }
        let mut out: Vec<_> = heap.into_iter().map(|Reverse(r)| r).collect();
        out.sort_by(|a, b| b.cmp(a));
        out.into_iter().map(|Ranked(score, p, i)| Hit { path: p.to_path_buf(), item: *i, score }).collect()
    }
}

/// Writes `index` to `path` privately.
pub fn save(index: &Index, path: &Path) -> io::Result<()> {
    malva_core::fsutil::write_atomic(path, index.to_text().as_bytes(), 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn put(p: &Path, text: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn names(hits: &[Hit], root: &Path) -> Vec<String> {
        hits.iter().map(|h| h.path.strip_prefix(root).unwrap().to_string_lossy().into_owned()).collect()
    }

    fn tree() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("home");
        for f in [
            "docs/report.pdf",
            "docs/Report Final.docx",
            "docs/old/annual-report-2020.pdf",
            "docs/notes.txt",
            "photos/holiday/beach.jpg",
            "photos/holiday/BEACH2.JPG",
            "code/node_modules/dep/index.js",
            "code/app/main.rs",
            ".cache/junk.bin",
            "docs/scratch.tmp",
            "docs/backup~",
            "ünï/Ärger.txt",
        ] {
            put(&r.join(f), "x");
        }
        (d, r)
    }

    fn scanned(r: &Path) -> Index {
        let mut i = Index::new(vec![r.to_path_buf()], Rules::default(), 1_000_000);
        i.scan_all();
        i
    }

    #[test]
    fn the_scan_skips_hidden_folders_junk_names_and_patterns() {
        let (_d, r) = tree();
        let i = scanned(&r);
        let all: Vec<String> = i.items.keys().map(|p| p.strip_prefix(&r).unwrap().to_string_lossy().into_owned()).collect();
        assert!(all.contains(&"docs/report.pdf".to_string()) && all.contains(&"code/app/main.rs".to_string()));
        for no in [".cache", "node_modules", "scratch.tmp", "backup~"] {
            assert!(!all.iter().any(|p| p.contains(no)), "{no} should be left out: {all:?}");
        }
        let with_hidden = {
            let mut i = Index::new(vec![r.clone()], Rules { hidden: true, ..Rules::default() }, 1000);
            i.scan_all();
            i
        };
        assert!(with_hidden.items.contains_key(&r.join(".cache/junk.bin")));
        let excl = {
            let mut i = Index::new(vec![r.clone()], Rules { paths: vec![r.join("photos")], ..Rules::default() }, 1000);
            i.scan_all();
            i
        };
        assert!(!excl.items.keys().any(|p| p.starts_with(r.join("photos"))));
    }

    #[test]
    fn symlinks_are_listed_but_never_followed() {
        let (_d, r) = tree();
        std::os::unix::fs::symlink(&r, r.join("docs/loop")).unwrap();
        std::os::unix::fs::symlink("/etc", r.join("docs/etc-link")).unwrap();
        let i = scanned(&r);
        assert!(i.items.contains_key(&r.join("docs/loop")));
        assert!(!i.items.keys().any(|p| p.starts_with(r.join("docs/loop")) && p != &r.join("docs/loop")));
        assert!(i.items.contains_key(&r.join("docs/etc-link")));
        assert!(!i.items.keys().any(|p| p.starts_with(r.join("docs/etc-link")) && p != &r.join("docs/etc-link")));
    }

    #[test]
    fn the_item_limit_stops_the_scan_and_says_so() {
        let (_d, r) = tree();
        let mut i = Index::new(vec![r.clone()], Rules::default(), 5);
        i.scan_all();
        assert!(i.truncated && i.items.len() == 5);
    }

    #[test]
    fn the_best_match_comes_first() {
        let (_d, r) = tree();
        let i = scanned(&r);
        let h = i.search(&Query::parse("report").unwrap(), 10, NOW);
        let n = names(&h, &r);
        assert_eq!(n[0], "docs/report.pdf", "the file named exactly that");
        assert_eq!(n[1], "docs/Report Final.docx", "then names that start with it");
        assert_eq!(n[2], "docs/old/annual-report-2020.pdf", "then a word inside a name");
        assert_eq!(n.len(), 3);
    }

    #[test]
    fn matching_ignores_case_and_all_words_must_match() {
        let (_d, r) = tree();
        let i = scanned(&r);
        assert_eq!(names(&i.search(&Query::parse("BEACH jpg").unwrap(), 10, NOW), &r).len(), 2);
        assert_eq!(names(&i.search(&Query::parse("beach2").unwrap(), 10, NOW), &r), ["photos/holiday/BEACH2.JPG"]);
        assert!(i.search(&Query::parse("beach pdf").unwrap(), 10, NOW).is_empty());
        assert_eq!(names(&i.search(&Query::parse("ärger").unwrap(), 10, NOW), &r), ["ünï/Ärger.txt"]);
        // the folder a file is in counts when the name does not match
        assert_eq!(names(&i.search(&Query::parse("holiday beach").unwrap(), 10, NOW), &r).len(), 2);
    }

    #[test]
    fn filters_narrow_by_extension_kind_and_folder() {
        let (_d, r) = tree();
        let i = scanned(&r);
        let pdfs = i.search(&Query::parse("ext:pdf").unwrap(), 10, NOW);
        assert_eq!(pdfs.len(), 2);
        assert_eq!(i.search(&Query::parse("ext:.JPG").unwrap(), 10, NOW).len(), 2, "case and a leading dot do not matter");
        let dirs = i.search(&Query::parse("type:dir").unwrap(), 50, NOW);
        assert!(dirs.iter().all(|h| h.item.dir) && dirs.len() >= 6);
        let q = Query::parse(&format!("in:{} report", r.join("docs/old").display())).unwrap();
        assert_eq!(names(&i.search(&q, 10, NOW), &r), ["docs/old/annual-report-2020.pdf"]);
        assert_eq!(names(&i.search(&Query::parse("type:file holiday").unwrap(), 10, NOW), &r).len(), 2, "files in a folder with that name");
        for bad in ["", "   ", "type:other", "in:relative/path"] {
            assert!(Query::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn typos_in_the_middle_still_find_things_but_rank_last() {
        let (_d, r) = tree();
        let i = scanned(&r);
        let h = i.search(&Query::parse("rprt").unwrap(), 10, NOW);
        assert!(!h.is_empty());
        assert!(h.iter().all(|x| x.score < 30), "{h:?}");
        assert!(i.search(&Query::parse("zz").unwrap(), 10, NOW).is_empty(), "two letters are not fuzzy");
    }

    #[test]
    fn the_limit_keeps_the_best_and_recent_things_get_a_small_bonus() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("h");
        for n in 0..50 {
            put(&r.join(format!("a/file{n:02}.txt")), "x");
        }
        put(&r.join("file.txt"), "x");
        let i = scanned(&r);
        let h = i.search(&Query::parse("file").unwrap(), 3, NOW);
        assert_eq!(h.len(), 3);
        assert_eq!(h[0].path, r.join("file.txt"), "the exact name and the shallower place win");
        assert!(h[0].score >= h[1].score && h[1].score >= h[2].score);
        let all = i.search(&Query::parse("file").unwrap(), 1000, NOW);
        assert_eq!(all.len(), 51);
        assert_eq!(h, all[..3], "the same top three whatever the limit");
    }

    #[test]
    fn refresh_picks_up_new_removed_and_moved_things_by_folder_time() {
        let (_d, r) = tree();
        let mut i = scanned(&r);
        assert!(i.plan().is_empty(), "nothing changed, nothing to read");
        std::thread::sleep(std::time::Duration::from_millis(30));
        put(&r.join("docs/new/deep/fresh.txt"), "x");
        fs::remove_file(r.join("docs/notes.txt")).unwrap();
        fs::rename(r.join("photos/holiday"), r.join("photos/trip")).unwrap();
        let plan = i.plan();
        assert!(!plan.is_empty());
        i.apply(&plan);
        assert!(i.items.contains_key(&r.join("docs/new/deep/fresh.txt")));
        assert!(!i.items.contains_key(&r.join("docs/notes.txt")));
        assert!(!i.items.keys().any(|p| p.starts_with(r.join("photos/holiday"))));
        assert!(i.items.contains_key(&r.join("photos/trip/beach.jpg")));
        assert!(i.plan().is_empty(), "and then it is up to date");
        // a removed folder takes its subtree with it
        fs::remove_dir_all(r.join("docs/new")).unwrap();
        let plan = i.plan();
        i.apply(&plan);
        assert!(!i.items.keys().any(|p| p.starts_with(r.join("docs/new"))));
        let fresh = scanned(&r);
        assert_eq!(i.items.keys().collect::<Vec<_>>(), fresh.items.keys().collect::<Vec<_>>(), "same as a full scan");
    }

    #[test]
    fn a_file_replaced_by_a_folder_of_the_same_name_is_noticed() {
        let (_d, r) = tree();
        let mut i = scanned(&r);
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::remove_file(r.join("docs/notes.txt")).unwrap();
        put(&r.join("docs/notes.txt/inside.md"), "x");
        let plan = i.plan();
        i.apply(&plan);
        assert!(i.items[&r.join("docs/notes.txt")].dir);
        assert!(i.items.contains_key(&r.join("docs/notes.txt/inside.md")));
    }

    #[test]
    fn a_new_root_is_scanned_by_refresh_and_a_missing_one_is_harmless() {
        let (d, r) = tree();
        let mut i = Index::new(vec![r.clone(), d.path().join("later")], Rules::default(), 1000);
        i.scan_all();
        assert!(i.plan().is_empty());
        put(&d.path().join("later/x.txt"), "x");
        let plan = i.plan();
        i.apply(&plan);
        assert!(i.items.contains_key(&d.path().join("later/x.txt")));
    }

    #[test]
    fn the_saved_index_loads_back_and_is_refused_for_other_roots_or_damage() {
        let (d, r) = tree();
        put(&r.join("tab\tand\nnewline.txt"), "x");
        let i = scanned(&r);
        let text = i.to_text();
        let back = Index::from_text(&text, std::slice::from_ref(&r), Rules::default(), 1000).unwrap();
        assert_eq!(back.items, i.items);
        assert_eq!(back.dirs, i.dirs);
        assert!(back.plan().is_empty(), "the saved folder times make a start-up refresh cheap");
        assert!(Index::from_text(&text, &[d.path().to_path_buf()], Rules::default(), 1000).is_none());
        assert!(Index::from_text("garbage", std::slice::from_ref(&r), Rules::default(), 1000).is_none());
        assert!(Index::from_text(&text.replace("\td\t", "\tx\t").replace("\nd\t", "\nx\t"), &[r], Rules::default(), 1000).is_none());
        let file = d.path().join("idx");
        save(&i, &file).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn patterns() {
        assert!(glob("*.tmp", "a.tmp") && !glob("*.tmp", "a.txt"));
        assert!(glob("cache*", "cache-1") && !glob("cache*", "mycache"));
        assert!(glob("exact", "exact") && !glob("exact", "exact2"));
    }
}
