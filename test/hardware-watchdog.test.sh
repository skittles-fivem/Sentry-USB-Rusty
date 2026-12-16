#!/usr/bin/env bash
# The runtime patches that bound a reboot (watchdog drop-in named to win over
# Raspberry Pi's, target job timeouts, stop timeouts, shutdown trace), run
# against fake folders with stubbed tools; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
out = ''
for name in ('apply_hardware_watchdog', 'apply_bounded_stops'):
    match = re.search(r'^' + name + r'\(\) \{.*?^\}', source, re.M | re.S)
    assert match, name + ' is missing'
    assert 'run_patch ' + name in source, name + ' is not in the run list'
    out += match[0] + '\n'
open(sys.argv[2], 'w').write(out)
PY

bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; : > "$calls"
cat > "$bin/findmnt" <<'STUB'
#!/bin/sh
echo "ro,noatime"
STUB
for tool in mount systemctl busctl; do
  cat > "$bin/$tool" <<STUB
#!/bin/sh
echo "$tool \$*" >> "$calls"
STUB
done
cat > "$bin/sync" <<STUB
#!/bin/sh
echo "sync \$*" >> "$calls"
STUB
chmod +x "$bin"/*
export PATH="$bin:$PATH"

log() { echo "[patches] $1"; }
err() { echo "[patches] ERROR $1" >&2; }
source "$scratch/patch.sh"

export SENTRYUSB_SYSTEM_CONF_DIR=$scratch/system.conf.d
export SENTRYUSB_SYSTEMD_DIR=$scratch/etc-systemd
mkdir -p "$SENTRYUSB_SYSTEM_CONF_DIR" "$SENTRYUSB_SYSTEMD_DIR"
printf '[Manager]\nRuntimeWatchdogSec=15\n' > "$SENTRYUSB_SYSTEM_CONF_DIR/10-sentryusb-watchdog.conf"

# ── Watchdog ──
# 1. The old 10- file (which lost to Raspberry Pi's 40- file) is replaced by a 99- one.
apply_hardware_watchdog | grep -q 'RebootWatchdogSec=2min'
new=$SENTRYUSB_SYSTEM_CONF_DIR/99-sentryusb-watchdog.conf
[ ! -e "$SENTRYUSB_SYSTEM_CONF_DIR/10-sentryusb-watchdog.conf" ]
grep -qx '\[Manager\]' "$new"
grep -qx 'RuntimeWatchdogSec=15' "$new"
grep -qx 'RebootWatchdogSec=2min' "$new"
grep -qx 'DefaultTimeoutStopSec=30s' "$new"
# Sorts after Raspberry Pi's drop-in, so it wins.
last=$(printf '%s\n' 40-rpi-enable-watchdog.conf "$(basename "$new")" | LC_ALL=C sort | tail -1)
[ "$last" = 99-sentryusb-watchdog.conf ]
grep -qx 'JobTimeoutAction=reboot-force' "$SENTRYUSB_SYSTEMD_DIR/reboot.target.d/99-sentryusb.conf"
grep -qx 'JobTimeoutSec=3min' "$SENTRYUSB_SYSTEMD_DIR/reboot.target.d/99-sentryusb.conf"
grep -qx 'JobTimeoutAction=poweroff-force' "$SENTRYUSB_SYSTEMD_DIR/poweroff.target.d/99-sentryusb.conf"
# Root unlocked and locked again, synced with -f; systemd reloaded, never re-executed;
# the running systemd gets the reboot bound for the reboot that ends the update.
[ "$(head -1 "$calls")" = 'mount -o remount,rw /' ]
grep -qx 'mount -o remount,ro /' "$calls"
grep -qx 'sync -f /' "$calls"
! grep -qx 'sync' "$calls" || exit 1
grep -qx 'systemctl daemon-reload' "$calls"
! grep -q 'daemon-reexec' "$calls" || exit 1
grep -q '^busctl set-property .* RebootWatchdogUSec t 120000000$' "$calls"
! ls "$SENTRYUSB_SYSTEM_CONF_DIR"/*.sentryusb-new 2>/dev/null || exit 1

# 2. Running again is a no-op.
: > "$calls"
apply_hardware_watchdog | grep -q 'already current'
[ ! -s "$calls" ]

# 3. A failing busctl (older systemd) does not fail the patch.
rm "$SENTRYUSB_SYSTEMD_DIR/reboot.target.d/99-sentryusb.conf"
printf '#!/bin/sh\nexit 1\n' > "$bin/busctl"
apply_hardware_watchdog >/dev/null
[ -s "$SENTRYUSB_SYSTEMD_DIR/reboot.target.d/99-sentryusb.conf" ]

# 4. A write failure is reported, root is locked again, and the old file is kept
#    (never no watchdog setting at all).
printf '[Manager]\nRuntimeWatchdogSec=15\n' > "$SENTRYUSB_SYSTEM_CONF_DIR/10-sentryusb-watchdog.conf"
rm -rf "$SENTRYUSB_SYSTEMD_DIR/poweroff.target.d"; : > "$SENTRYUSB_SYSTEMD_DIR/poweroff.target.d"
: > "$calls"
if apply_hardware_watchdog 2>/dev/null; then echo 'FAIL: write failure not reported'; exit 1; fi
[ -e "$SENTRYUSB_SYSTEM_CONF_DIR/10-sentryusb-watchdog.conf" ]
[ "$(grep '^mount' "$calls" | tail -1)" = 'mount -o remount,ro /' ]
rm -f "$SENTRYUSB_SYSTEMD_DIR/poweroff.target.d"

# ── Bounded stops and the shutdown trace ──
fake_bin=$scratch/sentryusb
printf '#!/bin/sh\necho "Commands: gadget snapshot"\n' > "$fake_bin"; chmod +x "$fake_bin"
export SENTRYUSB_BINARY=$fake_bin
export SENTRYUSB_SHUTDOWN_HOOK_DIR=$scratch/system-shutdown
# 5. A binary without the trace: stops bounded, no trace unit.
: > "$calls"
apply_bounded_stops | grep -q 'no shutdown trace yet'
sd=$SENTRYUSB_SYSTEMD_DIR
grep -qx 'TimeoutStopSec=20' "$sd/sentryusb.service.d/99-sentryusb-stop.conf"
grep -qx 'TimeoutStopSec=10' "$sd/sentryusb-ble.service.d/99-sentryusb-stop.conf"
grep -qx 'TimeoutStopSec=10' "$sd/sentryusb-ble-adv.service.d/99-sentryusb-stop.conf"
for m in mnt-archive mnt-musicarchive; do
    grep -qx 'ForceUnmount=yes' "$sd/$m.mount.d/99-sentryusb-stop.conf"
    grep -qx 'LazyUnmount=yes' "$sd/$m.mount.d/99-sentryusb-stop.conf"
    grep -qx 'TimeoutSec=20s' "$sd/$m.mount.d/99-sentryusb-stop.conf"
done
[ ! -e "$sd/sentryusb-shutdown-trace.service" ]
grep -qx 'mount -o remount,ro /' "$calls"
# The telemetry sampler keeps its own, longer stop (it releases the radio).
[ ! -e "$sd/sentryusb-telemetry.service.d/99-sentryusb-stop.conf" ]

# 6. A binary with the trace: the unit is installed and wanted by the shutdown targets.
printf '#!/bin/sh\necho "Commands: shutdown-trace reboot-guard"\n' > "$fake_bin"
apply_bounded_stops | grep -q 'shutdowns traced'
grep -qx 'ExecStart=/opt/sentryusb/sentryusb shutdown-trace watch' "$sd/sentryusb-shutdown-trace.service"
for t in reboot poweroff halt; do
    [ "$(readlink "$sd/$t.target.wants/sentryusb-shutdown-trace.service")" = "$sd/sentryusb-shutdown-trace.service" ]
done
# 7. Idempotent.
: > "$calls"
apply_bounded_stops | grep -q 'already current'
[ ! -s "$calls" ]

# 8. The final guard: an executable systemd-shutdown hook (it runs after the
#    hardware watchdog is no longer any help, right before the kernel's device
#    shutdown). It returns at once and leaves a detached timer that writes the
#    sysrq key (b reboot, o power off) after the delay; nothing for kexec/halt.
hook=$SENTRYUSB_SHUTDOWN_HOOK_DIR/sentryusb-final-guard
[ -x "$hook" ]
head -1 "$hook" | grep -qx '#!/bin/sh'
trig=$scratch/sysrq-trigger
for case in 'reboot b' 'poweroff o'; do
    set -- $case
    : > "$trig"
    start=$(date +%s)
    SENTRYUSB_SYSRQ_TRIGGER=$trig SENTRYUSB_FINAL_GUARD_SECONDS=1 "$hook" "$1"
    [ $(( $(date +%s) - start )) -le 1 ] || { echo "FAIL: the final guard waited for its timer ($1)"; exit 1; }
    [ ! -s "$trig" ] || { echo "FAIL: the final guard fired at once ($1)"; exit 1; }
    for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do [ -s "$trig" ] && break; sleep 0.2; done
    [ "$(cat "$trig")" = "$2" ] || { echo "FAIL: the final guard wrote '$(cat "$trig")' for $1"; exit 1; }
done
for arg in kexec halt ''; do
    : > "$trig"
    SENTRYUSB_SYSRQ_TRIGGER=$trig SENTRYUSB_FINAL_GUARD_SECONDS=0 "$hook" "$arg"
    sleep 0.5
    [ ! -s "$trig" ] || { echo "FAIL: the final guard acted for '$arg'"; exit 1; }
done
#    A hook that lost its executable bit is put back.
chmod 644 "$hook"
apply_bounded_stops | grep -q 'final guard installed'
[ -x "$hook" ]

# ── Archive loop exit trap is bounded and traced ──
grep -q "timeout -k 2 10 /root/bin/awake_stop" "$root/run/archiveloop"
grep -q 'shutdown_note "archiveloop: stopping ($SHUTDOWN_WHY)"' "$root/run/archiveloop"
grep -q 'shutdown_note "archiveloop: stopped ($SHUTDOWN_WHY)"' "$root/run/archiveloop"
# The next boot reports how far the previous shutdown got, and adds its own
# boot line: a boot line still last at the next boot means nothing was
# recorded (power cut or crash), never a stale line from a service restart.
eval "$(awk '/^function log_previous_shutdown / {keep=1} keep {print} keep && /^}/ {exit}' "$root/run/archiveloop")"
eval "$(awk '/^function shutdown_why / {keep=1} keep {print} keep && /^}/ {exit}' "$root/run/archiveloop")"
plog=$scratch/archiveloop.log; slog=$scratch/shutdown.log
log() { printf '%s\n' "$*" >> "$plog"; }
shutdown_note() { printf '2026-12-16 10:00:00 up=3.0s %s\n' "$*" >> "$slog"; }
export SHUTDOWN_LOG=$slog SHUTDOWN_LOG_MARKER=$scratch/prev-logged BOOT_ID_FILE=$scratch/boot_id
echo 1111-boot > "$BOOT_ID_FILE"
: > "$plog"; rm -f "$slog"
log_previous_shutdown
[ ! -s "$plog" ]                                     # first boot: nothing to report
grep -qx '2026-12-16 10:00:00 up=3.0s boot 1111-boot' "$slog"
log_previous_shutdown                                # once per boot
[ "$(grep -c boot "$slog")" = 1 ]
# Next boot after a power cut: only the boot line is there.
rm -f "$SHUTDOWN_LOG_MARKER"; echo 2222-boot > "$BOOT_ID_FILE"
log_previous_shutdown
grep -q 'Previous shutdown: nothing recorded after the boot at 2026-12-16 10:00:00 (power cut or crash?)' "$plog"
# Next boot after a reboot that got as far as the trace.
printf '2026-12-16 11:00:00 up=99.0s kernel: usb 1-1.2: USB disconnect\n' >> "$slog"
rm -f "$SHUTDOWN_LOG_MARKER"; : > "$plog"
log_previous_shutdown
grep -qx 'Previous shutdown last reached: 2026-12-16 11:00:00 up=99.0s kernel: usb 1-1.2: USB disconnect' "$plog"
# The exit trap names the reason for the stop.
timeout() { while [ "${1#-}" != "$1" ]; do [ "$1" = -k ] && shift; shift; done; shift; "$@"; }
systemctl() { echo "$fake_state"; }
fake_state=stopping; [ "$(shutdown_why)" = 'system shutting down' ]
fake_state=running; [ "$(shutdown_why)" = 'service stop or restart, not a shutdown' ]
unset -f timeout systemctl log shutdown_note

# Fresh-install server units carry the bound too.
grep -qx 'TimeoutStopSec=20' "$root/install-pi.sh"
grep -qx 'TimeoutStopSec=20' "$root/setup/pi/setup-sentryusb"
grep -qx 'TimeoutStopSec=10' "$root/server/ble/sentryusb-ble.service"
grep -qx 'TimeoutStopSec=10' "$root/setup/pi/sentryusb-ble-adv.service"

echo "hardware watchdog and bounded stops: ok"
