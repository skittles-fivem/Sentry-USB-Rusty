#!/usr/bin/env bash
# The Wi-Fi keeper (run/wifi-keeper) against fake /sys, /proc, /run and
# /mutable folders with every command stubbed, and the patch that installs its
# service. No real network, service or restart is touched.
# shellcheck disable=SC2034,SC2317,SC2015
set -uo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(readlink -f "$(mktemp -d)")
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*"; echo '--- calls'; cat "$work/calls" 2>/dev/null; echo '--- log'; cat "$LOG_FILE" 2>/dev/null; exit 1; }

# Without NetworkManager it ends by itself, and systemd leaves it at that.
mkdir "$work/empty"
out=$(PATH=$work/empty "$(command -v bash)" "$root/run/wifi-keeper") || fail 'without NetworkManager: an error'
[[ $out == *'not in use'* ]] || fail "without NetworkManager: $out"

S=$work/sys P=$work/proc R=$work/run D=$work/mutable T=$work/tmp
export WIFI_KEEPER_TEST=1 WIFI_KEEPER_SYS=$S WIFI_KEEPER_PROC=$P WIFI_KEEPER_RUN=$R WIFI_KEEPER_TMP=$T WIFI_KEEPER_DATA=$D
export WIFI_KEEPER_PROFILES=$work/profiles WIFI_LINK_CONFIGS=$work/sentryusb.conf WIFI_LINK_SETUP_MARKERS=$work/SENTRYUSB_SETUP_STARTED
LOG_FILE=$D/archiveloop.log
# shellcheck source=/dev/null
source "$root/run/wifi-keeper"

# ── The stubbed world ──
HOME_ID=11111111-1111-1111-1111-111111111111 OTHER_ID=22222222-2222-2222-2222-222222222222
call() { echo "$*" >> "$work/calls"; }
calls() { cat "$work/calls" 2>/dev/null || true; }
timeout() { while [[ $1 == -k ]]; do shift 2; done; shift; "$@"; }
sleep() { call "sleep $1"; }
mountpoint() { [[ $mounted == yes ]]; }
rfkill() { call "rfkill $*"; }
ping() { [[ $gateway == yes ]]; }
pgrep() {
  case "$*" in
    '-x file-storage') [[ -z $storage_pid ]] || echo "$storage_pid" ;;
    '-f '*) [[ $snapshot != no && $snapshot =~ $2 ]] ;;
    *) return 1 ;;
  esac
}
systemctl() {
  case "$*" in
    '--quiet is-enabled NetworkManager.service') [[ $nm_enabled == yes ]] ;;
    *) call "systemctl $*"; [[ $* != *restart*NetworkManager* || $services_heal == no ]] || { nm=yes; echo yes > "$work/nm"; } ;;
  esac
}
nmcli() {
  [[ $(cat "$work/nm") == yes ]] || return 124
  case "$*" in
    '-t -f DEVICE,TYPE,STATE device') if [[ -e $work/devices ]]; then printf '%b' "$(cat "$work/devices")"; else printf '%b' "$devices"; fi ;;
    '-t -f UUID,TYPE,AUTOCONNECT connection show') printf '%b' "$profiles" ;;
    '-g 802-11-wireless.mode,connection.interface-name,802-11-wireless.ssid,802-11-wireless.hidden connection show uuid '*)
      case $6 in
        "$HOME_ID") printf 'infrastructure\n%s\nho\\:me\n%s\n' "$nm_bound" "$nm_hidden" ;;
        "$OTHER_ID") printf 'infrastructure\n\nother\nno\n' ;;
        *) printf 'ap\nap0\nhotspot\nno\n' ;;
      esac ;;
    '-t -f SSID device wifi list --rescan '*) eval "$on_scan"; local v="scan_${10}"; [[ ${!v} != fail ]] || return 1; printf '%b' "${!v}" ;;
    '--wait 30 connection up '*) call "up ${*: -1} ${6:0:1}"; eval "$on_up"; [[ $join_ok == yes ]] ;;
    'connection modify '*) call "nmcli $*" ;;
    'radio wifi on') ;;
    *) fail "unexpected: nmcli $*" ;;
  esac
}
reset_world() {
  rm -rf "$S" "$P" "$R" "$D" "$T" "$work/calls" "$work/devices" "$work/sentryusb.conf" "$work/profiles" "$work"/SENTRYUSB_*
  mkdir -p "$S/class/net/wlan0/wireless" "$S/class/net/wlan1/wireless" "$P/net" "$P/77" "$R" "$D" "$T" "$work/profiles"
  mkdir -p "$S/devices/usb2/2-1"; ln -s ../../../devices/usb2/2-1 "$S/class/net/wlan1/device"
  printf 'iface=wlan1\nusb=/sys/devices/usb2/2-1\nid=37ad:0104\n' > "$D/sentryusb_wifi_link.state"
  printf 'Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\n' > "$P/net/route"
  : > "$P/locks"; echo yes > "$work/nm"; echo 'write_bytes: 5000' > "$P/77/io"
  printf '[connection]\ntype=wifi\n' > "$work/profiles/home.nmconnection"
  mounted=yes gateway=no storage_pid=77 snapshot=no nm_enabled=yes services_heal=no join_ok=no nm_bound='' nm_hidden=no on_scan='' on_up=''
  devices='wlan0:wifi:disconnected\nwlan1:wifi:disconnected\neth0:ethernet:unavailable\nap0:wifi:connected\n'
  profiles="$HOME_ID:802-11-wireless:yes\n33333333-3333-3333-3333-333333333333:802-11-wireless:yes\n"
  scan_wlan0='Cafe\n' scan_wlan1='Cafe\nho\\:me\n'
  clock=10000
  reset_state
}
# $1 minutes.
minutes() { local i; for ((i = 0; i < $1; i++)); do clock=$((clock + 60)); echo "$clock.50 1.0" > "$P/uptime"; tick >/dev/null || true; done; }
count() { calls | grep -c "^$1" || true; }
services() { count 'systemctl restart NetworkManager'; }
restarts() { count 'systemctl reboot'; }
quiet_calls() { [[ -z $(calls) ]] || fail "did something: $1"; }

# 1. A saved network in range and nothing connected: joined within a minute,
#    on the interface that sees it, with nothing reset and no name logged.
reset_world; join_ok=yes; minutes 1
[[ $(calls) == 'up wlan1 1' ]] || fail 'not joined'
grep -q 'wlan1 was not connected; it joined' "$LOG_FILE" || fail 'join not logged'
! grep -q 'ho:me\|Cafe' "$LOG_FILE" || fail 'a network name in the log'
#    Its state does not depend on the archive loop: an archive that still
#    runs or hangs, Travel Mode and a setup that failed don't stop a join.
for state in archive travel failed-setup cable; do
  reset_world; join_ok=yes
  case $state in
    archive) : > "$T/archive-cycle" ;;
    travel) echo 'export TRAVEL_MODE_ENABLED=yes' > "$work/sentryusb.conf" ;;
    failed-setup) : > "$work/SENTRYUSB_SETUP_STARTED"; : > "$work/SENTRYUSB_SETUP_ERROR" ;;
    cable) devices="${devices/unavailable/connected}" ;;
  esac
  minutes 1; [[ $(count up) == 1 ]] || fail "no join: $state"
done
#    The other interface is used when it is the one that sees the network.
reset_world; join_ok=yes; rm -rf "$S/class/net/wlan1"; devices='wlan0:wifi:disconnected\n' scan_wlan0='ho\\:me\n'; minutes 1
[[ $(calls) == 'up wlan0 1' ]] || fail 'the remaining interface was not used'

# 2. A working connection, one in progress, or a reason to keep out: nothing.
reset_world; devices='wlan0:wifi:disconnected\nwlan1:wifi:connected\n'; minutes 70; quiet_calls connected
reset_world; devices='wlan1:wifi:connecting (getting IP configuration)\n'; minutes 10; quiet_calls connecting
#    The scan made NetworkManager join, or start to, or the hotspot, setup or
#    an update started meanwhile: the new state counts, not the old one.
for state in connected 'connecting (configuring)'; do
  reset_world; on_scan="echo 'wlan0:wifi:disconnected\\nwlan1:wifi:$state\\n' > '$work/devices'"; minutes 1; quiet_calls "$state since the scan"
  reset_world; on_scan="echo 'wlan0:wifi:$state\\nwlan1:wifi:disconnected\\n' > '$work/devices'"; minutes 1; quiet_calls "the other interface $state since the scan"
done
reset_world; on_scan='mkdir -p "$S/class/net/ap0"'; minutes 1; quiet_calls 'hotspot since the scan'
reset_world; on_scan=': > "$work/SENTRYUSB_SETUP_STARTED"'; minutes 1; quiet_calls 'setup since the scan'
reset_world; scan_wlan1='Cafe\n'; minutes 120; quiet_calls 'out of range'
reset_world; scan_wlan0='' scan_wlan1=''; minutes 120; quiet_calls 'no networks at all'
reset_world; profiles=''; minutes 70; quiet_calls 'no saved network'
reset_world; clock=0; minutes 1; quiet_calls 'just started'
out_of_the_way() { minutes 70; quiet_calls "$1"; }
reset_world; mkdir "$S/class/net/ap0"; out_of_the_way hotspot
reset_world; printf '{\n  "mode": "auto"\n}' > "$D/sentryusb_away_mode.json"; out_of_the_way 'automatic Away Mode'
reset_world; printf '{\n  "remaining_sec": 300\n}' > "$D/sentryusb_away_mode.json"; out_of_the_way 'Away Mode timer'
reset_world; : > "$work/SENTRYUSB_SETUP_STARTED"; out_of_the_way setup
reset_world; : > "$T/sentryusb-update.lock"
echo "1: FLOCK  ADVISORY  WRITE 42 $(python3 -c 'import os, sys; s = os.stat(sys.argv[1]); print("%02x:%02x:%d" % (os.major(s.st_dev), os.minor(s.st_dev), s.st_ino))' "$T/sentryusb-update.lock") 0 EOF" > "$P/locks"
out_of_the_way update
reset_world; mkdir "$D/wifi-firmware"; echo '{"state": "running"}' > "$D/wifi-firmware/state.json"; out_of_the_way 'firmware job'
#    A timer that ran out and a finished setup are no reason.
reset_world; join_ok=yes; printf '{\n  "remaining_sec": 0\n}' > "$D/sentryusb_away_mode.json"
: > "$work/SENTRYUSB_SETUP_STARTED"; : > "$work/SENTRYUSB_SETUP_FINISHED"; minutes 1
[[ $(count up) == 1 ]] || fail 'kept out for nothing'
#    Nor while the link watchdog holds the lock.
reset_world; exec 8> "$R/sentryusb_wifi_watchdog.lock"; flock -n 8; minutes 5; quiet_calls 'locked'; exec 8>&-
minutes 1; [[ $(count up) == 1 ]] || fail 'no join after the lock was free'

# 3. Two saved networks in range: a failed one does not hide the other.
reset_world; profiles="$HOME_ID:802-11-wireless:yes\n$OTHER_ID:802-11-wireless:yes\n"; scan_wlan1='ho\\:me\nother\n'; minutes 2
[[ $(calls | tr '\n' '|') == 'up wlan1 1|up wlan1 2|' ]] || fail 'always the same network'
#    A network tied to a missing interface is let go after 5 minutes.
reset_world; join_ok=yes nm_bound=wlan7; minutes 5; quiet_calls 'tied, missing for a moment'
minutes 1
[[ $(calls | tr '\n' '|') == "nmcli connection modify --temporary uuid $HOME_ID connection.interface-name |up wlan1 1|" ]] || fail 'tied network not freed'
#    Tied to one that is there: left alone.
reset_world; nm_bound=wlan0; minutes 20; quiet_calls 'tied to the other interface'
#    A hidden network never shows: tried now and then, without a word.
reset_world; nm_hidden=yes scan_wlan1='Cafe\n'; minutes 20
[[ $(count up) == 2 && ! -s $LOG_FILE && $(services) == 0 ]] || fail "hidden network: $(count up) tries"

#    Nor does another network that keeps refusing hide it, whenever that began.
for first in 0 1; do
  reset_world; nm_hidden=yes profiles="$HOME_ID:802-11-wireless:yes\n$OTHER_ID:802-11-wireless:yes\n" scan_wlan0='Cafe\n' scan_wlan1='Cafe\n'
  devices='wlan1:wifi:disconnected\n'; minutes "$first"; scan_wlan1='other\n'; minutes 40
  [[ $(count 'up wlan1 1') == 4 ]] || fail "hidden network next to a refusing one: $(count 'up wlan1 1') tries"
done

# 4. NetworkManager stops answering: restarted after 5 minutes, and later again
#    only after 30, 60, ... minutes. Never while the connection works.
reset_world; echo no > "$work/nm"; minutes 5; [[ $(services) == 0 ]] || fail 'services restarted too early'
minutes 1; [[ $(services) == 1 && $(count 'systemctl restart wpa_supplicant') == 1 ]] || fail 'services not restarted'
minutes 29; [[ $(services) == 1 ]] || fail 'services restarted twice in 30 minutes'
minutes 1; [[ $(services) == 2 ]] || fail 'no second try'
reset_world; echo no > "$work/nm"; services_heal=yes join_ok=yes; minutes 7
[[ $(calls | tail -n 1) == 'up wlan1 1' && $(restarts) == 0 ]] || fail 'not joined after the services came back'
reset_world; echo no > "$work/nm"; gateway=yes; echo up > "$S/class/net/wlan1/operstate"
printf 'wlan1\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\n' >> "$P/net/route"; minutes 60; quiet_calls 'working link, NetworkManager silent'
#    A router that ignores ping but answers the address lookup works too.
gateway=no; printf 'IP address HW type Flags HW address Mask Device\n192.168.1.1 0x1 0x2 aa:aa:aa:aa:aa:aa * wlan1\n' > "$P/net/arp"
minutes 60; quiet_calls 'router without ping'
echo down > "$S/class/net/wlan1/operstate"; minutes 7; [[ $(services) == 1 ]] || fail 'a dead link counted as working'
reset_world; echo no > "$work/nm"; nm_enabled=no; minutes 30; [[ $(services) == 0 ]] || fail 'a NetworkManager somebody switched off was started'
reset_world; devices='wlan1:wifi:unavailable\n'; minutes 6; [[ $(services) == 1 && $(count 'rfkill unblock wifi') == 1 ]] || fail 'unavailable Wi-Fi'
#    Joins that keep failing: after 15, and few lines in the log.
reset_world; minutes 14; [[ $(services) == 0 ]] || fail 'services restarted before 15 failed joins'
minutes 1; [[ $(services) == 1 && $(grep -c 'does not connect' "$LOG_FILE") == 3 ]] || fail 'failed joins'
#    In between NetworkManager tries by itself, or the adapter was just reset
#    and sees nothing: still counted on.
reset_world; trying='wlan0:wifi:disconnected\nwlan1:wifi:connecting (configuring)\n' idle=$devices seen=$scan_wlan1
for ((n = 1; n <= 14; n++)); do devices=$idle scan_wlan0='Cafe\n' scan_wlan1=$seen; minutes 1; devices=$trying; minutes 1; devices=$idle scan_wlan1='' scan_wlan0=''; minutes 1; done
[[ $(count up) == 14 && $(services) == 0 ]] || fail 'counted more than the failed joins'
scan_wlan1=$seen; minutes 1; [[ $(services) == 1 ]] || fail 'the count of failed joins was lost in between'
#    Gone out of range: starts over, and what was counted restarts nothing.
reset_world; minutes 14; scan_wlan1='Cafe\n'; minutes 1; scan_wlan1='ho\\:me\n'; minutes 14
[[ $(services) == 0 ]] || fail 'failed joins of an earlier stop counted'
reset_world; minutes 15; scan_wlan0='' scan_wlan1=''; minutes 90; [[ $(services) == 1 ]] || fail 'services restarted with nothing in range'
#    Connected in the last moment: nothing is restarted.
reset_world; minutes 14; on_up="echo 'wlan0:wifi:connected' > '$work/devices'"; minutes 1
[[ $(services) == 0 ]] || fail 'services restarted although connected by now'
#    Nor when the last join was overtaken by a hotspot, setup, or NetworkManager.
for what in 'mkdir -p "$S/class/net/ap0"' ': > "$work/SENTRYUSB_SETUP_STARTED"' "echo 'wlan0:wifi:connecting (configuring)' > '$work/devices'"; do
  reset_world; minutes 14; on_up=$what; minutes 1
  [[ $(count up) == 15 && $(services) == 0 ]] || fail "services restarted during: $what"
done
#    Switched off in the settings: joins only.
reset_world; echo 'export WIFI_LINK_WATCHDOG=no' > "$work/sentryusb.conf"; : > "$R/sentryusb_wifi_link.wedged"; minutes 120
[[ $(services) == 0 && $(restarts) == 0 && $(count up) == 120 ]] || fail 'WIFI_LINK_WATCHDOG=no'

# 5. The last resort. The driver hangs, the car is parked and quiet.
wedged() { reset_world; scan_wlan1='Cafe\n'; : > "$R/sentryusb_wifi_link.wedged"; }
wedged; minutes 45; [[ $(restarts) == 0 ]] || fail 'restarted before 45 minutes'
minutes 1; [[ $(restarts) == 1 && $(cat "$D/sentryusb_wifi_restarts") == 1 ]] || fail 'no restart'
grep -q 'offline for 45 min (the Wi-Fi driver hangs); restarting the Pi' "$LOG_FILE" || fail 'restart not logged'
#    Never for being away, or a place without any network (2 above), nor when
#    Wi-Fi works over the other interface.
wedged; devices='wlan0:wifi:connected\n'; minutes 60; [[ $(restarts) == 0 ]] || fail 'restarted a connected Pi'
wedged; scan_wlan1='ho\\:me\n'; minutes 45; on_up="echo 'wlan0:wifi:connected' > '$work/devices'"; minutes 1
[[ $(restarts) == 0 ]] || fail 'restarted although connected by now'
#    Not while anything else goes on.
stays_up() { local name=$1; minutes "${2:-50}"; [[ $(restarts) == 0 ]] || fail "restarted: $name"; }
wedged; i=0; minutes_writing() { for ((i = 0; i < $1; i++)); do echo "write_bytes: $((i * 2000000))" > "$P/77/io"; minutes 1; done; }
minutes_writing 60; [[ $(restarts) == 0 ]] || fail 'restarted while the car writes'
grep -q 'would be restarted, but the car is writing to its drive' "$LOG_FILE" || fail 'reason not logged'
[[ $(grep -c 'would be restarted' "$LOG_FILE") == 1 ]] || fail 'reason logged every minute'
minutes 9; [[ $(restarts) == 0 ]] || fail 'restarted right after the car wrote'
minutes 1; [[ $(restarts) == 1 ]] || fail 'no restart once the car is quiet'
wedged; rm "$P/77/io"; stays_up 'what the car writes is unknown'
wedged; echo 'shift_state=D' > "$D/sentryusb-ble-gate.txt"; stays_up driving
wedged; printf 'shift_state=D\nshift_state_stale=true\n' > "$D/sentryusb-ble-gate.txt"; minutes 46; [[ $(restarts) == 1 ]] || fail 'an old gear kept it up'
wedged; echo 'export TRAVEL_MODE_ENABLED=yes' > "$work/sentryusb.conf"; stays_up 'Travel Mode'
wedged; : > "$work/SENTRYUSB_SETUP_STARTED"; : > "$work/SENTRYUSB_SETUP_ERROR"; stays_up 'unfinished setup'
wedged; snapshot='/bin/bash /root/bin/make_snapshot.sh nofsck'; stays_up snapshot
# The bash script hands a snapshot of the removable USB drive to the program.
wedged; snapshot='/opt/sentryusb/sentryusb snapshot make --store=usb'; stays_up snapshot
wedged; mkdir "$R/sentryusb-health-hold"; echo 17000 > "$R/sentryusb-health-hold/fsck"; stays_up 'storage work'
wedged; mkdir "$S/class/net/ap0"; stays_up hotspot
wedged; devices="${devices/unavailable/connected}"; stays_up 'wired connection'
wedged; : > "$T/archive-cycle"; stays_up archive 110; minutes 20; [[ $(restarts) == 1 ]] || fail 'a hung archive kept it up for ever'
wedged; mounted=no; stays_up 'the restart cannot be counted'
wedged; clock=0; minutes 59; [[ $(restarts) == 0 ]] || fail 'restarted in the first hour'
#    At most two in a row, the second after 6 hours; Wi-Fi working for 10
#    minutes starts over, but the next still needs 6 hours.
wedged; echo 1 > "$D/sentryusb_wifi_restarts"; clock=18000; minutes 59; [[ $(restarts) == 0 ]] || fail 'second restart too early'
minutes 1; [[ $(restarts) == 1 && $(cat "$D/sentryusb_wifi_restarts") == 2 ]] || fail 'no second restart'
wedged; echo 2 > "$D/sentryusb_wifi_restarts"; clock=21000; minutes 100; [[ $(restarts) == 0 ]] || fail 'a third restart in a row'
wedged; echo junk > "$D/sentryusb_wifi_restarts"; clock=21000; minutes 60; [[ $(restarts) == 0 ]] || fail 'an unreadable count'
reset_world; echo 2 > "$D/sentryusb_wifi_restarts"; clock=0; devices='wlan1:wifi:connected\n'; minutes 10
[[ $(cat "$D/sentryusb_wifi_restarts") == 2 ]] || fail 'started over too early'
minutes 1; [[ $(cat "$D/sentryusb_wifi_restarts") == 0 ]] || fail 'did not start over'
devices='wlan1:wifi:disconnected\n' scan_wlan1=''; : > "$R/sentryusb_wifi_link.wedged"; minutes 60; [[ $(restarts) == 0 ]] || fail 'restarted again within 6 hours'
reset_world; echo 0 > "$D/sentryusb_wifi_restarts"; clock=30000; devices='wlan1:wifi:connected\n'; minutes 11
[[ ! -e $D/sentryusb_wifi_restarts ]] || fail 'the count is kept for ever'

# 6. What else leads to a restart: the adapter disappeared, NetworkManager
#    dead although the services were restarted, a recovery that never ends.
#    Not a home network that refuses the Pi: more likely a changed password.
reset_world; rm -rf "$S/class/net/wlan1"; devices='wlan0:wifi:disconnected\n'; minutes 46
[[ $(restarts) == 1 ]] && grep -q 'adapter has disappeared' "$LOG_FILE" || fail 'adapter gone'
reset_world; rm "$D/sentryusb_wifi_link.state"; rm -rf "$S/class/net/wlan1"; scan_wlan0=''; devices='wlan0:wifi:disconnected\n'; minutes 70; quiet_calls 'never had an adapter'
reset_world; echo no > "$work/nm"; minutes 60; [[ $(restarts) -ge 1 ]] || fail 'dead NetworkManager'
reset_world; clock=30000; minutes 600; [[ $(restarts) == 0 && ! -e $D/sentryusb_wifi_restarts && $(services) -ge 2 ]] || fail 'restarted for a network that refuses the Pi'
reset_world; scan_wlan1=''; exec 8> "$R/sentryusb_wifi_watchdog.lock"; flock -n 8; minutes 46; exec 8>&-
[[ $(restarts) == 1 ]] && grep -q 'recovery step hangs' "$LOG_FILE" || fail 'recovery that never ends'
#    It makes no iw or ip call: they hang with the driver.
! grep -vE '^ *#' "$root/run/wifi-keeper" | grep -Eq '(^|[ (|;])(iw|ip) [a-z-]' || fail 'calls iw or ip'

# 7. The service and the patch that installs it on Pis already set up.
python3 - "$root/setup/pi/apply-runtime-patches.sh" "$work/patch.sh" <<'PY' || fail patch
import re, sys
source = open(sys.argv[1]).read()
out = []
for name in ['with_root_rw', 'write_text_file', 'apply_wifi_keeper', '_wifi_keeper_write']:
    match = re.search(r'^' + name + r'\(\) \{.*?^\}', source, re.M | re.S)
    assert match, name + ' is missing'
    out.append(match[0])
run = source.index('run_patch apply_wifi_keeper\n')
assert source.index('run_patch apply_archive_runtime\n') < run < source.index('run_patch apply_ble_adv_helper\n')
open(sys.argv[2], 'w').write('\n'.join(out) + '\n')
PY
findmnt() { echo ro,noatime; }
mount() { call "mount $*"; }
sync() { :; }
systemctl() { call "systemctl $*"; [[ $1 != enable || ! -e $work/no-enable ]]; }
log() { echo "$1"; }; warn() { echo "$1"; }; err() { echo "ERROR $1"; }
# shellcheck source=/dev/null
source "$work/patch.sh"
export SENTRYUSB_NM_DIR=$work/nm-dir SENTRYUSB_SYSTEMD_DIR=$work/systemd
unit=$work/systemd/sentryusb-wifi-keeper.service; rm -f "$work/calls"
apply_wifi_keeper | grep -q 'not in use' && [[ ! -e $unit ]] || fail 'installed without NetworkManager'
mkdir "$work/nm-dir"
: > "$work/no-enable"; out=$(apply_wifi_keeper); [[ $? == 1 && $out == *ERROR* && ! -e $unit ]] || fail 'a service that never starts was left behind'
rm "$work/no-enable"; rm -f "$work/calls"
apply_wifi_keeper | grep -q 'from the next boot' || fail 'not installed'
grep -qx 'ExecStart=/bin/bash /root/bin/wifi-keeper' "$unit" || fail 'unit text'
[[ $(calls | tr '\n' '|') == 'mount -o remount,rw /|systemctl enable sentryusb-wifi-keeper.service|mount -o remount,ro /|systemctl daemon-reload|' ]] || fail 'install steps'
rm -f "$work/calls"; apply_wifi_keeper | grep -q 'already current' || fail 'second run'; quiet_calls 'second run'
echo '[Service]' > "$unit"; apply_wifi_keeper >/dev/null; ! calls | grep -q enable || fail 'enabled again after somebody switched it off'
rm "$unit"; ln -s /dev/null "$unit"; apply_wifi_keeper | grep -q masked && [[ -L $unit ]] || fail 'unmasked'

echo 'Wi-Fi keeper: joins, reasons to keep out, several networks, service restarts, last resort, limits and installation checks passed'
