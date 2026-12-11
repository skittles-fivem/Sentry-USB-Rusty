#!/bin/bash
# Tests for set_time (run/archiveloop): the clock is stepped from a time server
# only while it is not NTP-synced (car-control contract D.4, answers Q53/Q61).
set -euo pipefail

script=${1:-run/archiveloop}
src=$(awk '$0 ~ "^function set_time[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script")
[ -n "$src" ] || { echo "set_time not found in $script" >&2; exit 1; }
eval "$src"

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
calls=""
log() { :; }
sleep() { :; }
save_clock_checkpoint() { calls+="checkpoint "; }
ntpdig() { calls+="ntpdig "; return 0; }
sntp() { calls+="sntp "; return 0; }

synced=yes
timedatectl() { echo "$synced"; }

calls=""
set_time
[[ "$calls" != *ntpdig* && "$calls" != *sntp* ]] || fail "stepped a synced clock: $calls"
[[ "$calls" == *checkpoint* ]] || fail "no checkpoint while synced: $calls"

synced=no
calls=""
set_time
[[ "$calls" == *ntpdig* ]] || fail "an unsynced clock was not set: $calls"

# No timedatectl answer (not systemd, or it failed): treated as unsynced.
timedatectl() { return 1; }
calls=""
set_time
[[ "$calls" == *ntpdig* ]] || fail "no answer must count as unsynced: $calls"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop set_time: ok"
