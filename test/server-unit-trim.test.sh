#!/usr/bin/env bash
# The runtime patch that drops the nginx ExecStartPre lines from the web
# server unit, run against fake folders with stubbed tools.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
match = re.search(r'^apply_server_unit_trim\(\) \{.*?^\}', source, re.M | re.S)
assert match, 'apply_server_unit_trim is missing'
assert 'run_patch apply_server_unit_trim' in source, 'the patch is not in the run list'
open(sys.argv[2], 'w').write(match[0] + '\n')
PY

# New installs no longer write the lines, and keep Conflicts=.
for f in install-pi.sh setup/pi/setup-sentryusb; do
    ! grep -q 'ExecStartPre=-/bin/systemctl \(stop\|disable\) nginx' "$root/$f" || exit 1
    grep -q '^Conflicts=nginx.service$' "$root/$f"
done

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
unit=$SENTRYUSB_SYSTEMD_DIR/sentryusb.service

# 1. No unit: skipped.
apply_server_unit_trim | grep -q 'no server unit'

# 2. Old unit, nginx installed: untouched.
cat > "$unit" <<'U'
[Unit]
Description=SentryUSB Web Server
Conflicts=nginx.service

[Service]
Type=simple
ExecStartPre=-/bin/systemctl stop nginx
ExecStartPre=-/bin/systemctl disable nginx
ExecStartPre=/usr/local/bin/sentryusb-pick-binary
ExecStart=/opt/sentryusb/sentryusb-current --port 80
Restart=always

[Install]
WantedBy=multi-user.target
U
cp "$unit" "$scratch/orig"
: > "$scratch/units-b/nginx.service"
apply_server_unit_trim | grep -q 'nginx is installed'
cmp -s "$unit" "$scratch/orig"
! grep -q '^mount' "$calls" || exit 1

# 3. nginx gone: only the two lines are removed; root unlocked and relocked.
rm "$scratch/units-b/nginx.service"
apply_server_unit_trim | grep -q 'lines removed'
diff <(grep -vE 'systemctl (stop|disable) nginx' "$scratch/orig") "$unit"
grep -q '^Conflicts=nginx.service$' "$unit"
grep -q '^ExecStartPre=/usr/local/bin/sentryusb-pick-binary$' "$unit"
[ "$(head -1 "$calls")" = 'mount -o remount,rw /' ]
grep -q '^mount -o remount,ro /$' "$calls"
grep -q '^systemctl daemon-reload$' "$calls"
[ ! -e "$unit.sentryusb-new" ]

# 4. Running again is a no-op.
: > "$calls"
apply_server_unit_trim | grep -q 'already trimmed'
[ ! -s "$calls" ]

echo "server unit trim: ok"
