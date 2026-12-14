#!/usr/bin/env bash
# The runtime patches that arm the hardware watchdog, bound a hanging restart
# and bound the web server's stop, run against fake folders with stubbed
# tools; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() { echo "FAIL: $1"; exit 1; }

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
out = []
for name in ['with_root_rw', 'write_text_file', 'apply_hardware_watchdog', '_hardware_watchdog_write', 'apply_server_stop_timeout']:
    match = re.search(r'^' + name + r'\(\) \{.*?^\}', source, re.M | re.S)
    assert match, name + ' is missing'
    out.append(match[0])
for name in ['apply_hardware_watchdog', 'apply_server_stop_timeout']:
    assert len(re.findall(r'^run_patch ' + name + r'$', source, re.M)) == 1, name + ' is not in the run list once'
# Re-executing systemd in the middle of an update is never worth it.
code = '\n'.join(l for l in source.splitlines() if not l.lstrip().startswith('#'))
assert 'daemon-reexec' not in code
open(sys.argv[2], 'w').write('\n'.join(out) + '\n')
PY

bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; : > "$calls"; state=$scratch/root-state; echo ro > "$state"
cat > "$bin/findmnt" <<STUB
#!/bin/sh
echo "\$(cat "$state"),noatime"
STUB
cat > "$bin/mount" <<STUB
#!/bin/sh
echo "mount \$*" >> "$calls"
case "\$*" in *remount,rw*) echo rw > "$state" ;; *remount,ro*) echo ro > "$state" ;; esac
STUB
for tool in systemctl sync; do
    printf '#!/bin/sh\necho "%s $*" >> "%s"\n' "$tool" "$calls" > "$bin/$tool"
done
# BUSCTL_FAIL: no D-Bus. Otherwise the running watchdog is Raspberry Pi OS's minute.
cat > "$bin/busctl" <<STUB
#!/bin/sh
echo "busctl \$*" >> "$calls"
[ -z "\${BUSCTL_FAIL:-}" ] || { echo "Failed to connect to bus" >&2; exit 1; }
[ "\$1" != get-property ] || echo "t 60000000"
STUB
chmod +x "$bin"/*
export PATH="$bin:$PATH"

log() { echo "[patches] $1"; }
warn() { echo "[patches] WARN $1" >&2; }
err() { echo "[patches] ERROR $1" >&2; }
source "$scratch/patch.sh"

export SENTRYUSB_SYSTEM_CONF_DIR=$scratch/etc/system.conf.d SENTRYUSB_SYSTEMD_DIR=$scratch/etc/system
conf=$SENTRYUSB_SYSTEM_CONF_DIR/99-sentryusb-watchdog.conf
old=$SENTRYUSB_SYSTEM_CONF_DIR/10-sentryusb-watchdog.conf
reboot=$SENTRYUSB_SYSTEMD_DIR/reboot.target.d/99-sentryusb.conf
poweroff=$SENTRYUSB_SYSTEMD_DIR/poweroff.target.d/99-sentryusb.conf
no_staged() { [ -z "$(find "$scratch/etc" -name '*.sentryusb-new')" ] || fail 'a staged file is left'; }
line() { grep -nxF -- "$1" "$calls" | head -1 | cut -d: -f1; }

# 1. The file of earlier releases gives way to the new ones.
mkdir -p "$SENTRYUSB_SYSTEM_CONF_DIR"
printf '[Manager]\nRuntimeWatchdogSec=15\n' > "$old"
apply_hardware_watchdog | grep -q 'from the next start'
[ ! -e "$old" ] || fail 'the old file is still there'
[ "$(cat "$conf")" = '# Managed by Sentry USB: a hung Pi restarts by itself.
[Manager]
RuntimeWatchdogSec=15s
RebootWatchdogSec=2min' ] || fail 'watchdog text'
[ "$(grep -v '^#' "$reboot")" = '[Unit]
JobTimeoutSec=5min
JobTimeoutAction=reboot-force' ] || fail 'reboot.target text'
[ "$(grep -v '^#' "$poweroff")" = '[Unit]
JobTimeoutSec=5min
JobTimeoutAction=poweroff-force' ] || fail 'poweroff.target text'
no_staged

# 2. systemd takes the last name in byte order over all its folders: ours must
#    come after Raspberry Pi OS's.
last=$(printf '%s\n' "$(basename "$conf")" 40-rpi-enable-watchdog.conf | LC_ALL=C sort | tail -1)
[ "$last" = 99-sentryusb-watchdog.conf ] || fail 'the 40- file still wins'

# 3. Root only is unlocked and locked again; only root is flushed.
[ "$(grep '^mount' "$calls")" = 'mount -o remount,rw /
mount -o remount,ro /' ] || fail 'mounts'
[ "$(grep '^sync' "$calls")" = 'sync -f /' ] || fail 'sync'
[ "$(cat "$state")" = ro ]

# 4. The running watchdog is pinned before the reload, which would otherwise
#    switch it to 15 s in the middle of the update; the limit on a restart is
#    live right away.
manager='org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager'
pin=$(line "busctl set-property $manager RuntimeWatchdogUSec t 60000000")
reload=$(line 'systemctl daemon-reload')
limit=$(line "busctl set-property $manager RebootWatchdogUSec t 120000000")
[ -n "$pin" ] && [ -n "$reload" ] && [ -n "$limit" ] || fail 'a live step is missing'
[ "$pin" -lt "$reload" ] || fail 'pinned after the reload'
! grep -q daemon-reexec "$calls" || fail 'daemon-reexec'

# 5. Running again is a no-op.
: > "$calls"
apply_hardware_watchdog | grep -q 'already current'
[ ! -s "$calls" ] || fail 'the second run did something'

# 6. Only the old file came back (an older release ran again): repaired.
printf '[Manager]\nRuntimeWatchdogSec=15\n' > "$old"
apply_hardware_watchdog >/dev/null
[ ! -e "$old" ]

# 7. Without D-Bus the patch still succeeds and nothing is pinned.
rm -f "$reboot"; : > "$calls"
BUSCTL_FAIL=1 apply_hardware_watchdog >/dev/null || fail 'a failing busctl failed the patch'
[ -f "$reboot" ]
! grep -q 'set-property.*RuntimeWatchdogUSec' "$calls" || fail 'pinned an unknown value'
grep -qx 'systemctl daemon-reload' "$calls"

# 8. Root the caller already opened stays open.
rm -f "$reboot"; : > "$calls"; echo rw > "$state"
apply_hardware_watchdog >/dev/null
! grep -q '^mount' "$calls" || fail 'remounted a root that was open'
echo ro > "$state"

# 9. A write failure is reported, root is locked again, and the old file only
#    goes once the new one is there.
printf '[Manager]\nRuntimeWatchdogSec=15\n' > "$old"
rm -f "$conf"; mkdir "$conf"; mkdir "$conf/in-the-way"
if apply_hardware_watchdog > /dev/null 2> "$scratch/err"; then fail 'write failure not reported'; fi
grep -q "could not write $conf" "$scratch/err" || fail 'the error does not name the file'
[ -f "$old" ] || fail 'the old file went without a replacement'
[ "$(cat "$state")" = ro ] || fail 'root left open after a failure'
rm -rf "$conf"

# ── The web server's stop ───────────────────────────────────────────────
unit=$SENTRYUSB_SYSTEMD_DIR/sentryusb.service
apply_server_stop_timeout | grep -q 'no server unit'
printf '[Unit]\nDescription=SentryUSB Web Server\n\n[Service]\nType=simple\nExecStart=/opt/sentryusb/sentryusb --port 80\nRestart=always\n\n[Install]\nWantedBy=multi-user.target\n' > "$unit"
cp "$unit" "$scratch/unit-before"
: > "$calls"
apply_server_stop_timeout | grep -q 'within 20 s'
awk '/^\[Service\]$/{s=1;next} /^\[/{s=0} s && $0 == "TimeoutStopSec=20" {n++} END{exit n != 1}' "$unit" || fail 'TimeoutStopSec is not in [Service] once'
grep -vx 'TimeoutStopSec=20' "$unit" | cmp -s - "$scratch/unit-before" || fail 'the rest of the unit changed'
grep -qx 'systemctl daemon-reload' "$calls"
[ "$(cat "$state")" = ro ]
: > "$calls"
apply_server_stop_timeout | grep -q 'already set'
[ ! -s "$calls" ]
# A value someone chose stays.
sed -i 's/^TimeoutStopSec=.*/TimeoutStopSec=45/' "$unit"
apply_server_stop_timeout | grep -q 'already set'
grep -qx 'TimeoutStopSec=45' "$unit"
no_staged

echo "hardware watchdog: ok"
