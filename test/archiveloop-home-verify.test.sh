#!/bin/bash
# Tests for home_verify_backlog (run/archiveloop): keep checking the
# verification queue while parked at home, in cancellable slices.
set -euo pipefail

script=${1:-run/archiveloop}
workdir=$(mktemp -d)
trap 'rm -rf "$workdir"' EXIT
src=$(awk '$0 ~ "^function home_verify_backlog[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script")
[ -n "$src" ] || { echo "home_verify_backlog not found in $script" >&2; exit 1; }
for f in archive_start_requested verify_now_keep verify_now_pace; do
  more=$(awk -v f="$f" '$0 ~ "^function " f " " {keep=1} keep {print} keep && /^}/ {exit}' "$script")
  [ -n "$more" ] || { echo "$f not found in $script" >&2; exit 1; }
  src+=$'\n'${more//\/tmp\//$workdir/}
done
src=${src//\/root\/bin\/connect-archive.sh/fake_connect}
src=${src//\/root\/bin\/disconnect-archive.sh/fake_disconnect}
eval "$src"

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
LOG_FILE="$workdir/log"
log() { echo "$*" >> "$LOG_FILE"; }
archive_state_note() { :; }
ARCHIVE_VERIFY_QUEUE="$workdir/queue"
ARCHIVE_VERIFY_NOW_FLAG="$workdir/verify-now"
SHARE_STATUS_DIR=.sentryusb SHARE_STATUS_NAME=archive-status.json

# Stubs: each verify slice checks up to $per_slice queue lines.
verify_on=true reachable=true cancel_after=0 connect_ok=true per_slice=3 slices=0 cycles=0 status_writes=0 disconnects=0
archive_verify_enabled() { $verify_on; }
work_shown="" work_cleared=""
archive_work_progress() { work_shown="$1:$2:$4"; }
archive_work_done() { work_cleared+="$1 "; }
archive_is_reachable() { $reachable; }
travel=false
travel_mode_active() { $travel; }
archive_run_command() { "$@"; }
fake_connect() { $connect_ok; }
fake_disconnect() { disconnects=$((disconnects + 1)); }
archive_cycle_begin() { cycles=$((cycles + 1)); }
archive_cycle_end() { [ "$cancel_after" = 0 ] || [ "$slices" -lt "$cancel_after" ]; }
write_share_status() { status_writes=$((status_writes + 1)); }
device_writes=0
write_device_status() { device_writes=$((device_writes + 1)); }
sleeps=0
sleep() { sleeps=$((sleeps + 1)); }
waiting_slices=0   # this many first slices find only clips waiting for Manager
verify_archived_clips() {
  slices=$((slices + 1))
  [ "$1" = home ] || fail "not told that this is the check at home"
  rm -f "$ARCHIVE_VERIFY_NOW_FLAG"
  [ -z "${stop_with:-}" ] || { ARCHIVE_VERIFY_STOPPED=$stop_with; return 0; }
  ARCHIVE_VERIFY_MATCHED=0
  [ -s "$ARCHIVE_VERIFY_QUEUE" ] || return 0
  if [ "$slices" -le "$waiting_slices" ]; then
    ARCHIVE_VERIFY_MATCHED=0 ARCHIVE_VERIFY_WAITING=$(wc -l < "$ARCHIVE_VERIFY_QUEUE")
    return 0
  fi
  local n
  n=$(wc -l < "$ARCHIVE_VERIFY_QUEUE")
  [ "$n" -le "$per_slice" ] || n=$per_slice
  ARCHIVE_VERIFY_MATCHED=$n ARCHIVE_VERIFY_LEFT=$(($(wc -l < "$ARCHIVE_VERIFY_QUEUE") - n))
  sed -i "1,${n}d" "$ARCHIVE_VERIFY_QUEUE"
  [ -s "$ARCHIVE_VERIFY_QUEUE" ] || rm -f "$ARCHIVE_VERIFY_QUEUE"
}
reset() { seq 1 "$1" > "$ARCHIVE_VERIFY_QUEUE"; slices=0 cycles=0 status_writes=0 disconnects=0; : > "$LOG_FILE"; }

# Drains the whole backlog in slices, one cycle each, status file updated.
reset 8
home_verify_backlog
[ ! -e "$ARCHIVE_VERIFY_QUEUE" ] || fail "queue not drained: $(wc -l < "$ARCHIVE_VERIFY_QUEUE") left"
[ "$slices" = 3 ] && [ "$cycles" = 3 ] && [ "$disconnects" = 3 ] && [ "$status_writes" = 3 ] ||
  fail "expected 3 slices/cycles/disconnects/status writes, got $slices/$cycles/$disconnects/$status_writes"
[ "$device_writes" = 6 ] || fail "expected the device status at the start and end of each slice (6), got $device_writes"
grep -q "Parked at home: checking more of the archive backlog (8 file(s) queued)" "$LOG_FILE" || fail "no start line: $(cat "$LOG_FILE")"

# The car leaves: stops before starting another slice.
reset 8
reachable=false
home_verify_backlog
[ "$slices" = 0 ] || fail "checked while the archive was unreachable"
reachable=true

# Cancel from the web UI stops after the current slice.
reset 8
cancel_after=1
home_verify_backlog
[ "$slices" = 1 ] || fail "kept going after cancel ($slices slices)"
grep -q "stopped by user" "$LOG_FILE" || fail "cancel not logged"
cancel_after=0

# A slice that checks nothing (server unreadable) doesn't spin.
reset 8
per_slice=0
home_verify_backlog
[ "$slices" = 1 ] || fail "spun on a slice with no progress ($slices slices)"
grep -q "made no progress" "$LOG_FILE" || fail "no-progress stop not logged"
per_slice=3

# Only clips waiting for Sentry Manager's checksum: waits and tries again
# (instead of giving up until the next trip home), then drains.
reset 4
waiting_slices=1 sleeps=0
ARCHIVE_VERIFY_MANAGER_POLL_SECONDS=60
home_verify_backlog
[ ! -e "$ARCHIVE_VERIFY_QUEUE" ] || fail "didn't come back for the waiting clips"
[ "$sleeps" = 60 ] || fail "expected a 60 s wait, got $sleeps"
grep -q "Waiting for Sentry Manager's checksums for 4 file(s)" "$LOG_FILE" || fail "wait not logged: $(cat "$LOG_FILE")"
[ "$work_shown" = "waiting_manager:Waiting for Sentry Manager's checksums:4" ] || fail "dashboard not told about the wait: $work_shown"
[[ "$work_cleared" == *waiting_manager* ]] || fail "wait status not cleared after the wait"
# ...but leaves if the car does while waiting.
reset 4
waiting_slices=5 sleeps=0
sleep() { sleeps=$((sleeps + 1)); reachable=false; }
home_verify_backlog
[ "$slices" = 1 ] || fail "kept going after the car left during the wait"
reachable=true waiting_slices=0
sleep() { sleeps=$((sleeps + 1)); }

# Can't connect: stops, retries next cycle.
reset 8
connect_ok=false
home_verify_backlog
[ "$slices" = 0 ] || fail "verified without a connection"
connect_ok=true

# Verification off, or nothing queued: does nothing.
reset 8
verify_on=false
home_verify_backlog
[ "$cycles" = 0 ] || fail "ran with verification off"
verify_on=true
rm -f "$ARCHIVE_VERIFY_QUEUE"; slices=0
home_verify_backlog
[ "$slices" = 0 ] || fail "ran with an empty queue"

# "Verify now": checks without archiving, even with nothing queued.
: > "$ARCHIVE_VERIFY_NOW_FLAG"; slices=0; : > "$LOG_FILE"
home_verify_backlog
[ "$slices" = 1 ] || fail "Verify now with nothing left should be one pass, got $slices"
[ ! -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "the request was not used up"
grep -q "Verify now: finished" "$LOG_FILE" || fail "end not logged"

# First checks are followed by one more pass for the second check, once.
reset 5; : > "$ARCHIVE_VERIFY_NOW_FLAG"
home_verify_backlog
[ "$slices" = 3 ] || fail "expected two slices and one second pass, got $slices"
[ ! -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "request left behind after the second pass"

# The waits at home run a request; one that can't connect is kept and is not
# retried every second; a cancelled one is dropped.
eval "$(awk '/^function verify_now_if_requested /{keep=1} keep {print} keep && /^}/ {exit}' "$script")"
awk '/^function wait_for_archive_to_be_unreachable /{keep=1} keep {print} keep && /^}/ {exit}' "$script" | grep -q verify_now_if_requested ||
  fail "the wait at home does not look for a request"
rm -f "$ARCHIVE_VERIFY_QUEUE"; : > "$ARCHIVE_VERIFY_NOW_FLAG"; cycles=0 slices=0 connect_ok=false
verify_now_if_requested; verify_now_if_requested
[ "$cycles" = 1 ] && [ -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "failed connect: $cycles tries, or request lost"
connect_ok=true ARCHIVE_VERIFY_NOW_RETRY_AT=0
verify_now_if_requested
[ "$slices" = 1 ] && [ ! -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "request not run once connected"
: > "$ARCHIVE_VERIFY_NOW_FLAG"; connect_ok=false cancel_after=1 slices=1
verify_now_if_requested
[ ! -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "cancelled request kept"
connect_ok=true cancel_after=0
: > "$ARCHIVE_VERIFY_NOW_FLAG"; verify_on=false cycles=0
verify_now_if_requested
[ "$cycles" = 0 ] && [ ! -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "request with verification off"
verify_on=true

# Cut short: the server can't be read, or the car left before the second
# check. The request stays; a cancel or a finished check uses it up.
rm -f "$ARCHIVE_VERIFY_QUEUE"; : > "$ARCHIVE_VERIFY_NOW_FLAG"; stop_with="couldn't read checksums from the archive server"
home_verify_backlog
[ -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "request lost when the server can't be read"
# So does a check cut short by the archive's retry; one that used up its own
# time limit goes on with the backlog instead.
stop_with="time limit of 1s reached"; : > "$ARCHIVE_VERIFY_NOW_FLAG"
home_verify_backlog "$((SECONDS + 100))"
[ -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "request lost when the retry cut the check short"
home_verify_backlog
[ ! -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "request kept after a full time limit"
: > "$ARCHIVE_VERIFY_NOW_FLAG"
stop_with="" cancel_after=1 slices=1
home_verify_backlog
[ ! -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "request kept after a cancel"
cancel_after=0
reset 5; : > "$ARCHIVE_VERIFY_NOW_FLAG"
eval "real_$(declare -f archive_cycle_end)"
archive_cycle_end() { reachable=false; }
home_verify_backlog
[ -e "$ARCHIVE_VERIFY_NOW_FLAG" ] && [ "$slices" = 1 ] || fail "request lost when the car left between the checks"
reachable=true

# Travel Mode: not run, and kept.
travel=true slices=0 ARCHIVE_VERIFY_NOW_RETRY_AT=0
verify_now_if_requested
[ "$slices" = 0 ] && [ -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "Verify now ran in Travel Mode, or was lost"
travel=false
eval "$(declare -f real_archive_cycle_end | sed '1s/real_//')"

# A clip waiting for Sentry Manager doesn't hold up the others' second check.
reset 3; : > "$ARCHIVE_VERIFY_NOW_FLAG"
eval "real_$(declare -f verify_archived_clips)"
nows=0
verify_archived_clips() {
  slices=$((slices + 1))
  [ ! -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || nows=$((nows + 1))
  rm -f "$ARCHIVE_VERIFY_NOW_FLAG"
  echo waiting > "$ARCHIVE_VERIFY_QUEUE"
  ARCHIVE_VERIFY_LEFT=1 ARCHIVE_VERIFY_WAITING=1
  [ "$slices" -gt 2 ] || ARCHIVE_VERIFY_MATCHED=2
}
sleep() { : > "$workdir/archive_is_reachable"; }   # Archive now is pressed
home_verify_backlog
[ "$nows" = 2 ] || fail "expected both checks at once, got $nows"
grep -q "still wait for Sentry Manager" "$LOG_FILE" || fail "waiting clips not logged: $(cat "$LOG_FILE")"
[ -e "$workdir/archive_is_reachable" ] || fail "the check used up the archive request"
[[ "$work_cleared" == *waiting_manager* ]] || fail "wait left on the dashboard"
# An archive asked for before a check goes first, and so does a retry's time.
slices=0; : > "$ARCHIVE_VERIFY_NOW_FLAG"
home_verify_backlog
[ "$slices" = 0 ] && [ -e "$ARCHIVE_VERIFY_NOW_FLAG" ] || fail "a check went before the archive that was asked for"
rm -f "$workdir/archive_is_reachable"
home_verify_backlog "$SECONDS"
[ "$slices" = 0 ] || fail "checked past the retry"
home_verify_backlog "$((SECONDS + 100))"
[ ! -e "$workdir/archive_is_reachable" ] || fail "waited for Sentry Manager before a retry"
eval "$(declare -f real_verify_archived_clips | sed '1s/real_//')"
sleep() { sleeps=$((sleeps + 1)); }

# The wait for departure starts an archive when one is asked for.
src=$(awk '/^function wait_for_archive_to_be_unreachable /{keep=1} keep {print} keep && /^}/ {exit}' "$script")
eval "${src//\/tmp\//$workdir/}"
retry() { "$@"; }
rm -f "$ARCHIVE_VERIFY_NOW_FLAG"; : > "$workdir/archive_is_reachable"; : > "$LOG_FILE"
wait_for_archive_to_be_unreachable
[ ! -e "$workdir/archive_is_reachable" ] && grep -q "Manual sync requested" "$LOG_FILE" || fail "Archive now ignored while parked"
# Each archive cycle uses up the requests made before it.
[ "$(grep -c '^  rm -f /tmp/archive_is_reachable /tmp/archive_is_unreachable$' "$script")" = 2 ] || fail "a cycle leaves its request behind"

if [ "$failures" -gt 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "home backlog verification tests passed"
