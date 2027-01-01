//! A fake `malva-compositor` control socket (`--control-socket PATH`): the line protocol, `ok ...` or `err ...` per command,
//! with the replies the real compositor gives for the commands the Malva daemons use. The reply shapes were captured from the
//! real compositor (v5.6 / 0.186.0, headless backend); what the fake does *behind* them is as simple as it can be.
//!
//! Supported: `ping`, `info`, `outputs`, `output-add`, `output-remove`, `output-mode`, `output-move`, `pack-outputs`,
//! `night-light status|mode|kelvin|schedule`, `keymap`, `idle-timeout`, `shot PATH` (writes a file that starts with the PNG
//! signature, or what `set_shot` says). Anything else is `err unknown command "X"`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::lock;

#[derive(Clone, Debug, PartialEq)]
pub struct Out {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub scale: f64,
    pub refresh_mhz: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Night {
    pub mode: String,
    pub kelvin: u32,
    pub start: String,
    pub end: String,
    pub ramp: u32,
}

struct St {
    outs: Vec<Out>,
    next_id: u32,
    layout: String,
    generation: u32,
    night: Night,
    idle_timeout: Option<u64>,
    idled: bool,
    locked: bool,
    inhibited: bool,
    /// What `shot` writes; `None` makes it fail the way the real one does when the frame cannot be encoded.
    shot: Option<Vec<u8>>,
    log: Vec<String>,
}

/// The layouts the fake's keymap compiler knows; any other name is refused the way libxkbcommon refuses it.
const LAYOUTS: &[&str] = &["us", "gb", "de", "fr", "es", "in", "ru", "jp", "it", "pt", "se", "no", "dk", "fi", "pl", "cz", "tr", "ara"];

fn hhmm(s: &str) -> Option<String> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then(|| format!("{h:02}:{m:02}"))
}

fn outputs_json(st: &St) -> serde_json::Value {
    serde_json::Value::Array(
        st.outs
            .iter()
            .map(|o| {
                let (lw, lh) = ((o.w as f64 / o.scale).round() as u32, (o.h as f64 / o.scale).round() as u32);
                json!({"id": o.id, "name": o.name, "make": "Malva", "model": "Virtual output", "description": format!("Malva Virtual output ({})", o.name),
                       "x": o.x, "y": o.y, "width": o.w, "height": o.h, "logical_width": lw, "logical_height": lh,
                       "scale": o.scale, "refresh_mhz": o.refresh_mhz, "transform": 0, "vrr": false, "mm": [0, 0],
                       "work_area": [o.x, o.y, lw, lh]})
            })
            .collect(),
    )
}

fn night_json(n: &Night) -> String {
    json!({"mode": n.mode, "target_kelvin": n.kelvin, "start": n.start, "end": n.end, "ramp_minutes": n.ramp, "clock": "real",
           "time": "12:00", "active": false, "kelvin": null})
    .to_string()
}

fn num(args: &[&str], i: usize) -> Result<f64, String> {
    let a = args.get(i).ok_or_else(|| "err missing argument".to_string())?;
    a.parse().map_err(|_| format!("err bad number {a:?}"))
}

fn pack(st: &mut St) {
    let mut x = 0;
    for o in &mut st.outs {
        o.x = x;
        o.y = 0;
        x += o.w as i32;
    }
}

fn handle(st: &mut St, line: &str) -> String {
    let mut it = line.split_whitespace();
    let Some(cmd) = it.next() else { return "err empty command".into() };
    let args: Vec<&str> = it.collect();
    let r: Result<String, String> = (|| match cmd {
        "ping" => Ok("ok pong".into()),
        "outputs" => Ok(format!("ok {}", outputs_json(st))),
        "info" => {
            let o = &st.outs[0];
            Ok(format!(
                "ok {}",
                json!({"width": o.w, "height": o.h, "scale": o.scale, "pointer": [640.0, 360.0], "clients": 0, "windows": 0, "layers": 0,
                       "locked": st.locked, "idle_inhibited": st.inhibited, "idle_inhibitors": 0, "active_idle_inhibitors": 0, "idled": st.idled,
                       "keymap_layout": st.layout, "keymap_generation": st.generation, "keymap_groups": 1, "repeat_rate": 25, "repeat_delay": 600,
                       "work_area": [0, 0, o.w, o.h],
                       "output": {"name": o.name, "make": "Malva", "model": "Virtual output", "description": format!("Malva Virtual output ({})", o.name), "mm": [0, 0]},
                       "outputs": outputs_json(st), "socket": "wayland-0"})
            ))
        }
        "output-add" => {
            let name = args.first().ok_or("err missing name")?;
            let (w, h) = args
                .get(1)
                .and_then(|s| s.split_once('x'))
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                .ok_or("err expected a size like 1280x720")?;
            let id = st.next_id;
            st.next_id += 1;
            let x = st.outs.iter().map(|o| o.x + (o.w as f64 / o.scale) as i32).max().unwrap_or(0);
            st.outs.push(Out { id, name: name.to_string(), x, y: 0, w, h, scale: 1.0, refresh_mhz: 60_000 });
            Ok(format!("ok {id}"))
        }
        "output-remove" => {
            let name = args.first().ok_or("err missing name")?;
            let i = st.outs.iter().position(|o| o.name == *name).ok_or_else(|| format!("err no output named {name:?}"))?;
            if st.outs.len() == 1 {
                return Err("err invalid output configuration: the last output cannot be removed".into());
            }
            st.outs.remove(i);
            Ok("ok".into())
        }
        "output-mode" => {
            let name = args.first().ok_or("err missing name")?;
            let (w, h) = (num(&args, 1)?, num(&args, 2)?);
            let scale = if args.len() > 3 { Some(num(&args, 3)?) } else { None };
            let hz = if args.len() > 4 { Some(num(&args, 4)? as u32) } else { None };
            let o = st.outs.iter_mut().find(|o| o.name == *name).ok_or_else(|| format!("err no output named {name:?}"))?;
            if w < 1.0 || h < 1.0 {
                return Err("err bad size".into());
            }
            o.w = w as u32;
            o.h = h as u32;
            if let Some(s) = scale {
                o.scale = s;
            }
            if let Some(r) = hz {
                o.refresh_mhz = r;
            }
            Ok("ok".into())
        }
        "output-move" => {
            let name = args.first().ok_or("err missing name")?;
            let (x, y) = (num(&args, 1)?, num(&args, 2)?);
            let o = st.outs.iter_mut().find(|o| o.name == *name).ok_or_else(|| format!("err no output named {name:?}"))?;
            o.x = x as i32;
            o.y = y as i32;
            Ok("ok".into())
        }
        "pack-outputs" => {
            pack(st);
            Ok("ok".into())
        }
        "shot" => {
            let path = args.first().ok_or("err missing path")?;
            let bytes = st.shot.clone().ok_or("err frame too large to encode")?;
            std::fs::write(path, &bytes).map_err(|e| format!("err cannot write {path}: {e}"))?;
            let o = &st.outs[0];
            Ok(format!("ok {}x{} {} bytes", o.w, o.h, bytes.len()))
        }
        "keymap" => {
            let layout = args.first().ok_or("err missing layout")?;
            let variant = args.get(1).copied().filter(|s| *s != "-").unwrap_or("");
            let options = args.get(2).copied().filter(|s| *s != "-").unwrap_or("");
            if !LAYOUTS.contains(layout) {
                return Err(format!("err libxkbcommon rejected keymap (layout={layout:?}, variant={variant:?}, options={options:?})"));
            }
            st.generation += 1;
            let same = st.layout == *layout && variant.is_empty() && options.is_empty();
            st.layout = layout.to_string();
            Ok(if same { "ok unchanged".into() } else { "ok changed".into() })
        }
        "idle-timeout" => match args.first().copied() {
            Some("off") => {
                st.idle_timeout = None;
                Ok("ok off".into())
            }
            Some(s) => {
                let ms: u64 = s.parse().map_err(|_| "err usage: idle-timeout <ms|off>".to_string())?;
                st.idle_timeout = Some(ms);
                st.idled = false;
                Ok(format!("ok {ms}"))
            }
            None => Err("err usage: idle-timeout <ms|off>".into()),
        },
        "night-light" => {
            let mut n = st.night.clone();
            match args.first().copied().unwrap_or("status") {
                "status" => {}
                "mode" => {
                    let m = args.get(1).copied().ok_or("err usage: night-light mode off|manual|scheduled|sunrise-sunset")?;
                    if !["off", "manual", "scheduled", "sunrise-sunset"].contains(&m) {
                        return Err(format!("err unknown night-light mode {m:?} (expected off|manual|scheduled|sunrise-sunset)"));
                    }
                    n.mode = m.to_string();
                }
                "kelvin" => {
                    let k = args.get(1).and_then(|s| s.parse::<u32>().ok()).ok_or("err usage: night-light kelvin 1900..6500")?;
                    if !(1900..=6500).contains(&k) {
                        return Err(format!("err kelvin {k} out of range (1900..=6500)"));
                    }
                    n.kelvin = k;
                }
                "schedule" => {
                    let (Some(a), Some(b)) = (args.get(1).and_then(|s| hhmm(s)), args.get(2).and_then(|s| hhmm(s))) else {
                        return Err("err usage: night-light schedule HH:MM HH:MM [ramp-minutes 0..120]".into());
                    };
                    n.start = a;
                    n.end = b;
                    if let Some(r) = args.get(3) {
                        n.ramp = r.parse::<u32>().ok().filter(|r| *r <= 120).ok_or_else(|| format!("err ramp {r:?} must be 0..=120 minutes"))?;
                    }
                }
                other => return Err(format!("err unknown night-light op {other:?}")),
            }
            st.night = n;
            Ok(format!("ok {}", night_json(&st.night)))
        }
        other => Err(format!("err unknown command {other:?}")),
    })();
    st.log.push(line.to_string());
    r.unwrap_or_else(|e| e)
}

pub struct FakeCompositor {
    path: PathBuf,
    st: Arc<Mutex<St>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeCompositor {
    /// Listens on `path` (mode 0600) with one output, `HEADLESS-1` at 1280x720, layout `us`, night light off.
    pub fn start(path: &Path) -> FakeCompositor {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).expect("cannot make the socket folder");
        }
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).expect("cannot bind the fake compositor socket");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).ok();
        let st = Arc::new(Mutex::new(St {
            outs: vec![Out { id: 0, name: "HEADLESS-1".into(), x: 0, y: 0, w: 1280, h: 720, scale: 1.0, refresh_mhz: 60_000 }],
            next_id: 1,
            layout: "us".into(),
            generation: 1,
            night: Night { mode: "off".into(), kelvin: 4000, start: "21:00".into(), end: "07:00".into(), ramp: 30 },
            idle_timeout: None,
            idled: false,
            locked: false,
            inhibited: false,
            shot: Some([&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A][..], b"fake picture"].concat()),
            log: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (st2, stop2) = (st.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("fake-compositor".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    if stop2.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(conn) = conn else { continue };
                    let st3 = st2.clone();
                    std::thread::spawn(move || {
                        let mut w = match conn.try_clone() {
                            Ok(w) => w,
                            Err(_) => return,
                        };
                        for line in BufReader::new(conn).lines().map_while(Result::ok) {
                            let reply = handle(&mut lock(&st3), &line);
                            if writeln!(w, "{reply}").is_err() {
                                return;
                            }
                        }
                    });
                }
            })
            .expect("cannot start the fake compositor");
        FakeCompositor { path: path.to_path_buf(), st, stop, thread: Some(thread) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The compositor goes away (a crash): the socket file stays behind like a real crashed one would leave it, but nothing
    /// answers any more.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }

    pub fn set_idled(&self, idled: bool) {
        lock(&self.st).idled = idled;
    }

    /// What `shot` writes into the file (`None`: the command fails).
    pub fn set_shot(&self, bytes: Option<Vec<u8>>) {
        lock(&self.st).shot = bytes;
    }

    pub fn set_locked(&self, locked: bool) {
        lock(&self.st).locked = locked;
    }

    pub fn set_inhibited(&self, inhibited: bool) {
        lock(&self.st).inhibited = inhibited;
    }

    /// A display is plugged in (it goes to the right of the others, like `output-add`).
    pub fn plug(&self, name: &str, w: u32, h: u32) {
        handle(&mut lock(&self.st), &format!("output-add {name} {w}x{h}"));
        lock(&self.st).log.pop();
    }

    pub fn unplug(&self, name: &str) {
        handle(&mut lock(&self.st), &format!("output-remove {name}"));
        lock(&self.st).log.pop();
    }

    pub fn layout(&self) -> String {
        lock(&self.st).layout.clone()
    }

    pub fn night(&self) -> Night {
        lock(&self.st).night.clone()
    }

    pub fn idle_timeout(&self) -> Option<u64> {
        lock(&self.st).idle_timeout
    }

    pub fn output(&self, name: &str) -> Option<Out> {
        lock(&self.st).outs.iter().find(|o| o.name == name).cloned()
    }

    /// Every command received, in order (reads included).
    pub fn commands(&self) -> Vec<String> {
        lock(&self.st).log.clone()
    }

    /// The commands that change something (no `ping`, `info`, `outputs` or `night-light status`).
    pub fn changes(&self) -> Vec<String> {
        lock(&self.st)
            .log
            .iter()
            .filter(|c| {
                let t: Vec<&str> = c.split_whitespace().collect();
                !(matches!(t.first().copied(), Some("ping" | "info" | "outputs" | "shot")) || (t.first() == Some(&"night-light") && t.get(1).copied().unwrap_or("status") == "status"))
            })
            .cloned()
            .collect()
    }

    pub fn clear_log(&self) {
        lock(&self.st).log.clear();
    }
}

impl Drop for FakeCompositor {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.stop();
        }
    }
}

/// A fake of the compositor's JSON socket (`--ipc-socket`): it answers `reload-config` the way the real one does and counts
/// the calls. Nothing else is supported (`{"ok":false,...}`).
pub struct FakeIpc {
    path: PathBuf,
    reloads: Arc<Mutex<u32>>,
    errors: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeIpc {
    pub fn start(path: &Path) -> FakeIpc {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).expect("cannot make the socket folder");
        }
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).expect("cannot bind the fake ipc socket");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).ok();
        let reloads = Arc::new(Mutex::new(0u32));
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (r2, e2, s2) = (reloads.clone(), errors.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("fake-ipc".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    if s2.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(conn) = conn else { continue };
                    let (r3, e3) = (r2.clone(), e2.clone());
                    std::thread::spawn(move || {
                        let Ok(mut w) = conn.try_clone() else { return };
                        for line in BufReader::new(conn).lines().map_while(Result::ok) {
                            let reply = if line.contains("\"reload-config\"") {
                                *lock(&r3) += 1;
                                let errs = lock(&e3).clone();
                                json!({"id": 1, "ok": true, "result": {"ok": errs.is_empty(), "changed": [], "pending_restart": [], "errors": errs}}).to_string()
                            } else {
                                json!({"id": 1, "ok": false, "error": {"code": "unknown_command", "message": "unknown command"}}).to_string()
                            };
                            if writeln!(w, "{reply}").is_err() {
                                return;
                            }
                        }
                    });
                }
            })
            .expect("cannot start the fake ipc socket");
        FakeIpc { path: path.to_path_buf(), reloads, errors, stop, thread: Some(thread) }
    }

    /// How many times `reload-config` was asked for.
    pub fn reloads(&self) -> u32 {
        *lock(&self.reloads)
    }

    /// The next `reload-config` answers that these files had errors.
    pub fn fail_with(&self, errors: &[&str]) {
        *lock(&self.errors) = errors.iter().map(|e| e.to_string()).collect();
    }
}

impl Drop for FakeIpc {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}
