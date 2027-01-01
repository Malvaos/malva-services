# Changelog

## 0.2.0 (2026-12-25)

The hardware and desktop services that the 0.1.0 gaps list named. All eight are tested against fakes of the system services
(and, for displayd, idled and portald, also against the real Malva compositor); none has run on real hardware yet.

* New services: `malva-powerd` (UPower, power-profiles-daemon, logind), `malva-netd` (NetworkManager), `malva-btd` (BlueZ and its
  pairing agent), `malva-audiod` (`pactl`), `malva-displayd` (backlight, night light, screens, pointer settings),
  `malva-idled` (dim, blank, lock, suspend; `org.freedesktop.ScreenSaver`), `malva-mountd` (UDisks2) and `malva-portald` (an
  `xdg-desktop-portal` backend: Settings, Inhibit, Notification, Screenshot).
* New libraries: `malva-bus` (D-Bus helpers, the "a signal means look again" loop), `malva-comp` (the compositor's control socket),
  `malva-fakes` (fake logind, UPower, power-profiles-daemon, NetworkManager, BlueZ, UDisks2, a fake `/sys` and a fake compositor
  control socket, for tests; never shipped).
* `malva-sessiond` starts all fifteen services in dependency order. `malvactl` has a command for each new service and `lock`.
* Systemd user units, example configuration, the portal registration files and the D-Bus activation file for portald, and the
  Makefile rules for all of them. New setting: `media.automount`.
* Found and fixed while checking the work: `malva-idled` could freeze when two programs used `org.freedesktop.ScreenSaver` at
  the same moment (it held its list while asking the bus), and `malva-btd` could freeze when BlueZ released the pairing agent while it
  was being registered. Both have tests that hung before the fix.

## 0.1.0 (2026-12-14)

First version.

* `malva-core`: paths, `malva-ctl/1` server and client, `malva-notify/1`, sd_notify, signals, settings schema, service `main`.
* `malva-settingsd`, `malva-notifyd`, `malva-alarmd`, `malva-trashd`, `malva-searchd`, `malva-clipd`, `malva-thumbd`,
  `malva-sessiond`, and `malvactl`.
* systemd user units and `malva-session.target`, the D-Bus activation file, example configuration, a Makefile.
