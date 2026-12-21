#!/bin/bash
# Tests for set_time (run/archiveloop): the clock is stepped from a time server
# only while it is not NTP-synced (car-control contract D.4, answers Q53/Q61),
# and only when systemd-timesyncd, where it runs, could not set it.
set -euo pipefail

script=${1:-run/archiveloop}
for name in clock_is_synced set_time_with_timesyncd retry_timesyncd mark_time_checked set_time; do
  src=$(awk '$0 ~ "^function '"$name"'[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script")
  [ -n "$src" ] || { echo "$name not found in $script" >&2; exit 1; }
  eval "$src"
done
TIME_SYNC_HOOK=$(mktemp)
chmod +x "$TIME_SYNC_HOOK"
TIME_CHECKED_STAMP=$(mktemp -u)
trap 'rm -f "$TIME_SYNC_HOOK" "$TIME_CHECKED_STAMP"' EXIT
# The holiday schedule's "clock checked" stamp is written on every path that
# finds the clock right (chrony/ntpsec Pis never get timesyncd's own stamp).
stamped() { [ -s "$TIME_CHECKED_STAMP" ] && rm -f "$TIME_CHECKED_STAMP"; }
timeout() { shift; [ "$*" = "$TIME_SYNC_HOOK none sentryusb-retry" ] || return 1; calls+="retry "; on_retry; }
on_retry() { :; }
active=no
systemctl() { [ "$*" = "-q is-active systemd-timesyncd.service" ] && [ "$active" = yes ]; }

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
stamped || fail "no time-checked stamp for an already synced clock"

synced=no
calls=""
set_time
[[ "$calls" == *ntpdig* ]] || fail "an unsynced clock was not set: $calls"
stamped || fail "no time-checked stamp after a step"

# No timedatectl answer (not systemd, or it failed): treated as unsynced.
timedatectl() { return 1; }
calls=""
set_time
[[ "$calls" == *ntpdig* ]] || fail "no answer must count as unsynced: $calls"

# systemd-timesyncd runs: it gets the servers that answer and sets the clock
# itself. A step would make it count as unsynced again.
timedatectl() { echo "$synced"; }
active=yes synced=no calls=""
on_retry() { synced=yes; }
set_time
[ "$calls" = "retry checkpoint " ] || fail "timesyncd could set the clock: $calls"
stamped || fail "no time-checked stamp after timesyncd set the clock"

# It cannot: the clock is stepped, and timesyncd is asked to take over.
on_retry() { :; }
synced=no calls=""
set_time
[ "$calls" = "retry ntpdig checkpoint retry " ] || fail "step, then timesyncd again: $calls"

# It sets the clock while the step is being retried: no step any more.
ntpdig() { calls+="ntpdig "; synced=yes; return 1; }
sntp() { return 1; }
synced=no calls=""
set_time
[ "$calls" = "retry ntpdig checkpoint " ] || fail "stepped a clock synced meanwhile: $calls"
stamped || fail "no time-checked stamp for a clock synced during the retries"

# Never synced and no time server answers: no stamp.
# shellcheck disable=SC2317 # called by set_time
ntpdig() { return 1; }
synced=no calls=""
set_time
[ ! -e "$TIME_CHECKED_STAMP" ] || fail "time-checked stamp without a good clock"

# No network script: timesyncd still gets its chance first.
chmod -x "$TIME_SYNC_HOOK"
ntpdig() { calls+="ntpdig "; return 0; }
synced=no calls=""
set_time
[ "$calls" = "ntpdig checkpoint " ] || fail "without the network script: $calls"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop set_time: ok"
