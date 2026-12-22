#!/usr/bin/env bash
# Keep-awake for 24-hour footage: no charge-port-close, Sentry held on, the
# car's refusals reported as refusals. Checks the real run/awake_start and
# run/awake_stop.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
start="$repo/run/awake_start"
stop="$repo/run/awake_stop"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail=0
bad() { echo "FAIL: $*"; fail=1; }

# 1. Keep-awake never closes the charge port (BLE or Tessie).
for f in "$start" "$stop"; do
  grep -nE 'sentryusb-ble-action charge-port-close|close_charge_port' "$f" && bad "$(basename "$f") sends charge-port-close"
done

# 2. The hold flag path matches the sampler's.
flag=$(sed -n 's/^ *SENTRY_HOLD_FLAG="\(.*\)"$/\1/p' "$start")
rust=$(sed -n 's/^pub const SENTRY_HOLD_FLAG: &str = "\(.*\)";$/\1/p' "$repo/crates/tesla_telemetry/src/lock.rs")
if [ -z "$flag" ] || [ "$flag" != "$rust" ]; then bad "SENTRY_HOLD_FLAG '$flag' != lock.rs '$rust'"; fi
grep -q "rm -f $rust" "$stop" || bad "awake_stop doesn't remove $rust"

# 3. awake_start writes the hold flag before the first sentry-on; awake_stop
#    removes it before sentry-off (so the sampler can't turn Sentry back on).
line_of() { grep -nF -- "$2" "$1" | head -1 | cut -d: -f1; }
# shellcheck disable=SC2016 # the literal script text is matched
touch_at=$(line_of "$start" 'touch "$SENTRY_HOLD_FLAG"')
on_at=$(line_of "$start" 'sentryusb-ble-action sentry-on')
if [ -z "$touch_at" ] || [ -z "$on_at" ] || [ "$touch_at" -ge "$on_at" ]; then bad "awake_start: hold flag not written before sentry-on"; fi
rm_at=$(line_of "$stop" "rm -f $rust")
off_at=$(line_of "$stop" 'sentryusb-ble-action sentry-off')
if [ -z "$rm_at" ] || [ -z "$off_at" ] || [ "$rm_at" -ge "$off_at" ]; then bad "awake_stop: hold flag not removed before sentry-off"; fi

# 3b. Sentry Mate's hold (a remote sentry-off): keep-awake runs as case 3 and
#     never touches the flag or sends sentry-on while the hold file exists.
hold=$(sed -n 's/^ *CARLINK_SENTRY_HOLD="\(.*\)"$/\1/p' "$start")
[ "$hold" = "/mutable/sentry-mate-control/sentry-hold" ] || bad "CARLINK_SENTRY_HOLD is '$hold'"
sed -n '/^  function effective_sentry_case {/,/^  }/p' "$start" > "$tmp/case.sh"
[ -s "$tmp/case.sh" ] || bad "effective_sentry_case not found"
# shellcheck disable=SC1091
source "$tmp/case.sh"
touch "$tmp/hold"
[ "$(effective_sentry_case 1 "$tmp/hold")" = 3 ] || bad "case 1 with the hold is not 3"
[ "$(effective_sentry_case 2 "$tmp/hold")" = 3 ] || bad "case 2 with the hold is not 3"
[ "$(effective_sentry_case 3 "$tmp/hold")" = 3 ] || bad "case 3 changed"
[ "$(effective_sentry_case 2 "$tmp/no-hold")" = 2 ] || bad "case 2 without the hold changed"
# shellcheck disable=SC2016 # the literal script text is matched
grep -q 'case "${sentry_case}" in' "$start" || bad "awake_start does not switch on the held case"
grep -q 'Sentry Mode stays off: Sentry Mate hold' "$start" || bad "awake_start does not log the hold"
# 3c. A case 3 forced by the hold sends no "SENTRY_CASE=3 is best effort" warning
#     and writes no marker (the owner did not choose case 3).
# shellcheck disable=SC2016 # the literal script text is matched
grep -q 'if \[ "$sentry_held" = 0 \] && \[\[ -n "${TESLA_BLE_VIN:+x}" \]\]' "$start" || bad "the case-3 warning is not skipped under the hold"
held_at=$(line_of "$start" 'sentry_held=1')
warn_at=$(line_of "$start" 'case3_marker="/mutable/sentryusb-ble-case3-warned"')
if [ -z "$held_at" ] || [ -z "$warn_at" ] || [ "$held_at" -ge "$warn_at" ]; then bad "sentry_held is not set before the case-3 warning"; fi

# 4. The car's refusal reason is read from the helper's output.
sed -n '/^  function ble_refusal_reason {/,/^  }/p' "$start" > "$tmp/fn.sh"
[ -s "$tmp/fn.sh" ] || bad "ble_refusal_reason not found"
# shellcheck disable=SC1091
source "$tmp/fn.sh"
got=$(ble_refusal_reason $'ERROR daemon refused action: car refused the command: low battery\nmore')
[ "$got" = "low battery" ] || bad "refusal reason: got '$got'"
got=$(ble_refusal_reason "ERROR BLE action timed out after 60s")
[ -z "$got" ] || bad "timeout read as a refusal: '$got'"

# 5. sentry-on/sentry-off success is only logged as "car confirmed".
grep -q 'Sentry Mode enabled (car confirmed)' "$start" || bad "awake_start sentry-on success text"
# shellcheck disable=SC2016 # the literal script text is matched
grep -q 'car refused Sentry Mode on: \$ble_reason' "$start" || bad "awake_start doesn't log the refusal"
grep -q 'car refused Sentry Mode off' "$stop" || bad "awake_stop doesn't log the refusal"

# 6. The no-daemon hold loop rate-limits its pushes like the sampler and
#    backs off: refusals once per reason (10/20/40/60 min waits), failures
#    from the third in a row at most every 10 min (30..300 s waits). Run
#    against a fake helper, clock and sleep.
mkdir -p "$tmp/bin"
sed -n '/^  function sentry_hold_loop {/,/^  }/p' "$start" \
  | sed "s|/root/bin/|$tmp/bin/|g" > "$tmp/loop.sh"
[ -s "$tmp/loop.sh" ] || bad "sentry_hold_loop not found"
cat > "$tmp/bin/send-push-message" <<'PUSH'
#!/bin/bash
echo "$2" >> "$PUSHES"
PUSH
cat > "$tmp/bin/sentryusb-ble-action" <<'HELPER'
#!/bin/bash
n=$(cat "$CALLS" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "$CALLS"
reply=$(sed -n "${n}p" "$SCRIPT")
case "$reply" in
  ok) echo Enabled ;;
  refuse:*) echo "ERROR car refused the command: ${reply#refuse:}" >&2; exit 4 ;;
  *) echo "ERROR BLE action timed out after 60s" >&2; exit 3 ;;
esac
HELPER
chmod +x "$tmp/bin/"*
run_loop() { # $1: one reply per call; prints the sleeps
  printf '%s\n' "$@" > "$tmp/script"
  : > "$tmp/pushes"; rm -f "$tmp/calls" "$tmp/sleeps"; echo 0 > "$tmp/clock"
  # shellcheck disable=SC2317 # the stubs are called by the sourced loop
  (
    export PUSHES="$tmp/pushes" CALLS="$tmp/calls" SCRIPT="$tmp/script"
    SENTRY_HOLD_FLAG="$tmp/flag"; touch "$SENTRY_HOLD_FLAG"
    total=$#
    log() { :; }
    nudge_label() { echo test; }
    date() { cat "$tmp/clock"; }
    sleep() {
      echo "$1" >> "$tmp/sleeps"
      echo $(( $(cat "$tmp/clock") + $1 )) > "$tmp/clock"
      [ "$(cat "$tmp/calls")" -ge "$total" ] && rm -f "$SENTRY_HOLD_FLAG"
      return 0
    }
    sed -n '/^  function ble_refusal_reason {/,/^  }/p' "$start" > "$tmp/fn2.sh"
    # shellcheck disable=SC1091
    source "$tmp/fn2.sh"
    # shellcheck disable=SC1091
    source "$tmp/loop.sh"
    sentry_hold_loop
  )
  tr '\n' ' ' < "$tmp/sleeps"
}
got=$(run_loop refuse:low refuse:low refuse:low refuse:low refuse:low refuse:camp ok refuse:low)
[ "$got" = "600 1200 2400 4800 4800 600 120 600 " ] && bad "refusal waits are not capped: $got"
[ "$got" = "600 1200 2400 3600 3600 3600 120 600 " ] || bad "refusal waits: got '$got'"
pushes=$(grep -c "refused" "$tmp/pushes" || true)
[ "$pushes" = 3 ] || bad "refusal pushes: want 3 (low, camp, low after Sentry held), got $pushes"
got=$(run_loop x x x x x x x x)
[ "$got" = "30 60 120 240 300 300 300 300 " ] || bad "failure waits: got '$got'"
# Fails 3..8 come at t=90, 210, 450, 750, 1050, 1350 s: pushes at the 3rd
# (t=90), then only once 600 s have passed (t=750, t=1350).
pushes=$(grep -c "Keep awake failed" "$tmp/pushes" || true)
[ "$pushes" = 3 ] || bad "failure pushes: want 3, got $pushes"

# 7. awake_stop stops the loop with its children before sentry-off, and the
#    tree kill really takes the running helper down.
stop_at=$(line_of "$stop" 'stop_keep_awake_task /tmp/keep_awake_nudge_pid')
if [ -z "$stop_at" ] || [ "$stop_at" -ge "$off_at" ]; then bad "awake_stop: hold loop not stopped before sentry-off"; fi
sed -n '/^function stop_keep_awake_task {/,/^}/p' "$stop" > "$tmp/stop.sh"
[ -s "$tmp/stop.sh" ] || bad "stop_keep_awake_task not found in awake_stop"
# shellcheck disable=SC1091
source "$tmp/stop.sh"
# shellcheck disable=SC2016 # expanded by the child shell
bash -c 'while true; do out=$(sleep 300; echo x); done' &
loop_pid=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
  child=$(pgrep -P "$loop_pid" | head -1 || true)
  [ -n "$child" ] && break
  sleep 0.2
done
echo "$loop_pid" > "$tmp/pid"
stop_keep_awake_task "$tmp/pid"
wait "$loop_pid" 2>/dev/null || true
running() { local st; st=$(ps -o stat= -p "$1" 2>/dev/null || true); [ -n "$st" ] && [ "${st#Z}" = "$st" ]; }
running "$loop_pid" && bad "loop still running"
[ -n "$child" ] && running "$child" && bad "loop's child still running"
[ -e "$tmp/pid" ] && bad "pid file not removed"

# 8. Every sentry-off releases the hold, also on the direct-BLE path (the
#    helper does it before choosing IPC or direct), and sentry-ensure
#    re-checks the flag before it sends.
helper="$repo/crates/tesla_ble/src/bin/sentryusb_ble_action.rs"
rel_at=$(line_of "$helper" 'command::release_sentry_hold_at(')
ipc_at=$(line_of "$helper" 'match try_via_ipc(verb.as_str())')
if [ -z "$rel_at" ] || [ -z "$ipc_at" ] || [ "$rel_at" -ge "$ipc_at" ]; then bad "sentry-off doesn't release the hold before dispatch"; fi
# (Piece 3: the re-check also covers Sentry Mate's hold, sentry_ensure_stop.)
grep -q 'Path::new(SENTRY_HOLD_FLAG).exists(),' "$repo/crates/tesla_ble/src/command.rs" || bad "sentry-ensure doesn't re-check the hold flag"
grep -q 'if let Some(stop) = sentry_ensure_stop(' "$repo/crates/tesla_ble/src/command.rs" || bad "sentry-ensure doesn't stop on a hold"

# 9. A session the web server started leaves Sentry on when it was on before or
#    nobody knows, and away from home; an archive's stop always turns it off.
{
  sed -n '/^  function gate_sentry_state {/,/^  }/p; /^  function tessie_sentry_state {/,/^  }/p; /^  function note_sentry_before {/,/^  }/p' "$start"
  sed -n '/^  function car_sentry_state {/,/^  }/p' "$start" | sed 's/^  function car_sentry_state/function real_car_sentry_state/'
  sed -n '/^at_home() {/,/^}/p; /^sentry_stays_on() {/,/^}/p' "$stop" | sed "s|/root/bin/|$tmp/bin/|g"
} > "$tmp/web.sh"
# shellcheck disable=SC1091
source "$tmp/web.sh"
gate="$tmp/gate"
gate_is() { printf 'sentry_mode=%s\n%supdated=%s\n' "$1" "${3:-}" "$(($(date +%s) - $2))" > "$gate"; }
reads() { local got; got=$(gate_sentry_state "$gate"); [ "$got" = "$1" ] || bad "$2: read as '$got'"; }
for on in Armed Idle Aware; do gate_is "$on" 10; reads on "Sentry $on"; done
gate_is Off 10; reads off "Sentry Off"
gate_is unknown 10; reads unknown "Sentry unknown"
gate_is Armed 700; reads unknown "an old reading"
gate_is Off 700; reads unknown "an old Off"
gate_is Off 10 $'sentry_mode_stale=true\n'; reads unknown "a stale reading"
rm "$gate"; reads unknown "no reading"
tessie() { printf '{"state":"online","vehicle_state":{"sentry_mode":%s,"timestamp":%s000}}' "$1" "$(($(date +%s) - $2))" | tessie_sentry_state; }
[ "$(tessie true 5000)" = on ] || bad "Tessie: Sentry on not seen"
[ "$(tessie false 10)" = off ] || bad "Tessie: Sentry off not seen"
[ "$(tessie false 5000)" = unknown ] || bad "Tessie: an old Off was used"
for reply in '' '{"error":"x"}' 'not json' '{"vehicle_state":{}}'; do
  got=$(tessie_sentry_state <<< "$reply"); [ "${got:-unknown}" = unknown ] || bad "Tessie: '$reply' not unknown"
done
# shellcheck disable=SC2317 # called by real_car_sentry_state
( gate_sentry_state() { echo "$gate_says"; }
  curl() { echo asked >> "$tmp/asked"; [ "$net" = up ] && printf '{"vehicle_state":{"sentry_mode":true}}'; }
  set -e
  export TESSIE_API_TOKEN=t TESSIE_VIN=v
  net=up gate_says=off; [ "$(real_car_sentry_state)" = off ] && [ ! -e "$tmp/asked" ]
  gate_says=unknown; [ "$(real_car_sentry_state)" = on ]
  net=down; [ "$(real_car_sentry_state)" = unknown ]
  unset TESSIE_API_TOKEN; net=up; [ "$(real_car_sentry_state)" = unknown ]
) || bad "the car's Sentry state is not read from Tessie when Bluetooth has none"
# shellcheck disable=SC2034 # used by note_sentry_before
SENTRY_BEFORE_FILE="$tmp/before"
# shellcheck disable=SC2317 # called by note_sentry_before
car_sentry_state() { echo "$car"; }
for car in on off unknown; do
  rm -f "$tmp/before"; KEEP_AWAKE_WEB=1 note_sentry_before
  [ "$(cat "$tmp/before")" = "$car" ] || bad "Sentry $car before the session not noted"
done
echo off > "$tmp/before"; car=on; KEEP_AWAKE_WEB=1 note_sentry_before
[ "$(cat "$tmp/before")" = off ] || bad "keep-awake's own Sentry taken for the owner's"
[ -e "$tmp/before.new" ] && bad "a temporary note left behind"
echo on > "$tmp/before"; note_sentry_before
[ "$(cat "$tmp/before")" = archive ] || bad "an archive's keep-awake would leave Sentry on"
# shellcheck disable=SC2016 # expanded when it runs
printf '#!/bin/bash\n[ "$1" = nas ]\n' > "$tmp/bin/archive-is-reachable.sh"; chmod +x "$tmp/bin/archive-is-reachable.sh"
home_is() { local rc=0; at_home || rc=$?; [ "$rc" = "$1" ]; }
ARCHIVE_SERVER=nas home_is 0 || bad "home not recognised"
ARCHIVE_SERVER='' RSYNC_SERVER=nas home_is 0 || bad "home not recognised (rsync)"
ARCHIVE_SERVER=gone home_is 1 || bad "an unreachable server counts as home"
ARCHIVE_SERVER='' RSYNC_SERVER='' home_is 2 || bad "no server says where the car is"
ARCHIVE_SYSTEM=rclone ARCHIVE_SERVER=nas home_is 2 || bad "a cloud archive says where the car is"

# The whole awake_stop, with the car's and the webhook's commands recorded.
sed "s|/tmp/|$tmp/run/|g; s|/root/bin/|$tmp/bin/|g; s|/root/sentryusb.conf|$tmp/conf|g" "$stop" > "$tmp/awake_stop"
mkdir -p "$tmp/run" "$tmp/fake"
# shellcheck disable=SC2016 # expanded when they run
{
  printf '#!/bin/bash\necho "$1" >> "%s/sent"\n' "$tmp" > "$tmp/bin/sentryusb-ble-action"
  printf '#!/bin/bash\nwhile [ $# -gt 0 ]; do [ "$1" != -d ] || echo "$2" >> "%s/sent"; shift; done\nprintf 200\n' "$tmp" > "$tmp/fake/curl"
}
printf '#!/bin/bash\nexit 0\n' > "$tmp/fake/systemctl"
chmod +x "$tmp/bin/sentryusb-ble-action" "$tmp/fake/curl" "$tmp/fake/systemctl"
log() { echo "$*" >> "$tmp/stop.log"; }
export -f log
export tmp
# ends <note> <what the car or webhook gets> <why> [VAR=value...]
ends() {
  local note=$1 want=$2 why=$3 got; shift 3
  rm -f "$tmp/sent"; : > "$tmp/stop.log"
  echo "$note" > "$tmp/run/keep_awake_sentry_before"
  env -u TESSIE_API_TOKEN -u TESLAFI_API_TOKEN PATH="$tmp/fake:$PATH" SENTRY_CASE=1 KEEP_AWAKE_WEB=1 "$@" bash "$tmp/awake_stop" || bad "$why: awake_stop failed"
  got=$(cat "$tmp/sent" 2>/dev/null || true)
  [ "$got" = "$want" ] || bad "$why: sent '$got', not '$want'"
  [ ! -e "$tmp/run/keep_awake_sentry_before" ] || bad "$why: the note outlives its session"
}
echo 'export BLE_KEEP_AWAKE_ENABLED=yes' > "$tmp/conf"
ble=(TESLA_BLE_VIN=v)
ends off sentry-off "web session at home" "${ble[@]}" ARCHIVE_SERVER=nas
ends on "" "Sentry was on before" "${ble[@]}" ARCHIVE_SERVER=nas
ends unknown "" "nobody knows whether Sentry was on" "${ble[@]}" ARCHIVE_SERVER=nas
ends off "" "web session away" "${ble[@]}" ARCHIVE_SERVER=gone
ends archive "" "drive processing that ends away" "${ble[@]}" ARCHIVE_SERVER=gone
ends off "" "no archive server" "${ble[@]}"
grep -q "can't tell whether the car is there" "$tmp/stop.log" || bad "the log gives a wrong reason: $(cat "$tmp/stop.log")"
ends archive sentry-off "drive processing after a cloud archive" "${ble[@]}" ARCHIVE_SYSTEM=rclone
ends on sentry-off "an archive's own stop" "${ble[@]}" KEEP_AWAKE_WEB=0
hook=(KEEP_AWAKE_WEBHOOK_URL=http://192.0.2.1/hook)
ends off '{"awake_command":"stop"}' "webhook at home" "${hook[@]}" ARCHIVE_SERVER=nas
ends off '{"awake_command":"stop","leave_sentry_on":true}' "webhook without an archive server" "${hook[@]}"
ends unknown '{"awake_command":"stop","leave_sentry_on":true}' "webhook, Sentry not known" "${hook[@]}" ARCHIVE_SERVER=nas
ends on '{"awake_command":"stop"}' "webhook, an archive's own stop" "${hook[@]}" KEEP_AWAKE_WEB=0
grep -q 'export KEEP_AWAKE_WEB=1' "$repo/crates/api/src/drives_handler.rs" || bad "the server doesn't mark its sessions"

[ "$fail" -eq 0 ] && echo "keep-awake sentry hold: ok"
exit "$fail"
