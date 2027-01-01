# Protocols

## malva-ctl/1: asking a service

A Unix stream socket at `<runtime>/malva/<service>.sock` (`$XDG_RUNTIME_DIR/malva/`; the folder is mode 0700, the socket 0600,
and the server also checks the peer's user id). One request line, then zero or more `row` lines and a final status line.

```
request :  <verb>[\t<arg>]*\n
reply   :  row[\t<field>]*\n   ...   then   ok\n    or    err\t<message>\n
stream  :  ok\n   then   event[\t<field>]*\n   lines until either side closes     (verbs such as `watch`)
```

* Fields are escaped: a tab, newline, carriage return and backslash inside a field are written `\t`, `\n`, `\r`, `\\`.
* A request line is at most 64 KiB (longer: refused, connection closed). A connection may carry any number of requests one
  after the other; one that says nothing for 30 s is dropped; at most 64 connections at a time.
* Every service answers `ping` (no rows) and `version` (one row: `malva-ctl/1`, the service name, its version).
* `err` ends a request with no result: **the client drops any rows that came before it**. A verb that does several things
  and may fail on some (`trash`, `delete`, `empty` of trashd; `forget` of thumbd) therefore answers `ok` with one row per
  item, `failed` for the ones that did not work.
* An unknown verb is `err unknown command ...`. A later version may add verbs and extra columns on the right; clients ignore
  columns they do not know and `event`/other line kinds they do not know.

From Rust, use `malva_core::ctl::Client` (`call`, `call_one`, `watch`, `ping`, `version`). From a shell, `malvactl call
SERVICE VERB ARGS...`. With `socat`: `printf 'status\n' | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/malva/clipd.sock`.

## malva-notify/1: showing a notification

One datagram (`SOCK_DGRAM`) to the panel's socket, `<runtime>/malva/notify.sock`. Text, UTF-8, at most 60,000 bytes (longer is cut):

```
malva-notify/1
app: Calendar
title: Design review
body: Today at 10:00\nRoom 4
icon: calendar
urgency: normal          (low, normal or critical; normal when missing or unknown)
id: calendar-ab12-1700000000   (optional; the same id again replaces the earlier card)
actions: Reply|Mute   (optional, the labels of the buttons, separated by `|`; the panel today shows none)
```

Values use the same escapes as `malva-ctl`. Empty fields are left out. A datagram with neither a title nor a body is ignored.
Nobody answers: the sender learns only whether a panel socket exists (`send_to` fails when nothing listens). `malva_core::notify`
builds and reads these; `malvactl notify` sends one; notifyd and alarmd both send them.

## systemd readiness (sd_notify)

The services send to `$NOTIFY_SOCKET` (when set): `READY=1` with `STATUS=<text>` once they listen, and `STOPPING=1` when
told to stop. `sessiond` sets `NOTIFY_SOCKET` for each service it starts and reads the same messages (`READY=1`, `STATUS=`),
so the services behave the same under systemd and under it. `WATCHDOG=1` is sent when systemd sets `WATCHDOG_USEC`, but the
units do not enable the watchdog (see [KNOWN_GAPS.md](KNOWN_GAPS.md)).

## Verbs by service

See [SERVICES.md](SERVICES.md).
