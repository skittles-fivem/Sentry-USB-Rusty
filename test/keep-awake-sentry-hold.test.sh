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

# 9. A session the web server started leaves Sentry on when it was on before,
#    and away from home; an archive's stop always turns it off.
{
  sed -n '/^  function car_sentry_is_on {/,/^  }/p; /^  function note_sentry_before {/,/^  }/p' "$start"
  sed -n '/^at_home() {/,/^}/p' "$stop" | sed "s|/root/bin/|$tmp/bin/|g"
} > "$tmp/web.sh"
# shellcheck disable=SC1091
source "$tmp/web.sh"
gate="$tmp/gate"
gate_is() { printf 'sentry_mode=%s\n%supdated=%s\n' "$1" "${3:-}" "$(($(date +%s) - $2))" > "$gate"; }
for on in Armed Idle Aware; do gate_is "$on" 10; car_sentry_is_on "$gate" || bad "Sentry $on not seen as on"; done
gate_is Off 10; car_sentry_is_on "$gate" && bad "Sentry Off seen as on"
gate_is unknown 10; car_sentry_is_on "$gate" && bad "Sentry unknown seen as on"
gate_is Armed 700; car_sentry_is_on "$gate" && bad "an old reading was used"
gate_is Armed 10 $'sentry_mode_stale=true\n'; car_sentry_is_on "$gate" && bad "a stale reading was used"
rm "$gate"; car_sentry_is_on "$gate" && bad "no reading seen as on"
SENTRY_BEFORE_FILE="$tmp/before"
# shellcheck disable=SC2317 # called by note_sentry_before
car_sentry_is_on() { [ "$car_on" = 1 ]; }
car_on=1; KEEP_AWAKE_WEB=1 note_sentry_before
[ "$(cat "$tmp/before")" = on ] || bad "Sentry on before the session not noted"
car_on=0; rm "$tmp/before"; KEEP_AWAKE_WEB=1 note_sentry_before
car_on=1; KEEP_AWAKE_WEB=1 note_sentry_before
[ "$(cat "$tmp/before")" = off ] || bad "keep-awake's own Sentry taken for the owner's"
echo on > "$tmp/before"; note_sentry_before
[ "$(cat "$tmp/before")" = off ] || bad "an archive's keep-awake would leave Sentry on"
# shellcheck disable=SC2016 # expanded when it runs
printf '#!/bin/bash\n[ "$1" = nas ]\n' > "$tmp/bin/archive-is-reachable.sh"; chmod +x "$tmp/bin/archive-is-reachable.sh"
ARCHIVE_SERVER=nas at_home || bad "home not recognised"
ARCHIVE_SERVER='' RSYNC_SERVER=nas at_home || bad "home not recognised (rsync)"
ARCHIVE_SERVER=gone at_home && bad "an unreachable server counts as home"
ARCHIVE_SERVER='' RSYNC_SERVER='' at_home && bad "no server counts as home"
ARCHIVE_SYSTEM=rclone ARCHIVE_SERVER=nas at_home && bad "a cloud archive counts as home"
# The decision itself, in the real order: note read and removed, then the
# Sentry-off chain with everything after these checks replaced.
{
  sed -n '/^    sentry_was_on=0$/,/^    rm -f \/tmp\/keep_awake_sentry_before$/p' "$stop"
  sed -n '/^    elif \[ "$sentry_was_on" = 1 \]$/,/^    elif \[\[ .*TESLAFI/p' "$stop" | sed '1s/elif/if/; $d'
  echo '    else echo sentry-off; fi'
} | sed "s|/tmp/keep_awake_sentry_before|$tmp/before|g" > "$tmp/decide.sh"
# shellcheck disable=SC2317,SC1091 # used by the sourced lines
decide() { ( set +e; log() { :; }; at_home() { [ "$home" = 1 ]; }; source "$tmp/decide.sh" ); }
echo off > "$tmp/before"
[ "$(home=1 KEEP_AWAKE_WEB=1 decide)" = sentry-off ] || bad "web session at home: Sentry not turned off"
[ -e "$tmp/before" ] && bad "the note outlives its session"
[ -z "$(home=0 KEEP_AWAKE_WEB=1 decide)" ] || bad "web session away: Sentry turned off"
echo on > "$tmp/before"
[ -z "$(home=1 KEEP_AWAKE_WEB=1 decide)" ] || bad "Sentry was on before: turned off"
echo on > "$tmp/before"
[ "$(home=0 decide)" = sentry-off ] || bad "an archive's stop no longer turns Sentry off"
grep -q 'export KEEP_AWAKE_WEB=1' "$repo/crates/api/src/drives_handler.rs" || bad "the server doesn't mark its sessions"

[ "$fail" -eq 0 ] && echo "keep-awake sentry hold: ok"
exit "$fail"
