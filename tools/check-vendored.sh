#!/bin/sh
# Compares the files vendored into malva-alarmd with the apps they came from.
#   tools/check-vendored.sh DIR     where DIR holds the checkouts malva-calendar/ and malva-clock/
set -eu
apps="${1:?usage: $0 DIR-WITH-malva-calendar-AND-malva-clock}"
here="$(cd "$(dirname "$0")/.." && pwd)/crates/malva-alarmd/src/vendored"
bad=0
for f in civil model ics rrule; do
    cmp -s "$here/$f.rs" "$apps/malva-calendar/src/$f.rs" || { echo "differs: $f.rs (malva-calendar)"; bad=1; }
done
for f in alarms timers; do
    cmp -s "$here/$f.rs" "$apps/malva-clock/src/$f.rs" || { echo "differs: $f.rs (malva-clock)"; bad=1; }
done
[ "$bad" = 0 ] && echo "the vendored files match the apps"
exit "$bad"
