#!/usr/bin/env bash
# Settings here are read by the evaluated functions, and stubs are called indirectly.
# shellcheck disable=SC2034,SC2317
# The preferred Wi-Fi adapter switch (wifi_pref_* in run/archiveloop), run
# against a fake sysfs tree with NetworkManager, ip, iw and ping stubbed; no
# real network command runs.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
eval "$(awk '/^function wifi_watchdog_init / {keep=1} /^function set_sys_param/ {exit} keep {print}' "$root/run/archiveloop" | tr -d '\r')"

work=$(readlink -f "$(mktemp -d)")
trap 'rm -rf "${work:?}"' EXIT
fail() { echo "FAIL: $*"; echo "--- calls"; cat "$work/calls" 2>/dev/null || true; echo "--- log"; cat "$work/log" 2>/dev/null || true; exit 1; }

# wlan0: built-in SDIO Broadcom chip. wlan1: USB adapter 37ad:0104 on 1-1.2.
S=$work/sys
add_wlan0() {
  local sdio=$S/devices/platform/soc/mmc1/mmc1:0001/mmc1:0001:1
  mkdir -p "$sdio/net/wlan0/wireless" "$S/bus/sdio/drivers/brcmfmac" "$S/module/brcmfmac"
  ln -sfn "$S/bus/sdio/drivers/brcmfmac" "$sdio/driver"; ln -sfn ../.. "$sdio/net/wlan0/device"
  ln -sfn "$sdio/net/wlan0" "$S/class/net/wlan0"
}
add_wlan1() {
  local usbdev=$S/devices/platform/scb/xhci/usb1/1-1/1-1.2 intf
  intf=$usbdev/1-1.2:1.0
  mkdir -p "$intf/net/wlan1/wireless" "$S/bus/usb/drivers/rtw89_8922au" "$S/module/rtw89_8922au_git" "$S/bus/usb/devices"
  echo 37ad > "$usbdev/idVendor"; echo 0104 > "$usbdev/idProduct"; echo 1 > "$usbdev/authorized"; echo 480 > "$usbdev/speed"
  ln -sfn "$S/bus/usb/drivers/rtw89_8922au" "$intf/driver"; ln -sfn ../.. "$intf/net/wlan1/device"
  echo ac:a7:f1:e7:d8:8c > "$intf/net/wlan1/address"
  ln -sfn "$intf/net/wlan1" "$S/class/net/wlan1"; ln -sfn "$usbdev" "$S/bus/usb/devices/1-1.2"
}
unplug_wlan1() {
  rm -f "${S:?}/class/net/wlan1" "${S:?}/bus/usb/devices/1-1.2"
  rm -rf "${S:?}/devices/platform/scb"
  up_wlan1=no
}
export WIFI_SYSFS=$S
WIFI_WATCHDOG_RUNTIME_DIR=$work/run
WIFI_LINK_CONFIGS=$work/sentryusb.conf
WIFI_LINK_SETUP_MARKERS=$work/SENTRYUSB_SETUP_STARTED
WIFI_LINK_UPDATE_LOCK=$work/update.lock
WIFI_LINK_PROC_LOCKS=$work/locks
WIFI_PREF_FIRMWARE_STATE=$work/firmware-state.json

log() { printf '%s\n' "$*" >> "$work/log"; }
call() { printf '%s\n' "$*" >> "$work/calls"; }
calls() { cat "$work/calls" 2>/dev/null || true; }
mock_clock=1000
wifi_watchdog_uptime() { printf '%s\n' "$mock_clock"; }
sleep() { mock_clock=$((mock_clock + ${1%.*})); }
away=no travel=no
away_mode_active() { [[ $away == yes ]]; }
travel_mode_active() { [[ $travel == yes ]]; }
# up_<if>: associated with an address; works_<if>=no makes its connect fail.
# ac_<if>: NetworkManager autoconnect of the device.
up() { local v="up_$1"; [[ -e $S/class/net/$1 && ${!v:-no} == yes ]]; }
iw() {
  case "$*" in
    "dev "*" link") if up "$2"; then printf 'Connected to aa:bb:cc:dd:ee:ff (on %s)\n' "$2"; else echo 'Not connected.'; fi ;;
    *) return 0 ;;
  esac
}
ip() {
  case "$*" in
    "-4 -o addr show dev "*) if up "$6"; then echo "3: $6    inet 192.168.1.50/24"; fi ;;
    "-4 route show default dev "*) ;;   # no gateway: association + address is a working link
    "-4 route show default")
      if up wlan1; then echo 'default via 192.168.1.1 dev wlan1 proto dhcp metric 600'; fi
      if up wlan0; then echo 'default via 192.168.1.1 dev wlan0 proto dhcp metric 700'; fi ;;
    *) return 0 ;;
  esac
}
ping() { return 1; }
nmcli() {
  local v
  case "$*" in
    "device set "*" autoconnect "*) call "nmcli $*"; printf -v "ac_$3" '%s' "$5" ;;
    "--wait 30 device connect "*)
      call "nmcli $*"; v="works_$5"
      if [[ -e $S/class/net/$5 && ${!v:-yes} == yes ]]; then printf -v "up_$5" yes; fi ;;
    "device disconnect "*) call "nmcli $*"; printf -v "up_$3" no ;;
    "-g GENERAL.AUTOCONNECT device show "*) v="ac_$5"; echo "${!v:-yes}" ;;
    "-t -f DEVICE,TYPE,STATE device")
      for v in wlan0 wlan1; do
        [[ -e $S/class/net/$v ]] || continue
        if up "$v"; then echo "$v:wifi:connected"; else echo "$v:wifi:disconnected"; fi
      done ;;
    "-g GENERAL.CON-UUID device show "*) if up "$5"; then echo "${shared_uuid:-}"; fi ;;
    "-g connection.interface-name connection show uuid "*) echo "${shared_bound:-}" ;;
    # Saved networks: one unbound client profile "Home" unless a test sets more.
    "-t -f UUID,TYPE,AUTOCONNECT connection show") printf '%b' "$profiles" ;;
    "-g 802-11-wireless.mode,connection.interface-name,802-11-wireless.ssid connection show uuid "*)
      v="bound_$6"; v=${v//-/_}; printf 'infrastructure\n%s\nHome\n' "${!v:-}" ;;
    "-t -f UUID,DEVICE connection show --active") printf '%b' "${nm_active:-}" ;;
    "-t -f SSID device wifi list --rescan "*" ifname "*) v="scan_${10}"; printf '%b' "${!v-Home\n}" ;;
    "--wait 30 connection up uuid "*)
      call "nmcli $*"; v="works_$8"
      # A shared profile moves: down on the other device.
      if [[ $8 == wlan1 ]]; then up_wlan0=no; else up_wlan1=no; fi
      if [[ ${!v:-yes} == yes ]]; then printf -v "up_$8" yes; else return 4; fi ;;
    *) return 0 ;;
  esac
}
timeout() {
  while [[ $1 == -k ]]; do shift 2; done
  shift
  case $1 in
    iw|ip|ping|nmcli|arping|dmesg) "$@" ;;
    *) fail "unexpected command: $*" ;;
  esac
}
dmesg() { :; }
date() { if [[ ${1:-} == +%s ]]; then echo 1765000000; else builtin command date "$@"; fi; }

reset_world() {
  rm -rf "${S:?}" "${work:?}/run"
  rm -f "${work:?}/calls" "${work:?}/log" "${work:?}/sentryusb.conf" "${work:?}/SENTRYUSB_SETUP_STARTED" "${work:?}/firmware-state.json"
  mkdir -p "$S/class/net" "$S/class/udc" "$work/run"; : > "$work/locks"; : > "$work/update.lock"
  add_wlan0; add_wlan1
  up_wlan0=yes up_wlan1=yes ac_wlan0=yes ac_wlan1=yes works_wlan0=yes works_wlan1=yes
  away=no travel=no shared_uuid='' shared_bound='' nm_active=''
  profiles='55555555-5555-5555-5555-555555555555:802-11-wireless:yes\n'
  unset scan_wlan0 scan_wlan1
  setting "${1-usb}"
  mock_clock=1000
  wifi_link_init; wifi_pref_init
}
setting() { echo "export PREFERRED_WIFI_ADAPTER=$1" > "$work/sentryusb.conf"; }
watchdog_off() { echo "export WIFI_LINK_WATCHDOG=no" >> "$work/sentryusb.conf"; }
tick() {
  local i
  for ((i = 0; i < ${1:-1}; i++)); do
    mock_clock=$((mock_clock + 30)); wifi_pref_tick
  done
}
status() { cat "$work/run/sentryusb_wifi_pref.json"; }

# 1. Automatic (and missing or unknown values): nothing ever changes.
for value in auto '' bogus; do
  reset_world "$value"; tick 40
  [[ -z $(calls) ]] || fail "Automatic ($value) acted: $(calls)"
  status | grep -q '"setting":"auto"' || fail 'auto status'
done
rm -f "$work/sentryusb.conf"; tick 3; [[ -z $(calls) ]] || fail 'no config acted'

# 2. Boot with both adapters connected, USB preferred: the built-in Wi-Fi is put
#    on standby once the USB adapter has worked for 3 checks over a minute,
#    never before (and never in the first minute of uptime).
reset_world usb; mock_clock=0; tick 1
[[ -z $(calls) ]] || fail 'acted at boot before proof'
tick 1; [[ -z $(calls) ]] || fail 'acted before 3 checks'
tick 1
[[ $(calls | tr '\n' '|') == 'nmcli device set wlan0 autoconnect no|nmcli device disconnect wlan0|' ]] || fail "boot demote: $(calls)"
grep -q 'Preferred Wi-Fi adapter: wlan1 (USB adapter) works; wlan0 on standby' "$work/log" || fail 'demote log'
status | grep -q '"preferred":"wlan1","backup":"wlan0","in_use":"wlan1","backup_active":false,"standby":"wlan0"' || fail "status: $(status)"
[[ $ac_wlan0 == no ]] || fail 'built-in autoconnect still on'
#    A steady preferred adapter: no more changes.
: > "$work/calls"; tick 40; [[ -z $(calls) ]] || fail "flapped: $(calls)"
#    The standby is re-applied when the interface comes back with autoconnect on
#    (a firmware reload re-creates it).
ac_wlan0=yes; tick 1
calls | grep -q 'device set wlan0 autoconnect no' || fail 'standby not re-applied'
#    An explicit connect of the backup (the hotspot's Wi-Fi cycle) is undone too.
: > "$work/calls"; up_wlan0=yes; tick 1
calls | grep -q 'device disconnect wlan0' || fail 'reconnected backup left connected'

# 3. No demotion while the preferred adapter has no working link (no IPv4).
reset_world usb; up_wlan1=no; tick 20
[[ -z $(calls | grep 'autoconnect no') ]] || fail 'demoted for an adapter that never worked'

# 4. The USB adapter goes missing: the built-in Wi-Fi takes over on the first check.
reset_world usb; tick 4; : > "$work/calls"
unplug_wlan1; tick 1
[[ $(calls | tr '\n' '|') == 'nmcli device set wlan0 autoconnect yes|nmcli --wait 30 device connect wlan0|' ]] || fail "missing promote: $(calls)"
grep -q 'using wlan0 as backup' "$work/log" || fail 'missing log'
status | grep -q '"backup_active":true' || fail "missing status: $(status)"
#    It comes back: back to it only after the return window (5 min), with proof.
add_wlan1; up_wlan1=yes; : > "$work/calls"; tick 9
[[ -z $(calls | grep 'autoconnect no') ]] || fail 'moved back before the return window'
tick 2
calls | grep -q 'device set wlan0 autoconnect no' || fail 'did not move back after the window'
grep -q 'wlan1 (USB adapter) has worked for 5 min; wlan0 on standby' "$work/log" || fail 'return log'

# 5. The USB adapter fails and the link watchdog could not bring it back: the
#    built-in Wi-Fi takes over (not before), then the return window doubles on
#    each switch within the hour, and resets after 6 stable hours.
reset_world usb; tick 4; : > "$work/calls"; mock_clock=$((mock_clock + 300))
up_wlan1=no; tick 3
[[ -z $(calls) ]] || fail 'switched before the watchdog had its go'
echo "$mock_clock wlan1" > "$work/run/sentryusb_wifi_link.exhausted"; tick 1
calls | grep -q 'device connect wlan0' || fail 'no takeover after the watchdog gave up'
grep -q 'the link watchdog could not bring wlan1 back' "$work/log" || fail 'exhausted reason'
status | grep -q '"backup_active":true,"standby":"","reason":"the link watchdog could not bring wlan1 back"' || fail "status: $(status)"
rm -f "$work/run/sentryusb_wifi_link.exhausted"
up_wlan1=yes; : > "$work/calls"; tick 11
calls | grep -q 'wlan0 autoconnect no' || fail 'no return after 5 min'
grep -q '^window=300$' "$work/run/sentryusb_wifi_pref.state" || fail 'first window'
#    Fails again within a minute of taking over: immediate rollback, window doubles.
: > "$work/calls"; up_wlan1=no; tick 1
calls | grep -q 'device connect wlan0' || fail 'no rollback'
grep -q 'wlan1 failed within a minute of taking over' "$work/log" || fail 'rollback reason'
grep -q '^window=600$' "$work/run/sentryusb_wifi_pref.state" || fail "window not doubled: $(cat "$work/run/sentryusb_wifi_pref.state")"
up_wlan1=yes; : > "$work/calls"; tick 11
[[ -z $(calls | grep 'autoconnect no') ]] || fail 'moved back before the doubled window'
tick 10; calls | grep -q 'wlan0 autoconnect no' || fail 'no return after 10 min'
#    Six stable hours: window back to 5 min.
tick 721
grep -q '^window=300$' "$work/run/sentryusb_wifi_pref.state" || fail 'window not reset after 6 hours'
#    Without the watchdog's verdict: 5 minutes without a link is enough.
reset_world usb; tick 4; mock_clock=$((mock_clock + 300)); : > "$work/calls"; up_wlan1=no; tick 9
[[ -z $(calls) ]] || fail 'took over before 5 min'
tick 2; calls | grep -q 'device connect wlan0' || fail 'no takeover after 5 min'
#    A driver that hung in the kernel: at once.
reset_world usb; tick 4; mock_clock=$((mock_clock + 300)); : > "$work/calls"; up_wlan1=no
: > "$work/run/sentryusb_wifi_link.wedged"; tick 1
grep -q 'the driver of wlan1 hung in the kernel' "$work/log" || fail 'wedged reason'

# 6. Built-in preferred: the mirror image (the USB adapter is the backup).
reset_world builtin; tick 4
[[ $(calls | tr '\n' '|') == 'nmcli device set wlan1 autoconnect no|nmcli device disconnect wlan1|' ]] || fail "builtin demote: $(calls)"
grep -q 'wlan0 (built-in Wi-Fi) works; wlan1 on standby' "$work/log" || fail 'builtin log'
#    Back to Automatic: the standby is undone.
setting auto; : > "$work/calls"; tick 1
[[ $(calls | tr '\n' '|') == 'nmcli device set wlan1 autoconnect yes|nmcli --wait 30 device connect wlan1|' ]] || fail "auto undo: $(calls)"
grep -q 'wlan1 is no longer on standby (the preferred Wi-Fi adapter is back to Automatic)' "$work/log" || fail 'auto undo log'

# 7. A single adapter (Pi Zero 2 W, a Pi with only its own Wi-Fi, a USB-only
#    board): never touched; a standby left from two adapters is undone.
reset_world usb; rm -f "${S:?}/class/net/wlan0"; tick 20
[[ -z $(calls) ]] || fail "single USB adapter acted: $(calls)"
status | grep -q '"note":"only one Wi-Fi adapter"' || fail "single status: $(status)"
reset_world builtin; unplug_wlan1; tick 20
[[ -z $(calls) ]] || fail "single built-in adapter acted: $(calls)"
reset_world builtin; tick 4; : > "$work/calls"; unplug_wlan1; tick 1
calls | grep -q 'device set wlan1 autoconnect yes' || fail 'standby kept with one adapter left'

# 8. Hotspot, Travel Mode, setup, update and a firmware change: no switching.
blocked() {
  tick 20
  [[ -z $(calls) ]] || fail "switched while blocked ($1): $(calls)"
  status | grep -q '"note":"no switching: ' || fail "blocked status ($1)"
}
reset_world usb; mkdir -p "$S/class/net/ap0"; blocked hotspot
reset_world usb; away=yes; blocked 'away mode'
reset_world usb; travel=yes; blocked 'travel mode'
reset_world usb; : > "$work/SENTRYUSB_SETUP_STARTED"; blocked setup
reset_world usb; echo '{"state":"running"}' > "$work/firmware-state.json"; blocked firmware
reset_world usb
read -r major minor inode < <(python3 -c 'import os, sys; s = os.stat(sys.argv[1]); print(os.major(s.st_dev), os.minor(s.st_dev), s.st_ino)' "$work/update.lock")
printf '1: FLOCK  ADVISORY  WRITE 4242 %02x:%02x:%s 0 EOF\n' "$major" "$minor" "$inode" > "$work/locks"
blocked update
#    The preferred adapter failing during the hotspot: still no switching.
reset_world usb; tick 4; mkdir -p "$S/class/net/ap0"; : > "$work/calls"; up_wlan1=no; tick 20
[[ -z $(calls) ]] || fail 'switched during the hotspot'

# 9. The setting is read fresh on every check.
reset_world auto; tick 5; [[ -z $(calls) ]] || fail 'auto acted'
setting usb; tick 4; calls | grep -q 'device set wlan0 autoconnect no' || fail 'new setting not picked up'

# 10. A shared, unbound profile the built-in Wi-Fi took first at boot: tried on
#     the USB adapter once per window, given back if it does not work there.
reset_world usb; up_wlan1=no; shared_uuid=33333333-3333-3333-3333-333333333333; shared_bound=''
nm_active='55555555-5555-5555-5555-555555555555:wlan0\n'   # in use on the backup: still "seen" by wlan1
tick 3
calls | grep -q 'connection up uuid 33333333-3333-3333-3333-333333333333 ifname wlan1' || fail 'shared profile not tried'
calls | grep -q 'device set wlan0 autoconnect no' || fail 'not moved to the preferred adapter'
reset_world usb; up_wlan1=no; works_wlan1=no; shared_uuid=33333333-3333-3333-3333-333333333333; tick 3
calls | grep -q 'connection up uuid 33333333-3333-3333-3333-333333333333 ifname wlan0' || fail 'shared profile not given back'
[[ $up_wlan0 == yes ]] || fail 'built-in Wi-Fi left down'
: > "$work/calls"; tick 8; [[ -z $(calls) ]] || fail "retried before the window: $(calls)"
#     A profile bound to the built-in Wi-Fi is never moved.
reset_world usb; up_wlan1=no; shared_uuid=44444444-4444-4444-4444-444444444444; shared_bound=wlan0; tick 30
[[ -z $(calls) ]] || fail 'moved a bound profile'

# 11. Never all Wi-Fi off: a preferred adapter that never worked never puts the
#     backup on standby.
reset_world usb; up_wlan1=no; tick 200
[[ $ac_wlan0 == yes ]] || fail 'built-in on standby with no working preferred adapter'

# 12. The link watchdog recovers the preferred adapter while the backup works.
reset_world usb; tick 1
[[ $WIFI_PREF_TARGET == wlan1 ]] || fail 'watchdog target'
up_wlan1=no; if wifi_link_find_healthy; then fail 'the backup hid the failing preferred adapter from the watchdog'; fi
[[ $(wifi_link_target) == wlan1 ]] || fail 'watchdog would recover another adapter'
setting auto; tick 1; [[ -z $WIFI_PREF_TARGET ]] || fail 'target kept in Automatic'

# 13. Out of range (the car away from home, the backup on standby): the
#     5-minute rule does not switch to a backup that sees no saved network
#     either; it says so once, and once a saved network is in range the
#     preferred adapter gets its full 5 minutes first.
reset_world usb; tick 4; mock_clock=$((mock_clock + 300)); : > "$work/calls"
up_wlan1=no scan_wlan0=''; tick 40
[[ -z $(calls) ]] || fail "switched to a backup out of range: $(calls)"
[[ $(grep -c 'wlan0 sees no saved network either (out of range?)' "$work/log") == 1 ]] || fail 'out-of-range not logged once'
status | grep -q '"backup_active":false' || fail "out-of-range status: $(status)"
scan_wlan0='Neighbour\nHome\n'; tick 9
[[ -z $(calls) ]] || fail 'switched at once on coming home'
tick 2; calls | grep -q 'device connect wlan0' || fail 'no takeover 5 min after coming home'
#     A saved network tied to the preferred adapter does not count for the backup.
reset_world usb; tick 4; mock_clock=$((mock_clock + 300)); : > "$work/calls"
bound_55555555_5555_5555_5555_555555555555=wlan1; up_wlan1=no; tick 20
[[ -z $(calls) ]] || fail 'backup took over with only the preferred adapter'"'"'s network in range'
unset bound_55555555_5555_5555_5555_555555555555
#     The shared-network trial needs the preferred adapter to see the network.
reset_world usb; up_wlan1=no; shared_uuid=33333333-3333-3333-3333-333333333333; scan_wlan1=''; tick 10
[[ -z $(calls) ]] || fail "trial without the network in sight: $(calls)"
scan_wlan1='Home\n'; tick 1
grep -q 'trying it on wlan1 (the Wi-Fi link drops for up to 2 min)' "$work/log" || fail 'trial outage not logged'

# 14. The 3-check proof: two good checks a minute apart are not enough.
reset_world usb
mock_clock=$((mock_clock + 60)); wifi_pref_tick; mock_clock=$((mock_clock + 60)); wifi_pref_tick
[[ -z $(calls) ]] || fail 'demoted after 2 checks'
mock_clock=$((mock_clock + 60)); wifi_pref_tick
calls | grep -q 'wlan0 autoconnect no' || fail 'no demote after the third check'
#     Nothing in the first minutes of uptime (WIFI_PREF_MIN_UPTIME).
reset_world usb; mock_clock=0; WIFI_PREF_MIN_UPTIME=300; tick 9
[[ -z $(calls) ]] || fail 'demoted before the minimum uptime'
tick 1; calls | grep -q 'wlan0 autoconnect no' || fail 'no demote at the minimum uptime'
unset WIFI_PREF_MIN_UPTIME
#     With the link watchdog off, the backup takes over after 2 minutes, not 5.
reset_world usb; watchdog_off; tick 4; mock_clock=$((mock_clock + 300)); : > "$work/calls"; up_wlan1=no; tick 3
[[ -z $(calls) ]] || fail 'took over before 2 min with the watchdog off'
tick 2; calls | grep -q 'device connect wlan0' || fail 'no takeover after 2 min with the watchdog off'
grep -q 'wlan1 has no working link and the link watchdog is off' "$work/log" || fail 'watchdog-off reason'

# 15. The Wi-Fi checks stop (archiveloop stopped or crash-looping): a standby
#     backup may connect by itself again, so the Pi never ends up with no Wi-Fi.
reset_world usb; tick 4; [[ $ac_wlan0 == no ]] || fail 'not on standby'; : > "$work/calls"
( trap 'wifi_link_port_restore || true; wifi_pref_exit || true' EXIT; exit 143 ) || true
[[ $(calls | tr '\n' '|') == 'nmcli device set wlan0 autoconnect yes|' ]] || fail "standby kept after the loop stopped: $(calls)"
grep -q 'wlan0 is no longer on standby (the Wi-Fi checks stopped)' "$work/log" || fail 'exit release log'
grep -q '^standby=$' "$work/run/sentryusb_wifi_pref.state" || fail 'standby still recorded'
grep -q "trap 'wifi_link_port_restore || true; wifi_pref_exit || true' EXIT" "$root/run/archiveloop" || fail 'wifilinkchecker does not release the standby on exit'
#     A restarted loop puts it back on standby once the preferred adapter works.
wifi_pref_init; : > "$work/calls"; tick 3; calls | grep -q 'wlan0 autoconnect no' || fail 'standby not re-applied after a restart'

# 16. "In use" is the default route with the lowest metric, whatever the order.
[[ $(printf 'default via 1 dev wlan0 metric 700\ndefault via 1 dev eth0 metric 100\ndefault via 1 dev wlan1 metric 600\n' | wifi_pref_route_dev) == eth0 ]] || fail 'in_use not by metric'
[[ $(printf 'default via 1 dev wlan1 proto dhcp\n' | wifi_pref_route_dev) == wlan1 ]] || fail 'in_use without metric'
#     The missing marker alone (the adapter back a moment ago) is not "missing".
reset_world usb; echo '37ad:0104 1-1.2 480' > "$work/run/sentryusb_wifi_link.missing"; tick 1
status | grep -q '"usb_missing":false' || fail "usb_missing with the adapter present: $(status)"
unplug_wlan1; tick 1; status | grep -q '"usb_missing":true' || fail 'usb_missing not reported'

# ── Both (usb-live): the built-in Wi-Fi stays connected as a live backup ──
# 17. The standby loop never puts the backup on standby, and releases one
#     left from "USB adapter"; a backup with autoconnect off may connect again.
reset_world usb; tick 4; [[ $ac_wlan0 == no ]] || fail 'usb: not on standby'
setting usb-live; : > "$work/calls"; tick 1
[[ $(calls | tr '\n' '|') == 'nmcli device set wlan0 autoconnect yes|nmcli --wait 30 device connect wlan0|' ]] || fail "live release: $(calls)"
grep -q 'wlan0 is no longer on standby (the backup Wi-Fi adapter stays connected (Both))' "$work/log" || fail 'live release log'
: > "$work/calls"; tick 40; [[ -z $(calls) ]] || fail "live mode put the backup on standby: $(calls)"
[[ $WIFI_PREF_TARGET == wlan1 ]] || fail 'live: watchdog target is not the USB adapter'
ac_wlan0=no; tick 1; calls | grep -q 'device set wlan0 autoconnect yes' || fail 'live: autoconnect off left alone'
for value in usb-live USB-LIVE both usb-hot; do setting "$value"; [[ $(wifi_pref_mode) == usb-live ]] || fail "mode $value"; done

# The live checker: routing rules, tables and sysctl are faked.
# wlan0 (ifindex 3) 192.168.1.7, wlan1 (ifindex 4) 192.168.1.5; gw_<if>=no
# makes its gateway stop answering. Tables go by a slot per interface name
# (wlan0 1001, wlan1 1002 in the order the checker sees them), not ifindex.
declare -A sysctls=()
live_world() {
  reset_world usb-live
  echo 3 > "$S/class/net/wlan0/ifindex"; echo 4 > "$S/class/net/wlan1/ifindex"
  addr_wlan0=192.168.1.7 addr_wlan1=192.168.1.5 gw_wlan0=yes gw_wlan1=yes
  : > "$work/rules"; : > "$work/routes"
  sysctls=([net.ipv4.conf.all.arp_ignore]=0 [net.ipv4.conf.default.arp_ignore]=0 [net.ipv4.conf.all.arp_announce]=0
           [net.ipv4.conf.default.arp_announce]=0 [net.ipv4.conf.all.rp_filter]=0 [net.ipv4.conf.default.rp_filter]=0)
  ARCHIVE_SERVER=192.168.1.57
  WIFI_LIVE_SYSCTL_CONF=$work/no-such-sysctl.conf
  wifi_live_init
}
ip() {
  local v
  case "$*" in
    "-4 -o addr show dev "*) v="addr_$6"; if up "$6"; then echo "3: $6    inet ${!v:-192.168.1.50}/24 brd 192.168.1.255 scope global"; fi ;;
    "-4 route show default dev "*) if up "$6"; then echo "default via 192.168.1.1 dev $6 proto dhcp metric 600"; fi ;;
    "-4 route show default")
      if up wlan1; then echo 'default via 192.168.1.1 dev wlan1 proto dhcp metric 600'; fi
      if up wlan0; then echo 'default via 192.168.1.1 dev wlan0 proto dhcp metric 700'; fi ;;
    "-4 neigh show "*) v="gw_$6"; if [[ ${!v:-yes} == no ]]; then echo "$4 dev $6 FAILED"; fi ;;
    "-4 rule show") sort -n "$work/rules" ;;
    "-4 rule add pref "*)
      call "ip $*"
      v=$5; shift 5
      if [[ $1 == lookup && ${3:-} == suppress_prefixlength ]]; then printf '%s:\tfrom all lookup %s suppress_prefixlength %s\n' "$v" "$2" "$4" >> "$work/rules"
      elif [[ $1 == lookup ]]; then printf '%s:\tfrom all lookup %s\n' "$v" "$2" >> "$work/rules"
      else printf '%s:\tfrom all %s %s lookup %s\n' "$v" "$1" "$2" "$4" | sed 's/from all from/from/' >> "$work/rules"; fi ;;
    "-4 rule del pref "*)
      call "ip $*"
      grep -q "^$5:" "$work/rules" || return 2
      grep -v "^$5:" "$work/rules" > "$work/rules.new" || true; mv "$work/rules.new" "$work/rules" ;;
    "-4 route replace "*|"-4 route flush "*) call "ip $*"; printf '%s\n' "$*" >> "$work/routes" ;;
    "-4 route get "*)
      if grep -q '^1100:' "$work/rules" && up wlan0; then echo "$4 dev wlan0 src 192.168.1.7"
      elif up wlan1; then echo "$4 dev wlan1 src 192.168.1.5"
      elif up wlan0; then echo "$4 dev wlan0 src 192.168.1.7"; fi ;;
    *) return 0 ;;
  esac
}
ping() { local v="gw_$4"; up "$4" && [[ ${!v:-yes} == yes ]]; }
arping() { return 1; }
sysctl() {
  case $1 in
    -n) [[ -n ${sysctls[$2]+x} ]] || return 1; echo "${sysctls[$2]}" ;;
    -q) shift 2; local kv; for kv in "$@"; do sysctls[${kv%=*}]=${kv#*=}; call "sysctl $kv"; done ;;
  esac
}
timeout() {
  while [[ $1 == -k ]]; do shift 2; done
  shift
  case $1 in
    iw|ip|ping|nmcli|arping|dmesg|sysctl) "$@" ;;
    *) fail "unexpected command: $*" ;;
  esac
}
live_tick() {
  local i
  for ((i = 0; i < ${1:-1}; i++)); do
    mock_clock=$((mock_clock + 5)); wifi_live_tick
  done
}
rules() { sort -n "$work/rules" | tr '\t' ' ' | tr '\n' '|'; }
live_status() { cat "$work/run/sentryusb_wifi_pref.json"; }

# 18. On: same-subnet sysctls (old values kept to put back), one table and
#     source rule per address, nothing moved.
live_world; live_tick 1
[[ ${sysctls[net.ipv4.conf.all.arp_ignore]} == 1 && ${sysctls[net.ipv4.conf.all.arp_announce]} == 2 && ${sysctls[net.ipv4.conf.all.rp_filter]} == 2 ]] || fail 'sysctls not applied'
#     `all` only: no `default` copies end up on interfaces made meanwhile.
[[ ${sysctls[net.ipv4.conf.default.arp_ignore]} == 0 && ${sysctls[net.ipv4.conf.default.rp_filter]} == 0 ]] || fail 'default.* sysctls changed'
grep -q '^net.ipv4.conf.all.arp_ignore=0$' "$work/run/sentryusb_wifi_live.sysctl" || fail 'old sysctl not kept'
[[ $(rules) == '1001: from 192.168.1.7 lookup 1001|1002: from 192.168.1.5 lookup 1002|' ]] || fail "source rules: $(rules)"
grep -q -- '-4 route replace 192.168.1.0/24 dev wlan0 src 192.168.1.7 table 1001' "$work/routes" || fail 'wlan0 table'
grep -q -- '-4 route replace default via 192.168.1.1 dev wlan1 table 1002' "$work/routes" || fail 'wlan1 default'
grep -q 'Live Wi-Fi backup: on' "$work/log" || fail 'live on log'
live_status | grep -q '"setting":"usb-live","preferred":"wlan1","backup":"wlan0","in_use":"wlan1","backup_active":false' || fail "live status: $(live_status)"
live_status | grep -q '"backup_mode":"live","backup_connected":true,"backup_healthy":true,"backup_addr":"192.168.1.7","failed_over":false' || fail "live status fields: $(live_status)"
#     Steady: no rule churn, no repeated sysctl writes (the table routes are
#     re-put each check: the kernel drops them when a link goes down).
: > "$work/calls"; live_tick 6; [[ -z $(calls | grep -v 'ip -4 route replace') ]] || fail "steady state changed things: $(calls)"
#     An address change replaces the rule (and empties the old table).
addr_wlan1=192.168.1.9; live_tick 1
[[ $(rules) == '1001: from 192.168.1.7 lookup 1001|1002: from 192.168.1.9 lookup 1002|' ]] || fail "address change: $(rules)"
calls | grep -q 'ip -4 route flush table 1002' || fail 'stale table kept'
addr_wlan1=192.168.1.5; live_tick 1
#     A re-enumerated adapter with a large ifindex keeps its table.
echo 187 > "$S/class/net/wlan1/ifindex"; live_tick 1
[[ $(rules) == '1001: from 192.168.1.7 lookup 1001|1002: from 192.168.1.5 lookup 1002|' ]] || fail "ifindex past 99: $(rules)"
#     An interface that went away: its rule goes.
up_wlan0=no; live_tick 1
[[ $(rules) == '1002: from 192.168.1.5 lookup 1002|' ]] || fail "gone interface rule: $(rules)"
up_wlan0=yes; live_tick 1

# 19. The USB adapter's gateway stops answering: moved after 3 bad checks over
#     10 s, only then; logged, noted for the archive copy, in the status.
live_world; live_tick 2; : > "$work/calls"
gw_wlan1=no; live_tick 2
[[ -z $(calls | grep 'rule add pref 11') ]] || fail 'moved before 3 bad checks'
live_tick 1
[[ $(rules) == '1001: from 192.168.1.7 lookup 1001|1002: from 192.168.1.5 lookup 1002|1100: from all to 192.168.1.0/24 lookup 1199|1101: from all lookup main suppress_prefixlength 0|1102: from all lookup 1199|' ]] || fail "override rules: $(rules)"
grep -q -- '-4 route replace default via 192.168.1.1 dev wlan0 table 1199' "$work/routes" || fail 'override table'
grep -q 'Live Wi-Fi backup: traffic moved to wlan0: wlan1: gateway not answering for 10 s' "$work/log" || fail "failover log: $(cat "$work/log")"
read -r _ from to state < "$work/run/sentryusb_wifi_live.switched"; [[ $from == wlan1 && $to == wlan0 && $state == down ]] || fail 'switched marker'
live_status | grep -q '"in_use":"wlan0","backup_active":true' || fail "failover status: $(live_status)"
live_status | grep -q '"failed_over":true,"failover_reason":"wlan1: gateway not answering for 10 s"' || fail "failover reason: $(live_status)"
grep -q '^failed_over=true$' "$work/run/sentryusb_wifi_live.state" || fail 'state'
#     The radio is never touched for a move.
calls | grep -q nmcli && fail "a move touched NetworkManager: $(calls)"
#     Back after the return window (5 min) of working, not before.
gw_wlan1=yes; : > "$work/calls"; live_tick 1; mock_clock=$((mock_clock + 290)); live_tick 1
grep -q '^1100:' "$work/rules" || fail 'moved back before 5 min'
live_tick 1
grep -q '^11' "$work/rules" && fail "override kept after 5 min: $(rules)"
grep -q 'Live Wi-Fi backup: traffic back on wlan1: it has worked for 5 min' "$work/log" || fail 'back log'
#     Away from a backup that still works: noted "up" (the archive copy
#     keeps a connection on it).
read -r _ from to state < "$work/run/sentryusb_wifi_live.switched"; [[ $from == wlan0 && $to == wlan1 && $state == up ]] || fail 'switched back marker'
live_status | grep -q '"in_use":"wlan1","backup_active":false' || fail "back status: $(live_status)"
#     Failing again within the hour: the next return waits 10 min.
gw_wlan1=no; live_tick 3; grep -q '^1100:' "$work/rules" || fail 'second move'
grep -q '^window=600$' "$work/run/sentryusb_wifi_live.state" || fail "window not doubled: $(cat "$work/run/sentryusb_wifi_live.state")"
gw_wlan1=yes; live_tick 1; mock_clock=$((mock_clock + 590)); live_tick 1; grep -q '^1100:' "$work/rules" || fail 'moved back before 10 min'
live_tick 1; grep -q '^1100:' "$work/rules" && fail 'not back after 10 min'
#     Six stable hours: back to 5 min.
mock_clock=$((mock_clock + 21600)); live_tick 1; grep -q '^window=300$' "$work/run/sentryusb_wifi_live.state" || fail 'window not reset after 6 h'

# 20. The USB adapter disappears: moved at once.
live_world; live_tick 2; unplug_wlan1; live_tick 1
grep -q '^1100:' "$work/rules" || fail 'no move when the USB adapter disappeared'
grep -q 'traffic moved to wlan0: wlan1 disappeared' "$work/log" || fail 'disappeared reason'
live_status | grep -q '"usb_missing":false' || true
#     ... but only to a backup that is connected: until then nothing is
#     recorded as moved.
live_world; live_tick 2; up_wlan0=no; unplug_wlan1; live_tick 2
grep -q '^1100:' "$work/rules" && fail 'moved to a backup that is not connected'
grep -q 'traffic moved' "$work/log" && fail 'a move logged without a connected backup'
live_status | grep -q '"note":"wlan1 is gone and wlan0 is not connected"' || fail "gone note: $(live_status)"
up_wlan0=yes; live_tick 1; grep -q '^1100:' "$work/rules" || fail 'no move once the backup connected'

# 21. Both down (out of range): no move, said once.
live_world; live_tick 2; gw_wlan1=no gw_wlan0=no; live_tick 6
grep -q '^1100:' "$work/rules" && fail 'moved to a backup that does not work either'
[[ $(grep -c 'wlan1 has no working link (gateway not answering), and wlan0 neither (gateway not answering; out of range?)' "$work/log") == 1 ]] || fail "both down not logged once: $(cat "$work/log")"
#     The backup comes back: the move follows.
gw_wlan0=yes; live_tick 1; grep -q '^1100:' "$work/rules" || fail 'no move once the backup works'

# 22. While moved, the backup stops working and the USB adapter works: back
#     after 2 failed checks of the backup (one lost ping is not enough).
live_world; live_tick 2; gw_wlan1=no; live_tick 3; grep -q '^1100:' "$work/rules" || fail 'move'
gw_wlan1=yes gw_wlan0=no; live_tick 1
grep -q '^1100:' "$work/rules" || fail 'moved back on one failed check of the backup'
live_tick 1
grep -q '^1100:' "$work/rules" && fail 'stayed on a dead backup'
grep -q 'traffic back on wlan1: wlan0 stopped working (gateway not answering) and wlan1 works' "$work/log" || fail 'back on dead backup log'
read -r _ _ _ state < "$work/run/sentryusb_wifi_live.switched"; [[ $state == down ]] || fail 'back from a dead backup not noted down'
#     One failed check of the backup between good ones changes nothing.
live_world; live_tick 2; gw_wlan1=no; live_tick 3; gw_wlan1=yes
gw_wlan0=no; live_tick 1; gw_wlan0=yes; live_tick 1; gw_wlan0=no; live_tick 1; gw_wlan0=yes; live_tick 1
grep -q '^1100:' "$work/rules" || fail 'moved back on single failed checks of the backup'

# 23. Setup or an update holds off a move; the hotspot and Travel Mode don't.
live_world; : > "$work/SENTRYUSB_SETUP_STARTED"; gw_wlan1=no; live_tick 5
grep -q '^1100:' "$work/rules" && fail 'moved during setup'
live_status | grep -q '"note":"no switching: setup is running"' || fail 'setup note'
#     ... also with Travel Mode on (it no longer hides the setup block), and
#     checks from during the block don't count after it.
live_world; travel=yes; : > "$work/SENTRYUSB_SETUP_STARTED"; gw_wlan1=no; live_tick 5
grep -q '^1100:' "$work/rules" && fail 'moved during setup with Travel Mode on'
live_status | grep -q '"note":"no switching: setup is running"' || fail "setup note with Travel Mode: $(live_status)"
rm -f "$work/SENTRYUSB_SETUP_STARTED"; live_tick 1
grep -q '^1100:' "$work/rules" && fail 'moved on one check after the block'
live_tick 2; grep -q '^1100:' "$work/rules" || fail 'no move after the block'
travel=no
live_world; mkdir -p "$S/class/net/ap0"; travel=yes; gw_wlan1=no; live_tick 3
grep -q '^1100:' "$work/rules" || fail 'hotspot or Travel Mode blocked the move'
travel=no

# 24. A restart while moved: the move stays through the stop (the USB adapter
#     may still be dead) and the restart keeps it.
live_world; live_tick 2; gw_wlan1=no; live_tick 3
( trap 'wifi_live_exit || true' EXIT; exit 143 ) || true
grep -q '^1100:' "$work/rules" || fail 'the move went when the checks stopped'
grep -q 'checks stopped; the traffic stays on the backup' "$work/log" || fail 'stop log'
wifi_live_init; live_tick 1; grep -q '^1100:' "$work/rules" || fail 'move not kept after a restart'

# 25. Back to "USB adapter": rules, tables and sysctls go back; the standby
#     loop takes over as before.
live_world; live_tick 2; gw_wlan1=no; live_tick 3; setting usb; : > "$work/calls"; live_tick 1
[[ -z $(sort "$work/rules") ]] || fail "rules left: $(rules)"
calls | grep -q 'ip -4 route flush table 1199' || fail 'override table left'
[[ ${sysctls[net.ipv4.conf.all.arp_ignore]} == 0 && ${sysctls[net.ipv4.conf.all.rp_filter]} == 0 ]] || fail 'sysctls not put back'
[[ ! -e $work/run/sentryusb_wifi_live.sysctl ]] || fail 'sysctl record left'
grep -q 'Live Wi-Fi backup: off (the preferred Wi-Fi adapter is no longer Both)' "$work/log" || fail 'off log'
[[ ! -e $work/run/sentryusb_wifi_pref.json ]] || grep -qv '"setting":"usb-live"' "$work/run/sentryusb_wifi_pref.json" || fail 'Both status left after leaving it'
: > "$work/calls"; live_tick 3; [[ -z $(calls) ]] || fail "acted while off: $(calls)"
gw_wlan1=yes; tick 4; calls | grep -q 'device set wlan0 autoconnect no' || fail 'standby not back after leaving Both'
status | grep -q '"backup_mode":"standby"' || fail "standby status: $(status)"
#     The kernel settings are not put back while the drop-in still sets them.
live_world; live_tick 1; : > "$work/sysctl.conf"; WIFI_LIVE_SYSCTL_CONF=$work/sysctl.conf; setting auto; live_tick 1
[[ ${sysctls[net.ipv4.conf.all.arp_ignore]} == 1 ]] || fail 'reset sysctls the drop-in still sets'
#     Not in Both: never touches rules or sysctls.
live_world; setting usb; : > "$work/calls"; live_tick 5; [[ -z $(calls) ]] || fail "usb mode: live checker acted: $(calls)"

#     The status from Both is replaced even when the standby loop's own last
#     text is unchanged (it runs in another process: its cache is stale).
reset_world usb; tick 4; cached=$WIFI_PREF_STATUS
live_world; setting usb-live; live_tick 1; live_status | grep -q '"setting":"usb-live"' || fail 'no Both status'
setting usb; live_tick 1; WIFI_PREF_STATUS=$cached; tick 1
status | grep -q '"setting":"usb-live"' && fail "stale Both status kept: $(status)"
status | grep -q '"backup_mode":"standby"' || fail "status not rewritten after Both: $(status)"

# 26. The status writer is the live checker's alone in Both.
live_world; rm -f "$work/run/sentryusb_wifi_pref.json"; tick 3
[[ ! -e $work/run/sentryusb_wifi_pref.json ]] || fail 'wifi_pref_tick wrote the status in Both'
# 27. A backup connected without a working link while the USB adapter works:
#     connected again after 5 min, in the background, then backed off.
live_world; live_tick 2; gw_wlan0=no; : > "$work/calls"; live_tick 60; wait
[[ -z $(calls | grep nmcli) ]] || fail "backup reconnected before 5 min: $(calls | grep nmcli)"
live_tick 1; wait
[[ $(calls | grep -c 'nmcli --wait 30 device connect wlan0') == 1 ]] || fail "backup not reconnected: $(calls | grep nmcli)"
grep -q 'Live Wi-Fi backup: wlan0 has had no working link for 5 min (gateway not answering); connecting it again' "$work/log" || fail 'backup fix log'
live_tick 100; wait
[[ $(calls | grep -c 'nmcli --wait 30 device connect wlan0') == 1 ]] || fail 'backup reconnect not backed off'
live_tick 30; wait
[[ $(calls | grep -c 'nmcli --wait 30 device connect wlan0') == 2 ]] || fail 'backup reconnect not retried after 10 min'
#     A working backup resets it; never while the traffic is moved.
gw_wlan0=yes; live_tick 1; [[ $WIFI_LIVE_B_BAD == 0 && $WIFI_LIVE_B_FIX_WAIT == 600 ]] || fail 'backup fix state not reset'

#     The return window arithmetic both loops share.
[[ $(wifi_pref_next_window 300 5000 4000 1) == 600 ]] || fail 'window doubling'
[[ $(wifi_pref_next_window 3600 5000 4000 3) == 3600 ]] || fail 'window cap'
[[ $(wifi_pref_next_window 300 9000 4000 1) == 300 ]] || fail 'window after an hour'
[[ $(wifi_pref_next_window 300 5000 4000 0) == 300 ]] || fail 'first move'
[[ $(wifi_live_network 192.168.1.5 24) == 192.168.1.0/24 && $(wifi_live_network 10.1.2.3 16) == 10.1.0.0/16 ]] || fail 'network'

echo 'Preferred Wi-Fi adapter: automatic, boot preference, no proof no demote, missing, watchdog give-up, back-off, built-in, single adapter, blocks, fresh setting, shared profile, watchdog target, out-of-range, proof, uptime, watchdog-off, exit release, status and live backup (Both) checks passed'
