# malva-services

The background services of Malva OS, in Rust: settings, notifications, alarms and reminders, trash, file search, clipboard
history and thumbnails, power, network, Bluetooth, sound, screen brightness and night light, idle and screen locking, disks,
the desktop portal, a supervisor to run them, and `malvactl` to talk to them.

| Program | What it does |
|---|---|
| `malva-settingsd` | One place for the settings (theme, accessibility, locale, privacy...). Apps `get`, `set` and `watch`. |
| `malva-notifyd` | Takes `org.freedesktop.Notifications` on the session bus and hands each notification to the Malva panel. |
| `malva-alarmd` | Rings the Clock's alarms and timers and sends the Calendar's reminders on time, whether or not those apps are open. |
| `malva-trashd` | The home trash (same layout as the Files app), kept within the retention and size limits you set. |
| `malva-searchd` | A file-name index with ranked search, for the launcher and the Files app. |
| `malva-clipd` | Text clipboard history. Never records what a password manager marked secret. |
| `malva-thumbd` | freedesktop.org thumbnails of PNG, JPEG, GIF and WebP pictures. |
| `malva-powerd` | Battery, lid, suspend and power modes (UPower, power-profiles-daemon, logind). Locks the screen before sleep. |
| `malva-netd` | Wi-Fi and Ethernet: scan, join, forget, airplane mode (NetworkManager). |
| `malva-btd` | Bluetooth: scan, pair (it is BlueZ's pairing agent), connect, remove (BlueZ). |
| `malva-audiod` | Volume, mute, default output and input, ports and per-app volume (`pactl`: PipeWire or PulseAudio). |
| `malva-displayd` | Brightness, dim and blank, night light, screen layout, pointer and keyboard settings of the compositor. |
| `malva-idled` | Dim, blank, lock and suspend when nobody is there; starts the lock screen; `org.freedesktop.ScreenSaver`. |
| `malva-mountd` | USB drives and memory cards: list, mount when plugged in, eject, "pulled out without ejecting" (UDisks2). |
| `malva-portald` | The `xdg-desktop-portal` backend: appearance settings, stay-awake requests, notifications, screenshots for apps. |
| `malva-sessiond` | Starts the services in order, restarts them when they crash, stops them on logout. For systems without systemd. |
| `malvactl` | The command line for all of the above. |

Each one is a small program with a control socket (`malva-ctl/1`, a one-line text protocol) so apps and scripts can use it
without D-Bus. The services that talk to system or desktop D-Bus services (notifyd, powerd, netd, btd, displayd, idled, mountd,
portald) use the `zbus` crate and `malva-thumbd` uses `image` and `png`; the rest use the standard library and `libc`.

**What was and was not tried.** Everything was built and tested in a container. The hardware services were tested against
fakes of NetworkManager, BlueZ, UPower, UDisks2, logind, power-profiles-daemon, `/sys` and `pactl` that were written from those
projects' documentation, and (displayd, idled, portald) against the real Malva compositor running headless. None of it has run
against the real services or on real hardware: see [docs/KNOWN_GAPS.md](docs/KNOWN_GAPS.md).

## Build and test

```sh
cargo build --release          # or: make
cargo test                     # about 620 tests, several minutes
```

Built and tested with rustc 1.97 (it uses `Option::is_none_or`, so 1.82 at least; older compilers were not tried). The tests start the real programs in temporary folders with a fake panel and fake clipboard tools; the
tests of every service that uses D-Bus need `dbus-daemon` (they print `SKIPPED` and pass when it is not installed). Three
tests run against the real compositor and are skipped unless `MALVA_COMPOSITOR` names a `malva-compositor` binary.

## Try it without installing

```sh
export XDG_RUNTIME_DIR=$(mktemp -d) ; chmod 700 $XDG_RUNTIME_DIR
target/release/malva-sessiond &              # starts the others (it finds them next to itself)
target/release/malvactl status
target/release/malvactl settings set appearance.theme dark
target/release/malvactl notify "Hello" "from malvactl"      # needs the panel running
target/release/malvactl --table session status
```

## Install

```sh
sudo make install                       # /usr/local; PREFIX=/usr DESTDIR=... for a package
systemctl --user enable --now malva-session.target     # with systemd
# the portal needs XDG_CURRENT_DESKTOP=malva in the session (see docs/SERVICES.md, malva-portald)
```

Without systemd, start `malva-sessiond` from your session script instead (do not run both). Example configuration files are
installed in `share/malva-services/examples/conf/`; none is needed.

## malvactl in one screen

```sh
malvactl status                          # which services run
malvactl settings list files.            # settings starting with "files."
malvactl settings set files.trash-retention-days 14
malvactl notify "Backup finished" --urgency low
malvactl clip list 10 ; malvactl clip copy 42
malvactl find report ext:pdf limit:5
malvactl alarms                          # what rings next
malvactl trash put old.iso ; malvactl trash list ; malvactl trash restore old.iso
malvactl thumb get /home/me/Pictures/cat.jpg large
malvactl session restart clipd
malvactl sound volume +5 ; malvactl net wifi connect Home ; malvactl bt devices ; malvactl power status
malvactl display brightness 60 ; malvactl disks eject sdb1 ; malvactl lock
malvactl call settingsd schema privacy.  # any verb of any service
```

Output is tab-separated rows (`--table` to line them up); exit status 0 done, 1 refused, 2 wrong usage, 3 not running.

## Documents

* [docs/SERVICES.md](docs/SERVICES.md): every service, its files, settings, options and verbs.
* [docs/PROTOCOLS.md](docs/PROTOCOLS.md): `malva-ctl/1`, `malva-notify/1`, the systemd readiness messages.
* [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): how the code is organised and how it is tested.
* [docs/KNOWN_GAPS.md](docs/KNOWN_GAPS.md): what is **not** here, and what has not been tried on a real desktop.
* [CHANGELOG.md](CHANGELOG.md)

## Privacy

Nothing here talks to the network. Clipboard history and the search index are each a hard switch in the settings
(`privacy.clipboard-history`, `privacy.search-index`): switched off, the history or index in memory and on disk is deleted and
nothing is read. Their files are readable only by you (mode 0600), and so are all control sockets.

MIT licence.
