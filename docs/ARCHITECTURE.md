# Architecture

## Layout

```
crates/
  malva-core       shared library: paths, ctl protocol (server + client), notify wire, sd_notify, signals, settings schema,
                   service main, config files, time. Standard library + libc only.
  malva-bus        helpers over zbus' blocking API for the daemons that talk to D-Bus: connections, calls, signal pumps,
                   the state hub and the "a signal means look again" loop.
  malva-comp       a client for the compositor's control socket (displayd, idled, portald).
  malva-testkit    test helpers: temporary folders, a rig that runs a real daemon, a private D-Bus. Never shipped.
  malva-fakes      fake NetworkManager, BlueZ, UPower, logind, UDisks2, power-profiles-daemon, /sys and a fake compositor
                   control socket. Never shipped.
  malva-settingsd  malva-notifyd  malva-alarmd  malva-trashd  malva-searchd  malva-clipd  malva-thumbd
  malva-powerd  malva-netd  malva-btd  malva-audiod  malva-displayd  malva-idled  malva-mountd  malva-portald  malva-sessiond
  malvactl         the command line
packaging/         systemd user units, D-Bus activation files, the xdg-desktop-portal registration, example configuration
tools/check-vendored.sh   checks alarmd's copies of the app parsers against the apps
```

## One shape for every daemon

Each daemon crate is a library plus a three-line `main.rs`:

```rust
fn main() -> ExitCode { malva_core::service::main(&malva_x::SPEC, malva_x::run) }
```

`service::main` reads `--help/--version/--verbose/--config`, starts logging (to standard error; under systemd each line carries a priority the journal understands), installs the signal handlers, and calls `run(&Ctx)`. `Ctx` holds the folders (`Dirs`), a `Waker`, the parsed
arguments and the daemon's own configuration. `run` returns when `ctx.waker.wait(..)` says `Shutdown`.

* **SIGTERM / SIGINT** end the main loop; **SIGHUP** makes `wait` return `Reload`.
* A daemon is testable as a library (`run` on a thread with its own `Dirs`, stopped with `ctx.waker.shutdown()`) and as a
  program (the smoke tests start the real binary).
* `Dirs` is `home`, `data`, `state`, `cache`, `config`, `runtime` from the XDG variables. Everything a daemon touches goes
  through it, so a test puts all of it under one temporary folder.

## Talking to a service

A service answers `malva-ctl/1` on `<runtime>/malva/<name>.sock`. `malva_core::ctl::Handler` is the server side: `handle(&Request,
&mut Reply)` for ordinary verbs and `watch` for streams. `ctl::Client` is the client side, which apps can use (a dependency on
`malva-core` brings in no D-Bus or async code). The protocol is in [PROTOCOLS.md](PROTOCOLS.md).

Settings are also readable without the daemon: `settings::Snapshot::from_dirs` reads `settings.conf` directly. The services
use that to follow `privacy.*` and `files.*`, so **no service needs another one to be running**. `sessiond` and the units start
`settingsd` first only so that apps find it up.

## Threads

The daemons keep to few threads: the main loop, the control socket's accept loop (one short-lived thread per connection, at
most 64), and a worker where something is slow (searchd's scan thread, notifyd's D-Bus signal pump, thumbd's decode slots).
Shared state sits behind one mutex per daemon, taken briefly; slow work (disk walks, image decoding, running the clipboard tool)
never happens under it.

## Talking to D-Bus services: signals say "look again"

The daemons that sit on top of NetworkManager, BlueZ, UPower, UDisks2, logind and the sound server do not trust the details in a
signal. Any signal (or the poll timer, or a settings change) only pokes the main loop, which reads the whole picture again,
compares it with the last one and tells the watchers what differs (`malva_bus::run_loop_with`, `Hub`). A missed signal then
costs at most one poll, and there is no state to keep in step.

Two rules came out of tests that hung:

* **Never hold a lock while waiting for the bus on a connection that also serves objects.** An incoming method call runs on the
  connection's own executor; if it waits for your lock while you wait for the reply to a call you made on that connection, neither
  can go on. Copy what you need out of the lock, ask, then take the lock again (idled's screensaver list and btd's agent
  registration were fixed this way). `portald` makes its outgoing calls on a separate connection, from a bounded thread.
* **Methods that wait for a person or for a long job are `async`** and wait on a timer, so the executor stays free.

## What each service reads and writes

| Service | Reads | Writes |
|---|---|---|
| settingsd | `<config>/malva/settings.conf` | the same file (atomically, only what differs from the default) |
| notifyd | session bus | datagrams to the panel's `<runtime>/malva/notify.sock` |
| alarmd | `<data>/malva-clock/{alarms,timers}.conf`, `<data>/malva-calendar/*.ics`, settings | the Clock files (a one-time alarm that rang is switched off, as the Clock does), `<state>/alarmd.state`, datagrams to the panel |
| trashd | `<data>/Trash`, settings | `<data>/Trash/{files,info}`; moves files in and out |
| searchd | the folders in `root` (names, sizes, times; never contents) | `<cache>/malva/searchd.index` |
| clipd | the clipboard through `wl-paste`/`xclip`/`xsel` | `<state>/malva/clipd.history`; the clipboard on `copy` |
| thumbd | the pictures it is asked about | `<cache>/thumbnails/` |
| powerd | UPower, power-profiles-daemon and logind (system bus), settings | logind inhibitors; suspend, hibernate, reboot, power off; `power.profile`; datagrams to the panel |
| netd | NetworkManager (system bus) | NetworkManager connection profiles (only for networks it joins or forgets) |
| btd | BlueZ (system bus) | BlueZ (pairing, trust, connect, remove); datagrams to the panel |
| audiod | `pactl` (`list`, `subscribe`) | `pactl` set-volume, set-mute, set-default, set-port, move-sink-input |
| displayd | `/sys/class/backlight`, logind, the compositor's control socket and event socket, settings | logind `SetBrightness` (or the `brightness` file), `<config>/malva/compositor.d/50-malva-settings.toml`, `<state>/malva/displayd-{dim,outputs}` |
| idled | the compositor's `info`, logind, the session bus, settings | commands to displayd and powerd, the lock screen process, `org.freedesktop.ScreenSaver` on the session bus |
| mountd | UDisks2 (system bus), settings | UDisks2 mount, unmount, eject, power-off; datagrams to the panel |
| portald | the session bus, settings, the compositor | `org.freedesktop.impl.portal.desktop.malva` on the session bus; logind inhibitors; `Pictures/Screenshots`; notifyd through `org.freedesktop.Notifications` |
| sessiond | | `<runtime>/malva/sd-N.sock` (N = the service's number) while a service runs, for its readiness messages |

## Vendored app code in alarmd

alarmd must read the Clock's and Calendar's files exactly as those apps do, so it carries byte-identical copies of their
parsers (`civil`, `model`, `ics`, `rrule`, `alarms`, `timers` under `crates/malva-alarmd/src/vendored/`). `tools/check-vendored.sh
<apps folder>` compares them with the apps and fails when they differ. When an app changes its file format, copy the files
again and run the script; the alarmd tests then cover the new format.

## Tests

* **Unit tests** inside each crate (parsers, the alarm engine, the trash tree operations, the index and its ranking, the
  clipboard history limits, the thumbnail store, the supervisor's ordering).
* **Smoke tests** (`crates/*/tests/smoke.rs`) start the real binary in a temporary home with a fake panel (a datagram socket),
  fake clipboard tools (shell scripts), and for notifyd a private `dbus-daemon`. They cover the behaviour that only shows
  with a real process: readiness, SIGHUP, SIGTERM, restarts, files left behind.
* **Fakes.** The D-Bus services are tested against fakes of the system services (`malva-fakes`) on a private `dbus-daemon`, and
  `audiod` against a fake `pactl` script. Each hardware daemon has a pure model with unit tests (the decisions), a smoke suite that
  runs the real binary against the fakes, and was checked by injecting bugs one at a time into the source (a throwaway script,
  not part of this repository, that changes one rule, runs the tests and requires a failure). Every change that mattered is
  caught; the few that survive are checks that are written twice (the second one catches the same input) or need a failing disk.
* `displayd`, `idled` and `portald` each also have a test that runs the real compositor headless (`MALVA_COMPOSITOR=...`).
* `malvactl`'s tests run real `malva-ctl/1` servers inside the test and also run the real binary for the exit statuses.
* sessiond's tests run the real supervisor over a stand-in service (`malva-sessiond-fakesvc`) that can be told to crash, stay
  silent, or ignore SIGTERM.

What the tests cannot show is listed in [KNOWN_GAPS.md](KNOWN_GAPS.md).
