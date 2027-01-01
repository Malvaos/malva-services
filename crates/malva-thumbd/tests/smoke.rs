//! The real `malva-thumbd`: thumbnails over `malva-ctl`, the settings switch, clean-up at start, pictures that are too big,
//! and several requests at once.

use std::fs;
use std::path::Path;
use std::time::Duration;

use malva_core::ctl::Client;
use malva_core::paths::Dirs;
use malva_testkit::{eventually, tree, Rig};
use malva_thumbd::thumb::{read_meta, Caps, Size, Store};

const BIN: &str = env!("CARGO_BIN_EXE_malva-thumbd");
const T: Duration = Duration::from_secs(10);

fn picture(path: &Path, w: u32, h: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([(x % 251) as u8, (y % 241) as u8, 90, 255])).save(path).unwrap();
}

fn c(d: &Dirs) -> Client {
    Client::at(d, "thumbd").with_timeout(Duration::from_secs(20))
}

fn status(d: &Dirs, key: &str) -> String {
    c(d).call("status", &[]).unwrap().iter().find(|r| r[0] == key).map(|r| r[1].clone()).unwrap_or_default()
}

fn start(conf: &str) -> Rig {
    let (root, dirs) = tree();
    let p = dirs.config_file("thumbd.conf");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, conf).unwrap();
    let mut rig = Rig::spawn_in(root, dirs, BIN, &[], &[]);
    rig.wait_ready(T);
    rig
}

#[test]
fn get_makes_then_reuses_and_status_counts() {
    let rig = start("");
    let d = &rig.dirs;
    let src = d.home.join("Pictures/holiday 1.png");
    picture(&src, 500, 250);
    let rows = c(d).call("get", &[src.to_str().unwrap()]).unwrap();
    assert_eq!(rows.len(), 1);
    let thumb = Path::new(&rows[0][0]);
    assert_eq!(rows[0][1], "new");
    assert!(thumb.starts_with(d.cache.join("thumbnails/normal")), "{thumb:?}: the shared freedesktop folder, not a private one");
    assert_eq!(read_meta(thumb).map(|m| (m.1, m.2)), Some((128, 64)));
    assert_eq!(c(d).call("get", &[src.to_str().unwrap(), "normal"]).unwrap()[0][1], "cached");
    let big = c(d).call("get", &[src.to_str().unwrap(), "x-large"]).unwrap();
    assert_eq!(read_meta(Path::new(&big[0][0])).map(|m| (m.1, m.2)), Some((500, 250)), "not blown up");
    assert_eq!((status(d, "made").as_str(), status(d, "cached").as_str(), status(d, "thumbnails").as_str()), ("2", "1", "2"));
    assert_eq!(status(d, "enabled"), "yes");
}

#[test]
fn bad_requests_get_clear_errors() {
    let rig = start("");
    let d = &rig.dirs;
    let txt = d.home.join("a.txt");
    fs::write(&txt, "words").unwrap();
    let err = |args: &[&str]| c(d).call("get", args).unwrap_err().to_string();
    assert!(err(&[txt.to_str().unwrap()]).contains("not a picture"));
    assert!(err(&["relative.png"]).contains("absolute"));
    assert!(err(&[]).contains("needs"));
    assert!(err(&[txt.to_str().unwrap(), "huge"]).contains("not a size"));
    assert!(err(&["/nonexistent/x.png"]).contains("cannot read"));
    assert!(c(d).call("frobnicate", &[]).is_err());
    assert_eq!(
        status(d, "failed"),
        "3",
        "the text file, the relative path and the missing file count; a malformed request (no path, bad size, unknown verb) does not"
    );
}

#[test]
fn a_huge_picture_is_refused_before_it_is_unpacked_and_a_broken_one_is_remembered() {
    let rig = start("max-megapixels = 100\n");
    let d = &rig.dirs;
    // 20000 x 20000 one-bit pixels: a small file that would unpack to 400 million pixels
    let bomb = d.home.join("bomb.png");
    {
        let mut enc = png::Encoder::new(fs::File::create(&bomb).unwrap(), 20_000, 20_000);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::One);
        enc.set_compression(png::Compression::Fast);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(&vec![0u8; 20_000 / 8 * 20_000]).unwrap();
        w.finish().unwrap();
    }
    assert!(fs::metadata(&bomb).unwrap().len() < 20 << 20, "small on disk: {}", fs::metadata(&bomb).unwrap().len());
    let t0 = std::time::Instant::now();
    let e = c(d).call("get", &[bomb.to_str().unwrap()]).unwrap_err().to_string();
    assert!(e.contains("too large a picture"), "{e}");
    assert!(t0.elapsed() < Duration::from_secs(5), "refused quickly: {:?}", t0.elapsed());
    assert_eq!(status(d, "thumbnails"), "0");

    let half = d.home.join("half.png");
    picture(&half, 300, 300);
    let b = fs::read(&half).unwrap();
    fs::write(&half, &b[..b.len() / 2]).unwrap();
    assert!(c(d).call("get", &[half.to_str().unwrap()]).is_err());
    assert_eq!(status(d, "fail-markers"), "1");
    let again = c(d).call("get", &[half.to_str().unwrap()]).unwrap_err().to_string();
    assert!(again.contains("before"), "{again}");
}

#[test]
fn the_settings_switch_stops_new_thumbnails() {
    let rig = start("");
    let d = &rig.dirs;
    let src = d.home.join("p.png");
    picture(&src, 300, 300);
    let p = d.config_file("settings.conf");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, "files.thumbnails = false\n").unwrap();
    let e = c(d).call("get", &[src.to_str().unwrap()]).unwrap_err().to_string();
    assert!(e.contains("switched off"), "{e}");
    assert!(status(d, "enabled").starts_with("no"));
    fs::write(&p, "files.thumbnails = true\n").unwrap();
    assert_eq!(c(d).call("get", &[src.to_str().unwrap()]).unwrap()[0][1], "new");
}

#[test]
fn forget_and_clean_over_the_socket() {
    let rig = start("");
    let d = &rig.dirs;
    let (a, b) = (d.home.join("a.png"), d.home.join("b.png"));
    picture(&a, 300, 300);
    picture(&b, 300, 300);
    for p in [&a, &b] {
        c(d).call("get", &[p.to_str().unwrap()]).unwrap();
    }
    c(d).call("get", &[a.to_str().unwrap(), "large"]).unwrap();
    let rows = c(d).call("forget", &[a.to_str().unwrap(), "rel"]).unwrap();
    assert_eq!(rows[0], ["forgot", a.to_str().unwrap(), "2"]);
    assert_eq!(rows[1][0], "failed");
    assert_eq!(status(d, "thumbnails"), "1");
    fs::remove_file(&b).unwrap();
    let rows = c(d).call("clean", &[]).unwrap();
    assert_eq!(rows, [["removed", "1"], ["kept", "0"]]);
    assert_eq!(status(d, "thumbnails"), "0");
    assert_eq!(status(d, "cleaned"), "1");
}

#[test]
fn stale_thumbnails_are_cleaned_at_start() {
    let (root, dirs) = tree();
    let store = Store::new(dirs.cache.join("thumbnails"), Caps::default());
    let (keep, gone) = (dirs.home.join("keep.png"), dirs.home.join("gone.png"));
    picture(&keep, 200, 200);
    picture(&gone, 200, 200);
    let t_keep = store.get(&keep, Size::Normal).unwrap().0;
    let t_gone = store.get(&gone, Size::Normal).unwrap().0;
    fs::remove_file(&gone).unwrap();
    let mut rig = Rig::spawn_in(root, dirs, BIN, &[], &[]);
    rig.wait_ready(T);
    assert!(eventually(T, || (!t_gone.exists()).then_some(())).is_some(), "the thumbnail of a deleted picture is removed");
    assert!(t_keep.exists());
    assert_eq!(status(&rig.dirs, "cleaned"), "1");
}

#[test]
fn several_requests_at_once_all_get_answers() {
    let rig = start("jobs = 2\n");
    let d = rig.dirs.clone();
    let mut paths = Vec::new();
    for i in 0..12 {
        let p = d.home.join(format!("many/{i}.png"));
        picture(&p, 600, 400);
        paths.push(p);
    }
    let handles: Vec<_> = paths
        .into_iter()
        .map(|p| {
            let d = d.clone();
            std::thread::spawn(move || c(&d).call("get", &[p.to_str().unwrap()]).map(|r| r[0][1].clone()))
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().unwrap().unwrap(), "new");
    }
    assert_eq!(status(&d, "made"), "12");
    assert_eq!(status(&d, "jobs"), "2");
}
