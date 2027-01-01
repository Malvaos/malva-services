//! `malvactl`: the command line for the Malva session services.
//!
//! Everything it does is one `malva-ctl/1` request to a service (or, for `notify`, one datagram to the panel). Rows come back
//! as tab-separated lines on standard output (a tab, newline or backslash inside a field is written `\t`, `\n`, `\\`), so
//! `cut`, `awk` and `while read` work; `--table` lines the columns up for a person instead. Messages go to standard error.
//!
//! Exit status: 0 done, 1 the service refused or something failed, 2 wrong usage, 3 the service is not running.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use malva_core::ctl::{Client, CtlError};
use malva_core::notify::{self, Notification, Urgency};
use malva_core::paths::Dirs;

pub const OK: u8 = 0;
pub const FAILED: u8 = 1;
pub const USAGE: u8 = 2;
pub const NOT_RUNNING: u8 = 3;

/// Every service `status` asks about, in the order they start.
pub const SERVICES: [&str; 16] = [
    "settingsd", "notifyd", "alarmd", "trashd", "searchd", "clipd", "thumbd", "powerd", "netd", "btd", "audiod", "displayd", "mountd", "idled",
    "portald", "sessiond",
];

/// Where it runs: the session folders, and the folder relative paths mean.
pub struct Env<'a> {
    pub dirs: &'a Dirs,
    pub cwd: PathBuf,
}

const HELP: &str = "\
malvactl: the command line for the Malva session services

Usage: malvactl [--table] COMMAND [ARGS...]

  status [SERVICE...]          which services are running, and their version
  settings [VERB ARGS]         malva-settingsd: get KEY | set KEY VALUE | reset KEY | list [PREFIX] | schema [PREFIX] |
                               watch [PREFIX] | reload | status           (default: list)
  notify TITLE [BODY]          show a notification in the panel
        --app NAME  --icon NAME  --urgency low|normal|critical  --id ID
  clip [VERB ARGS]             malva-clipd, the clipboard history: list [N] | search WORDS | get ID | copy ID | add TEXT |
                               pin ID | unpin ID | delete ID | clear [all] | watch | status           (default: list)
  find QUERY...                search file names (malva-searchd); words, ext:png, type:dir, in:/path, limit:20
  index [status|rescan]        the file index (default: status)
  alarms [status|next [N]]     what malva-alarmd will ring or show next (default: next)
  trash [VERB ARGS]            malva-trashd: list [N] | put PATH... | restore NAME [DEST] | delete NAME... | empty |
                               purge | watch | status           (default: list)
  session [VERB ARGS]          malva-sessiond: status | start|stop|restart NAME | reload [NAME] | logs NAME [N] | shutdown
  thumb [VERB ARGS]            malva-thumbd (default: status)
  power [VERB ARGS]            malva-powerd: status | devices | profiles | profile [NAME] | can ACTION | suspend | hibernate |
                               hybrid-sleep | reboot | poweroff | inhibitors | refresh | watch           (default: status)
  net [VERB ARGS]              malva-netd, Wi-Fi and Ethernet: status | devices | info [IFACE] | wifi on|off|scan|list|
                               connect SSID [PASSWORD]|disconnect|forget SSID | airplane [on|off] | saved | up NAME|UUID |
                               down [IFACE] | forget NAME|UUID | refresh | watch           (default: status)
  bt [VERB ARGS]               malva-btd, Bluetooth: status | devices [all|paired|connected] | info ADDR | power on|off |
                               scan on|off | pair|cancel|connect|disconnect|remove ADDR | trust ADDR on|off | rename NAME |
                               discoverable on|off [SECONDS] | prompts | answer ID TEXT | reject ID | refresh | watch
                               (default: status)
  sound [VERB ARGS]            malva-audiod: status | sinks | sources | streams | ports [SINK] | volume [N|+N|-N] | mute [on|off|toggle] |
                               mic-volume [N|+N|-N] | mic-mute [on|off|toggle] | default sink|source NAME | port SINK PORT |
                               stream-volume ID N|+N|-N | stream-mute ID on|off|toggle | stream-move ID SINK | refresh |
                               watch           (default: status)
  display [VERB ARGS]          malva-displayd: status | backlights | brightness [N|+N|-N] | kbd [N|+N|-N] | dim | blank | restore |
                               night-light | outputs | output-mode NAME WxH [SCALE [HZ]] | output-scale NAME S |
                               output-move NAME X Y | output-arrange | refresh | watch           (default: status)
  idle [VERB ARGS]             malva-idled: status | lock | inhibitors | refresh | watch           (default: status)
  lock                         lock the screen now (the same as `idle lock`)
  disks [VERB ARGS]            malva-mountd: list [all|removable] | mount ID | unmount ID | eject ID | status | refresh | watch
                               (default: list)
  portal [VERB ARGS]           malva-portald, the desktop portal backend: status | inhibitors           (default: status)
  call SERVICE VERB [ARGS...]  any request to any service (SERVICE is settingsd, clipd, ...)
  watch SERVICE VERB [ARGS...] follow an event stream; -n N stops after N events

Options:  -t, --table   line the columns up;  -h, --help;  -V, --version
Exit status: 0 done, 1 refused or failed, 2 wrong usage, 3 the service is not running.
";

struct Group {
    command: &'static str,
    service: &'static str,
    default_verb: &'static str,
}

const GROUPS: [Group; 15] = [
    Group { command: "settings", service: "settingsd", default_verb: "list" },
    Group { command: "clip", service: "clipd", default_verb: "list" },
    Group { command: "index", service: "searchd", default_verb: "status" },
    Group { command: "alarms", service: "alarmd", default_verb: "next" },
    Group { command: "trash", service: "trashd", default_verb: "list" },
    Group { command: "session", service: "sessiond", default_verb: "status" },
    Group { command: "thumb", service: "thumbd", default_verb: "status" },
    Group { command: "power", service: "powerd", default_verb: "status" },
    Group { command: "net", service: "netd", default_verb: "status" },
    Group { command: "bt", service: "btd", default_verb: "status" },
    Group { command: "sound", service: "audiod", default_verb: "status" },
    Group { command: "display", service: "displayd", default_verb: "status" },
    Group { command: "idle", service: "idled", default_verb: "status" },
    Group { command: "disks", service: "mountd", default_verb: "list" },
    Group { command: "portal", service: "portald", default_verb: "status" },
];

fn field(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n").replace('\r', "\\r")
}

fn print_rows(rows: &[Vec<String>], table: bool, out: &mut dyn Write) {
    if !table {
        for r in rows {
            let _ = writeln!(out, "{}", r.iter().map(|f| field(f)).collect::<Vec<_>>().join("\t"));
        }
        return;
    }
    let cells: Vec<Vec<String>> = rows.iter().map(|r| r.iter().map(|f| field(f)).collect()).collect();
    let cols = cells.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> =
        (0..cols).map(|c| cells.iter().filter_map(|r| r.get(c)).map(|f| f.chars().count()).max().unwrap_or(0)).collect();
    for r in &cells {
        let mut line = String::new();
        for (i, f) in r.iter().enumerate() {
            line.push_str(f);
            if i + 1 < r.len() {
                line.push_str(&" ".repeat(widths[i] - f.chars().count() + 2));
            }
        }
        let _ = writeln!(out, "{line}");
    }
}

fn explain(service: &str, client: &Client, e: &CtlError) -> String {
    if e.is_unreachable() {
        format!("malvactl: {service} is not running ({})", client.path().display())
    } else {
        format!("malvactl: {service}: {e}")
    }
}

fn code_for(e: &CtlError) -> u8 {
    if e.is_unreachable() {
        NOT_RUNNING
    } else {
        FAILED
    }
}

fn absolute(cwd: &Path, p: &str) -> String {
    if p.starts_with('/') {
        p.to_string()
    } else {
        cwd.join(p).to_string_lossy().into_owned()
    }
}

/// `watch`: prints each event as it comes; `-n N` stops after N.
fn stream(service: &str, client: &Client, verb: &str, args: &[String], table: bool, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let (mut limit, mut args) = (None, args);
    if let [flag, n, rest @ ..] = args {
        if flag == "-n" {
            match n.parse::<usize>() {
                Ok(n) => limit = Some(n),
                Err(_) => {
                    let _ = writeln!(err, "malvactl: -n needs a number");
                    return USAGE;
                }
            }
            args = rest;
        }
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut w = match client.watch(verb, &refs) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "{}", explain(service, client, &e));
            return code_for(&e);
        }
    };
    let mut seen = 0;
    while limit.is_none_or(|l| seen < l) {
        match w.next_event(None) {
            Ok(Some(ev)) => {
                print_rows(&[ev], table, out);
                let _ = out.flush();
                seen += 1;
            }
            Ok(None) => break,
            Err(e) => {
                let _ = writeln!(err, "malvactl: {service}: {e}");
                return FAILED;
            }
        }
    }
    OK
}

fn request(service: &str, verb: &str, args: &[String], table: bool, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let client = Client::at(env.dirs, service);
    if verb == "watch" {
        return stream(service, &client, verb, args, table, out, err);
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match client.call(verb, &refs) {
        Ok(rows) => {
            print_rows(&rows, table, out);
            // trash, delete and empty answer one row per item and carry on after a failure; the exit status says so
            if service == "trashd" && rows.iter().any(|r| r.first().is_some_and(|k| k == "failed")) {
                return FAILED;
            }
            OK
        }
        Err(e) => {
            let _ = writeln!(err, "{}", explain(service, &client, &e));
            code_for(&e)
        }
    }
}

fn status(names: &[String], table: bool, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    for n in names {
        if !SERVICES.contains(&n.as_str()) {
            let _ = writeln!(err, "malvactl: `{n}` is not one of: {}", SERVICES.join(", "));
            return USAGE;
        }
    }
    let wanted: Vec<&str> = if names.is_empty() { SERVICES.to_vec() } else { names.iter().map(String::as_str).collect() };
    let mut rows = Vec::new();
    let mut missing = false;
    for n in &wanted {
        let c = Client::at(env.dirs, n).with_timeout(Duration::from_secs(2));
        match c.version() {
            Ok((_, _, v)) => rows.push(vec![n.to_string(), "running".into(), v]),
            Err(e) if e.is_unreachable() => {
                missing = true;
                rows.push(vec![n.to_string(), "not running".into(), "-".into()]);
            }
            Err(e) => {
                missing = true;
                rows.push(vec![n.to_string(), format!("not answering ({e})"), "-".into()]);
            }
        }
    }
    print_rows(&rows, table, out);
    if missing && !names.is_empty() {
        NOT_RUNNING
    } else {
        OK
    }
}

fn notify_cmd(args: &[String], env: &Env, err: &mut dyn Write) -> u8 {
    let mut pos: Vec<&str> = Vec::new();
    let (mut app, mut icon, mut urgency, mut id) = (String::from("malvactl"), String::new(), Urgency::Normal, None);
    let mut socket = env.dirs.panel_socket();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| it.next().cloned().ok_or_else(|| format!("{a} needs {what}"));
        let r: Result<(), String> = match a.as_str() {
            "--app" => value("a name").map(|v| app = v),
            "--icon" => value("an icon name").map(|v| icon = v),
            "--id" => value("an id").map(|v| id = Some(v)),
            "--panel-socket" => value("a path").map(|v| socket = PathBuf::from(v)),
            "--urgency" => value("low, normal or critical").and_then(|v| match v.as_str() {
                "low" | "normal" | "critical" => {
                    urgency = Urgency::parse(&v);
                    Ok(())
                }
                _ => Err(format!("`{v}` is not an urgency: use low, normal or critical")),
            }),
            s if s.starts_with("--") => Err(format!("unknown option {s}")),
            _ => {
                pos.push(a);
                Ok(())
            }
        };
        if let Err(m) = r {
            let _ = writeln!(err, "malvactl: notify: {m}");
            return USAGE;
        }
    }
    let (title, body) = match pos.as_slice() {
        [t] => (*t, ""),
        [t, b] => (*t, *b),
        _ => {
            let _ = writeln!(err, "malvactl: notify needs a title and optionally a body: malvactl notify TITLE [BODY]");
            return USAGE;
        }
    };
    let mut n = Notification::new(&app, title, body);
    n.icon = icon;
    n.urgency = urgency;
    n.id = id;
    match notify::send_to(&socket, &n) {
        Ok(()) => OK,
        Err(e) => {
            let _ = writeln!(err, "malvactl: the panel is not listening on {} ({e})", socket.display());
            NOT_RUNNING
        }
    }
}

/// Runs one `malvactl` command line (without the program name) and returns the exit status.
pub fn run(args: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let mut table = false;
    let mut rest = args;
    while let Some(first) = rest.first() {
        match first.as_str() {
            "-t" | "--table" => table = true,
            "-h" | "--help" => {
                let _ = write!(out, "{HELP}");
                return OK;
            }
            "-V" | "--version" => {
                let _ = writeln!(out, "malvactl {}", malva_core::VERSION);
                return OK;
            }
            s if s.starts_with('-') && s.len() > 1 => {
                let _ = writeln!(err, "malvactl: unknown option {s}\nTry --help.");
                return USAGE;
            }
            _ => break,
        }
        rest = &rest[1..];
    }
    let Some((cmd, rest)) = rest.split_first() else {
        let _ = write!(err, "{HELP}");
        return USAGE;
    };
    match cmd.as_str() {
        "help" => {
            let _ = write!(out, "{HELP}");
            OK
        }
        "status" => status(rest, table, env, out, err),
        "notify" => notify_cmd(rest, env, err),
        "find" => {
            if rest.is_empty() {
                let _ = writeln!(err, "malvactl: find needs something to look for: malvactl find QUERY...");
                return USAGE;
            }
            request("searchd", "search", rest, table, env, out, err)
        }
        "lock" => {
            if !rest.is_empty() {
                let _ = writeln!(err, "malvactl: lock takes no arguments");
                return USAGE;
            }
            request("idled", "lock", &[], table, env, out, err)
        }
        "call" | "watch" => {
            let [service, verb, args @ ..] = rest else {
                let _ = writeln!(err, "malvactl: {cmd} needs a service and a verb: malvactl {cmd} SERVICE VERB [ARGS...]");
                return USAGE;
            };
            if service.is_empty() || service.contains('/') || service.starts_with('.') {
                let _ = writeln!(err, "malvactl: `{service}` is not a service name");
                return USAGE;
            }
            if cmd == "watch" {
                return stream(service, &Client::at(env.dirs, service), verb, args, table, out, err);
            }
            request(service, verb, args, table, env, out, err)
        }
        other => {
            let Some(g) = GROUPS.iter().find(|g| g.command == other) else {
                let _ = writeln!(err, "malvactl: unknown command `{other}`\nTry --help.");
                return USAGE;
            };
            let (verb, args) = match rest.split_first() {
                Some((v, a)) => (v.as_str(), a.to_vec()),
                None => (g.default_verb, Vec::new()),
            };
            let (verb, mut args) = match (g.command, verb) {
                ("trash", "put") => ("trash", args),
                _ => (verb, args),
            };
            // trashd wants absolute paths; a person types relative ones
            if g.command == "trash" && verb == "trash" {
                args = args.iter().map(|a| absolute(&env.cwd, a)).collect();
            }
            if g.command == "trash" && verb == "restore" && args.len() == 2 {
                args[1] = absolute(&env.cwd, &args[1]);
            }
            request(g.service, verb, &args, table, env, out, err)
        }
    }
}
