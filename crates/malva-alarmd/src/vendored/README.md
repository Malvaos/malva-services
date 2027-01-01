# Vendored from the Malva apps

These six files are **byte-for-byte copies** of the apps' own modules, so the daemon reads the Clock's and the Calendar's
files exactly the way the apps do (the panel keeps copies of the calendar ones the same way):

| here | from |
|---|---|
| `civil.rs`, `model.rs`, `ics.rs`, `rrule.rs` | `malva-calendar/src/` (`civil.rs` is identical in malva-clock and malva-panel) |
| `alarms.rs`, `timers.rs` | `malva-clock/src/` |

Do not edit them here. `tools/check-vendored.sh <path to the apps' checkouts>` compares them against the apps and fails when
one has changed, which is the signal to copy it again.
