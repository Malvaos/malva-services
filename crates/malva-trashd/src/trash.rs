//! A freedesktop.org home trash (`<dir>/files/NAME` and `<dir>/info/NAME.trashinfo`), the layout the Files app writes too, so
//! what one of them trashes the other can list, restore and empty.
//!
//! Nothing here reads a clock or the environment: callers pass the time and the UTC offset.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use malva_core::timefmt::{format_iso, parse_iso};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The name inside `files/` (what every other call takes).
    pub name: String,
    /// Where it was before. Relative when the `.trashinfo` says so (written by a tool for another kind of trash).
    pub original: PathBuf,
    /// The deletion time as wall-clock seconds (floating local), from the `.trashinfo`, else the file's own time.
    pub deleted: i64,
    pub size: u64,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Link,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::Dir => "dir",
            Kind::Link => "link",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Why {
    Old,
    Size,
}

#[derive(Clone, Debug)]
pub struct Trash {
    pub dir: PathBuf,
}

fn err(kind: io::ErrorKind, msg: impl Into<String>) -> io::Error {
    io::Error::new(kind, msg.into())
}

/// A name that is one plain file name: what may appear in `files/`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && name != "." && name != ".." && !name.contains(['/', '\0'])
}

pub fn percent_encode(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode(text: &str) -> PathBuf {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h << 4 | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// The text of a `.trashinfo` for a file that was at `original` at wall-clock time `local_secs`.
pub fn info_text(original: &Path, local_secs: i64) -> String {
    format!("[Trash Info]\nPath={}\nDeletionDate={}\n", percent_encode(original), format_iso(local_secs))
}

/// `(Path, DeletionDate)` of a `.trashinfo`; the date is None when it is missing or unreadable.
pub fn parse_info(text: &str) -> Option<(PathBuf, Option<i64>)> {
    let mut in_section = false;
    let (mut path, mut date) = (None, None);
    for line in text.lines() {
        let l = line.trim();
        if l == "[Trash Info]" {
            in_section = true;
        } else if l.starts_with('[') {
            in_section = false;
        } else if in_section {
            if let Some(v) = l.strip_prefix("Path=") {
                path.get_or_insert_with(|| percent_decode(v));
            } else if let Some(v) = l.strip_prefix("DeletionDate=") {
                date.get_or_insert_with(|| parse_iso(v));
            }
        }
    }
    Some((path?, date.flatten()))
}

/// The size of everything under `path`, without following symlinks.
pub fn tree_size(path: &Path) -> u64 {
    fn walk(p: &Path, depth: u32) -> u64 {
        let Ok(md) = fs::symlink_metadata(p) else { return 0 };
        if !md.is_dir() {
            return md.len();
        }
        if depth > 200 {
            return 0;
        }
        let Ok(rd) = fs::read_dir(p) else { return 0 };
        rd.flatten().map(|e| walk(&e.path(), depth + 1)).sum()
    }
    walk(path, 0)
}

fn kind_of(md: &fs::Metadata) -> Kind {
    if md.file_type().is_symlink() {
        Kind::Link
    } else if md.is_dir() {
        Kind::Dir
    } else {
        Kind::File
    }
}

/// Removes a file or a whole folder without following links; folders without write permission are opened up first.
fn force_remove(path: &Path) -> io::Result<()> {
    let md = fs::symlink_metadata(path)?;
    if !md.is_dir() {
        return fs::remove_file(path);
    }
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            open_up(path, 0);
            fs::remove_dir_all(path)
        }
        other => other,
    }
}

fn open_up(dir: &Path, depth: u32) {
    if depth > 200 {
        return;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                open_up(&e.path(), depth + 1);
            }
        }
    }
}

/// Moves `from` to `to`: a rename, or, across file systems, a copy that keeps links and permissions and then removal.
fn move_path(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            if let Err(e) = copy_tree(from, to, 0) {
                let _ = force_remove(to);
                return Err(e);
            }
            force_remove(from)
        }
        Err(e) => Err(e),
    }
}

fn copy_tree(from: &Path, to: &Path, depth: u32) -> io::Result<()> {
    if depth > 200 {
        return Err(err(io::ErrorKind::InvalidInput, "folders nested too deeply"));
    }
    let md = fs::symlink_metadata(from)?;
    if md.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)
    } else if md.is_dir() {
        fs::create_dir(to)?;
        for e in fs::read_dir(from)? {
            let e = e?;
            copy_tree(&e.path(), &to.join(e.file_name()), depth + 1)?;
        }
        // permissions last: a folder without write permission could not be filled
        fs::set_permissions(to, md.permissions())
    } else if md.is_file() {
        fs::copy(from, to).map(|_| ())
    } else {
        Err(err(io::ErrorKind::InvalidInput, "not a regular file, folder or link"))
    }
}

/// `name (2).ext` for the first of 2, 3, ... that does not exist next to `wanted`.
fn free_name(wanted: &Path) -> PathBuf {
    let stem = wanted.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = wanted.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
    for n in 2..100_000 {
        let c = wanted.with_file_name(format!("{stem} ({n}){ext}"));
        if fs::symlink_metadata(&c).is_err() {
            return c;
        }
    }
    wanted.to_path_buf()
}

impl Trash {
    pub fn new(dir: impl Into<PathBuf>) -> Trash {
        Trash { dir: dir.into() }
    }

    pub fn files(&self) -> PathBuf {
        self.dir.join("files")
    }

    pub fn info(&self) -> PathBuf {
        self.dir.join("info")
    }

    /// Makes the folders (private, as the spec asks).
    pub fn ensure(&self) -> io::Result<()> {
        for d in [&self.dir, &self.files(), &self.info()] {
            fs::create_dir_all(d)?;
        }
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))
    }

    /// What is in the trash, newest first.
    pub fn list(&self, offset: i32) -> Vec<Entry> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(self.info()) else { return out };
        for e in rd.flatten() {
            let fname = e.file_name().to_string_lossy().into_owned();
            let Some(name) = fname.strip_suffix(".trashinfo") else { continue };
            let Ok(md) = fs::symlink_metadata(self.files().join(name)) else { continue };
            let Ok(text) = fs::read_to_string(e.path()) else { continue };
            let Some((original, date)) = parse_info(&text) else { continue };
            let deleted = date.unwrap_or_else(|| {
                e.metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64 + i64::from(offset))
            });
            let kind = kind_of(&md);
            let size = if kind == Kind::Dir { tree_size(&self.files().join(name)) } else { md.len() };
            out.push(Entry { name: name.to_string(), original, deleted, size, kind });
        }
        out.sort_by(|a, b| b.deleted.cmp(&a.deleted).then_with(|| a.name.cmp(&b.name)));
        out
    }

    /// `(items, bytes)`.
    pub fn usage(&self, offset: i32) -> (usize, u64) {
        let l = self.list(offset);
        (l.len(), l.iter().map(|e| e.size).sum())
    }

    /// `(.trashinfo files whose item is gone, items without a .trashinfo)`, by name.
    pub fn orphans(&self) -> (Vec<String>, Vec<String>) {
        let infos: BTreeSet<String> = fs::read_dir(self.info())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".trashinfo").map(str::to_string))
            .collect();
        let files: BTreeSet<String> =
            fs::read_dir(self.files()).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        (infos.difference(&files).cloned().collect(), files.difference(&infos).cloned().collect())
    }

    /// Moves `src` (an absolute path; a link itself, not what it points at) into the trash at Unix time `now`.
    pub fn trash(&self, src: &Path, now: i64, offset: i32) -> io::Result<Entry> {
        if !src.is_absolute() {
            return Err(err(io::ErrorKind::InvalidInput, "the path must be absolute"));
        }
        if src.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
            return Err(err(io::ErrorKind::InvalidInput, "the path must not contain . or .. parts"));
        }
        let base =
            src.file_name().ok_or_else(|| err(io::ErrorKind::InvalidInput, "that place cannot be trashed"))?.to_string_lossy().into_owned();
        let md = fs::symlink_metadata(src)?;
        // the trash itself, what is in it, and every folder that holds it are not for trashing
        let trash_real = fs::canonicalize(&self.dir).unwrap_or_else(|_| self.dir.clone());
        let parent_real =
            src.parent().and_then(|p| fs::canonicalize(p).ok()).unwrap_or_else(|| src.parent().map(Path::to_path_buf).unwrap_or_default());
        let src_real = parent_real.join(src.file_name().unwrap_or_default());
        if src_real.starts_with(&trash_real) || (md.is_dir() && trash_real.starts_with(&src_real)) {
            return Err(err(io::ErrorKind::InvalidInput, "that holds the trash itself"));
        }
        self.ensure()?;
        let payload = info_text(src, now + i64::from(offset));
        for attempt in 1..=10_000u32 {
            let name = if attempt == 1 { base.clone() } else { format!("{base}.{attempt}") };
            if name.len() > 240 {
                return Err(err(io::ErrorKind::InvalidInput, "the name is too long"));
            }
            let (info, dest) = (self.info().join(format!("{name}.trashinfo")), self.files().join(&name));
            if fs::symlink_metadata(&dest).is_ok() {
                continue;
            }
            let mut f = match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            };
            if let Err(e) = f.write_all(payload.as_bytes()).and_then(|_| f.flush()) {
                drop(f);
                let _ = fs::remove_file(&info);
                return Err(e);
            }
            drop(f);
            if let Err(e) = move_path(src, &dest) {
                let _ = fs::remove_file(&info);
                return Err(e);
            }
            let size = if md.is_dir() { tree_size(&dest) } else { md.len() };
            return Ok(Entry { name, original: src.to_path_buf(), deleted: now + i64::from(offset), size, kind: kind_of(&md) });
        }
        Err(err(io::ErrorKind::AlreadyExists, "no free name in the trash"))
    }

    fn entry(&self, name: &str, offset: i32) -> io::Result<Entry> {
        if !valid_name(name) {
            return Err(err(io::ErrorKind::InvalidInput, format!("`{name}` is not a name in the trash")));
        }
        self.list(offset)
            .into_iter()
            .find(|e| e.name == name)
            .ok_or_else(|| err(io::ErrorKind::NotFound, format!("`{name}` is not in the trash")))
    }

    /// Puts `name` back where it was (or at `dest`), making missing folders; if something is there already the restored one
    /// gets `name (2).ext`. The path it ended up at.
    pub fn restore(&self, name: &str, dest: Option<&Path>, offset: i32) -> io::Result<PathBuf> {
        let e = self.entry(name, offset)?;
        let target = match dest {
            Some(d) => d.to_path_buf(),
            None => e.original.clone(),
        };
        if !target.is_absolute() {
            return Err(err(io::ErrorKind::InvalidInput, "the original place is not known; give a destination"));
        }
        if target.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
            return Err(err(io::ErrorKind::InvalidInput, "the destination must not contain . or .. parts"));
        }
        if target.file_name().is_none() {
            return Err(err(io::ErrorKind::InvalidInput, "the destination needs a name"));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let target = if fs::symlink_metadata(&target).is_ok() { free_name(&target) } else { target };
        move_path(&self.files().join(name), &target)?;
        let _ = fs::remove_file(self.info().join(format!("{name}.trashinfo")));
        Ok(target)
    }

    /// Deletes `name` for good. The bytes freed.
    pub fn delete(&self, name: &str) -> io::Result<u64> {
        if !valid_name(name) {
            return Err(err(io::ErrorKind::InvalidInput, format!("`{name}` is not a name in the trash")));
        }
        let (file, info) = (self.files().join(name), self.info().join(format!("{name}.trashinfo")));
        let known = fs::symlink_metadata(&file).is_ok() || fs::symlink_metadata(&info).is_ok();
        if !known {
            return Err(err(io::ErrorKind::NotFound, format!("`{name}` is not in the trash")));
        }
        let size = tree_size(&file);
        // the item first: a crash in between leaves a .trashinfo with nothing behind it, which is cleaned up later
        match force_remove(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match fs::remove_file(&info) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(size)
    }

    /// Deletes everything that is listed. `(items, bytes, failures)`.
    pub fn empty(&self, offset: i32) -> (usize, u64, Vec<(String, String)>) {
        let (mut n, mut bytes, mut failed) = (0, 0, Vec::new());
        for e in self.list(offset) {
            match self.delete(&e.name) {
                Ok(b) => {
                    n += 1;
                    bytes += b;
                }
                Err(err) => failed.push((e.name, err.to_string())),
            }
        }
        (n, bytes, failed)
    }

    /// Deletes what is older than `days` days (0 keeps everything), then the oldest items until the rest fits in `max_bytes`
    /// (0 for no limit). `now_local` is the wall-clock time, the same scale the deletion dates are on. A `.trashinfo` whose
    /// item has been gone for over an hour is removed too; an item without a `.trashinfo` is never touched.
    pub fn purge(&self, now_local: i64, days: u64, max_bytes: u64, offset: i32) -> Vec<(String, u64, Why)> {
        let mut gone = Vec::new();
        let mut keep = Vec::new();
        for e in self.list(offset) {
            let old = days > 0 && e.deleted > 0 && now_local - e.deleted > (days as i64).saturating_mul(86_400);
            if old {
                if let Ok(b) = self.delete(&e.name) {
                    gone.push((e.name, b, Why::Old));
                    continue;
                }
            }
            keep.push(e);
        }
        if max_bytes > 0 {
            let mut total: u64 = keep.iter().map(|e| e.size).sum();
            keep.sort_by(|a, b| a.deleted.cmp(&b.deleted).then_with(|| a.name.cmp(&b.name)));
            for e in keep {
                if total <= max_bytes {
                    break;
                }
                if let Ok(b) = self.delete(&e.name) {
                    total = total.saturating_sub(e.size);
                    gone.push((e.name, b, Why::Size));
                }
            }
        }
        let (dangling, _) = self.orphans();
        for name in dangling {
            let info = self.info().join(format!("{name}.trashinfo"));
            let stale =
                fs::metadata(&info).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 3600);
            if stale {
                let _ = fs::remove_file(info);
            }
        }
        gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn setup() -> (tempfile::TempDir, Trash, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let work = d.path().join("home");
        fs::create_dir_all(&work).unwrap();
        let t = Trash::new(d.path().join("Trash"));
        (d, t, work)
    }

    fn put(p: &Path, text: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn percent_coding_round_trips_odd_names() {
        for s in ["/home/a b/ä%x#.txt", "/tmp/new\nline", "/plain/path-1_2.~x"] {
            assert_eq!(percent_decode(&percent_encode(Path::new(s))), Path::new(s));
        }
        assert_eq!(percent_encode(Path::new("/a b")), "/a%20b");
        assert_eq!(percent_decode("/a%2"), Path::new("/a%2"), "a cut-off escape stays as written");
        assert_eq!(percent_decode("/a%ZZb"), Path::new("/a%ZZb"));
        let raw = Path::new(std::ffi::OsStr::from_bytes(b"/x/\xff\xfe"));
        assert_eq!(percent_decode(&percent_encode(raw)), raw, "names that are not UTF-8 survive");
    }

    #[test]
    fn info_files_are_what_the_spec_and_the_files_app_write() {
        assert_eq!(info_text(Path::new("/home/u/a b.txt"), 0), "[Trash Info]\nPath=/home/u/a%20b.txt\nDeletionDate=1970-01-01T00:00:00\n");
        let (p, d) = parse_info("[Trash Info]\nPath=/home/u/a%20b.txt\nDeletionDate=2026-12-13T05:06:07\n").unwrap();
        assert_eq!(p, Path::new("/home/u/a b.txt"));
        assert!(d.is_some());
        assert_eq!(parse_info("[Trash Info]\nPath=/x\n").unwrap().1, None);
        assert!(parse_info("Path=/x\n").is_none(), "no section, no entry");
        assert!(parse_info("[Other]\nPath=/x\n").is_none());
        assert_eq!(parse_info("[Trash Info]\nPath=/first\nPath=/second\n").unwrap().0, Path::new("/first"));
    }

    #[test]
    fn trashing_moves_the_file_and_writes_the_info() {
        let (_d, t, work) = setup();
        let f = work.join("note.txt");
        put(&f, "hello");
        let e = t.trash(&f, NOW, 3600).unwrap();
        assert_eq!((e.name.as_str(), e.size, e.kind), ("note.txt", 5, Kind::File));
        assert!(!f.exists());
        assert_eq!(fs::read_to_string(t.files().join("note.txt")).unwrap(), "hello");
        let info = fs::read_to_string(t.info().join("note.txt.trashinfo")).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath="), "{info}");
        assert!(info.contains(&format!("DeletionDate={}", format_iso(NOW + 3600))));
        let l = t.list(0);
        assert_eq!(l.len(), 1);
        assert_eq!((l[0].original.clone(), l[0].deleted), (f.clone(), NOW + 3600));
        assert_eq!(fs::metadata(&t.dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(t.info().join("note.txt.trashinfo")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn two_files_with_one_name_get_two_names_and_a_folder_counts_its_contents() {
        let (_d, t, work) = setup();
        put(&work.join("a/x.txt"), "1");
        put(&work.join("b/x.txt"), "22");
        let first = t.trash(&work.join("a/x.txt"), NOW, 0).unwrap();
        let second = t.trash(&work.join("b/x.txt"), NOW + 1, 0).unwrap();
        assert_eq!((first.name.as_str(), second.name.as_str()), ("x.txt", "x.txt.2"));
        put(&work.join("dir/in/deep.bin"), "123456");
        put(&work.join("dir/top.bin"), "1234");
        let d = t.trash(&work.join("dir"), NOW + 2, 0).unwrap();
        assert_eq!((d.kind, d.size), (Kind::Dir, 10));
        let l = t.list(0);
        assert_eq!(l.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["dir", "x.txt.2", "x.txt"], "newest first");
        assert_eq!(t.usage(0), (3, 13));
    }

    #[test]
    fn a_symlink_is_trashed_as_itself_and_never_followed() {
        let (_d, t, work) = setup();
        put(&work.join("real/keep.txt"), "precious");
        std::os::unix::fs::symlink(work.join("real"), work.join("link")).unwrap();
        let e = t.trash(&work.join("link"), NOW, 0).unwrap();
        assert_eq!(e.kind, Kind::Link);
        assert!(work.join("real/keep.txt").exists());
        t.delete("link").unwrap();
        assert!(work.join("real/keep.txt").exists(), "deleting the trashed link leaves its target alone");
        assert!(t.list(0).is_empty());
    }

    #[test]
    fn bad_paths_are_refused() {
        let (_d, t, work) = setup();
        put(&work.join("a.txt"), "x");
        assert!(t.trash(Path::new("a.txt"), NOW, 0).is_err(), "relative");
        assert!(t.trash(&work.join("x/../a.txt"), NOW, 0).is_err(), "dot-dot");
        assert!(t.trash(&work.join("missing"), NOW, 0).is_err());
        assert!(t.trash(Path::new("/"), NOW, 0).is_err());
        t.trash(&work.join("a.txt"), NOW, 0).unwrap();
        assert!(t.trash(&t.files().join("a.txt"), NOW, 0).is_err(), "what is already in the trash");
        assert!(t.trash(&t.dir, NOW, 0).is_err(), "the trash itself");
        let parent = t.dir.parent().unwrap().to_path_buf();
        assert!(t.trash(&parent, NOW, 0).is_err(), "a folder that holds the trash");
        assert!(work.exists());
    }

    #[test]
    fn restoring_puts_it_back_makes_folders_and_never_overwrites() {
        let (_d, t, work) = setup();
        let f = work.join("deep/er/doc.txt");
        put(&f, "v1");
        t.trash(&f, NOW, 0).unwrap();
        fs::remove_dir_all(work.join("deep")).unwrap();
        assert_eq!(t.restore("doc.txt", None, 0).unwrap(), f);
        assert_eq!(fs::read_to_string(&f).unwrap(), "v1");
        assert!(t.list(0).is_empty() && !t.info().join("doc.txt.trashinfo").exists());

        // something took its place meanwhile
        t.trash(&f, NOW, 0).unwrap();
        put(&f, "v2");
        let back = t.restore("doc.txt", None, 0).unwrap();
        assert_eq!(back, work.join("deep/er/doc (2).txt"));
        assert_eq!(fs::read_to_string(&f).unwrap(), "v2");
        assert_eq!(fs::read_to_string(back).unwrap(), "v1");

        // to somewhere else
        t.trash(&f, NOW, 0).unwrap();
        let elsewhere = work.join("other/copy.txt");
        assert_eq!(t.restore("doc.txt", Some(&elsewhere), 0).unwrap(), elsewhere);
        assert!(t.restore("doc.txt", None, 0).is_err(), "gone from the trash now");
        assert!(t.restore("../x", None, 0).is_err());
        assert!(t.restore("", None, 0).is_err());
    }

    #[test]
    fn an_info_with_a_relative_path_needs_a_destination() {
        let (_d, t, work) = setup();
        t.ensure().unwrap();
        put(&t.files().join("odd.txt"), "x");
        put(&t.info().join("odd.txt.trashinfo"), "[Trash Info]\nPath=sub/odd.txt\nDeletionDate=2026-12-13T05:06:07\n");
        assert_eq!(t.list(0)[0].original, Path::new("sub/odd.txt"));
        assert!(t.restore("odd.txt", None, 0).is_err());
        assert_eq!(t.restore("odd.txt", Some(&work.join("odd.txt")), 0).unwrap(), work.join("odd.txt"));
        assert!(t.restore("odd.txt", Some(Path::new("/tmp/../etc/x")), 0).is_err());
    }

    #[test]
    fn deleting_and_emptying_remove_files_folders_and_read_only_folders() {
        let (_d, t, work) = setup();
        put(&work.join("a.txt"), "1234");
        put(&work.join("ro/inner/f"), "x");
        fs::set_permissions(work.join("ro/inner"), fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(work.join("ro"), fs::Permissions::from_mode(0o500)).unwrap();
        t.trash(&work.join("a.txt"), NOW, 0).unwrap();
        t.trash(&work.join("ro"), NOW + 1, 0).unwrap();
        assert_eq!(t.delete("a.txt").unwrap(), 4);
        assert!(t.delete("a.txt").is_err());
        let (n, _b, failed) = t.empty(0);
        assert_eq!((n, failed.len()), (1, 0), "{failed:?}");
        assert_eq!(fs::read_dir(t.files()).unwrap().count() + fs::read_dir(t.info()).unwrap().count(), 0);
    }

    #[test]
    fn purge_by_age_keeps_what_is_newer_and_what_has_no_date() {
        let (_d, t, work) = setup();
        // a file without a date is dated by its .trashinfo's own time, which is the real clock
        let now = malva_core::timefmt::unix_now();
        for (n, at) in [("old", now - 40 * 86_400), ("mid", now - 29 * 86_400), ("new", now - 3600)] {
            put(&work.join(n), n);
            t.trash(&work.join(n), at, 0).unwrap();
        }
        put(&t.files().join("nodate"), "x");
        put(&t.info().join("nodate.trashinfo"), "[Trash Info]\nPath=/x/nodate\n");
        let gone = t.purge(now, 30, 0, 0);
        assert_eq!(gone.iter().map(|g| (g.0.as_str(), g.2.clone())).collect::<Vec<_>>(), [("old", Why::Old)]);
        let mut left: Vec<_> = t.list(0).into_iter().map(|e| e.name).collect();
        left.sort();
        assert_eq!(left, ["mid", "new", "nodate"]);
        assert!(t.purge(now, 0, 0, 0).is_empty(), "0 days keeps everything");
    }

    #[test]
    fn purge_by_size_drops_the_oldest_first() {
        let (_d, t, work) = setup();
        for (i, n) in ["a", "b", "c", "d"].into_iter().enumerate() {
            put(&work.join(n), &"x".repeat(100));
            t.trash(&work.join(n), NOW + i as i64, 0).unwrap();
        }
        let gone = t.purge(NOW + 10, 0, 250, 0);
        assert_eq!(gone.iter().map(|g| g.0.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(gone.iter().all(|g| g.2 == Why::Size));
        assert_eq!(t.usage(0), (2, 200));
    }

    #[test]
    fn leftovers_are_reported_and_only_stale_dangling_infos_are_cleaned() {
        let (_d, t, _work) = setup();
        t.ensure().unwrap();
        put(&t.info().join("fresh.trashinfo"), "[Trash Info]\nPath=/a\n");
        put(&t.info().join("stale.trashinfo"), "[Trash Info]\nPath=/b\n");
        put(&t.files().join("loose"), "no record of where it came from");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        fs::File::options().write(true).open(t.info().join("stale.trashinfo")).unwrap().set_modified(old).unwrap();
        let (dangling, loose) = t.orphans();
        assert_eq!((dangling.len(), loose), (2, vec!["loose".to_string()]));
        t.purge(NOW, 30, 1, 0);
        assert!(t.info().join("fresh.trashinfo").exists(), "it may belong to a move in progress");
        assert!(!t.info().join("stale.trashinfo").exists());
        assert!(t.files().join("loose").exists(), "data without a record is never deleted automatically");
    }

    #[test]
    fn names_that_could_escape_are_not_names() {
        for bad in ["", ".", "..", "a/b", "/etc/passwd", "../x", "a\0b"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(valid_name("report (1).pdf") && valid_name(".hidden"));
        let (_d, t, _w) = setup();
        assert!(t.delete("../info").is_err());
        assert!(t.restore("../../x", None, 0).is_err());
    }
}
