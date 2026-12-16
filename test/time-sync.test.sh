#!/usr/bin/env bash
# The NetworkManager script that gives systemd-timesyncd one list of time
# servers and nudges an unsynced time service, and the runtime patch that
# installs it. Fake folders and stubbed tools; never the real system.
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
cat > "$bin/ip" <<STUB
#!/bin/sh
[ "\$*" = "-4 route show default" ] || exit 1
cat "$scratch/routes"
STUB
# Sentry USB's program: answers for the servers named in the file "answers"
# (those in "wrong" have another time than the others, those in "doubtful" are
# behind the time the Pi saved, those in "refused" can not be right), says what "clock" holds,
# and syncs the clock like another caller would when "sync-meanwhile" is there.
cat > "$bin/program" <<STUB
#!/bin/sh
[ "\$1 \$2" = "ask-time-servers --" ] || exit 2
shift 2
echo "asked \$*" >> "$calls"
echo "INFO some log line"
for server; do grep -qxF -- "\$server" "$scratch/answers" && echo "answered \$server"; done
for server; do grep -qxF -- "\$server" "$scratch/wrong" && echo "wrong \$server"; done
for server; do grep -qxF -- "\$server" "$scratch/doubtful" && echo "doubtful \$server"; done
for server; do grep -qxF -- "\$server" "$scratch/refused" && echo "refused \$server"; done
cat "$scratch/clock"
[ ! -e "$scratch/sync-meanwhile" ] || echo yes > "$scratch/synced"
[ ! -e "$scratch/hang" ] || exec sleep 60
exit 0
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
export SENTRYUSB_PROGRAM=$bin/program
: > "$scratch/routes"; : > "$scratch/answers"; : > "$scratch/wrong"
: > "$scratch/doubtful"; : > "$scratch/refused"; : > "$scratch/clock"
dropin=$scratch/run/90-sentryusb-dhcp.conf
internet="pool-a.example pool-b.example time.cloudflare.com time.google.com time.nist.gov 162.159.200.1 129.6.15.28"
# The runtime file holds exactly these servers, after the line that clears
# what the other files named.
holds() { [ "$(grep '^NTP=' "$dropin")" = "NTP=
NTP=$1" ] || { cat "$dropin" >&2; fail "$2"; }; }
hook() { : > "$calls"; bash "$root/setup/pi/nm-timesync.sh" "$@"; }
restarts() { grep -c 'try-restart' "$calls" || true; }

# 1. The router's server is used first, the usual ones after it, and the
#    unsynced service is restarted once.
DHCP4_NTP_SERVERS="192.0.2.1 192.0.2.2" hook wlan0 up
holds "192.0.2.1 192.0.2.2 $internet" "runtime file"
grep -qx '\[Time\]' "$dropin" || fail "section"
grep -qx 'systemctl --no-block try-restart systemd-timesyncd.service' "$calls" || fail "nudge"
[ "$(restarts)" = 1 ] || fail "one restart"

# 2. A changed offer replaces it; junk and unusable addresses are ignored.
DHCP4_NTP_SERVERS='198.51.100.7 * 0.0.0.0 127.0.0.1 239.1.1.1 evil;reboot' hook wlan0 dhcp4-change
holds "198.51.100.7 $internet" "changed offer"

# 3. A synced service is never restarted, whatever the event, and nothing is
#    restarted when the state cannot be read.
for state in yes ''; do
  echo "$state" > "$scratch/synced"
  DHCP4_NTP_SERVERS=192.0.2.9 hook wlan0 up
  [ ! -s "$calls" ] || fail "a synced clock: nobody is asked"
  CONNECTIVITY_STATE=FULL hook '' connectivity-change
  [ "$(restarts)" = 0 ] || fail "restarted with synced='$state'"
done
holds "192.0.2.9 $internet" "the file is still refreshed"
echo no > "$scratch/synced"

# 4. Two connections: both count, and each goes with its own connection.
DHCP4_NTP_SERVERS=192.0.2.5 hook eth0 up
holds "192.0.2.5 192.0.2.9 $internet" "two connections"
hook eth0 down
holds "192.0.2.9 $internet" "one connection left"
# The last one no longer offers a server: the others stay.
hook wlan0 dhcp4-change
holds "$internet" "the offer is gone"
DHCP4_NTP_SERVERS=192.0.2.9 hook wlan0 up
hook wlan0 down
holds "$internet" "the connection is gone"

# 5. A time server set on the Pi is first, then the gateway (of the route used
#    first), the router's offer and the internet, each once. The files
#    themselves are never touched.
printf 'default via 198.51.100.1 dev eth0 proto dhcp metric 600\ndefault via 192.0.2.1 dev wlan0 proto dhcp src 192.0.2.50 metric 100 \ndefault via 198.51.100.9 dev usb0 metric 50 linkdown\n' > "$scratch/routes"
for own in 50-local.conf 60-sentryusb-time-server.conf; do
  # The setting's file repeats the usual servers on a second line.
  text=$'[Time]\nNTP=203.0.113.1\n'
  [ "$own" = 50-local.conf ] || text+=$'NTP=pool-b.example\n'
  printf '%s' "$text" > "$scratch/etc/timesyncd.conf.d/$own"
  DHCP4_NTP_SERVERS="192.0.2.1 192.0.2.9" hook wlan0 dhcp4-change
  holds "203.0.113.1 192.0.2.1 192.0.2.9 $internet" "$own is first, then the gateway"
  [ "$(restarts)" = 1 ] || fail "nudged with $own"
  [ "$(cat "$scratch/etc/timesyncd.conf.d/$own")" = "${text%$'\n'}" ] || fail "$own was changed"
  rm "$scratch/etc/timesyncd.conf.d/$own"
done
grep -qx '# gateway=192.0.2.1' "$dropin" && grep -qx '# router=192.0.2.1 192.0.2.9' "$dropin" || fail "where they come from"
# Two files and the main one, read the way systemd does; other sections,
# comments and junk do not count.
printf '[Other]\nNTP=no.example\n[Time]\nNTP=192.0.2.3 192.0.2.1\nFallbackNTP=no.example\n' > "$SENTRYUSB_TIMESYNCD_CONF"
printf '[Time]\n#NTP=no.example\nNTP = 203.0.113.2 $(x) -x\r\n' > "$scratch/etc/timesyncd.conf.d/60-x.conf"
hook wlan0 dhcp4-change
holds "192.0.2.3 192.0.2.1 203.0.113.2 $internet" "several files"
printf '[Time]\nNTP=\nNTP=203.0.113.2\n' > "$scratch/etc/timesyncd.conf.d/60-x.conf"
hook wlan0 dhcp4-change
holds "203.0.113.2 192.0.2.1 $internet" "an empty line clears"
rm "$scratch/etc/timesyncd.conf.d/60-x.conf"
printf '[Time]\n#NTP=\n' > "$SENTRYUSB_TIMESYNCD_CONF"

# 5b. The owner's case: the own file names the silent gateway. All are asked
#     at once, those that answer come first in the order of the list, the
#     silent ones after them, and timesyncd is restarted once.
printf '[Time]\nNTP=192.0.2.1\n' > "$scratch/etc/timesyncd.conf.d/50-local.conf"
printf '%s\n' 129.6.15.28 pool-b.example not-in-the-list.example > "$scratch/answers"
hook wlan0 up
grep -qx "asked 192.0.2.1 $internet" "$calls" || fail "all are asked"
holds "pool-b.example 129.6.15.28 192.0.2.1 pool-a.example time.cloudflare.com time.google.com time.nist.gov 162.159.200.1" "those that answer first"
[ "$(restarts)" = 1 ] || fail "one restart"
# Synced: an event does not put the silent one back in front.
echo yes > "$scratch/synced"
hook wlan0 dhcp4-change
grep -q '^NTP=pool-b.example ' "$dropin" || fail "the order was lost"
[ ! -s "$calls" ] || fail "synced: nothing to do"
# The gateway answers too: it is number 1.
echo no > "$scratch/synced"
echo 192.0.2.1 >> "$scratch/answers"
hook none sentryusb-retry
holds "192.0.2.1 pool-b.example 129.6.15.28 pool-a.example time.cloudflare.com time.google.com time.nist.gov 162.159.200.1" "the gateway is first"
[ "$(restarts)" = 1 ] || fail "retry restarts"
# The clock got synced while asking: no restart.
touch "$scratch/sync-meanwhile"
hook none sentryusb-retry
[ "$(restarts)" = 0 ] || fail "restarted a clock synced meanwhile"
rm "$scratch/sync-meanwhile"
# A retry with a synced clock, or where timesyncd is not used, does nothing.
hook none sentryusb-retry
[ ! -s "$calls" ] || fail "retry while synced"
echo no > "$scratch/synced"; echo ntpsec > "$scratch/active"
hook none sentryusb-retry
[ ! -s "$calls" ] || fail "retry without timesyncd"
hook wlan0 up
if grep -q asked "$calls"; then fail "asked for another time service"; fi
echo systemd-timesyncd > "$scratch/active"
# The gateway has another time than the others: it goes to the very end.
echo no > "$scratch/synced"
printf '%s\n' 129.6.15.28 pool-b.example > "$scratch/answers"; echo 192.0.2.1 > "$scratch/wrong"
hook none sentryusb-retry
sorted="pool-b.example 129.6.15.28 pool-a.example time.cloudflare.com time.google.com time.nist.gov 162.159.200.1 192.0.2.1"
holds "$sorted" "a gateway with a wrong clock is last"
# A round without any answer keeps the good order and restarts nothing.
: > "$scratch/answers"; : > "$scratch/wrong"
hook none sentryusb-retry
holds "$sorted" "a lost round threw the order away"
[ "$(restarts)" = 0 ] || fail "restarted although nobody answers"
# A connection that comes up then nudges, with that order.
hook wlan0 up
holds "$sorted" "up without an answer"
[ "$(restarts)" = 1 ] || fail "up nudges"
# Nobody answers and there is no list yet: the plain order.
rm "$dropin"
hook none sentryusb-retry
holds "192.0.2.1 $internet" "plain order"
[ "$(restarts)" = 1 ] || fail "a new list is loaded"
# The program hangs, is an old one or is missing: the plain order too, soon.
touch "$scratch/hang"; before=$SECONDS
hook wlan0 up
[ $((SECONDS - before)) -le 8 ] || fail "waited for a hanging program"
holds "192.0.2.1 $internet" "hanging program"
[ "$(restarts)" = 1 ] || fail "nudged with a hanging program"
rm "$scratch/hang"
for SENTRYUSB_PROGRAM in "$scratch/missing" "$bin/mount"; do
  hook wlan0 up
  holds "192.0.2.1 $internet" "no program"
  [ "$(restarts)" = 1 ] || fail "nudged without the program"
done
SENTRYUSB_PROGRAM=$bin/program
# The runtime file is read last, so it hides a file edited later. The server
# looks for that: the list is made again, also while the clock is synced.
[[ "$(basename "$dropin")" > 60-sentryusb-time-server.conf ]]
echo yes > "$scratch/synced"
[ -z "$(hook none sentryusb-check)" ] && [ ! -s "$calls" ] || fail "nothing was edited"
printf '[Time]\nNTP=192.0.2.5\n' > "$scratch/etc/timesyncd.conf.d/50-local.conf"
echo pool-b.example > "$scratch/answers"
[ "$(hook none sentryusb-check)" = changed ] || fail "an edited file"
holds "pool-b.example 192.0.2.5 192.0.2.1 pool-a.example time.cloudflare.com time.google.com time.nist.gov 162.159.200.1 129.6.15.28" "the edited server is in, those that answer first"
[ "$(restarts)" = 0 ] || fail "the server restarts it, not the check"
[ -z "$(hook none sentryusb-check)" ] || fail "only once"
: > "$scratch/answers"
printf '[Time]\nNTP=192.0.2.6 192.0.2.5\n' > "$scratch/etc/timesyncd.conf.d/50-local.conf"
hook none sentryusb-check > /dev/null
holds "192.0.2.6 192.0.2.5 192.0.2.1 $internet" "nobody answers: the edited order"
printf '[Time]\nNTP=192.0.2.5 192.0.2.6\n' > "$scratch/etc/timesyncd.conf.d/50-local.conf"
[ "$(hook none sentryusb-check)" = changed ] || fail "only the order was edited"
holds "192.0.2.5 192.0.2.6 192.0.2.1 $internet" "the new order"
rm "$scratch/etc/timesyncd.conf.d/50-local.conf"
hook none sentryusb-check > /dev/null
holds "192.0.2.1 $internet" "a removed file"
# Without our file the others count as they are.
mv "$dropin" "$scratch/kept"
[ -z "$(hook none sentryusb-check)" ] && [ ! -e "$dropin" ] || fail "check without our file"
mv "$scratch/kept" "$dropin"
echo no > "$scratch/synced"
: > "$scratch/routes"

# 5c. The gateway alone answers, with a time that can not be right: it is
#     left out, so timesyncd never comes to it while the others are silent.
printf 'default via 192.0.2.1 dev wlan0\n' > "$scratch/routes"
for why in doubtful refused; do
  rm -f "$dropin"
  hook none sentryusb-rebuild
  holds "192.0.2.1 $internet" "before it answers"
  echo 192.0.2.1 > "$scratch/$why"
  hook none sentryusb-retry
  holds "$internet" "$why: left out"
  [ "$(restarts)" = 1 ] || fail "$why: timesyncd drops it"
  hook none sentryusb-retry
  grep -q '^asked 192.0.2.1 ' "$calls" || fail "$why: asked again, its clock may be set by now"
  [ "$(restarts)" = 0 ] || fail "$why: nothing new, nothing to restart"
  : > "$scratch/$why"
  hook wlan0 up
  holds "$internet" "$why: a round without an answer"
  echo pool-b.example > "$scratch/answers"; echo 192.0.2.1 > "$scratch/$why"
  hook none sentryusb-retry
  holds "pool-b.example pool-a.example time.cloudflare.com time.google.com time.nist.gov 162.159.200.1 129.6.15.28" "$why: another one answers"
  : > "$scratch/answers"
  # Online for minutes and nobody else answers: the saved time may be wrong,
  # so it does not count. A server that is refused stays out.
  hook none sentryusb-retry long
  if [ "$why" = doubtful ]; then
    holds "192.0.2.1 $internet" "the only one is used in the end"
    [ "$(restarts)" = 1 ] || fail "the only one is loaded"
  else
    [ "$(restarts)" = 0 ] && ! grep '^NTP=' "$dropin" | grep -qw 192.0.2.1 || fail "refused: never"
  fi
  # It has the time of the others now: back in front.
  : > "$scratch/$why"; printf '%s\n' 192.0.2.1 pool-b.example > "$scratch/answers"
  hook none sentryusb-retry
  holds "192.0.2.1 pool-b.example pool-a.example time.cloudflare.com time.google.com time.nist.gov 162.159.200.1 129.6.15.28" "$why: back"
  grep -qx '# left-out=' "$dropin" || fail "$why: nothing is left out"
  : > "$scratch/answers"
done

# 5d. A synced clock is compared once for each connection.
pending=$scratch/state/compare
compare() { hook none sentryusb-compare; }
asked() { grep -c '^asked' "$calls" || true; }
echo 192.0.2.1 > "$scratch/answers"
hook wlan0 up
[ -e "$pending" ] || fail "a new connection: to be compared"
# The router alone set it, wrong. Nobody to compare with yet: nothing happens.
echo yes > "$scratch/synced"
compare
[ "$(asked) $(restarts)" = "1 0" ] && [ -e "$pending" ] || fail "nobody to compare with"
# The internet is there.
printf '%s\n' pool-a.example pool-b.example > "$scratch/answers"
echo 192.0.2.1 > "$scratch/wrong"; echo 'clock off' > "$scratch/clock"
CONNECTIVITY_STATE=FULL hook '' connectivity-change
[ "$(restarts)" = 1 ] || fail "a clock that is off: restarted although synced"
holds "pool-a.example pool-b.example time.cloudflare.com time.google.com time.nist.gov 162.159.200.1 129.6.15.28 192.0.2.1" "the wrong one is last"
# Right now: looked at once more, then never again for this connection.
echo 'clock right' > "$scratch/clock"
compare
[ "$(asked) $(restarts)" = "1 0" ] && [ ! -e "$pending" ] || fail "a clock that agrees is left alone"
compare; [ ! -s "$calls" ] || fail "only once"
CONNECTIVITY_STATE=FULL hook '' connectivity-change; [ ! -s "$calls" ] || fail "only once, by event"
hook wlan0 dhcp4-change
[ ! -e "$pending" ] || fail "a renewed address is no new connection"
# No two servers ever answer: five rounds, not for ever.
: > "$scratch/clock"
hook wlan0 up
for _ in 1 2 3 4 5; do compare; [ "$(asked) $(restarts)" = "1 0" ] || fail "a round"; done
compare; [ ! -s "$calls" ] || fail "given up"
# Nor does a restart that does not help go on for ever.
echo 'clock off' > "$scratch/clock"
hook wlan0 up
for _ in 1 2 3 4 5; do compare; [ "$(restarts)" = 1 ] || fail "still off"; done
compare; [ ! -s "$calls" ] || fail "restarted for ever"
# Not while unsynced (sentryusb-retry does it then), nor for another service.
hook wlan0 up; echo no > "$scratch/synced"
compare; [ ! -s "$calls" ] && [ -e "$pending" ] || fail "compared while unsynced"
echo yes > "$scratch/synced"; echo chrony > "$scratch/active"
compare; [ ! -s "$calls" ] || fail "compared for another service"
# With another service there is nothing to compare, so nothing stays pending.
rm "$pending"
for service in chrony ntp ntpsec; do
  echo "$service" > "$scratch/active"
  hook wlan0 up; hook none sentryusb-rebuild
  [ ! -e "$pending" ] || fail "$service: a check is pending for ever"
done
echo systemd-timesyncd > "$scratch/active"; echo no > "$scratch/synced"
: > "$scratch/clock"; : > "$scratch/answers"; : > "$scratch/wrong"; : > "$scratch/routes"
rm "$dropin"

# 6. Sentry USB's own call reads what is connected now, and restarts nothing.
printf 'GENERAL.DEVICE:wlan0\nDHCP4.OPTION[1]:requested_ntp_servers = 1\nDHCP4.OPTION[2]:ntp_servers = 192.0.2.44\n\nGENERAL.DEVICE:lo\n' > "$scratch/nmcli"
hook none sentryusb-rebuild
grep -q '^NTP=192.0.2.44 ' "$dropin" || fail "rebuild from nmcli"
[ "$(restarts)" = 0 ] || fail "rebuild restarts nothing"
# NetworkManager not answering keeps what is known.
rm "$scratch/nmcli"
hook none sentryusb-rebuild
grep -q '^NTP=192.0.2.44 ' "$dropin" || fail "kept without nmcli"

# 7. timesyncd gives no list of its own: the Debian servers are used.
: > "$scratch/fallback"
DHCP4_NTP_SERVERS=192.0.2.3 hook wlan0 up
grep -q '^NTP=192.0.2.3 0.debian.pool.ntp.org 1.debian' "$dropin" || fail "fallback names"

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
grep -q '^NTP=192.0.2.44 ' "$dropin" || fail "router's server used at once"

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
