# Services

Options live in `<config>/malva/<name>.conf` (`key = value` lines, `#` comments; examples in `packaging/conf/`). Every
daemon also takes `--help`, `--version`, `--verbose` and `--config FILE`. Reply columns are given for `malvactl call` /
`ctl::Client::call`; a verb that says "status" lists `key`, `value` rows.

## malva-settingsd

The settings of the session: theme, accessibility, locale, notifications, session, input, display, sound, privacy, files. The
known keys (type, range, default) are in `malva_core::settings::SCHEMA`; `malvactl settings schema` prints them.

* File: `<config>/malva/settings.conf`, only the choices that differ from the default. Edit by hand and the daemon notices
  within two seconds and tells the watchers. An unknown key is kept (`x.` keys are free-form); a value that does not fit its
  type is refused by `set` and ignored when read from the file.
* Verbs: `get KEY` (one value), `set KEY VALUE` (one value, the normalised one: `DARK` becomes `dark`), `reset KEY`,
  `list [PREFIX]` (`key`, `value`, `default`|`set`), `schema [PREFIX]` (`key`, type, default, description), `watch [PREFIX]`
  (an event `key`, `value` for each setting now, then for each change), `reload`, `status`.

## malva-notifyd

The bus name `org.freedesktop.Notifications` on the session bus, so `notify-send`, libnotify and every desktop program can
show notifications. Each `Notify` call becomes one `malva-notify/1` datagram to the panel.

* Keeps the last 50 notifications the panel missed (it was not running) and sends them in order when it appears; drops an
  identical notification repeated within a second; holds back an app sending more than 30 in 10 seconds (critical ones pass).
* Answers `CloseNotification`, `GetCapabilities` (`body` and `persistence` only: no `actions`, `body-markup` or `sound`),
  `GetServerInformation`, and emits `NotificationClosed` (reason 1 when the time ran out, 3 when the app closed it).
* Not done: the `transient` hint is ignored; notifications are not held back by `notifications.do-not-disturb` (that is for the panel).
* Verb: `status`. Options: `notifyd.conf.example`. With systemd the bus activation file starts it on the first
  notification.

## malva-alarmd

Rings the Clock's alarms and timers and sends the Calendar's reminders, whether or not those apps are open.

* Reads the apps' own files with copies of their parsers (see ARCHITECTURE). Sends a critical notification to the panel with
  the Clock's wording, and optionally runs `ring-command` (`{sound}` is the `sound.alarm-sound` setting).
* While the Clock app is open (a process named `malva-clock`) alarms and timers are left to it; Calendar reminders carry
  the Calendar's own notification id, so one card shows even if both send it.
* After sleep or being off: an alarm late by more than `grace-seconds` but due within `missed-hours` is a "Missed alarm"
  notification (normal urgency), not a ring; a timer that ended meanwhile is reported without a ring, as a normal-urgency "Time's up" saying how long ago it ended.
* If the panel is not running the notification is retried for 10 minutes, then dropped (counted as `gave-up`).
* Verbs: `status`; `next [COUNT]` (rows `alarm`|`timer`|`reminder`|`missed`, local time, seconds until, label).
* Not done: snooze, waking the computer from suspend.

## malva-trashd

The freedesktop.org home trash, `<data>/Trash/{files,info}`, the layout the Files app uses.

* `trash PATH...` moves absolute paths in (across disks it copies, then removes); never follows symlinks. `restore NAME [DEST]`
  puts it back (to `DEST` if given), as `name (2).ext` if the place is taken. Retention days and the size limit come from the
  settings `files.trash-retention-days` (30) and `files.trash-max-mb` (0 = none); oldest items go first for size. Items with
  no `.trashinfo` are never deleted automatically.
* Verbs: `status`; `list [N]` (`name`, original path, deleted at, size, `file`|`dir`|`link`); `trash PATH...` (`trashed`, name,
  path | `failed`, path, reason); `restore NAME [DEST]` (`restored`, path); `delete NAME...` (`deleted`, name, bytes |
  `failed`, name, reason); `empty` (`emptied`, items, bytes, then `failed` rows); `purge` (`purged`, items, bytes); `watch`
  (an event `changed`, items, bytes now and on each change).
* Not done: per-disk `.Trash-UID` folders, the `directorysizes` cache.

## malva-searchd

A file-name index (names, sizes, times: never contents) with ranked search.

* Starts from the index it saved, looks again at folders whose time changed every `refresh-seconds`, and rescans
  everything every `full-rescan-minutes` (a file written in place does not change its folder's time).
* Query: words that must all match (`report 2026`), `ext:pdf`, `type:dir|file`, `in:/folder`, `limit:N`. Ranking prefers
  exact, then prefix, then word, then substring, then subsequence matches, and nearer, newer, shorter names.
* `privacy.search-index = false` deletes the index (memory and file) and makes `search` and `rescan` refuse.
* Verbs: `status`; `search WORDS...` (path, `file`|`dir`, size, modified, score); `rescan` (`started` or `already scanning`).

## malva-clipd

Text clipboard history. Polls the clipboard through `wl-paste`/`wl-copy`, `xclip` or `xsel` (or the commands in the conf).

* A copy is not recorded when the clipboard offers a secret marker type (`x-kde-passwordManagerHint`,
  `org.nspasteboard.ConcealedType`) or starts with an `ignore-prefix`. Only text, at most 1 MiB each; 200 entries, 8 MiB,
  7 days; pinned ones exempt. Saved to `<state>/malva/clipd.history` (0600).
* `privacy.clipboard-history = false` clears memory and file and makes the verbs refuse; copies made while it was off are
  not recorded when it is switched on again.
* Verbs: `status`; `list [N]` / `search WORDS...` (id, time, pinned `0`|`1`, bytes, preview); `get ID` (the text); `copy ID`
  (`copied`, id; puts it on the clipboard); `add TEXT...` (`added`|`again`, id); `pin ID`, `unpin ID`, `delete ID`; `clear
  [all]` (`cleared`, count; `all` includes pinned); `watch` (an event `added`, id, preview).
* Needs `WAYLAND_DISPLAY` or `DISPLAY` in its environment. Under systemd that means the user manager must have them
  (`systemctl --user import-environment WAYLAND_DISPLAY DISPLAY` from your session script).

## malva-thumbd

freedesktop.org thumbnails (`<cache>/thumbnails/{normal,large,x-large,xx-large}/<md5 of the URI>.png`, with `Thumb::URI` and
`Thumb::MTime`), so other file managers share them.

* PNG, JPEG (turned upright by EXIF), GIF (first frame), WebP, recognised by content. Refuses files over 128 MB and
  pictures over 100 megapixels before decoding. Never upscales. A picture that cannot be decoded gets a marker in
  `thumbnails/fail/malva-thumbd/` until it changes.
* Cleans thumbnails of deleted or changed pictures at start and every 24 hours. `files.thumbnails = false` makes `get` refuse.
* Verbs: `status`; `get PATH [SIZE]` (thumbnail path, `cached`|`new`); `forget PATH...` (`forgot`, path, files removed |
  `failed`, path, reason); `clean` (`removed`, n; `kept`, n).

## malva-powerd

Battery and mains state, power modes, the lid, low-battery handling, and suspend / hibernate / reboot / power off, on top of
UPower, power-profiles-daemon and logind (all on the **system** bus).

* Holds a logind `handle-lid-switch` inhibitor and does what `power.lid-close-action` (battery) or `power.lid-close-action-ac`
  says when the lid closes: nothing, lock, suspend or hibernate.
* Holds a logind `sleep` delay inhibitor. Before the computer sleeps it asks `malva-idled` to lock the screen (if
  `session.lock-on-suspend`) and waits until that is done (at most `lock-wait-ms`).
* Warns once at `power.low-battery-percent` and takes `power.critical-action` at `power.critical-percent`, each once per
  discharge (hibernate becomes power off on a computer that cannot hibernate).
* Keeps `power.profile` and power-profiles-daemon in step in both directions.
* Verbs: `status`, `devices`, `profiles`, `profile [NAME]`, `can ACTION`, `suspend`, `hibernate`, `hybrid-sleep`, `reboot`,
  `poweroff`, `inhibitors`, `refresh`, `watch`. Options: `powerd.conf.example`.
* Not done: the power button (logind handles it), docking logic, a grace period before the critical action.

## malva-netd

Wi-Fi and Ethernet, scanning, joining and forgetting networks and airplane mode, on top of NetworkManager (system bus).

* One picture for the panel and the Settings app: whether NetworkManager runs, connection state and internet reachability, the
  Wi-Fi card and the network it is on, the cable, and the networks in range with a padlock and a "saved" mark.
* `wifi connect SSID [PASSWORD]` waits for the answer (connected, or why not: wrong password, out of range, no address). A
  profile that netd made for a join that failed is deleted again.
* Verbs: `status`, `devices`, `info [IFACE]`, `wifi on|off|scan|list|connect|disconnect|forget`, `airplane [on|off]`, `saved`,
  `up`, `down`, `forget`, `refresh`, `watch`. Options: `netd.conf.example`.
* Not done: 802.1X Wi-Fi (a clear error says so), hidden networks, captive-portal help, VPNs, mobile broadband, static addresses
  and proxies, metered connections, a hotspot.

## malva-btd

The Bluetooth adapter and devices, scanning, pairing, connecting and removing, on top of BlueZ (system bus).

* Lists devices in the order a list wants them (connected, paired, nearest) with a kind, an icon name and the battery level.
* It is BlueZ's **pairing agent**. A confirmation, PIN, passkey or authorisation becomes a *prompt* that a person answers with
  `answer` or `reject` (the Settings app does that), up to `prompt-timeout-seconds`; a request that a remote device started is
  also announced to the panel.
* `pair ADDR` pairs, trusts and connects and waits for the outcome. Scanning stops by itself after `scan-timeout-seconds`.
* Verbs: `status`, `devices [all|paired|connected]`, `info`, `power`, `scan`, `pair`, `cancel`, `connect`, `disconnect`,
  `remove`, `trust`, `rename`, `discoverable on|off [SECONDS]`, `prompts`, `answer ID TEXT`, `reject ID`, `refresh`, `watch`.
  Options: `btd.conf.example`.
* Not done: file transfer (OBEX), the audio profile choice, LE-only devices that need GATT, several adapters, blocking devices.

## malva-audiod

Outputs, inputs, volume and mute, the default device, the port a card uses (speakers or headphones) and the volume of each
playing app, on top of `pactl` (PipeWire's `pipewire-pulse` and PulseAudio answer it; needs `--format=json`, so PulseAudio 16 or
newer).

* Volume is 0 to 100, or to 150 when `sound.overamplification` is on. Raising the volume of a muted output unmutes it.
* Verbs: `status`, `sinks`, `sources`, `streams`, `ports [SINK]`, `volume`, `mute`, `mic-volume`, `mic-mute`, `default sink|source
  NAME`, `port SINK PORT`, `stream-volume`, `stream-mute`, `stream-move`, `refresh`, `watch`. Options: `audiod.conf.example`.
* Not done: balance and fade, per-device sound profiles, recording streams, desktop sound effects.

## malva-displayd

Brightness, dimming and blanking, night light, the layout of the screens, and the pointer and keyboard settings of the
compositor.

* Brightness: backlights from `/sys/class/backlight` and the keyboard light, changed through logind's `Session.SetBrightness`
  (no root needed), or by writing the file when there is no logind. Never below 1 percent through `brightness`.
* `dim`, `blank`, `restore` for `malva-idled`; the level before is kept (`<state>/malva/displayd-dim`) so a restart puts it back.
* Night light: makes the compositor's night light what `display.night-light*` say; sends only what differs.
* `input.*` go to `<config>/malva/compositor.d/50-malva-settings.toml` and the compositor is asked to reload; the keyboard
  layout goes through the compositor's `keymap` command.
* Screens: `outputs`, `output-mode`, `output-scale`, `output-move`, `output-arrange`; what was set is remembered per screen name.
* Verbs: `status`, `backlights`, `brightness`, `kbd`, `dim`, `blank`, `restore`, `night-light`, `outputs`, `output-*`,
  `refresh`, `watch`. Options: `displayd.conf.example`.
* Not done: screens switched off (the compositor has no DPMS, so `blank` is backlight 0), automatic brightness, colour
  profiles, mirroring, rotation, an always-on night light, sunrise-to-sunset hours.

## malva-idled

What happens when nobody uses the computer, and the one place that starts the lock screen.

* The chain: dim (`session.idle-dim-seconds`, asks displayd), blank (`session.idle-blank-seconds`), lock
  (`session.idle-lock-seconds`), suspend (`power.sleep-on-battery-minutes` / `power.sleep-on-ac-minutes`, asks powerd). 0 means
  never. Input takes dim and blank back.
* Stays awake while a window has a Wayland idle inhibitor, a program uses `org.freedesktop.ScreenSaver.Inhibit` (this daemon
  provides the interface on the session bus) or a `systemd-inhibit --what=idle` of the same user is held.
* `lock` starts `lock-command` (`malva-lock`) and answers when the compositor says the session is locked.
  `loginctl lock-session` and `org.freedesktop.ScreenSaver.Lock` start it too. Only one lock screen runs at a time.
* Verbs: `status`, `lock`, `inhibitors`, `refresh`, `watch`. Options: `idled.conf.example`.
* The compositor documents an `idle_changed` event but does not send it, so the daemon looks at the compositor's `info` every
  second (a stage can be up to a second late).

## malva-mountd

The disks, on top of UDisks2 (system bus).

* Lists volumes with a name a person would use, size, state (`mounted`, `unmounted`, `locked`) and whether the drive is removable.
* Mounts removable volumes when they are plugged in (and those there at start) if `media.automount` is on; a volume handled once
  is not mounted again until it is taken out and plugged in. Only plain unmounted filesystems that UDisks2 marks for automounting,
  always with UDisks2's default options.
* `eject ID` unmounts everything on the drive, ejects or powers it off, and says it is safe to remove. The panel is told when a
  drive was mounted, is safe to remove, failed to mount, or was **pulled out without being ejected**.
* Verbs: `status`, `list [all|removable]`, `mount`, `unmount`, `eject`, `refresh`, `watch`. Options: `mountd.conf.example`.
* Not done: unlocking encrypted volumes, mounting images, formatting, mount options, loop and RAM devices.

## malva-portald

The Malva backend for `xdg-desktop-portal` (`org.freedesktop.impl.portal.desktop.malva` on the session bus). Apps, sandboxed or
not, ask the portal frontend; it hands four kinds of request to this daemon:

* **Settings**: `org.freedesktop.appearance` (`color-scheme`, `accent-color`, `contrast`, `reduced-motion`) and four keys of
  `org.gnome.desktop.interface`, from `appearance.*`, `a11y.*` and `locale.clock-24h`, with `SettingChanged` when they change.
  `appearance.theme = system` is reported as "no preference".
* **Inhibit**: a logind `block` inhibitor for as long as the request lives (idle and sleep only; holding back a logout or user
  switch is ignored and said once in the log). `CreateMonitor` reports whether the screen is locked.
* **Notification**: handed to `malva-notifyd`, so it gets the same do-not-disturb, rate limit and backlog. No buttons.
* **Screenshot**: the whole screen, from the compositor's own `shot` command, saved in `Pictures/Screenshots`; never while the
  screen is locked. Programs outside a sandbox get it; sandboxed ones only if `consent-command` says yes. `PickColor` answers "no".
* Verbs: `status`, `inhibitors`. Options: `portald.conf.example`. The files that register it with the portal frontend are in
  `packaging/portal/` (`malva.portal`, `malva-portals.conf`); they need `XDG_CURRENT_DESKTOP=malva` in the session.
* Not offered: file chooser, app chooser, print, account, background, camera/microphone/location, remote desktop, screen cast;
  `malva-portals.conf` sends those to the GTK backend when it is installed.

## malva-sessiond

The supervisor, for systems without systemd. Starts settingsd, then notifyd (after settingsd), alarmd (after notifyd), trashd,
searchd, clipd, thumbd, powerd, netd, btd, audiod, displayd and mountd (all after settingsd), idled (after displayd and powerd)
and portald (after notifyd); each when the ones it comes after are ready (or after `start-timeout`). The ones that need the
compositor or a system service wait for it themselves, so none has to come after the compositor.

* Restarts a service that dies after 0.5 s, 1 s, 2 s ... (up to 30 s); gives up after more than `max-restarts` deaths in a
  minute (state `failed`) until `start NAME`. Output of each service goes to its log prefixed `[name]`, and the last 200
  lines are kept for `logs`. If the supervisor is killed, the services get SIGTERM from the kernel.
* Stops everything in reverse order on SIGTERM or `shutdown`: SIGTERM, then SIGKILL after `stop-timeout`.
* Verbs: `status` (name, state, pid, restarts, uptime seconds, last exit, status text, `after`; `-` for none); `start|stop|restart
  NAME`; `reload [NAME]` (SIGHUP; answers the names that got it); `logs NAME [N]`; `shutdown`. States: `waiting`, `starting`,
  `running`, `restarting`, `failed`, `stopping`, `stopped`, `disabled`.
* No watchdog: it cannot tell a hung service from a busy one.

## malvactl

See the README and `malvactl --help`. One command per service (`settings`, `clip`, `index`, `alarms`, `trash`, `session`, `thumb`,
`power`, `net`, `bt`, `sound`, `display`, `idle`, `disks`, `portal`), each taking that service's verbs, plus `lock`, `find`,
`notify`, `status`, `call` and `watch` for any service.
