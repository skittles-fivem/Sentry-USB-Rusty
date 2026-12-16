#!/usr/bin/env bash
# The stuck-Pi recovery outside the Rust program: the archive loop's heartbeat
# and holds, the service installed by setup and by the update patch. Stubbed
# tools and fake folders; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

# ── run/archiveloop ──
loop=$root/run/archiveloop
for fn in loop_heartbeat health_hold health_unhold; do
    src=$(awk -v f="$fn" '$0 ~ "^function " f " " {keep=1} keep {print} keep && /^}/ {exit}' "$loop")
    [ -n "$src" ] || fail "$fn not found in run/archiveloop"
    eval "$src"
done
grep -qx 'loop_heartbeat &' "$loop" || fail "the heartbeat is never started"
# It must not wait for the storage: a Pi without its drive is not a stuck one.
[ "$(grep -nx 'loop_heartbeat &' "$loop" | cut -d: -f1)" -lt "$(grep -nx 'wait_for_usb_storage' "$loop" | cut -d: -f1)" ] \
    || fail "the heartbeat starts only after the storage wait"
# The file the program reads.
grep -q '^LOOP_ALIVE_FILE=.*:-/run/sentryusb-archiveloop.alive}$' "$loop" || fail "heartbeat path"
grep -q '"/run/sentryusb-archiveloop.alive"' "$root/crates/sentryusb/src/stuck_guard.rs" || fail "heartbeat path in the program"
grep -q '^HEALTH_HOLD_DIR=.*:-/run/sentryusb-health-hold}$' "$loop" || fail "hold path"
grep -q '"/run/sentryusb-health-hold"' "$root/crates/config/src/health_hold.rs" || fail "hold path in the program"

# touch and sleep are separate programs, so a heartbeat shows they still start.
bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; : > "$calls"
real_sleep=$(command -v sleep)
cat > "$bin/sleep" <<STUB
#!/bin/sh
echo "sleep \$*" >> "$calls"
exec $real_sleep 0.05
STUB
chmod +x "$bin/sleep"
LOOP_ALIVE_FILE=$scratch/alive
( PATH="$bin:$PATH" loop_heartbeat ) &
beat=$!
for _ in $(seq 100); do [ "$(grep -c '^sleep 30$' "$calls")" -ge 3 ] && break; "$real_sleep" 0.05; done
[ -e "$LOOP_ALIVE_FILE" ] || fail "no heartbeat file"
rm -f "$LOOP_ALIVE_FILE"
for _ in $(seq 100); do [ -e "$LOOP_ALIVE_FILE" ] && break; "$real_sleep" 0.05; done
[ -e "$LOOP_ALIVE_FILE" ] || fail "the heartbeat stopped"
kill "$beat" 2>/dev/null || true
wait "$beat" 2>/dev/null || true

HEALTH_HOLD_DIR=$scratch/holds
read -r up _ < /proc/uptime
health_hold fsck 600
until=$(cat "$HEALTH_HOLD_DIR/fsck")
[ "$until" -ge $(( ${up%%.*} + 600 )) ] && [ "$until" -le $(( ${up%%.*} + 660 )) ] || fail "hold ends at $until, up $up"
health_unhold fsck
[ -z "$(ls -A "$HEALTH_HOLD_DIR")" ] || fail "the hold stayed"
: > "$scratch/file"; HEALTH_HOLD_DIR=$scratch/file/no
health_hold fsck 600 || fail "a hold that can't be written failed the caller"
health_unhold fsck || fail "ending it failed the caller"
[ "$(grep -c 'health_hold fsck 600' "$loop")" = 2 ] && [ "$(grep -c 'health_unhold fsck' "$loop")" = 4 ] || fail "holds around the image checks"

# ── The unit ──
python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" "$root/setup/pi/setup-sentryusb" "$scratch/setup-unit" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
parts = []
for name in ['with_root_rw', 'write_text_file', 'apply_stuck_guard', '_stuck_guard_write']:
    match = re.search(r'^' + name + r'\(\) \{.*?^\}', source, re.M | re.S)
    assert match, name + ' is missing'
    parts.append(match[0])
patch = '\n'.join(parts) + '\n'
assert '\nrun_patch apply_stuck_guard\n' in source, 'the patch is not in the run list'
assert 'systemctl start' not in patch and 'systemctl restart' not in patch, 'started in the middle of an update'
open(sys.argv[2], 'w').write(patch)
setup = open(sys.argv[3]).read()
unit = re.search(r"sentryusb-stuck-guard\.service << 'EOF'\n(.*?)^EOF$", setup, re.M | re.S)
assert unit, 'setup-sentryusb does not install the service'
assert '\ninstall_stuck_guard_service\n' in setup, 'setup-sentryusb never calls it'
open(sys.argv[4], 'w').write(unit[1])
PY

cat > "$bin/findmnt" <<'STUB'
#!/bin/sh
echo "ro,noatime"
STUB
cat > "$bin/mount" <<STUB
#!/bin/sh
echo "mount \$*" >> "$calls"
STUB
cat > "$bin/sync" <<STUB
#!/bin/sh
echo "sync \$*" >> "$calls"
STUB
cat > "$bin/systemctl" <<STUB
#!/bin/sh
echo "systemctl \$*" >> "$calls"
[ "\$1" != enable ] || [ ! -e "$scratch/enable-fails" ]
STUB
chmod +x "$bin"/*
export PATH="$bin:$PATH"
log() { echo "[patches] $1"; }
warn() { echo "[patches] $1" >&2; }
err() { echo "[patches] ERROR $1" >&2; }
source "$scratch/patch.sh"
export SENTRYUSB_SYSTEMD_DIR=$scratch/systemd SENTRYUSB_PROGRAM=$scratch/sentryusb
mkdir -p "$SENTRYUSB_SYSTEMD_DIR"
unit=$SENTRYUSB_SYSTEMD_DIR/sentryusb-stuck-guard.service
program() { printf '#!/bin/sh\necho "  status-led-restore  x"\necho "  %s  x"\n' "$1" > "$SENTRYUSB_PROGRAM"; chmod +x "$SENTRYUSB_PROGRAM"; }

# 1. No program, or one without the command: nothing happens.
: > "$calls"
apply_stuck_guard | grep -q "doesn't have it yet" || fail "no program"
program gadget
apply_stuck_guard | grep -q "doesn't have it yet" || fail "old program"
[ ! -e "$unit" ] && [ ! -s "$calls" ] || fail "an old program got the service"

# 2. Installed and enabled, not started; root unlocked and locked again.
program stuck-guard
apply_stuck_guard | grep -q 'runs from the next boot' || fail "not installed"
cmp "$unit" "$scratch/setup-unit" || fail "setup and the patch write different services"
[ "$(cat "$calls")" = "$(printf '%s\n' 'mount -o remount,rw /' 'systemctl enable sentryusb-stuck-guard.service' 'sync -f /' 'mount -o remount,ro /' 'systemctl daemon-reload')" ] \
    || fail "steps: $(cat "$calls")"
grep -qx 'ExecStart=/opt/sentryusb/sentryusb stuck-guard' "$unit" || fail "ExecStart"
! grep -qE 'FailureAction|StartLimitAction|DefaultDependencies' "$unit" || fail "a failing guard must never restart the Pi"

# 3. Again: no change, root left alone.
: > "$calls"
apply_stuck_guard | grep -q 'already current' || fail "second run"
[ ! -s "$calls" ] || fail "the second run did something"

# 4. An older text is replaced; someone's choice to disable it is kept.
echo '[Service]' > "$unit"
apply_stuck_guard >/dev/null
cmp "$unit" "$scratch/setup-unit" || fail "old text kept"
! grep -q 'systemctl enable' "$calls" || fail "enabled again"

# 5. Masked: left alone.
rm -f "$unit"; ln -s /dev/null "$unit"; : > "$calls"
apply_stuck_guard | grep -q 'masked' || fail "masked"
[ -L "$unit" ] && [ ! -s "$calls" ] || fail "unmasked"
rm -f "$unit"

# 6. Can't be enabled: reported, tried again next time, root locked again.
: > "$scratch/enable-fails"; : > "$calls"
if apply_stuck_guard >/dev/null 2>&1; then fail "a failure to enable was not reported"; fi
[ ! -e "$unit" ] || fail "a service that never starts was left behind"
grep -qx 'mount -o remount,ro /' "$calls" || fail "root left writable"
rm -f "$scratch/enable-fails"
apply_stuck_guard >/dev/null && [ -f "$unit" ] || fail "no second try"

echo "stuck guard: ok"
