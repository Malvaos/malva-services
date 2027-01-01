# Known gaps

Read this before relying on it. "Not tried" means the code exists and its tests pass, but it has not run in that situation.

## Services that do not exist

A polkit authentication agent, location, printing, and the other portals (file chooser, app chooser, print, camera, microphone,
screen cast, remote desktop). Power, network, Bluetooth, sound, brightness and night light, idle and locking, disks, and four
portals (settings, inhibit, notification, screenshot) now exist (version 0.2.0).

The lock screen program that `malva-idled` starts (`malva-lock`) is **not in this repository**: it is in the `malva-session`
repository (`crates/malva-lock`). Without it `malvactl lock` and the idle chain's lock stage report that the program is missing.
`malva-idled` and the real `malva-lock` have not yet been run together.

Settings that no service here acts on: the `appearance.*`, `a11y.*`, `locale.*` and `notifications.*` ones (the compositor, panel
and apps read them; portald only passes some of them on to apps that ask through the portal).

## Not tried on a real system

* Everything here was built and tested in a container: no real desktop, no real Malva panel, no PipeWire, no real Wayland or
  X11 clipboard (clipd was tested against shell scripts that behave like `wl-paste`/`xclip`), no systemd user manager running
  the units. The units were checked with `systemd-analyze verify`, which checks the files, not that the services behave
  under systemd (sandboxing options could make a service fail on a kernel or systemd version that differs).
* **The hardware services were tested against fakes, not the real thing.** powerd, netd, btd, mountd and the logind parts of
  displayd, idled and portald were tested against fakes of UPower, power-profiles-daemon, NetworkManager, BlueZ, UDisks2 and
  logind that were written from those projects' documentation, on a private `dbus-daemon`. audiod was tested against a shell
  script that behaves like `pactl --format=json`. displayd against a fake `/sys`. A real service that differs from its
  documentation, or from the fake, will show up first on a real machine. Nothing here was run on a real battery, Wi-Fi card,
  Bluetooth radio, sound card, backlight, USB drive or lid switch.
* **The real compositor was used** (headless) for displayd, idled and portald: the replies were captured from it and three tests run
  it for real (idle flag, a real PNG for a screenshot, the control socket commands). No real screen, input device or GPU.
* **The portal was not tried with a real `xdg-desktop-portal`**, a Flatpak app or a browser. The Settings, Inhibit and Screenshot
  signatures come from the portal documentation (checked against it); the Notification backend interface was written from
  memory and not re-checked.
* **The unit files** were checked with `systemd-analyze verify` (which finds bad keys and bad groups). The system-call filter
  in them was checked by running the services' tests under `strace` and comparing: every system call they made is allowed (this was checked on one run in a development container and not repeated for the
  latest changes; run it again before relying on it). A
  path of a service that no test took could still call one that is not (the filter then kills it: look for `status=31/SYS` in
  the journal and remove `SystemCallFilter` in a drop-in). `malva-idled`, `malva-audiod` and `malva-portald` have a lighter
  sandbox on purpose (they start programs: the lock screen with PAM, `pactl`, the permission dialog).
* The D-Bus interface of notifyd was tested against a private `dbus-daemon` with a Rust client (zbus) and GLib's `gdbus`, not against
  `libnotify` programs, Firefox, Electron apps and so on.
* The panel as it stands (the `malva-panel` app) has no message for "close this notification" and shows no action
  buttons; notifyd sends what the panel understands. The DND setting is not applied by notifyd.
* trashd and searchd were only tried on the container's own filesystem under a temporary folder: network mounts, FUSE and
  case-insensitive disks are untested (folder times, renames across devices).

## Behaviour limits

* alarmd: no snooze; no waking from suspend (an alarm that falls during suspend is reported as missed on wake). It looks
  at the apps' files at least every `poll-seconds` (30), so an alarm or reminder created less than that before it is due can
  ring late by up to that much.
* notifyd: the `transient` hint is ignored; what the panel missed is kept in memory only (lost when notifyd stops).
* trashd: home trash only; items on other disks are copied (slow for big ones); no `directorysizes` cache, so `status` walks
  the trash.
* searchd: names only. A file rewritten in place shows its new size and time only at the next full rescan (an hour by default),
  because its folder's time does not change. The whole index is held in memory; its size grows with the number of files
  (`max-items` caps it at 2 million) and was not measured.
* clipd: polls every 750 ms, text only (no images or files), and cannot see a copy that was replaced between two polls.
  Secrets are recognised only when the clipboard tool can list types and the program sets a marker.
* thumbd: PNG/JPEG/GIF/WebP only (no video, PDF, SVG, RAW, HEIC); no embedded-thumbnail shortcut for JPEG, so big JPEGs are
  decoded in full.
* sessiond: a service that hangs (does not exit but does not work) is not restarted. The `WATCHDOG_USEC` support in the core
  library feeds systemd's watchdog from a timer thread, which proves the process runs but not that its main loop does, so the
  units do not set `WatchdogSec`.
* While the supervisor is shutting down its control socket no longer answers.
* powerd: the power button, docking logic and a grace period before the critical action are not done.
* netd: no 802.1X Wi-Fi (a clear error says so), hidden networks, captive-portal help, VPNs, mobile broadband, static
  addresses or proxies, metered connections or hotspot.
* btd: no file transfer, no audio profile choice, no LE-only devices that need GATT, one adapter (the first).
* audiod: no balance, no per-device profiles, no recording streams, no desktop sounds. Needs PulseAudio 16 or newer for `--format=json`.
* displayd: no DPMS (the compositor has none, so `blank` sets the backlight to 0, which does nothing on a monitor without one), no
  automatic brightness, no colour profiles, no mirroring or rotation, no always-on night light, no sunrise-to-sunset hours.
* idled: a stage time under about 2 s can miss a very short touch; it polls the compositor (every second, with a 200 ms look while
  idle) because the compositor does not send `idle_changed`. After an inhibitor ends the chain starts again from the first stage.
* mountd: no unlocking of encrypted volumes, no formatting, UDisks2's default mount options only, loop and RAM devices not listed,
  and a restart of udisks may mount things again.
* portald: only Settings, Inhibit, Notification and Screenshot. Logout and user-switch inhibits are ignored (said once in the
  log); `appearance.theme = system` is reported as "no preference"; notification buttons are not offered and `ActionInvoked` is
  never sent; `PickColor` answers "no"; screenshots are of the whole screen only and are refused while locked (a tiny window
  remains between the lock check and the picture). Sandboxed apps are refused unless `consent-command` is set. The dialog is `malva-portal-ask`
  (in `malva-session`; set `consent-command = /usr/bin/malva-portal-ask`). It was tested on its own and has not yet been run
  as the command of a real `malva-portald`.

## Security notes

Control sockets are 0600 in a 0700 folder and check the peer's user id, so only you can use them. The services run as you and
can do what you can; the units add sandboxing that does not need extra privileges (`NoNewPrivileges`, system call filter,
`MemoryDenyWriteExecute`, address family limits). Three units leave some of that out because the program they start would
inherit it: `malva-idled` (the lock screen needs PAM's setuid helper), `malva-audiod` (`pactl`) and `malva-portald` (the dialog).
Mount-namespace hardening (`ProtectSystem`, private `/tmp`) is offered as an opt-in drop-in because it fails on kernels without unprivileged user namespaces.
