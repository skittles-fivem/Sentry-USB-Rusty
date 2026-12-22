#!/bin/bash
# Exercise real loop decisions with a simulated clock/network; no Pi or sleeps.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
python3 - "$root/run/archiveloop" "$work" <<'PY'
import re, sys
from pathlib import Path
source = Path(sys.argv[1]).read_text()
names = ['home_archive_retry_pace', 'wait_after_archive_cycle', 'run_archive_cycle',
         'wait_for_archive_to_be_reachable', 'archive_clips', 'archive_destination_is_full',
         'archive_destination_full_notice_due', 'wait_for_departure_or_manual_sync',
         'archive_state_note', 'archive_state_result']
functions = []
for name in names:
    match = re.search(r'^function ' + name + r'\b[^\n]*\n.*?^}', source, re.M | re.S)
    assert match, name
    functions.append(match[0].replace('/tmp/', sys.argv[2] + '/').replace('/root/bin/', sys.argv[2] + '/bin/'))
functions.append('ARCHIVE_DEST_FULL_MARKER=' + sys.argv[2] + '/archive_destination_full')
Path(sys.argv[2], 'functions').write_text('\n'.join(functions))
PY
source "$work/functions"
ARCHIVE_STATE_FILE=$work/state.json ARCHIVE_STATE_LAST_FILE=$work/last.json
# The waits count SECONDS against a deadline. Bash's SECONDS keeps adding
# real time to whatever is assigned, so a slow runner crossing a wall-clock
# second mid-loop would end a wait one fake sleep early. Unset, it is an
# ordinary variable that only the fake sleep below advances.
unset SECONDS
SECONDS=0
pipeline_source=$(declare -f archive_clips)
log() { printf '%s\n' "$*" >> "$work/log"; }
archive_is_reachable() { [[ $reachable == 1 ]]; }
verify_now_if_requested() { :; }
verify_now_pace() { :; }
travel_mode_active() { [[ $travel == 1 ]]; }
travel_mode_fast_retry_active() { [[ $fast == 1 ]]; }
travel_mode_pace() { travel_waits=$((travel_waits + 1)); }
wait_for_archive_to_be_unreachable() { departure_waits=$((departure_waits + 1)); }
archive_cancel_requested() { [[ $cancel == 1 ]]; }
archive_cancel_cleanup() { :; }
away_mode_active() { [[ ${away:-0} == 1 ]]; }
# The Wi-Fi side of the wait: no real radio; scans only count, and one without
# a time limit (it could hold up the loop for good) fails.
nmcli() { echo 'nmcli without a time limit' >&2; exit 1; }
iw() { return 1; }
scans=0
timeout() { [[ "$*" != '-k 1 10 nmcli device wifi rescan' ]] || scans=$((scans + 1)); }
archive_clips() {
  attempts=$((attempts + 1))
  attempt_was_retry=$ARCHIVE_RETRY_ATTEMPT
  return "$transfer_result"
}
sleep() {
  SECONDS=$((SECONDS + $1))
  slept=$((slept + $1))
  case "$during_sleep" in
    disconnect) reachable=0 ;;
    reconnect) reachable=1 ;;
    # One dropped probe, then the network is back.
    blip) if [[ $reachable == 1 ]]; then reachable=0; else reachable=1; during_sleep=''; fi ;;
    reconnect_after_60) if (( SECONDS > 60 )); then reachable=1; fi ;;
    reconnect_after_200) if (( SECONDS > 200 )); then reachable=1; fi ;;
    manual) touch "$work/archive_is_reachable" ;;
    travel) travel=1 ;;
  esac
}
reset() {
  reachable=1 travel=0 fast=0 cancel=0 transfer_result=0
  departure_waits=0 travel_waits=0 attempts=0 slept=0 during_sleep=''
  ARCHIVE_CYCLE_FAILED=0 ARCHIVE_CYCLE_CANCELLED=0
  ARCHIVE_HOME_RETRY_DELAY=0 ARCHIVE_HOME_RETRY_PENDING=0
  export ARCHIVE_SYSTEM=cifs
  rm -f "$work/archive_is_reachable"
}

for backend in cifs nfs rsync rclone; do
  reset
  ARCHIVE_SYSTEM=$backend transfer_result=1
  run_archive_cycle
  [[ $ARCHIVE_CYCLE_FAILED == 1 && $attempt_was_retry == 0 ]]
  for delay in 60 120 240 300 300; do
    slept=0
    wait_after_archive_cycle
    [[ $slept == "$delay" && $departure_waits == 0 ]]
    [[ $ARCHIVE_HOME_RETRY_PENDING == 1 ]]
    run_archive_cycle
    [[ $attempt_was_retry == 1 && $ARCHIVE_CYCLE_FAILED == 1 ]]
  done
  # A later success ends the retry sequence and restores ordinary departure waiting.
  wait_after_archive_cycle
  transfer_result=0
  run_archive_cycle
  [[ $attempt_was_retry == 1 && $ARCHIVE_CYCLE_FAILED == 0 ]]
  wait_after_archive_cycle
  [[ $departure_waits == 1 && $ARCHIVE_HOME_RETRY_DELAY == 0 && $ARCHIVE_HOME_RETRY_PENDING == 0 ]]
  run_archive_cycle
  [[ $attempt_was_retry == 0 ]]
done

reset
run_archive_cycle
wait_after_archive_cycle
[[ $slept == 0 && $departure_waits == 1 ]]
ARCHIVE_SYSTEM=none ARCHIVE_CYCLE_FAILED=1
wait_after_archive_cycle
[[ $slept == 0 && $departure_waits == 2 ]]

for travel_setting in 0 1; do
  reset
  travel=$travel_setting cancel=1
  run_archive_cycle
  [[ $attempts == 0 && $ARCHIVE_CYCLE_CANCELLED == 1 && $ARCHIVE_CYCLE_FAILED == 0 ]]
  wait_after_archive_cycle
  [[ $departure_waits == 1 && $travel_waits == 0 && $slept == 0 ]]
done
for fast_setting in 0 1; do
  reset
  travel=1 fast=$fast_setting transfer_result=1
  run_archive_cycle
  wait_after_archive_cycle
  [[ $travel_waits == 1 && $departure_waits == 0 && $slept == 0 ]]
  run_archive_cycle
  [[ $attempt_was_retry == "$fast_setting" ]]
done

reset
ARCHIVE_CYCLE_FAILED=1 reachable=0 ARCHIVE_HOME_RETRY_DELAY=300
wait_after_archive_cycle
[[ $slept == 0 && $departure_waits == 0 && $ARCHIVE_HOME_RETRY_DELAY == 0 ]]
# Leaving (three failed probes in a row, the first up to 5 s later) ends the retry wait and resets it.
reachable=1 during_sleep=disconnect
wait_after_archive_cycle
[[ $slept == 3 && $ARCHIVE_HOME_RETRY_PENDING == 0 && $ARCHIVE_HOME_RETRY_DELAY == 0 ]]
reachable=1 during_sleep=''
run_archive_cycle
[[ $attempt_was_retry == 0 ]]

# One dropped probe is not a departure: the retry keeps waiting and stays a
# retry, so it doesn't notify again.
reset
ARCHIVE_CYCLE_FAILED=1 during_sleep=blip
wait_after_archive_cycle
[[ $slept == 60 && $ARCHIVE_HOME_RETRY_PENDING == 1 ]]
run_archive_cycle
[[ $attempt_was_retry == 1 ]]

# A brief drop right after the cooldown keeps the retry state...
reset
ARCHIVE_CYCLE_FAILED=1 ARCHIVE_HOME_RETRY_PENDING=1 ARCHIVE_HOME_RETRY_DELAY=300
reachable=0 during_sleep=reconnect
wait_for_archive_to_be_reachable
[[ $ARCHIVE_HOME_RETRY_PENDING == 1 ]]
run_archive_cycle
[[ $attempt_was_retry == 1 ]]
# ...but a real absence makes the next arrival a fresh cycle.
reset
ARCHIVE_CYCLE_FAILED=1 ARCHIVE_HOME_RETRY_PENDING=1 ARCHIVE_HOME_RETRY_DELAY=300
SECONDS=0 reachable=0 during_sleep=reconnect_after_60
wait_for_archive_to_be_reachable
[[ $ARCHIVE_HOME_RETRY_PENDING == 0 && $ARCHIVE_HOME_RETRY_DELAY == 0 ]]
run_archive_cycle
[[ $attempt_was_retry == 0 ]]

# A full archive server is recognised from the transfer's output.
printf 'rsync: [receiver] write failed on "/mnt/archive/SentryClips/x.mp4": No space left on device (28)\n' > "$work/archive-error.log"
archive_destination_is_full
printf 'rsync: write failed on "x": Disk quota exceeded (122)\n' > "$work/archive-error.log"
archive_destination_is_full
printf 'rsync error: error in socket IO (code 10)\n' > "$work/archive-error.log"
! archive_destination_is_full
rm -f "$work/archive-error.log"
! archive_destination_is_full

# A full server stops timed retries: no backoff wait, and a manual Sync after
# freeing space is a fresh attempt.
reset
ARCHIVE_CYCLE_FAILED=1 ARCHIVE_DEST_FULL=1 during_sleep=manual
wait_after_archive_cycle
[[ $slept == 1 && ! -e "$work/archive_is_reachable" && $departure_waits == 0 ]]
[[ $ARCHIVE_HOME_RETRY_PENDING == 0 && $ARCHIVE_HOME_RETRY_DELAY == 0 ]]
run_archive_cycle
[[ $attempt_was_retry == 0 && $ARCHIVE_DEST_FULL == 0 ]]
# Or the car leaves, and the next arrival tries once more (noticed up to 4 s later:
# while the server answers it is asked every 5 s).
reset
ARCHIVE_CYCLE_FAILED=1 ARCHIVE_DEST_FULL=1 during_sleep=disconnect
wait_after_archive_cycle
[[ $slept == 7 && $ARCHIVE_HOME_RETRY_PENDING == 0 ]]
# Even in Travel Mode with fast retry, a full server isn't retried on a timer.
reset
travel=1 fast=1 ARCHIVE_CYCLE_FAILED=1 ARCHIVE_DEST_FULL=1 during_sleep=manual
wait_after_archive_cycle
[[ $travel_waits == 0 && $slept == 1 ]]

# The full-server notice goes out once, then at most every 12 hours.
rm -f "$work/archive_destination_full"
archive_destination_full_notice_due
touch "$work/archive_destination_full"
! archive_destination_full_notice_due
touch -t "$(date -v-13H +%Y%m%d%H%M 2>/dev/null || date -d '13 hours ago' +%Y%m%d%H%M)" "$work/archive_destination_full"
archive_destination_full_notice_due

reset
ARCHIVE_CYCLE_FAILED=1 during_sleep=manual
wait_after_archive_cycle
[[ $slept == 1 && ! -e "$work/archive_is_reachable" ]]
[[ $ARCHIVE_HOME_RETRY_PENDING == 0 && $ARCHIVE_HOME_RETRY_DELAY == 0 && $departure_waits == 0 ]]
run_archive_cycle
[[ $attempt_was_retry == 0 ]]

reset
ARCHIVE_CYCLE_FAILED=1 during_sleep=travel
wait_after_archive_cycle
[[ $slept == 1 && $travel_waits == 1 && $ARCHIVE_HOME_RETRY_PENDING == 0 ]]

# A connect helper can mount the archive before failing on another step.
# Exercise the actual early-failure pipeline: release that partial mount,
# retain failure state and schedule a retry without touching footage.
reset
eval "$pipeline_source"
archive_run_command() { return 1; }
mkdir -p "$work/bin"
printf '#!/bin/bash\nprintf disconnected > "%s"\n' "$work/disconnected" > "$work/bin/disconnect-archive.sh"
chmod +x "$work/bin/disconnect-archive.sh"
export LOG_FILE="$work/log"
run_archive_cycle
[[ $ARCHIVE_CYCLE_FAILED == 1 && -f "$work/disconnected" ]]
wait_after_archive_cycle
[[ $slept == 60 && $ARCHIVE_HOME_RETRY_PENDING == 1 ]]

# While waiting for home it scans now and then, and never while Away Mode
# holds the radio. Joining is run/wifi-keeper's.
reset
SECONDS=0 reachable=0 during_sleep=reconnect_after_200 scans=0
wait_for_archive_to_be_reachable
[[ $scans -ge 3 ]]
reset
SECONDS=0 reachable=0 during_sleep=reconnect_after_200 scans=0 away=1
wait_for_archive_to_be_reachable
[[ $scans == 0 ]]
away=0

# A transfer cut by a Wi-Fi link switch (live Wi-Fi backup): tried again
# after 10 s, leaving the back-off step where it was; the next try is a
# retry (no second start push) whose own failure is still told once.
reset
switch_cut=1
archive_clips() {
  attempts=$((attempts + 1))
  attempt_was_retry=$ARCHIVE_RETRY_ATTEMPT
  attempt_untold=${ARCHIVE_FAILURE_UNTOLD:-0}
  ARCHIVE_LINK_SWITCH_FAILED=$switch_cut
  return "$transfer_result"
}
transfer_result=1
switch_cut=0
run_archive_cycle; slept=0; wait_after_archive_cycle
[[ $slept == 60 && $ARCHIVE_HOME_RETRY_DELAY == 60 ]]
switch_cut=1
run_archive_cycle
[[ $ARCHIVE_CYCLE_FAILED == 1 && $ARCHIVE_LINK_SWITCH_FAILED == 1 ]]
slept=0; wait_after_archive_cycle
[[ $slept == 10 && $ARCHIVE_HOME_RETRY_PENDING == 1 && $ARCHIVE_HOME_RETRY_DELAY == 60 ]]
switch_cut=0
run_archive_cycle
[[ $attempt_was_retry == 1 && $attempt_untold == 1 && $ARCHIVE_LINK_SWITCH_FAILED == 0 ]]
slept=0; wait_after_archive_cycle
[[ $slept == 120 ]]
# The finish notice: suppressed for a cut, told for a retry's own failure
# while untold, quiet again once told.
grep -q 'ARCHIVE_LINK_SWITCH_FAILED:-0}" = "1" ] ||' "$root/run/archiveloop"
grep -q 'ARCHIVE_FAILURE_UNTOLD:-0}" != "1" ]; }; }; then' "$root/run/archiveloop"
grep -q 'notification_category=archive_error; ARCHIVE_FAILURE_UNTOLD=0; fi' "$root/run/archiveloop"
# Only the archive copy's own mark counts as a cut (not any failure after
# a move).
grep -q 'if archive_link_switch_cut; then' "$root/run/archiveloop"

# What the Dashboard shows: the last result and what the loop waits for.
state() { python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d["wait"], d["until"] is not None, *(d["last"] or {}).values())' "$work/state.json" | sed -E 's/ [0-9]{10}/ T/'; }
reset
switch_cut=0
archive_clips() { ARCHIVE_LAST_END=$((${ARCHIVE_LAST_END:-0} + 1)) ARCHIVE_LAST_RESULT=$1 ARCHIVE_LAST_ARCHIVED=312 ARCHIVE_LAST_LEFT=$2; [[ $1 == ok ]]; }
eval "$(declare -f archive_clips | sed 's/\$1/$fake_result/g; s/\$2/$fake_left/g')"
fake_result=ok fake_left=0
run_archive_cycle
[[ $(cat "$work/last.json") == '{"result":"ok","finished_unix":'*',"files_archived":312,"files_left":0}' ]]
reachable=0 during_sleep=reconnect
wait_for_archive_to_be_reachable
[[ $(state) == "away False ok T 312 0" ]] || { state; exit 1; }
fake_result=failed fake_left=5 during_sleep=''
run_archive_cycle
wait_after_archive_cycle
[[ $(state) == "retry True failed copy_failed T 312 5" ]] || { state; exit 1; }
# Failing before it got to the clips does not repeat the old numbers.
archive_clips() { return 1; }
run_archive_cycle
[[ $(cat "$work/last.json") == '{"result":"failed","reason":"prepare_failed","finished_unix":'*',"files_archived":0,"files_left":null}' ]]
ARCHIVE_DEST_FULL=1 during_sleep=manual
wait_after_archive_cycle
[[ $(state) == "full False failed prepare_failed T 0 None" ]] || { state; exit 1; }
# Why it failed. The real pipeline: the share does not open, or the server went
# out of reach, at the start or during the copy.
reason() { sed -nE 's/.*"reason":"([a-z_]+)".*/\1/p' "$work/last.json"; }
eval "$pipeline_source"
reset
archive_run_command() { return 1; }
run_archive_cycle
[[ $(reason) == connect_failed ]] || { reason; exit 1; }
reachable=0
run_archive_cycle
[[ $(reason) == link_lost ]] || { reason; exit 1; }
archive_run_command() { return 0; }
write_device_status() { :; }
has_cam_disk() { :; }
usb_gadget_is_active() { :; }
clear_archive_status() { :; }
printf '#!/bin/bash\n' > "$work/bin/send-live-activity"
chmod +x "$work/bin/send-live-activity"
archive_teslacam_clips() { ARCHIVE_LAST_END=$((${ARCHIVE_LAST_END:-0} + 1)) ARCHIVE_LAST_RESULT=$copy_result ARCHIVE_DEST_FULL=$copy_full; [[ $copy_result == ok ]]; }
copy_result=failed copy_full=0
run_archive_cycle
[[ $(reason) == link_lost ]] || { reason; exit 1; }
copy_full=1
run_archive_cycle
[[ $(reason) == full ]] || { reason; exit 1; }
# Everything was copied before the car left: that archive went well.
copy_result=ok copy_full=0
run_archive_cycle
[[ $(cat "$work/last.json") == '{"result":"ok","finished_unix":'* ]] || { cat "$work/last.json"; exit 1; }
# A cut by a Wi-Fi switch, and the reason of an earlier cycle is not kept.
archive_clips() { ARCHIVE_LINK_SWITCH_FAILED=1; return 1; }
run_archive_cycle
[[ $(reason) == link_switch ]] || { reason; exit 1; }
archive_clips() { return 1; }
run_archive_cycle
[[ $(reason) == prepare_failed ]] || { reason; exit 1; }
# After a restart the last result comes from storage; a broken file is no result.
ARCHIVE_STATE_LAST="" ARCHIVE_STATE_NOW=""
archive_state_note starting
[[ $(state) == "starting False failed prepare_failed T 0 None" ]]
echo '{"result":' > "$work/last.json"
ARCHIVE_STATE_LAST="" ARCHIVE_STATE_NOW=""
archive_state_note starting
[[ $(state) == "starting False" ]]
# The same wait is written once.
rm -f "$work/state.json"
archive_state_note starting
[[ ! -e "$work/state.json" ]]
# A place that can't be written never stops the loop.
(set -eu; ARCHIVE_STATE_FILE=/nonexistent/a ARCHIVE_STATE_LAST_FILE=/nonexistent/b ARCHIVE_STATE_LAST=""; archive_state_note away; archive_state_result x; archive_state_note home) 2> "$work/err"
[[ ! -s "$work/err" ]]
# No archive set up: nothing to show.
echo '{}' > "$work/state.json"
ARCHIVE_SYSTEM=none archive_state_note home
[[ ! -e "$work/state.json" ]]
reset
switch_cut=0

# While the server answers it is asked every 5 s, not every second; the marker
# file is still looked at every second.
eval "$(awk '/^function wait_for_archive_to_be_unreachable/ {k=1} k {print} k && /^}/ {exit}' "$root/run/archiveloop" |
  sed "s@/tmp/archive_is_unreachable@$work/archive_is_unreachable@g")"
retry() { "$@"; }
probes=0
archive_is_reachable() { probes=$((probes + 1)); [[ $reachable == 1 ]]; }
for wait in wait_for_archive_to_be_unreachable wait_for_departure_or_manual_sync; do
  reset
  probes=0
  sleep() { slept=$((slept + $1)); [[ $slept -lt 63 ]] || touch "$work/archive_is_unreachable"; }
  $wait
  [[ $slept == 63 && $probes == 13 ]] || { echo "FAIL: $wait asked $probes times in $slept s"; exit 1; }
done

echo 'PASS: failed transfers retry with capped backoff, brief Wi-Fi drops keep retries quiet, a full archive server pauses retries; success, cancellation, departure, manual sync and Travel Mode retain their behavior; a link switch retries in 10 s quietly'
