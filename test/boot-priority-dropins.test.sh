#!/usr/bin/env bash
# The runtime patch that lowers the Bluetooth daemons' priority at boot, run
# against fake folders with stubbed tools; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
match = re.search(r'^apply_boot_priority_dropins\(\) \{.*?^\}', source, re.M | re.S)
assert match, 'apply_boot_priority_dropins is missing'
assert 'run_patch apply_boot_priority_dropins' in source, 'the patch is not in the run list'
open(sys.argv[2], 'w').write(match[0] + '\n')
PY

# Fresh-install unit files carry the same line.
for f in server/ble/sentryusb-ble.service server/ble/sentryusb-telemetry.service setup/pi/sentryusb-ble-adv.service; do
    awk '/^\[Service\]/{s=1;next} /^\[/{s=0} s && /^Nice=10$/{found=1} END{exit !found}' "$root/$f" \
        || { echo "FAIL: $f has no Nice=10 in [Service]"; exit 1; }
done
# The archive and web server units must never be lowered.
! grep -q 'sentryusb-archive\|sentryusb\.service.d' "$scratch/patch.sh" || exit 1

bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; : > "$calls"
cat > "$bin/findmnt" <<'STUB'
#!/bin/sh
echo "ro,noatime"
STUB
cat > "$bin/mount" <<STUB
#!/bin/sh
echo "mount \$*" >> "$calls"
STUB
cat > "$bin/systemctl" <<STUB
#!/bin/sh
echo "systemctl \$*" >> "$calls"
STUB
cat > "$bin/sync" <<'STUB'
#!/bin/sh
exit 0
STUB
chmod +x "$bin"/*
export PATH="$bin:$PATH"

log() { echo "[patches] $1"; }
err() { echo "[patches] ERROR $1" >&2; }
source "$scratch/patch.sh"

export SENTRYUSB_SYSTEMD_DIR=$scratch/etc-systemd
export SENTRYUSB_UNIT_DIRS="$scratch/units-a $scratch/units-b"
mkdir -p "$SENTRYUSB_SYSTEMD_DIR" "$scratch/units-b"

# 1. No Bluetooth units installed: nothing written, root untouched.
apply_boot_priority_dropins | grep -q 'already current'
[ -z "$(ls -A "$SENTRYUSB_SYSTEMD_DIR")" ]
! grep -q '^mount' "$calls" || exit 1

# 2. Installed units (in /etc and in a lib dir) get the drop-in; the missing
#    one does not. Root is unlocked and locked again; daemon-reload runs.
: > "$SENTRYUSB_SYSTEMD_DIR/sentryusb-ble.service"
: > "$scratch/units-b/sentryusb-telemetry.service"
apply_boot_priority_dropins | grep -q 'next start of: sentryusb-ble.service sentryusb-telemetry.service$'
for u in sentryusb-ble sentryusb-telemetry; do
    conf="$SENTRYUSB_SYSTEMD_DIR/$u.service.d/boot-priority.conf"
    grep -qx '\[Service\]' "$conf"
    grep -qx 'Nice=10' "$conf"
done
[ ! -e "$SENTRYUSB_SYSTEMD_DIR/sentryusb-ble-adv.service.d" ]
[ "$(head -1 "$calls")" = 'mount -o remount,rw /' ]
grep -q '^mount -o remount,ro /$' "$calls"
grep -q '^systemctl daemon-reload$' "$calls"
! ls "$SENTRYUSB_SYSTEMD_DIR"/*.d/*.sentryusb-new 2>/dev/null || exit 1

# 3. Running again is a no-op and leaves root alone.
: > "$calls"
apply_boot_priority_dropins | grep -q 'already current'
[ ! -s "$calls" ]

# 4. A drop-in with other content is brought up to date; the advertiser
#    once installed gets its own.
printf '[Service]\nNice=5\n' > "$SENTRYUSB_SYSTEMD_DIR/sentryusb-ble.service.d/boot-priority.conf"
: > "$scratch/units-b/sentryusb-ble-adv.service"
apply_boot_priority_dropins | grep -q 'next start of: sentryusb-ble.service sentryusb-ble-adv.service$'
grep -qx 'Nice=10' "$SENTRYUSB_SYSTEMD_DIR/sentryusb-ble.service.d/boot-priority.conf"
grep -qx 'Nice=10' "$SENTRYUSB_SYSTEMD_DIR/sentryusb-ble-adv.service.d/boot-priority.conf"

# 5. A write failure is reported (non-zero) and root is still locked again.
: > "$calls"
rm -rf "$SENTRYUSB_SYSTEMD_DIR/sentryusb-telemetry.service.d"
: > "$SENTRYUSB_SYSTEMD_DIR/sentryusb-telemetry.service.d"   # a file where the dir should be
if apply_boot_priority_dropins 2>/dev/null; then echo 'FAIL: write failure not reported'; exit 1; fi
[ "$(grep '^mount' "$calls" | tail -1)" = 'mount -o remount,ro /' ]

echo "boot priority drop-ins: ok"
