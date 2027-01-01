//! Making and finding thumbnails the freedesktop.org way (Thumbnail Managing Standard): a PNG in
//! `<cache>/thumbnails/<size>/<md5 of the file's URI>.png` with the text chunks `Thumb::URI` and `Thumb::MTime`, which says
//! whose thumbnail it is and for which version of the file. A file that could not be read gets a marker in
//! `<cache>/thumbnails/fail/malva-thumbd/` so nobody tries again until the file changes.

use std::fs::{self, File};
use std::io::{BufReader, Cursor};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use malva_core::fsutil;

use crate::md5;

pub const APP: &str = "malva-thumbd";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Normal,
    Large,
    XLarge,
    XXLarge,
}

impl Size {
    pub const ALL: [Size; 4] = [Size::Normal, Size::Large, Size::XLarge, Size::XXLarge];

    pub fn parse(s: &str) -> Option<Size> {
        Size::ALL.into_iter().find(|z| z.dir() == s)
    }
    pub fn dir(self) -> &'static str {
        match self {
            Size::Normal => "normal",
            Size::Large => "large",
            Size::XLarge => "x-large",
            Size::XXLarge => "xx-large",
        }
    }
    pub fn px(self) -> u32 {
        match self {
            Size::Normal => 128,
            Size::Large => 256,
            Size::XLarge => 512,
            Size::XXLarge => 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// There was a good thumbnail already.
    Cached,
    /// Made now.
    Made,
}

impl Outcome {
    pub fn word(self) -> &'static str {
        match self {
            Outcome::Cached => "cached",
            Outcome::Made => "new",
        }
    }
}

/// `get` failed. `Unsupported` is not remembered (every `.txt` would otherwise fill the fail folder); the others are.
#[derive(Debug, PartialEq, Eq)]
pub enum Fail {
    Refused(String),
    Unsupported(String),
    Broken(String),
    BrokenBefore,
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Refused(m) | Fail::Unsupported(m) | Fail::Broken(m) => write!(f, "{m}"),
            Fail::BrokenBefore => write!(f, "this file could not be read as a picture before and has not changed since"),
        }
    }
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

pub fn uri_of(path: &Path) -> String {
    format!("file://{}", percent_encode(path))
}

pub fn path_of(uri: &str) -> Option<PathBuf> {
    uri.strip_prefix("file://").filter(|p| p.starts_with('/')).map(percent_decode)
}

#[derive(Clone, Debug)]
pub struct Caps {
    /// Bigger source files are not read.
    pub max_source_bytes: u64,
    /// Pictures with more pixels than this are not decoded (a small file can unpack to gigabytes).
    pub max_pixels: u64,
}

impl Default for Caps {
    fn default() -> Self {
        Caps { max_source_bytes: 128 << 20, max_pixels: 100_000_000 }
    }
}

#[derive(Clone, Debug)]
pub struct Store {
    /// `<cache>/thumbnails`
    pub root: PathBuf,
    pub limits: Caps,
}

/// The text chunks of a PNG: (keyword, text).
pub type TextChunks = Vec<(String, String)>;

/// The text chunks of a thumbnail (or fail marker), and its width and height; `None` when it is not a readable PNG.
pub fn read_meta(path: &Path) -> Option<(TextChunks, u32, u32)> {
    let f = File::open(path).ok()?;
    let reader = png::Decoder::new(BufReader::new(f)).read_info().ok()?;
    let i = reader.info();
    Some((i.uncompressed_latin1_text.iter().map(|t| (t.keyword.clone(), t.text.clone())).collect(), i.width, i.height))
}

fn meta<'a>(m: &'a [(String, String)], key: &str) -> Option<&'a str> {
    m.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn mtime_of(md: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    md.mtime()
}

fn encode(img: &DynamicImage, text: &[(&str, String)]) -> Result<Vec<u8>, String> {
    let rgba = img.to_rgba8();
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(Cursor::new(&mut out), rgba.width(), rgba.height());
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    for (k, v) in text {
        enc.add_text_chunk((*k).to_string(), v.clone()).map_err(|e| e.to_string())?;
    }
    let mut w = enc.write_header().map_err(|e| e.to_string())?;
    w.write_image_data(rgba.as_raw()).map_err(|e| e.to_string())?;
    w.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

impl Store {
    pub fn new(root: PathBuf, limits: Caps) -> Store {
        Store { root, limits }
    }

    pub fn name_of(uri: &str) -> String {
        format!("{}.png", md5::hex(uri.as_bytes()))
    }

    pub fn thumb_path(&self, uri: &str, size: Size) -> PathBuf {
        self.root.join(size.dir()).join(Store::name_of(uri))
    }

    pub fn fail_path(&self, uri: &str) -> PathBuf {
        self.root.join("fail").join(APP).join(Store::name_of(uri))
    }

    fn good(&self, thumb: &Path, uri: &str, mtime: i64) -> bool {
        read_meta(thumb)
            .is_some_and(|(m, _, _)| meta(&m, "Thumb::URI") == Some(uri) && meta(&m, "Thumb::MTime") == Some(mtime.to_string().as_str()))
    }

    /// The thumbnail of `src` at `size`: the one in the cache if it is for this version of the file, else a new one.
    pub fn get(&self, src: &Path, size: Size) -> Result<(PathBuf, Outcome), Fail> {
        if !src.is_absolute() {
            return Err(Fail::Refused("the path must be absolute".into()));
        }
        let md = fs::metadata(src).map_err(|e| Fail::Refused(format!("cannot read {}: {e}", src.display())))?;
        if !md.is_file() {
            return Err(Fail::Refused(format!("{} is not a file", src.display())));
        }
        if md.len() > self.limits.max_source_bytes {
            return Err(Fail::Refused(format!("{} is too big to make a thumbnail of ({} MB)", src.display(), md.len() >> 20)));
        }
        let (uri, mtime) = (uri_of(src), mtime_of(&md));
        let thumb = self.thumb_path(&uri, size);
        if self.good(&thumb, &uri, mtime) {
            return Ok((thumb, Outcome::Cached));
        }
        if self.good(&self.fail_path(&uri), &uri, mtime) {
            return Err(Fail::BrokenBefore);
        }
        match self.make(src, &uri, mtime, md.len(), size) {
            Ok(png) => {
                fsutil::private_dir(thumb.parent().unwrap_or(&self.root))
                    .map_err(|e| Fail::Refused(format!("cannot make the thumbnail folder: {e}")))?;
                fsutil::write_atomic(&thumb, &png, 0o600).map_err(|e| Fail::Refused(format!("cannot write {}: {e}", thumb.display())))?;
                let _ = fs::remove_file(self.fail_path(&uri));
                Ok((thumb, Outcome::Made))
            }
            Err(Fail::Broken(m)) => {
                self.mark_failed(&uri, mtime);
                Err(Fail::Broken(m))
            }
            Err(e) => Err(e),
        }
    }

    fn mark_failed(&self, uri: &str, mtime: i64) {
        let one = DynamicImage::new_rgba8(1, 1);
        if let Ok(png) =
            encode(&one, &[("Thumb::URI", uri.to_string()), ("Thumb::MTime", mtime.to_string()), ("Software", APP.to_string())])
        {
            let p = self.fail_path(uri);
            if fsutil::private_dir(p.parent().unwrap_or(&self.root)).is_ok() {
                let _ = fsutil::write_atomic(&p, &png, 0o600);
            }
        }
    }

    fn make(&self, src: &Path, uri: &str, mtime: i64, bytes: u64, size: Size) -> Result<Vec<u8>, Fail> {
        let unsupported =
            || Fail::Unsupported(format!("{} is not a picture Malva can make thumbnails of (PNG, JPEG, GIF and WebP)", src.display()));
        let mut reader = ImageReader::open(src).map_err(|e| Fail::Refused(format!("cannot read {}: {e}", src.display())))?;
        reader = reader.with_guessed_format().map_err(|e| Fail::Refused(format!("cannot read {}: {e}", src.display())))?;
        if reader.format().is_none() {
            return Err(unsupported());
        }
        let mut limits = Limits::default();
        limits.max_image_width = Some(30_000);
        limits.max_image_height = Some(30_000);
        limits.max_alloc = Some(self.limits.max_pixels.saturating_mul(4).min(1 << 31));
        reader.limits(limits);
        let mut decoder = reader.into_decoder().map_err(|e| match e {
            image::ImageError::Unsupported(_) => unsupported(),
            e => Fail::Broken(format!("{}: {e}", src.display())),
        })?;
        let (w, h) = decoder.dimensions();
        if u64::from(w) * u64::from(h) > self.limits.max_pixels {
            return Err(Fail::Refused(format!("{} is too large a picture ({w} x {h})", src.display())));
        }
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let mut img = DynamicImage::from_decoder(decoder).map_err(|e| Fail::Broken(format!("{}: {e}", src.display())))?;
        img.apply_orientation(orientation);
        let px = size.px();
        let img = if img.width() > px || img.height() > px { img.thumbnail(px, px) } else { img };
        encode(
            &img,
            &[
                ("Thumb::URI", uri.to_string()),
                ("Thumb::MTime", mtime.to_string()),
                ("Thumb::Size", bytes.to_string()),
                ("Thumb::Image::Width", w.to_string()),
                ("Thumb::Image::Height", h.to_string()),
                ("Software", APP.to_string()),
            ],
        )
        .map_err(Fail::Broken)
    }

    /// Removes every thumbnail of `src` (all sizes, and the fail marker). How many files went.
    pub fn forget(&self, src: &Path) -> usize {
        let uri = uri_of(src);
        let mut n = 0;
        for p in Size::ALL.iter().map(|&z| self.thumb_path(&uri, z)).chain([self.fail_path(&uri)]) {
            if fs::remove_file(p).is_ok() {
                n += 1;
            }
        }
        n
    }

    /// Removes thumbnails whose picture is gone or has changed, ones that are not readable, and (with `max_age_days` > 0) ones
    /// not touched for that long. `stop` is asked now and then so a shutdown is not kept waiting. (removed, kept)
    pub fn clean(&self, now: i64, max_age_days: u64, stop: &dyn Fn() -> bool) -> (usize, usize) {
        let (mut removed, mut kept) = (0, 0);
        let mut dirs: Vec<PathBuf> = Size::ALL.iter().map(|z| self.root.join(z.dir())).collect();
        dirs.push(self.root.join("fail").join(APP));
        for d in dirs {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                if stop() {
                    return (removed, kept);
                }
                let p = e.path();
                if p.extension().is_none_or(|x| x != "png") {
                    continue;
                }
                let Ok(md) = e.metadata() else { continue };
                if !md.is_file() {
                    continue;
                }
                let old = max_age_days > 0 && now - mtime_of(&md) > (max_age_days as i64) * 86_400;
                let stale = match read_meta(&p) {
                    None => true,
                    Some((m, _, _)) => {
                        match (meta(&m, "Thumb::URI").and_then(path_of), meta(&m, "Thumb::MTime").and_then(|t| t.parse::<i64>().ok())) {
                            (Some(src), Some(t)) => fs::metadata(&src).map(|s| mtime_of(&s) != t).unwrap_or(true),
                            // a thumbnail some other program made without the keys is theirs to look after
                            _ => false,
                        }
                    }
                };
                if old || stale {
                    if fs::remove_file(&p).is_ok() {
                        removed += 1;
                    }
                } else {
                    kept += 1;
                }
            }
        }
        (removed, kept)
    }

    /// (thumbnails, bytes, fail markers) now on disk.
    pub fn usage(&self) -> (usize, u64, usize) {
        let count = |d: PathBuf| -> (usize, u64) {
            fs::read_dir(d)
                .map(|rd| {
                    rd.flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).fold((0, 0), |(n, b), m| (n + 1, b + m.len()))
                })
                .unwrap_or((0, 0))
        };
        let (mut n, mut b) = (0, 0);
        for z in Size::ALL {
            let (c, s) = count(self.root.join(z.dir()));
            n += c;
            b += s;
        }
        (n, b, count(self.root.join("fail").join(APP)).0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgba, RgbaImage};

    fn store(root: &Path) -> Store {
        Store::new(root.join("cache/thumbnails"), Caps::default())
    }

    fn png_file(path: &Path, w: u32, h: u32) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut img = RgbaImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
        img.save(path).unwrap();
    }

    fn bump_mtime(p: &Path, secs: i64) {
        let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs((mtime_of(&fs::metadata(p).unwrap()) + secs) as u64);
        File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn uris_are_encoded_the_way_the_standard_wants_and_come_back() {
        let p = Path::new("/home/jens/photo collection/Ünï#1 %.png");
        let u = uri_of(p);
        assert_eq!(u, "file:///home/jens/photo%20collection/%C3%9Cn%C3%AF%231%20%25.png");
        assert_eq!(path_of(&u).unwrap(), p);
        assert_eq!(path_of("http://x/y"), None);
        assert_eq!(path_of("file://host/x"), None);
        assert_eq!(Store::name_of("file:///home/jens/photo.png").len(), 36);
    }

    #[test]
    fn a_picture_gets_a_thumbnail_that_fits_and_names_its_source() {
        let t = tempfile::tempdir().unwrap();
        let s = store(t.path());
        let src = t.path().join("pics/wide one.png");
        png_file(&src, 400, 200);
        let (thumb, how) = s.get(&src, Size::Normal).unwrap();
        assert_eq!(how, Outcome::Made);
        assert_eq!(thumb, s.thumb_path(&uri_of(&src), Size::Normal));
        let (m, w, h) = read_meta(&thumb).unwrap();
        assert_eq!((w, h), (128, 64), "fits 128 x 128, keeps the shape");
        assert_eq!(meta(&m, "Thumb::URI"), Some(uri_of(&src).as_str()));
        assert_eq!(meta(&m, "Thumb::MTime"), Some(mtime_of(&fs::metadata(&src).unwrap()).to_string().as_str()));
        assert_eq!(
            (meta(&m, "Thumb::Image::Width"), meta(&m, "Thumb::Image::Height"), meta(&m, "Software")),
            (Some("400"), Some("200"), Some(APP))
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&thumb).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(thumb.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        // asked again: from the cache
        assert_eq!(s.get(&src, Size::Normal).unwrap(), (thumb, Outcome::Cached));
        // another size is another file
        let (big, _) = s.get(&src, Size::Large).unwrap();
        assert_eq!(read_meta(&big).unwrap().1, 256);
        assert_eq!(s.usage().0, 2);
    }

    #[test]
    fn small_pictures_are_not_blown_up() {
        let t = tempfile::tempdir().unwrap();
        let s = store(t.path());
        let src = t.path().join("tiny.png");
        png_file(&src, 20, 10);
        let (thumb, _) = s.get(&src, Size::XXLarge).unwrap();
        assert_eq!((read_meta(&thumb).unwrap().1, read_meta(&thumb).unwrap().2), (20, 10));
    }

    #[test]
    fn a_changed_picture_gets_a_new_thumbnail() {
        let t = tempfile::tempdir().unwrap();
        let s = store(t.path());
        let src = t.path().join("a.png");
        png_file(&src, 300, 300);
        s.get(&src, Size::Normal).unwrap();
        png_file(&src, 600, 300);
        bump_mtime(&src, 10);
        let (thumb, how) = s.get(&src, Size::Normal).unwrap();
        assert_eq!(how, Outcome::Made);
        assert_eq!((read_meta(&thumb).unwrap().1, read_meta(&thumb).unwrap().2), (128, 64));
    }

    #[test]
    fn jpeg_gif_and_webp_are_read_by_what_they_are_not_by_their_name() {
        let t = tempfile::tempdir().unwrap();
        let s = store(t.path());
        let rgb = image::RgbImage::from_pixel(300, 150, image::Rgb([200, 30, 30]));
        let jpg = t.path().join("looks-like.txt");
        image::codecs::jpeg::JpegEncoder::new(File::create(&jpg).unwrap())
            .write_image(rgb.as_raw(), 300, 150, image::ExtendedColorType::Rgb8)
            .unwrap();
        assert_eq!(read_meta(&s.get(&jpg, Size::Normal).unwrap().0).unwrap().1, 128);
        let gif = t.path().join("x.gif");
        image::DynamicImage::ImageRgb8(rgb.clone()).save(&gif).unwrap();
        assert_eq!(s.get(&gif, Size::Normal).unwrap().1, Outcome::Made);
        let webp = t.path().join("x.webp");
        image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(64, 64, Rgba([1, 2, 3, 255]))).save(&webp).unwrap();
        assert_eq!(s.get(&webp, Size::Normal).unwrap().1, Outcome::Made);
    }

    #[test]
    fn the_exif_orientation_is_applied() {
        let t = tempfile::tempdir().unwrap();
        let s = store(t.path());
        let rgb = image::RgbImage::from_pixel(40, 20, image::Rgb([10, 200, 10]));
        let mut jpg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpg).write_image(rgb.as_raw(), 40, 20, image::ExtendedColorType::Rgb8).unwrap();
        // APP1 "Exif": a TIFF header and one IFD entry, Orientation (0x0112) = 6 (turn 90 degrees clockwise)
        let tiff: Vec<u8> = [&b"II*\0\x08\0\0\0"[..], &[1, 0], &[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0], &[0, 0, 0, 0]].concat();
        let mut seg = b"Exif\0\0".to_vec();
        seg.extend(tiff);
        let mut out = jpg[..2].to_vec();
        out.extend([0xFF, 0xE1]);
        out.extend(((seg.len() + 2) as u16).to_be_bytes());
        out.extend(seg);
        out.extend(&jpg[2..]);
        let src = t.path().join("phone.jpg");
        fs::write(&src, out).unwrap();
        let (thumb, _) = s.get(&src, Size::Normal).unwrap();
        let (_, w, h) = read_meta(&thumb).unwrap();
        assert_eq!((w, h), (20, 40), "a picture taken sideways is shown upright");
    }

    #[test]
    fn things_that_are_not_pictures_are_refused_and_a_broken_one_is_remembered_until_it_changes() {
        let t = tempfile::tempdir().unwrap();
        let s = store(t.path());
        let txt = t.path().join("notes.txt");
        fs::write(&txt, "just words").unwrap();
        assert!(matches!(s.get(&txt, Size::Normal), Err(Fail::Unsupported(_))));
        assert_eq!(s.usage(), (0, 0, 0), "not remembered");

        assert!(matches!(s.get(Path::new("relative.png"), Size::Normal), Err(Fail::Refused(m)) if m.contains("absolute")));
        assert!(matches!(s.get(t.path(), Size::Normal), Err(Fail::Refused(m)) if m.contains("not a file")));
        assert!(matches!(s.get(&t.path().join("missing.png"), Size::Normal), Err(Fail::Refused(_))));

        // a PNG cut in half: it looks like a picture and is not
        let bad = t.path().join("half.png");
        png_file(&bad, 200, 200);
        let bytes = fs::read(&bad).unwrap();
        fs::write(&bad, &bytes[..bytes.len() / 2]).unwrap();
        assert!(matches!(s.get(&bad, Size::Normal), Err(Fail::Broken(_))));
        assert_eq!(s.usage(), (0, s.usage().1, 1), "one marker");
        assert_eq!(s.get(&bad, Size::Large), Err(Fail::BrokenBefore), "not tried again, whatever the size");
        // mended: a different version of the file, tried again
        png_file(&bad, 200, 200);
        bump_mtime(&bad, 5);
        assert_eq!(s.get(&bad, Size::Normal).unwrap().1, Outcome::Made);
        assert_eq!(s.usage().2, 0, "the marker is gone");
    }

    #[test]
    fn size_limits_are_kept() {
        let t = tempfile::tempdir().unwrap();
        let mut s = store(t.path());
        let src = t.path().join("big.png");
        png_file(&src, 300, 300);
        s.limits.max_source_bytes = 100;
        assert!(matches!(s.get(&src, Size::Normal), Err(Fail::Refused(m)) if m.contains("too big")));
        s.limits = Caps { max_source_bytes: 1 << 30, max_pixels: 1000 };
        assert!(matches!(s.get(&src, Size::Normal), Err(Fail::Refused(m)) if m.contains("too large a picture")));
    }

    #[test]
    fn forget_and_clean() {
        let t = tempfile::tempdir().unwrap();
        let s = store(t.path());
        let (a, b, c) = (t.path().join("a.png"), t.path().join("b.png"), t.path().join("c.png"));
        for p in [&a, &b, &c] {
            png_file(p, 300, 300);
            s.get(p, Size::Normal).unwrap();
        }
        s.get(&a, Size::Large).unwrap();
        assert_eq!(s.usage().0, 4);
        assert_eq!(s.forget(&a), 2, "both sizes");
        assert_eq!(s.usage().0, 2);
        // b is deleted, c changed: both thumbnails are stale
        fs::remove_file(&b).unwrap();
        bump_mtime(&c, 7);
        // and one thumbnail that is not a PNG at all
        fs::write(s.root.join("normal/garbage.png"), "nope").unwrap();
        // and one without our keys, which is somebody else's and stays
        let foreign = encode(&DynamicImage::new_rgba8(2, 2), &[("Software", "other".into())]).unwrap();
        fs::write(s.root.join("normal/foreign.png"), foreign).unwrap();
        let (removed, kept) = s.clean(malva_core::timefmt::unix_now(), 0, &|| false);
        assert_eq!((removed, kept), (3, 1), "b, c and the garbage went; the foreign one stays");
        assert!(s.root.join("normal/foreign.png").exists());
        // age: everything older than a day goes, even if still valid
        let d = t.path().join("d.png");
        png_file(&d, 50, 50);
        s.get(&d, Size::Normal).unwrap();
        let far = malva_core::timefmt::unix_now() + 3 * 86_400;
        let (removed, _) = s.clean(far, 1, &|| false);
        assert_eq!(removed, 2, "the new thumbnail and the foreign one are both three days old by then");
        // a shutdown stops it
        png_file(&d, 50, 50);
        s.get(&d, Size::Normal).unwrap();
        assert_eq!(s.clean(far, 1, &|| true), (0, 0));
    }
}
