#!/usr/bin/env bash
# awake_start/awake_stop run under `bash -eu`: a Tessie or TeslaFi curl that
# fails (no answer, DNS or Wi-Fi blink) must be handled as HTTP 000 (retried
# and reported), never kill the keep-awake loop or the script through errexit.
# Checks the real run/awake_start and run/awake_stop.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail=0
bad() { echo "FAIL: $*"; fail=1; }

# 1. Every `http_response=$(curl ...)` command ends with `|| http_response=000`.
for f in "$repo/run/awake_start" "$repo/run/awake_stop"; do
  awk -v f="$(basename "$f")" '
    /http_response=\$\(curl/ { open=1; start=NR }
    open && !/\\$/ {
      if ($0 !~ /\|\| http_response=000$/) print f ":" start ": curl failure not handled"
      open=0
    }' "$f" > "$tmp/unhandled"
  if [ -s "$tmp/unhandled" ]; then bad "$(cat "$tmp/unhandled")"; fi
done

# 2. The real Tessie keep-awake loop under errexit: curl times out on every
#    attempt, yet the loop retries 3 times and sends the failure push.
awk '/^  function nudge \{/{k=1} k{print} k&&/^  }$/{exit}' "$repo/run/awake_start" > "$tmp/nudge.sh"
[ -s "$tmp/nudge.sh" ] || bad "nudge not found in awake_start"
sed -i "s#/root/bin/send-push-message#push_stub#" "$tmp/nudge.sh"
cat > "$tmp/run.sh" <<SCRIPT
log() { echo "log: \$*" >> "$tmp/out"; }
push_stub() { echo "push: \$*" >> "$tmp/out"; }
curl() { printf 000; return 28; }
sleep() { :; }
nudge_label() { echo test; }
ble_is_enabled() { return 1; }
TESSIE_API_TOKEN=token TESSIE_VIN=VIN
source "$tmp/nudge.sh"
nudge
echo "nudge returned" >> "$tmp/out"
SCRIPT
: > "$tmp/out"
bash -eu "$tmp/run.sh" || bad "the keep-awake loop exited with status $? on a curl failure"
grep -q 'No answer from Tessie within 100 s' "$tmp/out" || bad "a timed-out Tessie wake was not reported as 000"
[ "$(grep -c 'Tessie: Failed to wake the car (000)' "$tmp/out")" = 3 ] || bad "expected 3 attempts: $(cat "$tmp/out")"
grep -q '^push: .*Tessie: Keep awake failed (attempt 3/3)' "$tmp/out" || bad "no failure push after 3 attempts"
grep -q '^nudge returned$' "$tmp/out" || bad "nudge did not return normally"

[ "$fail" -eq 0 ] && echo "keep-awake curl failure: ok"
exit "$fail"
