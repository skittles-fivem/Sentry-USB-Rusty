#!/usr/bin/env bash
# The runtime patch that turns off stock boot services, run against fake
# folders with stubbed tools; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
match = re.search(r'^apply_boot_services_off\(\) \{.*?^\}', source, re.M | re.S)
assert match, 'apply_boot_services_off is missing'
assert 'run_patch apply_boot_services_off' in source, 'the patch is not in the run list'
open(sys.argv[2], 'w').write(match[0] + '\n')
PY

# Stub tools: record every call and pretend root is read-only.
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
# is-enabled display-manager.service answers from a file the test writes.
if [ "\$1" = is-enabled ]; then cat "$scratch/dm-state" 2>/dev/null || echo disabled; exit 0; fi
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
export SENTRYUSB_CLOUD_CONF_DIR=$scratch/cloud
export SENTRYUSB_CLOUD_STATE_DIR=$scratch/cloud-state
mkdir -p "$SENTRYUSB_SYSTEMD_DIR" "$scratch/units-b"

# 1. A board with none of the services is left alone, root untouched.
apply_boot_services_off | grep -q 'nothing to turn off'
[ -z "$(ls -A "$SENTRYUSB_SYSTEMD_DIR")" ]
! grep -q '^mount' "$calls"

# 2. An installed service is masked, with root unlocked for the write and
#    locked again. cloud-init stays on until its first boot has finished.
: > "$scratch/units-b/systemd-binfmt.service"
mkdir -p "$SENTRYUSB_CLOUD_CONF_DIR"
apply_boot_services_off | grep -q 'next restart: systemd-binfmt.service$'
[ "$(readlink "$SENTRYUSB_SYSTEMD_DIR/systemd-binfmt.service")" = /dev/null ]
[ ! -e "$SENTRYUSB_SYSTEMD_DIR/rpi-eeprom-update.service" ]
[ ! -e "$SENTRYUSB_CLOUD_CONF_DIR/cloud-init.disabled" ]
[ "$(head -1 "$calls")" = 'mount -o remount,rw /' ]
[ "$(tail -1 "$calls")" = 'mount -o remount,ro /' ]

# 3. After the first boot cloud-init is turned off; someone's own unit stays.
mkdir -p "$SENTRYUSB_CLOUD_STATE_DIR/instance"
: > "$SENTRYUSB_CLOUD_STATE_DIR/instance/boot-finished"
: > "$scratch/units-b/rpi-eeprom-update.service"
printf '[Unit]\n' > "$SENTRYUSB_SYSTEMD_DIR/rpi-eeprom-update.service"
apply_boot_services_off | grep -q 'next restart: cloud-init$'
[ -s "$SENTRYUSB_CLOUD_CONF_DIR/cloud-init.disabled" ]
[ "$(cat "$SENTRYUSB_SYSTEMD_DIR/rpi-eeprom-update.service")" = '[Unit]' ]

# 4. Running again changes nothing and leaves root alone.
: > "$calls"
apply_boot_services_off | grep -q 'nothing to turn off'
! grep -q '^mount' "$calls"

# 5. The console and e2scrub units are masked too when installed.
mkdir -p "$scratch/units-a"
for u in keyboard-setup.service console-setup.service e2scrub_reap.service; do
    : > "$scratch/units-a/$u"
done
apply_boot_services_off | grep -q 'next restart: keyboard-setup.service console-setup.service e2scrub_reap.service$'
for u in keyboard-setup.service console-setup.service e2scrub_reap.service; do
    [ "$(readlink "$SENTRYUSB_SYSTEMD_DIR/$u")" = /dev/null ]
done
apply_boot_services_off | grep -q 'nothing to turn off'

# 6. Desktop services and display probes, installed, with a display manager
#    enabled (the alias exists, or systemctl says "alias" or "enabled"): all
#    left alone.
for u in udisks2.service accounts-daemon.service packagekit.service; do
    : > "$scratch/units-b/$u"
done
: > "$scratch/units-a/rp1-test.service"
: > "$scratch/units-a/glamor-test.service"
ln -s /usr/lib/systemd/system/lightdm.service "$SENTRYUSB_SYSTEMD_DIR/display-manager.service"
out=$(apply_boot_services_off)
echo "$out" | grep -q 'nothing to turn off'
echo "$out" | grep -q 'display manager is enabled; desktop services left on'
rm "$SENTRYUSB_SYSTEMD_DIR/display-manager.service"
for state in enabled alias; do
    echo "$state" > "$scratch/dm-state"
    apply_boot_services_off | grep -q 'nothing to turn off'
done
for u in udisks2.service accounts-daemon.service packagekit.service rp1-test.service glamor-test.service; do
    [ ! -e "$SENTRYUSB_SYSTEMD_DIR/$u" ] && [ ! -L "$SENTRYUSB_SYSTEMD_DIR/$u" ]
done

# 7. No display manager: all masked, once; an existing path (someone's own
#    unit) stays, and how to undo the display probes is logged.
echo disabled > "$scratch/dm-state"
printf '[Unit]\n' > "$SENTRYUSB_SYSTEMD_DIR/packagekit.service"
printf '[Unit]\n' > "$SENTRYUSB_SYSTEMD_DIR/glamor-test.service"
out=$(apply_boot_services_off)
echo "$out" | grep -q 'next restart: udisks2.service accounts-daemon.service rp1-test.service$'
echo "$out" | grep -q "undo the display probes: rm $SENTRYUSB_SYSTEMD_DIR/rp1-test.service"
for u in udisks2.service accounts-daemon.service rp1-test.service; do
    [ "$(readlink "$SENTRYUSB_SYSTEMD_DIR/$u")" = /dev/null ]
done
[ "$(cat "$SENTRYUSB_SYSTEMD_DIR/packagekit.service")" = '[Unit]' ]
[ "$(cat "$SENTRYUSB_SYSTEMD_DIR/glamor-test.service")" = '[Unit]' ]
rm "$SENTRYUSB_SYSTEMD_DIR/glamor-test.service"
apply_boot_services_off | grep -q 'next restart: glamor-test.service$'
[ "$(readlink "$SENTRYUSB_SYSTEMD_DIR/glamor-test.service")" = /dev/null ]
apply_boot_services_off | grep -q 'nothing to turn off'

echo "boot services off: ok"
