//! `malva-audiod`: the sound outputs and inputs, their volume and mute, which one is the default, which port a card uses
//! (speakers or headphones), and the volume of each app that is playing, on top of `pactl` (PipeWire's `pipewire-pulse` and
//! PulseAudio both answer it; it needs `--format=json`, so PulseAudio 16 or newer).
//!
//! What it does:
//!
//! * It keeps one picture of the sound server: default output and input with volume and mute, all outputs and microphones with
//!   their ports, and the apps that are playing. `pactl subscribe` says when something changed; the daemon then reads
//!   everything again and tells its watchers what is different (the usual "a signal means look again" model).
//! * Volume goes from 0 to 100, or to 150 when the `sound.overamplification` setting is on. Raising the volume of a muted
//!   output unmutes it.
//!
//! `malva-ctl` verbs: `status`, `sinks`, `sources`, `streams`, `ports [SINK]`, `volume [N|+N|-N]`, `mute [on|off|toggle]`,
//! `mic-volume [N|+N|-N]`, `mic-mute [on|off|toggle]`, `default sink|source NAME`, `port SINK PORT`, `stream-volume ID
//! N|+N|-N`, `stream-mute ID on|off|toggle`, `stream-move ID SINK`, `refresh`, and `watch` (events: `available`,
//! `default-sink NAME DESC`, `volume PERCENT MUTED`, `port NAME DESC`, `default-source NAME DESC`, `mic PERCENT MUTED`,
//! `sink-added|sink-removed|source-added|source-removed`, `stream-added ID APP`, `stream-removed ID`; a new watcher first gets
//! the first six kinds as they stand).
//!
//! Configuration (`<config>/malva/audiod.conf`): `pactl` (the program, default `pactl`), `pactl-server` (a server address),
//! `poll-seconds` (10), `refresh-gap-ms` (100: dragging a slider sends many changes), `command-timeout-seconds` (5).
//!
//! Not done: balance and fade, per-device sound profiles (stereo, surround, headset), recording streams, the sound effects of
//! the desktop, and a sound that plays at a volume change.
//!
//! Tested against a fake `pactl` (a script that keeps a sound server in a file and answers in the same JSON), not against a
//! real PipeWire or PulseAudio.

pub mod model;
pub mod pulse;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use malva_bus::{event, run_loop_with, Hub, Tick};
use malva_core::ctl::{unknown, Handler, Reply, Request};
use malva_core::paths::Dirs;
use malva_core::service::{Ctx, Spec};
use malva_core::settings::Snapshot;
use malva_core::{log_info, log_warn};

use model::*;
use pulse::Pactl;

pub static SPEC: Spec = Spec {
    name: "audiod",
    about: "The Malva sound service: outputs and inputs, volume and mute, ports, per-app volume (pactl, PipeWire or PulseAudio).",
    options: &[],
    flags: &[],
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
struct Cfg {
    pactl: Pactl,
    poll: Duration,
    gap: Duration,
}

impl Cfg {
    fn from_conf(c: &malva_core::conf::Conf) -> Cfg {
        Cfg {
            pactl: Pactl { bin: c.string("pactl", "pactl"), server: c.get("pactl-server").map(str::to_string), timeout: Duration::from_secs(c.u64("command-timeout-seconds", 5).clamp(1, 60)) },
            poll: Duration::from_secs(c.u64("poll-seconds", 10).clamp(1, 3600)),
            gap: Duration::from_millis(c.u64("refresh-gap-ms", 100).clamp(0, 10_000)),
        }
    }
}

struct Core {
    pactl: Mutex<Pactl>,
    hub: Arc<Hub<AudioState>>,
    prev: Mutex<AudioState>,
    dirs: Dirs,
}

impl Core {
    fn pactl(&self) -> Pactl {
        lock(&self.pactl).clone()
    }

    fn refresh(&self) -> AudioState {
        let mut prev = lock(&self.prev);
        let new = match self.pactl().read_state() {
            Ok(s) => s,
            Err(error) => AudioState { available: false, error, ..AudioState::default() },
        };
        // while the server is away there is nothing to compare: one event, not one per device that "left"
        let events = if !new.available {
            if prev.available { vec![event("available", &["no"])] } else { Vec::new() }
        } else {
            diff(&prev, &new)
        };
        self.hub.publish(new.clone(), events);
        *prev = new.clone();
        new
    }

    fn live(&self) -> Result<AudioState, String> {
        let s = self.refresh();
        if s.available {
            Ok(s)
        } else {
            Err(if s.error.is_empty() { "the sound server is not running".into() } else { s.error })
        }
    }

    fn max(&self) -> u32 {
        max_volume(Snapshot::from_dirs(&self.dirs).bool("sound.overamplification"))
    }

    fn run(&self, args: &[&str]) -> Result<(), String> {
        self.pactl().run(args).map(|_| ())
    }
}

fn percent(n: u32) -> String {
    format!("{n}%")
}

/// `on`, `off` or `toggle` against the current state, as the `1` or `0` pactl wants.
fn mute_arg(req: &Request, i: usize, now: bool) -> Result<&'static str, String> {
    match req.arg(i).unwrap_or("toggle") {
        "on" => Ok("1"),
        "off" => Ok("0"),
        "toggle" => Ok(if now { "0" } else { "1" }),
        other => Err(format!("`{other}` is not on, off or toggle")),
    }
}

fn dev_row(d: &Dev, default: bool) -> Vec<String> {
    vec![
        d.name.clone(),
        d.description.clone(),
        d.kind.name().to_string(),
        d.kind.glyph(d.input).to_string(),
        d.volume.to_string(),
        yn(d.muted).to_string(),
        yn(default).to_string(),
        d.port().map(|p| p.description.clone()).unwrap_or_else(|| "-".into()),
        if d.state.is_empty() { "-".into() } else { d.state.clone() },
    ]
}

struct Ctl {
    core: Arc<Core>,
}

impl Ctl {
    fn volume_verb(&self, req: &Request, input: bool) -> Result<String, String> {
        let core = &self.core;
        let s = core.live()?;
        let dev = if input { s.source() } else { s.sink() }.ok_or(if input { "no microphone" } else { "no sound output" })?;
        let Some(arg) = req.arg(0) else { return Ok(dev.volume.to_string()) };
        let max = if input { 100 } else { core.max() };
        let n = parse_volume_arg(dev.volume, arg, max)?;
        let (set, mute) = if input { ("set-source-volume", "set-source-mute") } else { ("set-sink-volume", "set-sink-mute") };
        core.run(&[set, &dev.name, &percent(n)])?;
        // turning the volume up is a wish to hear it
        if dev.muted && n > dev.volume {
            core.run(&[mute, &dev.name, "0"])?;
        }
        core.refresh();
        Ok(n.to_string())
    }

    fn mute_verb(&self, req: &Request, input: bool) -> Result<String, String> {
        let core = &self.core;
        let s = core.live()?;
        let dev = if input { s.source() } else { s.sink() }.ok_or(if input { "no microphone" } else { "no sound output" })?;
        let v = mute_arg(req, 0, dev.muted)?;
        core.run(&[if input { "set-source-mute" } else { "set-sink-mute" }, &dev.name, v])?;
        core.refresh();
        Ok(if v == "1" { "on" } else { "off" }.to_string())
    }

    fn stream<'a>(&self, s: &'a AudioState, req: &Request) -> Result<&'a Stream, String> {
        let id: u32 = req.need(0, "the number of an app's sound (see `streams`)")?.parse().map_err(|_| "the number of an app's sound must be a number".to_string())?;
        s.streams.iter().find(|x| x.index == id).ok_or_else(|| format!("no app is playing sound number {id}"))
    }
}

impl Handler for Ctl {
    fn handle(&self, req: &Request, reply: &mut Reply) -> Result<(), String> {
        let core = &self.core;
        match req.verb.as_str() {
            "status" => {
                let s = core.hub.get();
                reply.row(&["available", yn(s.available)]);
                if !s.available {
                    reply.row(&["error", if s.error.is_empty() { "-" } else { s.error.as_str() }]);
                }
                reply.row(&["server", if s.server.is_empty() { "-" } else { s.server.as_str() }]);
                let sink = s.sink();
                reply.row(&["sink", sink.map(|d| d.name.as_str()).unwrap_or("-")]);
                reply.row(&["sink-description", sink.map(|d| d.description.as_str()).unwrap_or("-")]);
                reply.row(&["volume".to_string(), sink.map(|d| d.volume.to_string()).unwrap_or_else(|| "-".into())]);
                reply.row(&["muted", sink.map(|d| yn(d.muted)).unwrap_or("-")]);
                reply.row(&["port", sink.and_then(Dev::port).map(|p| p.description.as_str()).unwrap_or("-")]);
                reply.row(&["kind", sink.map(|d| d.kind.name()).unwrap_or("-")]);
                reply.row(&["glyph", sink.map(|d| d.kind.glyph(false)).unwrap_or("volume_off")]);
                let src = s.source();
                reply.row(&["source", src.map(|d| d.name.as_str()).unwrap_or("-")]);
                reply.row(&["mic-volume".to_string(), src.map(|d| d.volume.to_string()).unwrap_or_else(|| "-".into())]);
                reply.row(&["mic-muted", src.map(|d| yn(d.muted)).unwrap_or("-")]);
                reply.row(&["max-volume".to_string(), core.max().to_string()]);
                reply.row(&["sinks".to_string(), s.sinks.len().to_string()]);
                reply.row(&["sources".to_string(), s.sources.len().to_string()]);
                reply.row(&["streams".to_string(), s.streams.len().to_string()]);
                Ok(())
            }
            "sinks" => {
                let s = core.hub.get();
                for d in &s.sinks {
                    reply.row(&dev_row(d, d.name == s.default_sink));
                }
                Ok(())
            }
            "sources" => {
                let s = core.hub.get();
                for d in &s.sources {
                    reply.row(&dev_row(d, d.name == s.default_source));
                }
                Ok(())
            }
            "streams" => {
                let s = core.hub.get();
                for x in &s.streams {
                    let dev = s.sinks.iter().find(|d| d.index == x.device).map(|d| d.name.as_str()).unwrap_or("-");
                    reply.row(&[x.index.to_string(), x.app.clone(), x.binary.clone(), x.icon.clone(), x.media.clone(), dev.to_string(), x.volume.to_string(), yn(x.muted).to_string(), yn(x.corked).to_string()]);
                }
                Ok(())
            }
            "ports" => {
                let s = core.hub.get();
                let dev = match req.arg(0) {
                    Some(k) => s.find_sink(k).ok_or_else(|| format!("no sound output called `{k}`"))?,
                    None => s.sink().ok_or("no sound output")?,
                };
                for p in &dev.ports {
                    reply.row(&[p.name.clone(), p.description.clone(), yn(p.name == dev.active_port).to_string(), p.available.name().to_string()]);
                }
                Ok(())
            }
            "volume" => self.volume_verb(req, false).map(|v| reply.one(v)),
            "mic-volume" => self.volume_verb(req, true).map(|v| reply.one(v)),
            "mute" => self.mute_verb(req, false).map(|v| reply.one(v)),
            "mic-mute" => self.mute_verb(req, true).map(|v| reply.one(v)),
            "default" => {
                let what = req.need(0, "sink or source")?;
                let key = req.need(1, "a device name")?;
                let s = core.live()?;
                match what {
                    "sink" => {
                        let d = s.find_sink(key).ok_or_else(|| format!("no sound output called `{key}`"))?;
                        core.run(&["set-default-sink", &d.name])?;
                        core.refresh();
                        reply.one(d.description.clone());
                    }
                    "source" => {
                        let d = s.find_source(key).ok_or_else(|| format!("no microphone called `{key}`"))?;
                        core.run(&["set-default-source", &d.name])?;
                        core.refresh();
                        reply.one(d.description.clone());
                    }
                    other => return Err(format!("`{other}` is not sink or source")),
                }
                Ok(())
            }
            "port" => {
                let key = req.need(0, "a sound output")?;
                let port = req.need(1, "a port name")?;
                let s = core.live()?;
                let d = s.find_sink(key).ok_or_else(|| format!("no sound output called `{key}`"))?;
                let p = d.ports.iter().find(|p| p.name == port || p.description == port).ok_or_else(|| format!("`{}` has no port called `{port}`", d.description))?;
                core.run(&["set-sink-port", &d.name, &p.name])?;
                core.refresh();
                reply.one(p.description.clone());
                Ok(())
            }
            "stream-volume" => {
                let s = core.live()?;
                let x = self.stream(&s, req)?;
                let n = parse_volume_arg(x.volume, req.need(1, "a volume")?, 100)?;
                core.run(&["set-sink-input-volume", &x.index.to_string(), &percent(n)])?;
                core.refresh();
                reply.one(n.to_string());
                Ok(())
            }
            "stream-mute" => {
                let s = core.live()?;
                let x = self.stream(&s, req)?;
                let v = mute_arg(req, 1, x.muted)?;
                core.run(&["set-sink-input-mute", &x.index.to_string(), v])?;
                core.refresh();
                reply.one(if v == "1" { "on" } else { "off" });
                Ok(())
            }
            "stream-move" => {
                let s = core.live()?;
                let x = self.stream(&s, req)?;
                let key = req.need(1, "a sound output")?;
                let d = s.find_sink(key).ok_or_else(|| format!("no sound output called `{key}`"))?;
                core.run(&["move-sink-input", &x.index.to_string(), &d.name])?;
                core.refresh();
                reply.one(d.description.clone());
                Ok(())
            }
            "refresh" => {
                core.refresh();
                reply.one("ok");
                Ok(())
            }
            _ => Err(unknown(req)),
        }
    }

    fn watch(&self, req: &Request) -> Option<Result<std::sync::mpsc::Receiver<Vec<String>>, String>> {
        (req.verb == "watch").then(|| Ok(self.core.hub.subscribe(|s| s.snapshot_events())))
    }
}

/// Follows `pactl subscribe`: each event line says "something changed", which pokes the refresh loop. The listener starts the
/// program again when it ends (the sound server restarted) and says so with one more poke.
struct Listener {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Listener {
    fn start(pactl: Pactl, poke: Sender<()>) -> Listener {
        let stop = Arc::new(AtomicBool::new(false));
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let (stop2, slot2) = (stop.clone(), child_slot.clone());
        let thread = std::thread::Builder::new()
            .name("pactl-subscribe".into())
            .spawn(move || {
                while !stop2.load(Ordering::SeqCst) {
                    let mut cmd = Command::new(&pactl.bin);
                    if let Some(s) = &pactl.server {
                        cmd.arg("--server").arg(s);
                    }
                    cmd.arg("subscribe").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
                    match cmd.spawn() {
                        Ok(mut child) => {
                            let out = child.stdout.take();
                            *lock(&slot2) = Some(child);
                            if let Some(out) = out {
                                for line in BufReader::new(out).lines().map_while(Result::ok) {
                                    if line.starts_with("Event") && poke.send(()).is_err() {
                                        return;
                                    }
                                }
                            }
                            if let Some(mut c) = lock(&slot2).take() {
                                let _ = c.kill();
                                let _ = c.wait();
                            }
                        }
                        Err(e) => log_warn!("cannot run `{} subscribe`: {e}", pactl.bin),
                    }
                    if stop2.load(Ordering::SeqCst) {
                        return;
                    }
                    // the server went away (or pactl is missing): look again now and in a moment
                    let _ = poke.send(());
                    for _ in 0..20 {
                        if stop2.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .ok();
        Listener { stop, child: child_slot, thread }
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut c) = lock(&self.child).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let cfg = Cfg::from_conf(&ctx.conf);
    let (hub, rx) = Hub::new(AudioState::default());
    let core = Arc::new(Core { pactl: Mutex::new(cfg.pactl.clone()), hub: hub.clone(), prev: Mutex::new(AudioState::default()), dirs: ctx.dirs.clone() });
    let listener = Listener::start(cfg.pactl.clone(), hub.trigger());

    // the first reading comes before the first client can ask, so nobody sees an empty "unavailable" at start
    core.refresh();

    let handler = Arc::new(Ctl { core: core.clone() });
    let server = ctx.serve(handler).map_err(|e| format!("cannot listen on {}: {e}", ctx.socket().display()))?;
    ctx.ready("following the sound server through pactl");

    run_loop_with(&ctx.waker, &rx, cfg.poll, cfg.gap, |tick| {
        if tick == Tick::Reload {
            *lock(&core.pactl) = Cfg::from_conf(&ctx.load_conf()).pactl;
            log_info!("configuration reloaded");
        }
        core.refresh();
    });
    listener.stop();
    drop(server);
    Ok(())
}
