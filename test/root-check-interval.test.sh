#!/usr/bin/env bash
# The runtime patch that stops the system drive being fully checked after
# every unlock, run with stubbed tune2fs and findmnt; never touches a real
# partition.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
match = re.search(r'^apply_root_check_interval\(\) \{.*?^\}', source, re.M | re.S)
assert match, 'apply_root_check_interval is missing'
assert re.search(r'^run_patch apply_root_check_interval$', source, re.M), 'the patch is not in the run list'
# It runs before the patch that unlocks root for the boot services.
assert source.index('run_patch apply_root_check_interval') < source.index('run_patch apply_boot_services_off')
body = match[0]
assert 'remount' not in body, 'the patch must not remount root'
helper = re.search(r'^root_check_triggers\(\) \{.*?^\}', source, re.M | re.S)
assert helper, 'root_check_triggers is missing'
open(sys.argv[2], 'w').write(helper[0] + '\n' + body + '\n')
PY

bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; : > "$calls"
echo 1 > "$scratch/count"; : > "$scratch/fail"
cat > "$bin/tune2fs" <<STUB
#!/bin/sh
if [ "\$1" = "-l" ]; then
  echo "Mount count:              1"
  echo "Maximum mount count:      \$(cat "$scratch/count")"
  if [ "\$(cat "$scratch/count")" = 1 ]; then
    echo "Check interval:           15552000 (6 months)"
  else
    echo "Check interval:           0 (<none>)"
  fi
  exit 0
fi
echo "tune2fs \$*" >> "$calls"
if [ -s "$scratch/fail" ]; then exit 1; fi
# A successful write changes what -l reports next time.
case "\$*" in "-c -1 -i 0 "*) echo -1 > "$scratch/count" ;; esac
STUB
cat > "$bin/findmnt" <<STUB
#!/bin/sh
echo "findmnt \$*" >> "$scratch/findmnt-calls"
case "\$*" in
  *FSTYPE*) echo ext4 ;;
  *SOURCE*) echo /dev/sentryusb-test-absent ;;
esac
STUB
chmod +x "$bin"/*
export PATH="$bin:$PATH"
log() { echo "[patches] $1"; }
err() { echo "[patches] ERROR $1" >&2; }
source "$scratch/patch.sh"
dev=$scratch/rootfs; : > "$dev"
export SENTRYUSB_ROOT_DEV=$dev SENTRYUSB_ROOT_FSTYPE=ext4

# 1. Max mount count 1: exactly one write, turning both triggers off.
out=$(apply_root_check_interval)
echo "$out" | grep -q 'no longer fully checked'
# Before and after are logged, so the change is visible on the Pi.
echo "$out" | grep -q 'max mount count 1, check interval 15552000 (6 months) -> max mount count -1, check interval 0 (<none>)$'
[ "$(cat "$calls")" = "tune2fs -c -1 -i 0 $dev" ]

# 2. Running again changes nothing (idempotent).
: > "$calls"
apply_root_check_interval | grep -q 'root-check: interval is -1, left alone'
[ ! -s "$calls" ]

# 3. A count someone chose, or one tune2fs does not report: left alone.
for count in 20 -1 ''; do
  : > "$calls"; echo "$count" > "$scratch/count"
  apply_root_check_interval | grep -q 'left alone'
  [ ! -s "$calls" ]
done

# 4. Not ext4: no write.
: > "$calls"; echo 1 > "$scratch/count"
SENTRYUSB_ROOT_FSTYPE=btrfs apply_root_check_interval | grep -q 'not ext4, left alone'
[ ! -s "$calls" ]

# 5. tune2fs cannot write: an error line, and the run still succeeds.
echo yes > "$scratch/fail"
rc=0; errout=$(apply_root_check_interval 2>&1 >/dev/null) || rc=$?
[ "$rc" = 0 ]
echo "$errout" | grep -q 'ERROR root-check: tune2fs could not change the interval'
[ "$(cat "$calls")" = "tune2fs -c -1 -i 0 $dev" ]
: > "$scratch/fail"

# 6. No override: the device comes from findmnt; a missing or non-block
#    device is left alone without touching tune2fs.
: > "$calls"
unset SENTRYUSB_ROOT_DEV SENTRYUSB_ROOT_FSTYPE
apply_root_check_interval | grep -q 'no system drive device found (/dev/sentryusb-test-absent)'
[ ! -s "$calls" ]
grep -q 'findmnt -no SOURCE /' "$scratch/findmnt-calls"

# 7. The override still has to exist.
: > "$calls"
SENTRYUSB_ROOT_DEV=$scratch/absent apply_root_check_interval | grep -q 'no system drive device found'
[ ! -s "$calls" ]

echo "root check interval: ok"
