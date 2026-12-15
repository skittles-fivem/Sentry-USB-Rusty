#!/usr/bin/env bash
# The runtime patch that keeps saved Wi-Fi networks from looking never-joined
# after a restart (/var/lib/NetworkManager is a tmpfs), and the script it
# installs, run against scratch directories with stubbed tools; never touches
# the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() { echo "FAIL: $1"; exit 1; }

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
out = []
for name in ['with_root_rw', 'write_text_file', 'apply_nm_timestamps', '_nm_timestamps_write']:
    match = re.search(r'^' + name + r'\(\) \{.*?^\}', source, re.M | re.S)
    assert match, name + ' is missing'
    out.append(match[0])
run = source.index('run_patch apply_nm_timestamps\n')
assert run < source.index('run_patch apply_ble_adv_helper\n'), 'the patch must run before the download'
open(sys.argv[2], 'w').write('\n'.join(out) + '\n')
PY

bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; : > "$calls"
printf '#!/bin/sh\necho "ro,noatime"\n' > "$bin/findmnt"
for tool in mount sync systemctl; do
    printf '#!/bin/sh\necho "%s $*" >> "%s"\n' "$tool" "$calls" > "$bin/$tool"
done
chmod +x "$bin"/*
export PATH="$bin:$PATH"
log() { echo "[patches] $1"; }; warn() { echo "[patches] WARN $1" >&2; }; err() { echo "[patches] ERROR $1" >&2; }
source "$scratch/patch.sh"

export SENTRYUSB_NM_DIR=$scratch/etc/NetworkManager SENTRYUSB_SYSTEMD_DIR=$scratch/etc/systemd/system SENTRYUSB_SBIN_DIR=$scratch/sbin
helper=$SENTRYUSB_SBIN_DIR/sentryusb-nm-timestamps
dropin=$SENTRYUSB_SYSTEMD_DIR/NetworkManager.service.d/sentryusb-timestamps.conf

# 1. Without NetworkManager nothing is written.
apply_nm_timestamps | grep -q 'NetworkManager not in use' || fail 'no-NetworkManager note'
[ ! -e "$helper" ] && [ ! -e "$dropin" ] || fail 'wrote without NetworkManager'

# 2. With it: the script and the NetworkManager drop-in, root unlocked and
#    locked again, systemd reloaded. A second run changes nothing.
mkdir -p "$SENTRYUSB_NM_DIR"
apply_nm_timestamps >/dev/null || fail 'first run failed'
[ -x "$helper" ] || fail 'script not executable'
grep -qx '\[Service\]' "$dropin" || fail 'drop-in has no [Service]'
grep -qx 'ExecStartPre=-/usr/local/sbin/sentryusb-nm-timestamps' "$dropin" || fail 'drop-in does not run the script'
grep -qx 'mount -o remount,rw /' "$calls" && grep -qx 'mount -o remount,ro /' "$calls" || fail 'root not unlocked and locked again'
grep -qx 'systemctl daemon-reload' "$calls" || fail 'systemd not reloaded'
: > "$calls"
apply_nm_timestamps | grep -q 'already current' || fail 'second run not current'
[ ! -s "$calls" ] || fail "second run did something: $(cat "$calls")"
#    An older or edited script is replaced.
echo '#!/bin/sh' > "$helper"
apply_nm_timestamps >/dev/null
grep -q 'timestamps' "$helper" || fail 'edited script not replaced'

# 3. The script: saved Wi-Fi client networks (keyfiles in /etc and /run,
#    the netplan ones included) get time 1; the hotspot, wired connections and
#    networks NetworkManager already has a time for are left alone.
export SENTRYUSB_NM_TIMESTAMPS=$scratch/var/lib/NetworkManager/timestamps
export SENTRYUSB_NM_PROFILE_DIRS="$scratch/etc-conns $scratch/run-conns $scratch/missing"
mkdir -p "$scratch/etc-conns" "$scratch/run-conns"
printf '[connection]\nid=home\nuuid=aaaaaaaa-1111-2222-3333-444444444444\ntype=wifi\ninterface-name=wlan0\n\n[wifi]\nmode=infrastructure\nssid=home\n' \
    > "$scratch/etc-conns/home.nmconnection"
printf '[connection]\r\nid=phone\r\nuuid=bbbbbbbb-1111-2222-3333-444444444444\r\ntype=802-11-wireless\r\n' \
    > "$scratch/etc-conns/phone.nmconnection"
printf '[connection]\nid=SENTRYUSB_AP\nuuid=cccccccc-1111-2222-3333-444444444444\ntype=wifi\n[wifi]\nmode=ap\n' \
    > "$scratch/etc-conns/SENTRYUSB_AP.nmconnection"
printf '[connection]\nid=eth\nuuid=dddddddd-1111-2222-3333-444444444444\ntype=ethernet\n' > "$scratch/etc-conns/eth.nmconnection"
printf '[connection]\nid=netplan-wlan0-x\nuuid=eeeeeeee-1111-2222-3333-444444444444\ntype=wifi\n[wifi]\nmode=infrastructure\n' \
    > "$scratch/run-conns/netplan-wlan0-x.nmconnection"
echo 'not a profile' > "$scratch/etc-conns/notes.txt"

sh "$helper" || fail 'script failed on an empty tmpfs'
ts=$SENTRYUSB_NM_TIMESTAMPS
[ "$(head -n 1 "$ts")" = '[timestamps]' ] || fail "no [timestamps] group: $(cat "$ts")"
grep -qx 'aaaaaaaa-1111-2222-3333-444444444444=1' "$ts" || fail 'home network missing'
grep -qx 'bbbbbbbb-1111-2222-3333-444444444444=1' "$ts" || fail 'CRLF profile with the long type name missing'
grep -qx 'eeeeeeee-1111-2222-3333-444444444444=1' "$ts" || fail 'netplan profile in /run missing'
! grep -q 'cccccccc\|dddddddd' "$ts" || fail 'hotspot or wired connection given a time'
[ "$(grep -c '=' "$ts")" = 3 ] || fail "unexpected lines: $(cat "$ts")"

#    A time NetworkManager wrote stays, a 0 is replaced, other lines stay,
#    and a second run leaves the file as it is.
printf '[timestamps]\naaaaaaaa-1111-2222-3333-444444444444=1765000000\nbbbbbbbb-1111-2222-3333-444444444444=0\nffffffff-1111-2222-3333-444444444444=1764000000\n' > "$ts"
sh "$helper"
grep -qx 'aaaaaaaa-1111-2222-3333-444444444444=1765000000' "$ts" || fail 'real time overwritten'
grep -qx 'bbbbbbbb-1111-2222-3333-444444444444=1' "$ts" || fail 'zero time not replaced'
! grep -q 'bbbbbbbb-1111-2222-3333-444444444444=0' "$ts" || fail 'zero time kept'
grep -qx 'ffffffff-1111-2222-3333-444444444444=1764000000' "$ts" || fail 'other connection dropped'
grep -qx 'eeeeeeee-1111-2222-3333-444444444444=1' "$ts" || fail 'missing one not added'
[ "$(grep -c '^\[timestamps\]' "$ts")" = 1 ] || fail 'group duplicated'
before=$(cat "$ts")
sh "$helper"
[ "$(cat "$ts")" = "$before" ] || fail 'second run changed the file'
[ ! -e "$ts.sentryusb-new" ] || fail 'temporary file left'

#    No saved Wi-Fi network: no file at all.
rm -rf "$scratch/var"
SENTRYUSB_NM_PROFILE_DIRS=$scratch/missing sh "$helper"
[ ! -e "$ts" ] || fail 'file written without saved networks'

echo 'NetworkManager timestamps patch checks passed'
