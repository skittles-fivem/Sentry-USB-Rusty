#!/bin/bash
# travel_mode_interval (run/archiveloop): Travel Mode's wait between
# snapshot+archive cycles is always a whole number of seconds, at least 60.
# A SNAPSHOT_INTERVAL of 0 means the default (as in snapshotloop and
# travel_mode.rs), "half snapshots" of a tiny interval never reaches 0, and a
# bad TRAVEL_MODE_INTERVAL override is ignored instead of killing archiveloop
# in travel_mode_pace's arithmetic.
set -euo pipefail

script=${1:-run/archiveloop}
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$2"
}
src=$(extract travel_mode_interval "$script")
[ -n "$src" ] || { echo "travel_mode_interval not found in $script" >&2; exit 1; }
src=${src//\/root\/sentryusb.conf/$work/sentryusb.conf}
src=${src//\/boot\/firmware\/sentryusb.conf/$work/none1}
src=${src//\/boot\/sentryusb.conf/$work/none2}
eval "$src"
eval "$(extract saved_whole_number "$root/run/system-temperature.sh")"
refresh_saved_settings() { :; }

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
check() { # expected, description (TRAVEL_MODE_INTERVAL, SNAPSHOT_INTERVAL, conf set by the caller)
  local got
  got=$(travel_mode_interval) || { fail "$2: travel_mode_interval failed"; return; }
  [ "$got" = "$1" ] || fail "$2: expected $1, got '$got'"
  # The way travel_mode_pace uses it, under errexit.
  ( set -eu; local_deadline=$((SECONDS + got)); : "$local_deadline" ) 2>/dev/null || fail "$2: '$got' breaks travel_mode_pace"
}

: > "$work/sentryusb.conf"
unset TRAVEL_MODE_INTERVAL
SNAPSHOT_INTERVAL=1200 check 1200 "the user's interval"
SNAPSHOT_INTERVAL='' check 3480 "no interval"
SNAPSHOT_INTERVAL=0 check 3480 "an interval of 0 is the default"
SNAPSHOT_INTERVAL=08 check 60 "a leading zero is decimal, clamped"
SNAPSHOT_INTERVAL=10 check 60 "a tiny interval is clamped"
echo 'export TRAVEL_MODE_HALF_SNAPSHOTS=yes' > "$work/sentryusb.conf"
SNAPSHOT_INTERVAL=1200 check 600 "half snapshots"
SNAPSHOT_INTERVAL=1 check 60 "half of 1 is never 0"
SNAPSHOT_INTERVAL=0 check 1740 "half of the default"
: > "$work/sentryusb.conf"
SNAPSHOT_INTERVAL=1200 TRAVEL_MODE_INTERVAL=900 check 900 "the override"
SNAPSHOT_INTERVAL=1200 TRAVEL_MODE_INTERVAL=30m check 1200 "a non-numeric override is ignored"
SNAPSHOT_INTERVAL=1200 TRAVEL_MODE_INTERVAL=0 check 1200 "an override of 0 is ignored"
SNAPSHOT_INTERVAL=1200 TRAVEL_MODE_INTERVAL=5 check 60 "a tiny override is clamped"
SNAPSHOT_INTERVAL=1200 TRAVEL_MODE_INTERVAL=0900 check 900 "a leading zero in the override is decimal"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop travel mode interval: ok"
