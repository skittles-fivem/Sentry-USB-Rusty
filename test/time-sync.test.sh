#!/usr/bin/env bash
# The NetworkManager script that hands the router's time server to
# systemd-timesyncd and nudges an unsynced time service, and the runtime patch
# that installs it. Fake folders and stubbed tools; never the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() { echo "FAIL: $1" >&2; exit 1; }

bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; : > "$calls"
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
# One service is active: the one named in the file "active".
cat > "$bin/systemctl" <<STUB
#!/bin/sh
if [ "\$1 \$2" = "-q is-active" ]; then [ "\$3" = "\$(cat "$scratch/active").service" ]; exit; fi
echo "systemctl \$*" >> "$calls"
STUB
cat > "$bin/timedatectl" <<STUB
#!/bin/sh
case "\$*" in
  *NTPSynchronized*) cat "$scratch/synced" ;;
  *FallbackNTPServers*) cat "$scratch/fallback" ;;
esac
STUB
cat > "$bin/nmcli" <<STUB
#!/bin/sh
[ -e "$scratch/nmcli" ] || exit 1
cat "$scratch/nmcli"
STUB
chmod +x "$bin"/*
export PATH="$bin:$PATH"

echo systemd-timesyncd > "$scratch/active"
echo no > "$scratch/synced"
echo 'pool-a.example pool-b.example' > "$scratch/fallback"
export SENTRYUSB_TIMESYNC_STATE=$scratch/state
export SENTRYUSB_TIMESYNCD_CONF=$scratch/etc/timesyncd.conf
export SENTRYUSB_TIMESYNCD_RUNTIME=$scratch/run
mkdir -p "$scratch/etc/timesyncd.conf.d"
printf '[Time]\n#NTP=\n#FallbackNTP=pool-a.example\n' > "$SENTRYUSB_TIMESYNCD_CONF"
dropin=$scratch/run/90-sentryusb-dhcp.conf
hook() { : > "$calls"; bash "$root/setup/pi/nm-timesync.sh" "$@"; }
restarts() { grep -c 'try-restart' "$calls" || true; }

# 1. The router's server is used first, the usual ones after it, and the
#    unsynced service is restarted once.
DHCP4_NTP_SERVERS="192.0.2.1 192.0.2.2" hook wlan0 up
[ "$(grep '^NTP=' "$dropin")" = $'NTP=192.0.2.1 192.0.2.2\nNTP=pool-a.example pool-b.example' ] || fail "runtime file"
grep -qx '\[Time\]' "$dropin" || fail "section"
grep -qx 'systemctl --no-block try-restart systemd-timesyncd.service' "$calls" || fail "nudge"
[ "$(restarts)" = 1 ] || fail "one restart"

# 2. A changed offer replaces it; junk and unusable addresses are ignored.
DHCP4_NTP_SERVERS='198.51.100.7 * 0.0.0.0 127.0.0.1 239.1.1.1 evil;reboot' hook wlan0 dhcp4-change
grep -qx 'NTP=198.51.100.7' "$dropin" || fail "changed offer"

# 3. A synced service is never restarted, whatever the event, and nothing is
#    restarted when the state cannot be read.
for state in yes ''; do
  echo "$state" > "$scratch/synced"
  DHCP4_NTP_SERVERS=192.0.2.9 hook wlan0 up
  CONNECTIVITY_STATE=FULL hook '' connectivity-change
  [ "$(restarts)" = 0 ] || fail "restarted with synced='$state'"
done
grep -qx 'NTP=192.0.2.9' "$dropin" || fail "the file is still refreshed"
echo no > "$scratch/synced"

# 4. Two connections: both count, and each goes with its own connection.
DHCP4_NTP_SERVERS=192.0.2.5 hook eth0 up
grep -qx 'NTP=192.0.2.5 192.0.2.9' "$dropin" || fail "two connections"
hook eth0 down
grep -qx 'NTP=192.0.2.9' "$dropin" || fail "one connection left"
# The last one no longer offers a server: the file goes.
hook wlan0 dhcp4-change
[ ! -e "$dropin" ] || fail "removed when the offer is gone"
DHCP4_NTP_SERVERS=192.0.2.9 hook wlan0 up
hook wlan0 down
[ ! -e "$dropin" ] || fail "removed when the connection is gone"

# 5. A time server set on the Pi wins: nothing automatic is written, and a
#    file already there is taken away. 50-local.conf itself is never touched.
DHCP4_NTP_SERVERS=192.0.2.9 hook wlan0 up
[ -e "$dropin" ]
for own in 50-local.conf 60-sentryusb-time-server.conf; do
  printf '[Time]\nNTP=203.0.113.1\n' > "$scratch/etc/timesyncd.conf.d/$own"
  DHCP4_NTP_SERVERS=192.0.2.9 hook wlan0 dhcp4-change
  [ ! -e "$dropin" ] || fail "$own must win"
  [ "$(restarts)" = 1 ] || fail "still nudged with $own"
  [ "$(cat "$scratch/etc/timesyncd.conf.d/$own")" = $'[Time]\nNTP=203.0.113.1' ] || fail "$own was changed"
  rm "$scratch/etc/timesyncd.conf.d/$own"
done
# It is read after 50-local.conf, so a file added later is tried first too.
[[ "$(basename "$dropin")" > 60-sentryusb-time-server.conf ]]

# 6. Sentry USB's own call reads what is connected now, and restarts nothing.
printf 'GENERAL.DEVICE:wlan0\nDHCP4.OPTION[1]:requested_ntp_servers = 1\nDHCP4.OPTION[2]:ntp_servers = 192.0.2.44\n\nGENERAL.DEVICE:lo\n' > "$scratch/nmcli"
hook none sentryusb-rebuild
grep -qx 'NTP=192.0.2.44' "$dropin" || fail "rebuild from nmcli"
[ "$(restarts)" = 0 ] || fail "rebuild restarts nothing"
# NetworkManager not answering keeps what is known.
rm "$scratch/nmcli"
hook none sentryusb-rebuild
grep -qx 'NTP=192.0.2.44' "$dropin" || fail "kept without nmcli"

# 7. timesyncd gives no list of its own: the Debian servers are the fallback.
: > "$scratch/fallback"
DHCP4_NTP_SERVERS=192.0.2.3 hook wlan0 up
grep -q '^NTP=0.debian.pool.ntp.org ' "$dropin" || fail "fallback names"

# 8. Other time services: only the running one is restarted.
for service in ntpsec ntp chrony; do
  echo "$service" > "$scratch/active"
  hook wlan0 up
  [ "$(grep try-restart "$calls")" = "systemctl --no-block try-restart $service.service" ] || fail "$service"
done
echo none > "$scratch/active"
hook wlan0 up
[ ! -s "$calls" ] || fail "no time service, nothing to do"
echo systemd-timesyncd > "$scratch/active"

# 9. Other events do nothing; limited connectivity does not nudge.
hook wlan0 pre-up; hook '' hostname
[ ! -s "$calls" ] || fail "unrelated action"
CONNECTIVITY_STATE=LIMITED hook '' connectivity-change
[ ! -s "$calls" ] || fail "limited connectivity"
CONNECTIVITY_STATE=FULL hook '' connectivity-change
[ "$(restarts)" = 1 ] || fail "full connectivity"

# ── The runtime patch ────────────────────────────────────────────────────
python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch/patch.sh" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
def function(name):
    match = re.search(r'^' + name + r'\(\) \{.*?^\}\n', source, re.M | re.S)
    assert match, name + ' is missing'
    return match[0]
# Its body holds the script it installs, so it has more than one closing brace.
start = source.index('\napply_time_sync() {') + 1
main = source[start:source.index('\n}\n', source.index('local need_script', start)) + 3]
assert 'run_patch apply_time_sync\n' in source, 'the patch is not in the run list'
open(sys.argv[2], 'w').write(main + ''.join(map(function, ['with_root_rw', 'write_text_file', '_time_sync_write'])))
PY
log() { echo "[patches] $1"; }
warn() { echo "[patches] $1" >&2; }
err() { echo "[patches] ERROR $1" >&2; }
source "$scratch/patch.sh"
export SENTRYUSB_NM_DIR=$scratch/nm SENTRYUSB_SYSTEMD_DIR=$scratch/systemd
export SENTRYUSB_UNIT_DIRS="$scratch/units-a $scratch/units-b" SENTRYUSB_RESOLV_CONF=$scratch/resolv.conf
mkdir -p "$scratch/units-b" "$scratch/systemd"
script=$scratch/nm/dispatcher.d/60-sentryusb-timesync
dns=$scratch/systemd/systemd-timesyncd.service.d/sentryusb-dns.conf
rm -rf "$scratch/state" "$dropin"

# 10. No NetworkManager, resolv.conf a plain file: nothing to do.
: > "$scratch/units-b/systemd-timesyncd.service"
: > "$scratch/resolv.conf"; : > "$calls"
apply_time_sync | grep -q 'already current'
[ ! -s "$calls" ] || fail "root must stay as it is"
[ ! -e "$scratch/systemd/systemd-timesyncd.service.d" ]

# 11. resolv.conf points into /tmp: the installed services get the drop-in
#     (an alias does not), the script is installed, root is locked again, and
#     the router's server is used at once.
rm "$scratch/resolv.conf"; ln -s /tmp/resolv.conf "$scratch/resolv.conf"
: > "$scratch/units-b/ntpsec.service"; ln -s ntpsec.service "$scratch/units-b/ntp.service"
mkdir -p "$scratch/nm"
printf 'GENERAL.DEVICE:wlan0\nDHCP4.OPTION[2]:ntp_servers = 192.0.2.44\n' > "$scratch/nmcli"
apply_time_sync > /dev/null
cmp "$script" "$root/setup/pi/nm-timesync.sh" || fail "installed script differs from setup/pi/nm-timesync.sh"
[ -x "$script" ] || fail "not executable"
[ "$(tail -2 "$dns")" = $'[Service]\nPrivateTmp=no' ] || fail "PrivateTmp"
[ -e "$scratch/systemd/ntpsec.service.d/sentryusb-dns.conf" ] || fail "ntpsec"
[ ! -e "$scratch/systemd/ntp.service.d" ] && [ ! -e "$scratch/systemd/chrony.service.d" ] || fail "only installed services"
[ "$(grep -E '^(mount|sync)' "$calls")" = $'mount -o remount,rw /\nsync -f /\nmount -o remount,ro /' ] || fail "root relock"
grep -qx 'systemctl daemon-reload' "$calls"
[ "$(restarts)" = 1 ] || fail "unsynced: one restart"
grep -qx 'NTP=192.0.2.44' "$dropin" || fail "router's server used at once"

# 12. Again: nothing changes, root stays locked.
: > "$calls"
apply_time_sync | grep -q 'already current'
[ ! -s "$calls" ] || fail "idempotent"

# 13. An older script is replaced; a synced service is not restarted.
echo '#!/bin/bash' > "$script"; echo yes > "$scratch/synced"
apply_time_sync > /dev/null
cmp "$script" "$root/setup/pi/nm-timesync.sh"
[ "$(restarts)" = 0 ] || fail "synced service restarted"

# 14. A failed write is reported, and root is locked again.
rm -rf "$scratch/nm"; mkdir "$scratch/nm"; : > "$scratch/nm/dispatcher.d"; : > "$calls"
if apply_time_sync > /dev/null 2>&1; then fail "failure must be reported"; fi
[ "$(tail -1 "$calls")" = 'mount -o remount,ro /' ] || fail "relock after a failure"

echo "time sync: ok"
