#!/usr/bin/env bash
# Settings here are read by the evaluated functions, and stubs are called indirectly.
# shellcheck disable=SC2034,SC2317,SC2143,SC2015
# The Wi-Fi link watchdog (wifi_link_* in run/archiveloop), run against a
# fake sysfs tree with every network and module command stubbed; no real
# hardware or network command runs.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
eval "$(awk '/^function wifi_watchdog_init / {keep=1} /^function set_sys_param/ {exit} keep {print}' "$root/run/archiveloop" | tr -d '\r')"

work=$(readlink -f "$(mktemp -d)")
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*"; echo "--- calls"; cat "$work/calls" 2>/dev/null || true; echo "--- log"; cat "$work/log" 2>/dev/null || true; exit 1; }

# --- Fake sysfs ----------------------------------------------------------
# wlan1: USB adapter 37ad:0104 on 2-1 (rtw89_8922au_git). wlan0: built-in
# SDIO Broadcom chip. eth0: wired. The gadget controller is fe980000.usb.
S=$work/sys
build_tree() {
  rm -rf "$S"
  local usbdev=$S/devices/platform/scb/xhci/usb2/2-1
  local intf=$usbdev/2-1:1.0 sdio=$S/devices/platform/soc/mmc1/mmc1:0001/mmc1:0001:1
  mkdir -p "$intf/net/wlan1/wireless" "$sdio/net/wlan0/wireless" "$sdio/net/wlan0/phy80211" \
    "$S/class/net" "$S/class/udc" "$S/bus/usb/drivers/rtw89_8922au" "$S/bus/sdio/drivers/brcmfmac" \
    "$S/module/rtw89_8922au_git/holders" "$S/module/brcmfmac/holders" "$S/module/btusb/holders" \
    "$S/devices/platform/soc/fe980000.usb/udc/fe980000.usb" "$S/devices/platform/eth/net/eth0" \
    "$S/devices/platform/scb/xhci/usb2/2-0:1.0/usb2-port1"
  echo 0 > "$S/devices/platform/scb/xhci/usb2/2-0:1.0/usb2-port1/disable"
  echo 37ad > "$usbdev/idVendor"; echo 0104 > "$usbdev/idProduct"; echo 1 > "$usbdev/authorized"; echo 00 > "$usbdev/bDeviceClass"
  echo ff > "$intf/bInterfaceClass"; echo ff > "$intf/bInterfaceProtocol"
  : > "$S/module/rtw89_8922au_git/initstate"; : > "$S/module/brcmfmac/initstate"; : > "$S/module/btusb/initstate"
  ln -s "$S/module/rtw89_8922au_git" "$S/bus/usb/drivers/rtw89_8922au/module"
  ln -s "$S/module/brcmfmac" "$S/bus/sdio/drivers/brcmfmac/module"
  ln -s "$S/bus/usb/drivers/rtw89_8922au" "$intf/driver"
  ln -s "$S/bus/sdio/drivers/brcmfmac" "$sdio/driver"
  ln -s ../.. "$intf/net/wlan1/device"
  ln -s ../.. "$sdio/net/wlan0/device"
  ln -s "$intf/net/wlan1" "$S/class/net/wlan1"
  ln -s "$sdio/net/wlan0" "$S/class/net/wlan0"
  ln -s "$S/devices/platform/eth/net/eth0" "$S/class/net/eth0"
  ln -s "$S/devices/platform/soc/fe980000.usb/udc/fe980000.usb" "$S/class/udc/fe980000.usb"
  # The USB bus view, the device's own port link, its serial and speed.
  mkdir -p "$S/bus/usb/devices"
  ln -s "$usbdev" "$S/bus/usb/devices/2-1"
  ln -s "../2-0:1.0/usb2-port1" "$usbdev/port"
  echo 5000 > "$usbdev/speed"; echo 00e04c000001 > "$usbdev/serial"
  echo ac:a7:f1:e7:d8:8c > "$intf/net/wlan1/address"
}
USBDEV=$S/devices/platform/scb/xhci/usb2/2-1
PORT=devices/platform/scb/xhci/usb2/2-0:1.0/usb2-port1
export WIFI_SYSFS=$S
WIFI_WATCHDOG_RUNTIME_DIR=$work/run
WIFI_WATCHDOG_DIAGNOSTICS=$work/diag.txt
WIFI_LINK_SAVED_STATE=$work/saved.state
WIFI_LINK_CONFIGS=$work/sentryusb.conf
WIFI_LINK_SETUP_MARKERS=$work/SENTRYUSB_SETUP_STARTED
WIFI_LINK_UPDATE_LOCK=$work/update.lock
WIFI_LINK_PROC_LOCKS=$work/locks
LOG_FILE=$work/nm.log

# --- Stubbed world -------------------------------------------------------
# up_<if>=yes: associated with an address and default route; gw_<if>=yes:
# the gateway answers ping. heal: the action that brings wlan1 back
# (reconnect, usbreset, reload, never).
log() { printf '%s\n' "$*" >> "$work/log"; }
call() { printf '%s\n' "$*" >> "$work/calls"; }
calls() { cat "$work/calls" 2>/dev/null || true; }
mock_clock=1000
wifi_watchdog_uptime() { printf '%s\n' "$mock_clock"; }
sleep() { mock_clock=$((mock_clock + ${1%.*})); }
# Busy once when $work/flock_busy exists (another recovery holds the lock).
flock() { if [[ -e $work/flock_busy ]]; then rm -f "$work/flock_busy"; return 1; fi; return 0; }
no_iw=no
command() { if [[ $1 == -v && ${2:-} == iw && $no_iw == yes ]]; then return 1; fi; builtin command "$@"; }
away=no travel=no
away_mode_active() { [[ $away == yes ]]; }
travel_mode_active() { [[ $travel == yes ]]; }
chip_reset_result=0
wifi_watchdog_chip_reset() { call chip-reset; return "$chip_reset_result"; }
wifi_watchdog_module_reload() { call brcmfmac-reload; }
# Recovery steps run in subshells (wifi_link_bounded), so a heal is a file.
heal_now() { : > "$work/healed"; }

up() { local v="up_$1"; [[ ${!v:-no} == yes ]] || [[ $1 == wlan1 && -e $work/healed ]]; }
gw() { local v="gw_$1"; up "$1" && { [[ ${!v:-no} == yes ]] || [[ $1 == wlan1 && -e $work/healed ]]; }; }
iw() {
  [[ $no_iw == no ]] || return 127
  case "$*" in
    "dev "*" link") if up "$2"; then printf 'Connected to aa:bb:cc:dd:ee:ff (on %s)\n\tSSID: secret-home\n' "$2"; else echo 'Not connected.'; fi ;;
    *) return 0 ;;
  esac
}
ip() {
  case "$*" in
    "-4 -o addr show dev "*) if up "$6"; then echo "3: $6    inet 192.168.1.50/24"; fi ;;
    "-4 route show default dev "*) if up "$6"; then echo 'default via 192.168.1.1 proto dhcp metric 600'; fi ;;
    "-4 route show default")
      if [[ $eth_route == yes ]]; then echo 'default via 10.0.0.1 dev eth0 proto dhcp metric 100'; fi
      if up wlan1; then echo 'default via 192.168.1.1 dev wlan1 proto dhcp metric 600'; fi ;;
    "-4 neigh show 192.168.1.1 dev wlan1") [[ -z $neighbour ]] || echo "192.168.1.1 dev wlan1 $neighbour" ;;
    *) return 0 ;;
  esac
}
ping() {
  local dev=$4
  call "ping $dev"
  case $dev in
    eth0) [[ $eth_ok == yes ]] ;;
    *) gw "$dev" ;;
  esac
}
arping() {
  if [[ $1 == -V ]]; then
    if [[ $arping_kind == iputils ]]; then echo 'arping from iputils 20221126'; else echo 'ARPing 2.21, by Thomas Habets'; fi
    return 0
  fi
  [[ $arping_ok == yes || $arping_kind != iputils ]]
}
nmcli() {
  case "$*" in
    "-t -f UUID,TYPE,AUTOCONNECT connection show") printf '%b' "$profiles" ;;
    "-g 802-11-wireless.mode,connection.interface-name,802-11-wireless.ssid connection show uuid "*)
      case $6 in
        11111111-1111-1111-1111-111111111111) printf 'infrastructure\n%s\n%s\n' "$nm_bound" "$nm_ssid" ;;
        22222222-2222-2222-2222-222222222222) printf 'ap\nap0\nhotspot\n' ;;
        *) return 10 ;;
      esac ;;
    "-t -f DEVICE,TYPE,STATE device") printf '%b' "$nm_states" ;;
    "-t -f UUID,DEVICE connection show --active") printf '%b' "$nm_active" ;;
    "-g 802-11-wireless.mac-address connection show uuid "*) [[ $6 != 11111111-1111-1111-1111-111111111111 ]] || printf '%s\n' "${nmcli_mac:-}" ;;
    "-t -f SSID device wifi list --rescan "*" ifname "*)
      local v="scan_${10}"
      [[ ${!v:-} != fail ]] || return 10
      printf '%b' "${!v:-}" ;;
    "-g GENERAL.CON-UUID device show "*) up "$5" && echo 11111111-1111-1111-1111-111111111111 ;;
    "--wait 30 connection up "*|"--wait 30 device connect "*)
      call "nmcli $*"
      [[ $heal != reconnect ]] || heal_now
      up wlan1 ;;
    "device disconnect "*|"device connect "*|"con "*) call "nmcli $*" ;;
    *) return 0 ;;
  esac
}
# hang=yes: the first write never finishes (stuck in the kernel).
define_tee() {
  tee() {
    local value; value=$(cat)
    call "tee ${1#"$S"/} $value"
    [[ ! -e /proc/self/fd/9 ]] || call 'BAD: fd 9 (the recovery lock) open in a recovery step'
    [[ $1 == "$USBDEV/authorized" || $1 == "$S/$PORT/disable" || $1 == "${USBDEV%-1}-2/authorized" ]] || call "BAD: wrote to $1"
    if [[ $hang == yes ]]; then builtin command sleep 4; fi
    [[ $value != 1 || $heal != usbreset || $1 != *authorized ]] || heal_now
    [[ $value != 0 || $heal != portreset || $1 != */disable ]] || heal_now
  }
}
define_tee
rmmod() { call "rmmod $1"; [[ ! -e /proc/self/fd/9 ]] || call 'BAD: fd 9 open in rmmod'; rm -rf "${S:?}/module/$1"; }
modprobe() {
  call "modprobe $1"
  mkdir -p "$S/module/$1/holders"; : > "$S/module/$1/initstate"
  [[ $heal != reload ]] || heal_now
}
dmesg() {
  echo '[ 1.0] rtw89_8922au_git 2-1:1.0: 2.4 GHz performance may be better in a USB 2 port'
  echo '[ 1.1] usb 2-1: USB disconnect, device number 3'
  echo '[ 1.15] usb 2-1: new SuperSpeed USB device number 5 using xhci_hcd'
  if [[ -n ${boot_dmesg:-} ]]; then printf '%b' "$boot_dmesg"; fi
  echo '[ 1.2] dwc2 fe980000.usb: bound driver configfs-gadget.g1'
  echo '[ 1.3] usb 2-10: new SuperSpeed USB device number 4 using xhci_hcd'
}
lsusb() { echo 'Bus 002 Device 003: ID 37ad:0104 Realtek 802.11be'; }
vcgencmd() { echo throttled=0x0; }
timeout() {
  while [[ $1 == -k ]]; do shift 2; done
  shift
  case $1 in
    iw|ip|ping|arping|nmcli|tee|rmmod|modprobe|dmesg|lsusb|vcgencmd) "$@" ;;
    *) fail "unexpected command: $*" ;;
  esac
}

reset_world() {
  build_tree
  rm -rf "$work/run" "$work/calls" "$work/log" "$work/diag.txt" "$work/SENTRYUSB_SETUP_STARTED" "$work/SENTRYUSB_SETUP_FINISHED" \
    "$work/SENTRYUSB_SETUP_ERROR" "$work/saved.state" "$work/sentryusb.conf" "$work/healed" "$work/flock_busy"
  mkdir -p "$work/run"; : > "$work/locks"; : > "$work/update.lock"
  up_wlan1=yes gw_wlan1=yes up_wlan0=no gw_wlan0=no
  neighbour='' eth_route=no eth_ok=no arping_ok=no arping_kind=iputils away=no travel=no no_iw=no hang=no
  boot_dmesg="" nm_active="" heal=never chip_reset_result=0 nm_bound='' nm_ssid=secret-home WIFI_LINK_WRITE_LIMIT=20
  scan_wlan1='Neighbour\nsecret-home\n' scan_wlan0='Neighbour\nsecret-home\n'
  nm_states='wlan0:wifi:disconnected\nwlan1:wifi:disconnected\neth0:ethernet:unavailable\n'
  profiles='11111111-1111-1111-1111-111111111111:802-11-wireless:yes\n22222222-2222-2222-2222-222222222222:802-11-wireless:yes\n'
  mock_clock=1000
  wifi_link_init
}
tick() {
  local i
  for ((i = 0; i < ${1:-1}; i++)); do
    mock_clock=$((mock_clock + 30)); wifi_link_tick
    ! calls | grep -q '^BAD' || fail "$(calls | grep '^BAD' | head -n 1)"
  done
}
drop() { up_wlan1=no; rm -f "$work/healed"; }
recoveries() { if [[ -f $work/log ]]; then grep -c 'starting recovery' "$work/log" || true; else echo 0; fi; }

# 1. A healthy link never acts and remembers the adapter.
reset_world
tick 40
[[ -z $(calls | grep -v '^ping') ]] || fail 'a healthy link acted'
state=$(cat "$work/run/sentryusb_wifi_link.state")
[[ $state == *iface=wlan1* && $state == *id=37ad:0104* && $state == *module=rtw89_8922au_git* &&
   $state == *driver=rtw89_8922au* && $state == *usb=*/usb2/2-1$'\n'* && $state == *uuid=11111111-* ]] || fail "state: $state"

# 2. One failed check (or four) does nothing.
reset_world; tick 2
drop; tick 1; up_wlan1=yes; tick 3
drop; tick 4; up_wlan1=yes; tick 1
[[ $(recoveries) == 0 && -z $(calls | grep -v '^ping') ]] || fail 'short failures acted'

# 3. Sustained failure: the ladder runs in order and stops at the first
#    step that heals. The fifth failed check (2 minutes) starts it.
for heal_mode in reconnect usbreset portreset reload; do
  reset_world; tick 2; drop
  tick 4
  [[ $(recoveries) == 0 ]] || fail "acted before 2 minutes ($heal_mode)"
  heal=$heal_mode; tick 1
  [[ $(recoveries) == 1 ]] || fail "no recovery ($heal_mode)"
  got=$(calls | grep -v '^ping' | sed 's/ uuid [^ ]*//' | tr '\n' '|')
  case $heal_mode in
    reconnect) want='nmcli --wait 30 connection up ifname wlan1|' ;;
    usbreset) want='nmcli --wait 30 connection up ifname wlan1|nmcli --wait 30 device connect wlan1|tee devices/platform/scb/xhci/usb2/2-1/authorized 0|tee devices/platform/scb/xhci/usb2/2-1/authorized 1|nmcli --wait 30 connection up ifname wlan1|' ;;
    portreset) want='nmcli --wait 30 connection up ifname wlan1|nmcli --wait 30 device connect wlan1|tee devices/platform/scb/xhci/usb2/2-1/authorized 0|tee devices/platform/scb/xhci/usb2/2-1/authorized 1|nmcli --wait 30 connection up ifname wlan1|nmcli --wait 30 device connect wlan1|'"tee $PORT/disable 1|tee $PORT/disable 0|"'nmcli --wait 30 connection up ifname wlan1|' ;;
    reload) want='nmcli --wait 30 connection up ifname wlan1|nmcli --wait 30 device connect wlan1|tee devices/platform/scb/xhci/usb2/2-1/authorized 0|tee devices/platform/scb/xhci/usb2/2-1/authorized 1|nmcli --wait 30 connection up ifname wlan1|nmcli --wait 30 device connect wlan1|'"tee $PORT/disable 1|tee $PORT/disable 0|"'nmcli --wait 30 connection up ifname wlan1|nmcli --wait 30 device connect wlan1|rmmod rtw89_8922au_git|modprobe rtw89_8922au_git|nmcli --wait 30 connection up ifname wlan1|' ;;
  esac
  [[ $got == "$want" ]] || fail "$heal_mode ladder: $got"
  grep -q "wlan1 works again after the" "$work/log" || fail "no success log ($heal_mode)"
  [[ -s $work/diag.txt ]] || fail 'no diagnostics'
  grep -q 'Wi-Fi link watchdog pre-recovery' "$work/diag.txt" || fail 'diagnostics header'
  grep -q 'rtw89_8922au_git 2-1:1.0' "$work/diag.txt" && grep -q 'usb 2-1: USB disconnect' "$work/diag.txt" || fail 'adapter kernel lines missing'
  ! grep -q 'configfs-gadget\|usb 2-10:' "$work/diag.txt" || fail 'unrelated USB kernel lines in the diagnostics'
  ! grep -qi 'secret-home\|192\.168\|aa:bb' "$work/diag.txt" || fail 'diagnostics not sanitised'
  [[ -s $work/run/sentryusb_wifi_watchdog.attempt ]] || fail 'shared cooldown not recorded'
done

# 4. Everything fails: give up quietly (no reboot), then back off
#    10 min, 20, 40, 60, 60; a healthy half hour resets it.
reset_world; tick 2; drop; tick 5
[[ $(recoveries) == 1 ]] || fail 'first attempt'
grep -Eq 'still has no working link; next attempt in [0-9]+ min' "$work/log" || fail 'give-up log'
! calls | grep -qi reboot || fail 'rebooted'
read -r next backoff < "$work/run/sentryusb_wifi_link.backoff"
[[ $backoff == 1200 ]] || fail "backoff $backoff"
first=$mock_clock
tick 18   # 9 minutes: still within the backoff
[[ $(recoveries) == 1 ]] || fail 'attempt inside the backoff'
[[ $(grep -c 'waiting for the recovery backoff' "$work/log") == 1 ]] || fail 'backoff note not logged once'
tick 3
[[ $(recoveries) == 2 ]] || fail "second attempt after 10 minutes (at $((mock_clock - first)) s)"
until_attempt() {
  local before limit=0; before=$(recoveries)
  while [[ $(recoveries) == "$before" ]]; do
    tick; limit=$((limit + 1)); [[ $limit -lt 400 ]] || fail 'no further attempt'
  done
}
read -r next backoff < "$work/run/sentryusb_wifi_link.backoff"
[[ $backoff == 2400 ]] || fail "second backoff $backoff"
last=$mock_clock
for want in 3600:1200 3600:2400 3600:3600; do
  until_attempt
  read -r next backoff < "$work/run/sentryusb_wifi_link.backoff"
  [[ $backoff == "${want%:*}" ]] || fail "backoff $backoff, wanted ${want%:*}"
  gap=$((mock_clock - last)); last=$mock_clock
  [[ $gap -ge $((${want#*:} - 30)) && $gap -le $((${want#*:} + 30)) ]] || fail "attempt gap $gap, wanted ${want#*:}"
done
attempts=$(recoveries)
up_wlan1=yes; tick 59
[[ -e $work/run/sentryusb_wifi_link.backoff ]] || fail 'backoff reset too early'
tick 2
[[ ! -e $work/run/sentryusb_wifi_link.backoff ]] || fail 'backoff not reset after 30 healthy minutes'
grep -q 'recovery backoff back to 10 minutes' "$work/log" || fail 'reset log'
drop; tick 5
[[ $(recoveries) == $((attempts + 1)) ]] || fail 'no attempt after reset'
read -r next backoff < "$work/run/sentryusb_wifi_link.backoff"
[[ $backoff == 1200 ]] || fail "backoff after reset $backoff"

# 5. Blocks: none of these ever starts a recovery.
blocked() {
  local name=$1
  tick 2; drop; tick 12
  [[ $(recoveries) == 0 ]] || fail "recovered while blocked: $name"
  [[ -z $(calls | grep -v '^ping') ]] || fail "commands while blocked: $name"
}
reset_world; mkdir -p "$S/class/net/ap0"; blocked hotspot
grep -q 'Away Mode hotspot is active; not recovering' "$work/log" || fail 'hotspot note'
reset_world; away=yes; blocked 'away mode'
reset_world; travel=yes; blocked 'travel mode'
grep -q 'Travel Mode is on; not recovering' "$work/log" || fail 'travel note'
reset_world; : > "$work/SENTRYUSB_SETUP_STARTED"; blocked setup
reset_world
read -r major minor inode < <(python3 -c 'import os, sys; s = os.stat(sys.argv[1]); print(os.major(s.st_dev), os.minor(s.st_dev), s.st_ino)' "$work/update.lock")
key=$(printf '%02x:%02x:%s' "$major" "$minor" "$inode")
echo "1: FLOCK  ADVISORY  WRITE 4242 $key 0 EOF" > "$work/locks"
blocked update
grep -q 'an update is installing' "$work/log" || fail 'update note'
#    The same inode on another filesystem, or another inode, doesn't block.
reset_world; printf '1: FLOCK  ADVISORY  WRITE 4242 %02x:%02x:%s 0 EOF\n2: FLOCK  ADVISORY  WRITE 4243 %s9 0 EOF\n' \
  $(( (major + 1) % 256 )) "$minor" "$inode" "$key" > "$work/locks"
tick 2; drop; tick 5; [[ $(recoveries) == 1 ]] || fail 'an unrelated lock blocked recovery'
#    A real flock held on the file shows up in the real /proc/locks.
if [[ -r /proc/locks ]] && builtin command -v flock >/dev/null; then
  reset_world; "$(type -P flock)" -o "$work/update.lock" sleep 5 & locker=$!
  for ((i = 0; i < 50; i++)); do grep -q ":$inode " /proc/locks && break; builtin command sleep 0.1; done
  WIFI_LINK_PROC_LOCKS=/proc/locks
  [[ $(wifi_link_block_reason) == 'an update is installing' ]] || fail 'a real update flock was not seen'
  kill "$locker"; wait "$locker" 2>/dev/null || true
  [[ -z $(wifi_link_block_reason) ]] || fail 'a released update flock still blocks'
  WIFI_LINK_PROC_LOCKS=$work/locks
fi
#    A leftover STARTED marker next to FINISHED is not a running setup.
reset_world; : > "$work/SENTRYUSB_SETUP_STARTED"; : > "$work/SENTRYUSB_SETUP_FINISHED"
tick 2; drop; tick 5; [[ $(recoveries) == 1 ]] || fail 'a finished setup blocked recovery'
reset_world; eth_route=yes eth_ok=yes; blocked 'ethernet healthy'
reset_world; eth_route=yes eth_ok=no; tick 2; drop; tick 5
[[ $(recoveries) == 1 ]] || fail 'a dead wired link blocked recovery'
reset_world; profiles='22222222-2222-2222-2222-222222222222:802-11-wireless:yes\n'; blocked 'no client connection'
reset_world; profiles='11111111-1111-1111-1111-111111111111:802-11-wireless:no\n'; blocked 'no autoconnect client'
reset_world; echo 'export WIFI_LINK_WATCHDOG=no' > "$work/sentryusb.conf"; blocked 'turned off'
reset_world; echo 'export WIFI_LINK_WATCHDOG=yes' > "$work/sentryusb.conf"; tick 2; drop; tick 5
[[ $(recoveries) == 1 ]] || fail 'WIFI_LINK_WATCHDOG=yes'
# Early boot: the first 5 minutes never count.
reset_world; nm_bound=wlan1; mock_clock=0; drop; tick 11
[[ $(recoveries) == 0 ]] || fail 'acted in early boot'
tick 2; [[ $(recoveries) == 0 ]] || fail 'boot-time failures counted'
tick 1; [[ $(recoveries) == 1 ]] || fail 'no attempt after the boot grace'
# The shared 10-minute cooldown (a Broadcom reset just ran) is respected.
reset_world; echo 1100 > "$work/run/sentryusb_wifi_watchdog.attempt"; tick 2; drop; tick 12
[[ $(recoveries) == 0 ]] || fail 'ignored the shared cooldown'
tick 10; [[ $(recoveries) == 1 ]] || fail 'no attempt after the shared cooldown'
# Away Mode starting during the diagnostics: nothing recorded or run.
reset_world; tick 2; drop
wifi_link_capture() { away=yes; }
tick 5
unset -f wifi_link_capture
eval "$(awk '/^function wifi_link_capture / {keep=1} keep {print} keep && /^}/ {exit}' "$root/run/archiveloop")"
[[ $(recoveries) == 0 && ! -e $work/run/sentryusb_wifi_link.backoff && ! -e $work/run/sentryusb_wifi_watchdog.attempt ]] ||
  fail 'recovered after Away Mode started'

# 6. USB reset only for USB devices; the built-in chip keeps its own path.
reset_world; up_wlan1=no; up_wlan0=yes gw_wlan0=yes; tick 2
grep -q '^iface=wlan0' "$work/run/sentryusb_wifi_link.state" || fail 'wlan0 not remembered'
up_wlan0=no; tick 5
got=$(calls | grep -v '^ping' | tr '\n' '|')
r='nmcli --wait 30 connection up uuid 11111111-1111-1111-1111-111111111111 ifname wlan0|nmcli --wait 30 device connect wlan0|'
[[ $got == "${r}chip-reset|$r" ]] || fail "brcmfmac ladder: $got"
grep -q 'step 2 skipped: wlan0 is not a USB adapter' "$work/log" || fail 'USB skip log'
reset_world; up_wlan1=no; up_wlan0=yes gw_wlan0=yes; tick 2; up_wlan0=no; chip_reset_result=1; tick 5
[[ $(calls | grep -E '^(chip-reset|brcmfmac-reload)$' | tr '\n' '|') == 'chip-reset|brcmfmac-reload|' ]] || fail 'no-reset-control fallback'
reset_world; up_wlan1=no; up_wlan0=yes gw_wlan0=yes; tick 2; up_wlan0=no; chip_reset_result=2; tick 5
! calls | grep -q 'brcmfmac-reload\|rmmod' || fail 'driver touched after an unfinished chip reset'

# 7. The gadget and Bluetooth are never touched.
#    A Bluetooth interface on the same USB device: no USB reset.
reset_world; mkdir -p "$USBDEV/2-1:1.1" "$S/bus/usb/drivers/btusb"; echo e0 > "$USBDEV/2-1:1.1/bInterfaceClass"
echo 01 > "$USBDEV/2-1:1.1/bInterfaceProtocol"; ln -s "$S/bus/usb/drivers/btusb" "$USBDEV/2-1:1.1/driver"
tick 2; drop; tick 5
! calls | grep -q '^tee' || fail 'USB reset with Bluetooth on the device'
grep -q 'it also has a Bluetooth interface' "$work/log" || fail 'Bluetooth skip log'
calls | grep -q '^rmmod rtw89_8922au_git' || fail 'driver reload should still run'
! calls | grep -q 'btusb' || fail 'btusb touched'
#    A storage interface or a hub: no USB reset.
reset_world; mkdir -p "$USBDEV/2-1:1.1"; echo 08 > "$USBDEV/2-1:1.1/bInterfaceClass"
reason=$(wifi_link_usb_reset_allowed "$USBDEV" rtw89_8922au) && fail 'storage interface allowed'
[[ $reason == *storage* ]] || fail "storage reason: $reason"
reset_world; echo 09 > "$USBDEV/bDeviceClass"
wifi_link_usb_reset_allowed "$USBDEV" rtw89_8922au >/dev/null && fail 'hub allowed'
#    Anything under the gadget controller: no USB reset.
reset_world
gadget_dev=$S/devices/platform/soc/fe980000.usb/1-1; mkdir -p "$gadget_dev"; echo 1 > "$gadget_dev/authorized"
reason=$(wifi_link_usb_reset_allowed "$gadget_dev" x) && fail 'gadget controller allowed'
[[ $reason == *gadget* ]] || fail "gadget reason: $reason"
#    Protected modules are never reloaded, nor a module something holds or
#    another interface shares.
for module in dwc2 libcomposite g_ether g_mass_storage usb_f_mass_storage btusb bluetooth hci_uart brcmfmac cfg80211 mac80211 usb_storage uas xhci_pci; do
  mkdir -p "$S/module/$module/holders"; : > "$S/module/$module/initstate"
  wifi_link_module_reload_allowed "$module" wlan1 >/dev/null && fail "$module may be reloaded"
done
reset_world; : > "$S/module/rtw89_8922au_git/holders/other"
[[ $(wifi_link_module_reload_allowed rtw89_8922au_git wlan1) == *'other uses'* ]] || fail 'holder'
reset_world; rm "$S/module/rtw89_8922au_git/initstate"
[[ $(wifi_link_module_reload_allowed rtw89_8922au_git wlan1) == *'built into'* ]] || fail 'built-in'
reset_world; rm "$S/devices/platform/soc/mmc1/mmc1:0001/mmc1:0001:1/driver"
ln -s "$S/bus/usb/drivers/rtw89_8922au" "$S/devices/platform/soc/mmc1/mmc1:0001/mmc1:0001:1/driver"
[[ $(wifi_link_module_reload_allowed rtw89_8922au_git wlan1) == *'wlan0 also uses'* ]] || fail 'shared module'
reset_world
wifi_link_module_reload_allowed rtw89_8922au_git wlan1 >/dev/null || fail 'the adapter driver should be reloadable'
#    No recovery function names the gadget's configfs or UDC binding.
code=$(declare -f wifi_link_recover wifi_link_usb_reset wifi_link_bring_back wifi_link_reconnect)
[[ $code != *UDC* && $code != *lun.* && $code != *usb_gadget* && $code != *reboot* ]] || fail 'recovery mentions the gadget'

# 8. The adapter's interface vanished (driver crashed): reset the remembered
#    USB device.
reset_world; tick 2; drop; heal=usbreset
rm "$S/class/net/wlan1"; rm -rf "$USBDEV/2-1:1.0/net"; rm "$USBDEV/2-1:1.0/driver"
tee() {
  local value; value=$(cat)
  call "tee ${1#"$S"/} $value"
  if [[ $value == 1 ]]; then
    mkdir -p "$USBDEV/2-1:1.0/net/wlan1/wireless"; ln -sfn ../.. "$USBDEV/2-1:1.0/net/wlan1/device"
    ln -sfn "$S/bus/usb/drivers/rtw89_8922au" "$USBDEV/2-1:1.0/driver"; ln -sfn "$USBDEV/2-1:1.0/net/wlan1" "$S/class/net/wlan1"
    heal_now
  fi
}
tick 5
grep -q 'step 1 skipped: wlan1 is missing' "$work/log" || fail 'missing interface log'
calls | grep -q 'authorized 1' || fail 'remembered USB device not reset'
grep -q 'wlan1 works again after the USB reset' "$work/log" || fail 'not healed by the USB reset'
define_tee

# 9. Which interface: the bound one, else the only one, else the one
#    NetworkManager is connecting, else the only USB adapter; several and
#    no clue means no action.
add_wlan2() {
  local d=$S/devices/platform/scb/xhci/usb2/2-2
  mkdir -p "$d/2-2:1.0/net/wlan2/wireless"; echo 1 > "$d/authorized"; echo 0bda > "$d/idVendor"; echo 8812 > "$d/idProduct"
  ln -s ../.. "$d/2-2:1.0/net/wlan2/device"; ln -s "$d/2-2:1.0/net/wlan2" "$S/class/net/wlan2"
}
#    The field case right after boot: idle built-in wlan0, a USB adapter
#    that never came up, an unbound profile: the USB adapter is recovered.
reset_world; rm -f "$work/run/sentryusb_wifi_link.state" "$work/saved.state"; WIFI_LINK_IF=''; up_wlan1=no
mock_clock=2000; tick 6
[[ $(recoveries) == 1 ]] && grep -q 'step 2: resetting USB device 2-1 (37ad:0104)' "$work/log" || fail 'the only USB adapter not recovered'
reset_world; add_wlan2; rm -f "$work/run/sentryusb_wifi_link.state" "$work/saved.state"; WIFI_LINK_IF=''; up_wlan1=no
mock_clock=2000; tick 6
[[ $(recoveries) == 0 ]] || fail 'acted with an ambiguous interface'
grep -q 'unclear which Wi-Fi interface' "$work/log" || fail 'ambiguity note'
reset_world; add_wlan2; rm -f "$work/run/sentryusb_wifi_link.state" "$work/saved.state"; WIFI_LINK_IF=''; up_wlan1=no
nm_states='wlan0:wifi:disconnected\nwlan1:wifi:disconnected\nwlan2:wifi:connecting (configuring)\n'; scan_wlan2='secret-home\n'
mock_clock=2000; tick 6
[[ $(recoveries) == 1 ]] && calls | grep -q 'device connect wlan2' || fail 'the interface NetworkManager is connecting not recovered'
reset_world; add_wlan2; WIFI_LINK_IF=''; rm -f "$work/run/sentryusb_wifi_link.state" "$work/saved.state"; up_wlan1=no; nm_bound=wlan1; mock_clock=2000; tick 6
[[ $(recoveries) == 1 ]] && calls | grep -q 'device connect wlan1' || fail 'bound interface not recovered'

# 10. A gateway that never answered ping (ICMP dropped) can't fail the
#     check; arping counts when ping fails; a gateway that stopped
#     answering does.
reset_world; nm_bound=wlan1 gw_wlan1=no; tick 20
[[ $(recoveries) == 0 ]] || fail 'ICMP-blocked gateway triggered recovery'
#     An associated link needs no scan evidence (the scan here says out of
#     range).
reset_world; tick 2; gw_wlan1=no arping_ok=yes scan_wlan1='Neighbour\n'; tick 10
[[ $(recoveries) == 0 ]] || fail 'arping answer ignored'
arping_ok=no; tick 5
[[ $(recoveries) == 1 ]] || fail 'dead gateway not detected'
grep -q 'gateway not answering' "$work/log" || fail 'gateway reason'
#     Only iputils arping counts (the stub for another arping always "answers").
reset_world; tick 2; gw_wlan1=no arping_kind=habets; tick 5
[[ $(recoveries) == 1 ]] || fail 'a non-iputils arping counted as an answer'
#     The answering gateway is remembered across an archiveloop restart.
reset_world; tick 2; wifi_link_init; gw_wlan1=no; tick 5
[[ $(recoveries) == 1 ]] || fail 'gateway memory lost on restart'
#     A link receiving lots of data is busy, not dead.
reset_world; tick 2; gw_wlan1=no; mkdir -p "$S/class/net/wlan1/statistics"
for ((i = 1; i <= 12; i++)); do echo $((i * 1000000)) > "$S/class/net/wlan1/statistics/rx_bytes"; tick; done
[[ $(recoveries) == 0 ]] || fail 'a busy link was recovered'
tick 5; [[ $(recoveries) == 1 ]] || fail 'a link that stopped receiving was not recovered'

# 11. Adapter kernel faults shorten the wait to 2 checks but never act
#     alone, and count as evidence when the adapter sees no networks at all;
#     Broadcom messages stay with the old watchdog.
reset_world; tick 2; scan_wlan1='' scan_wlan0=''
wifi_link_observe_kernel '[ 2000.1] rtw89_8922au_git 2-1:1.0: failed to download firmware' 2000 || fail 'rtw89 fault ignored'
[[ -s $work/run/sentryusb_wifi_link.hint ]] || fail 'no hint'
tick 10
[[ $(recoveries) == 0 ]] || fail 'a kernel fault alone acted'
echo "$mock_clock" > "$work/run/sentryusb_wifi_link.hint"
drop; tick 1; [[ $(recoveries) == 0 ]] || fail 'one check after a fault acted'
tick 1; [[ $(recoveries) == 1 ]] || fail 'fault did not shorten the wait'
grep -q 'the adapter logged a fault and sees no networks' "$work/log" || fail 'fault evidence'
#     ...and when the scan fails, or a saved network is in range.
reset_world; tick 2; scan_wlan1=fail; echo "$mock_clock" > "$work/run/sentryusb_wifi_link.hint"; drop; tick 2
[[ $(recoveries) == 1 ]] || fail 'fault plus a failing scan did not act'
reset_world; tick 2; echo "$mock_clock" > "$work/run/sentryusb_wifi_link.hint"; drop; tick 2
[[ $(recoveries) == 1 ]] || fail 'fault plus the saved network in range did not act'
#     Driving away: a fresh fault, but the adapter scans and sees networks,
#     none of them saved. That is out of range: nothing is touched.
reset_world; tick 2; scan_wlan1='Neighbour\nCafe\n'
echo "$mock_clock" > "$work/run/sentryusb_wifi_link.hint"; drop; tick 12
[[ $(recoveries) == 0 && -z $(calls | grep -v '^ping') ]] || fail 'out of range after a kernel fault acted'
grep -q 'no saved network is in range; not recovering' "$work/log" || fail 'out-of-range note after a fault'
[[ ! -e $work/run/sentryusb_wifi_link.backoff ]] || fail 'backoff committed while out of range'
#     The lines mac80211 logs when the network fades are no fault of the
#     adapter, even naming its interface.
rm -f "$work/run/sentryusb_wifi_link.hint"; WIFI_LINK_STATE_READ=-1000
for line in 'wlan1: authentication with aa:bb:cc:dd:ee:ff timed out' 'wlan1: association with aa:bb:cc:dd:ee:ff timed out' \
  'wlan1: Connection to AP aa:bb:cc:dd:ee:ff lost' 'wlan1: deauthenticated from aa:bb:cc:dd:ee:ff (Reason: 15=4WAY_HANDSHAKE_TIMEOUT)' \
  'wlan1: disassociated from aa:bb:cc:dd:ee:ff (Reason: 4=DISASSOC_DUE_TO_INACTIVITY)'; do
  wifi_link_observe_kernel "[ 9.0] $line" 3000 && fail "counted: $line"
done
[[ ! -e $work/run/sentryusb_wifi_link.hint ]] || fail 'hint for a fading network'
wifi_link_observe_kernel '[ 9.0] wlan1: failed to set channel: error -110' 3000 || fail 'a fault naming the interface ignored'
rm -f "$work/run/sentryusb_wifi_link.hint"
wifi_link_observe_kernel '[ 9.0] usb 2-1: USB disconnect, device number 3' 3000 || fail 'adapter disconnect ignored'
rm -f "$work/run/sentryusb_wifi_link.hint"
wifi_link_observe_kernel '[ 9.0] usb 1-1.3: USB disconnect, device number 4' 3000 && fail 'another USB device counted'
wifi_link_observe_kernel '[ 9.0] brcmfmac: brcmf_sdio_txfail: sdio error' 3000 && fail 'brcmfmac counted'
wifi_link_observe_kernel '[ 9.0] rtw89_8922au_git 2-1:1.0: 2.4 GHz performance may be better in a USB 2 port' 3000 && fail 'benign rtw89 counted'
[[ ! -e $work/run/sentryusb_wifi_link.hint ]] || fail 'hint for a benign message'
#     Even with the Broadcom chip remembered as the link (module brcmfmac,
#     wlan0), its messages are left to the kernel-message watchdog.
printf 'iface=wlan0\nusb=\nid=\nmodule=brcmfmac\ndriver=brcmfmac\nuuid=\n' > "$work/run/sentryusb_wifi_link.state"
wifi_link_state_load; WIFI_LINK_STATE_READ=3000
[[ $WIFI_LINK_MODULE == brcmfmac && $WIFI_LINK_IF == wlan0 ]] || fail 'brcmfmac state'
wifi_link_observe_kernel '[ 9.0] brcmfmac: wlan0: brcmf_sdio_txfail: sdio error' 3000 && fail 'brcmfmac line counted'
[[ ! -e $work/run/sentryusb_wifi_link.hint ]] || fail 'brcmfmac hint'
wifi_link_observe_kernel '[ 9.0] mmc1: wlan0: error -110' 3000 || fail 'a fault naming the remembered interface ignored'

# 12. Out of range is not a fault: the car is away from home. A scan that
#     works and shows no saved network never acts, on a USB adapter or the
#     built-in chip; the saved network showing up later does.
reset_world; tick 2; drop; scan_wlan1='Neighbour\nCafe\n'; tick 40
[[ $(recoveries) == 0 && -z $(calls | grep -v '^ping') ]] || fail 'out of range acted'
[[ $(grep -c 'no saved network is in range; not recovering' "$work/log") == 1 ]] || fail 'out-of-range note not logged once'
! grep -q 'secret-home\|Neighbour\|Cafe' "$work/log" || fail 'SSID in the log'
scan_wlan1='Cafe\nsecret-home\n'; tick 5
[[ $(recoveries) == 1 ]] || fail 'saved network in range but not connecting: no recovery'
grep -q 'a saved network is in range but it does not connect' "$work/log" || fail 'in-range evidence'
reset_world; up_wlan1=no; up_wlan0=yes gw_wlan0=yes; tick 2; up_wlan0=no; scan_wlan0='Other\n'; tick 40
! calls | grep -q 'chip-reset\|brcmfmac-reload\|nmcli' || fail 'built-in chip reset while out of range'
#     Nothing at all in range: quiet, unless another interface sees networks.
reset_world; tick 2; drop; scan_wlan1='' scan_wlan0=''; tick 20
[[ $(recoveries) == 0 ]] || fail 'empty scan everywhere acted'
grep -q 'no Wi-Fi networks are in range' "$work/log" || fail 'empty scan note'
reset_world; tick 2; drop; scan_wlan1='' scan_wlan0='Neighbour\n'; tick 5
[[ $(recoveries) == 1 ]] && grep -q 'it sees no networks while wlan0 does' "$work/log" || fail 'deaf adapter not recovered'
#     A failing scan, or NetworkManager calling the device unavailable,
#     points at the adapter; an unmanaged device is left alone.
reset_world; tick 2; drop; scan_wlan1=fail; tick 5
[[ $(recoveries) == 1 ]] && grep -q 'it cannot scan for networks' "$work/log" || fail 'failing scan not recovered'
reset_world; tick 2; drop; scan_wlan1='Neighbour\n'; nm_states='wlan1:wifi:unavailable\n'; tick 5
[[ $(recoveries) == 1 ]] || fail 'unavailable device not recovered'
reset_world; tick 2; drop; nm_states='wlan1:wifi:unmanaged\n'; tick 20
[[ $(recoveries) == 0 ]] || fail 'unmanaged device recovered'
#     The interface vanishing is evidence by itself.
reset_world; tick 2; drop; scan_wlan1=fail; rm "$S/class/net/wlan1"; tick 5
[[ $(recoveries) == 1 ]] || fail 'vanished interface not recovered'
#     nmcli escapes ':' in names.
reset_world; tick 2; drop; nm_ssid='home\:5G' scan_wlan1='x\nhome\\:5G\n'; tick 5
[[ $(recoveries) == 1 ]] || fail 'escaped SSID not matched'
[[ $(wifi_link_unescape 'a\:b\\c') == 'a:b\c' ]] || fail 'unescape'

# 13. Without iw (setup may autoremove it) association comes from operstate:
#     a working link never acts, a dropped one does.
reset_world; no_iw=yes; echo up > "$S/class/net/wlan1/operstate"; echo down > "$S/class/net/wlan0/operstate"; tick 40
[[ $(recoveries) == 0 && -z $(calls | grep -v '^ping') ]] || fail 'acted without iw on a working link'
drop; echo dormant > "$S/class/net/wlan1/operstate"; tick 5
[[ $(recoveries) == 1 ]] || fail 'no recovery without iw'

# 14. A step that hangs in the kernel: the lock is not held by it, the
#     attempt stops, and nothing more is tried until the next boot.
reset_world; tick 2; drop; hang=yes WIFI_LINK_WRITE_LIMIT=1; tick 5
grep -q 'still hangs after 1s; the driver seems stuck in the kernel' "$work/log" || fail 'hang not reported'
[[ -e $work/run/sentryusb_wifi_link.wedged ]] || fail 'no wedged marker'
! calls | grep -q 'rmmod\|disable' || fail 'continued after a hung step'
! grep -q 'next attempt in' "$work/log" || fail 'promised another attempt after a hang'
hang=no; tick 200
[[ $(recoveries) == 1 ]] || fail 'retried after a hang'
[[ $(grep -c 'hung in the kernel; no more attempts until the next boot' "$work/log") == 1 ]] || fail 'wedged note'

# 15. Another recovery holds the shared lock: nothing runs, nothing is
#     recorded, and the next streak tries again.
reset_world; tick 2; drop; : > "$work/flock_busy"; tick 5
grep -q 'another recovery is in progress' "$work/log" || fail 'lock contention not logged'
[[ $(recoveries) == 0 && ! -e $work/run/sentryusb_wifi_link.backoff && -z $(calls | grep -v '^ping') ]] || fail 'ran without the lock'
tick 4; [[ $(recoveries) == 0 ]] || fail 'retried before a new streak'
tick 1; [[ $(recoveries) == 1 ]] || fail 'no attempt after the lock was free'

# 16. The adapter dropped off the USB bus: logged once with where it was
#     last, nothing is reset (no empty port cycled, no driver reload) over
#     many checks, the missing state is kept for the preferred-adapter
#     switch, and its return is noticed.
reset_world; tick 2; drop; rm "$S/class/net/wlan1"; rm -rf "$USBDEV"; heal=never
tick 40
[[ $(grep -c 'USB Wi-Fi adapter 37ad:0104 is not on USB (last seen 2-1 (USB 3))' "$work/log") == 1 ]] || fail 'missing adapter not logged once'
! calls | grep -q '^tee\|rmmod\|modprobe' || fail 'reset something while the adapter is gone'
[[ $(recoveries) == 0 ]] || fail 'recovery ladder ran on a missing adapter'
[[ $(cat "$work/run/sentryusb_wifi_link.missing") == '37ad:0104 2-1 5000' ]] || fail 'missing state'
build_tree; tick 1
grep -q 'USB Wi-Fi adapter 37ad:0104 is back on USB at 2-1 (USB 3)' "$work/log" || fail 'return not logged'
[[ ! -e $work/run/sentryusb_wifi_link.missing ]] || fail 'missing state kept after the return'
#     Gone, with its driver no longer loaded: one driver load is allowed.
reset_world; tick 2; drop; rm "$S/class/net/wlan1"; rm -rf "$USBDEV" "$S/module/rtw89_8922au_git"; heal=never; tick 5
[[ $(calls | grep -c '^modprobe rtw89_8922au_git') == 1 ]] || fail 'driver not loaded once for a missing adapter'
! calls | grep -q '^tee' || fail 'port touched for a missing adapter'
define_tee
#     Port paths, and no port reset on the gadget controller.
[[ $(wifi_link_usb_port /s/usb2/2-1) == /s/usb2/2-0:1.0/usb2-port1 ]] || fail 'root hub port path'
[[ $(wifi_link_usb_port /s/usb1/1-1/1-1.3) == /s/usb1/1-1/1-1:1.0/1-1-port3 ]] || fail 'hub port path'
reset_world; g=$S/devices/platform/soc/fe980000.usb/usb1; mkdir -p "$g/1-0:1.0/usb1-port1"; : > "$g/1-0:1.0/usb1-port1/disable"
wifi_link_port_reset wlan1 "$g/1-1" && fail 'port reset on the gadget controller'
grep -q 'on the USB gadget controller' "$work/log" && [[ -z $(calls) ]] || fail 'gadget port touched'

# 17. A vendor-class interface bound to btusb on the adapter: no USB reset.
reset_world; mkdir -p "$USBDEV/2-1:1.1" "$S/bus/usb/drivers/btusb"; echo ff > "$USBDEV/2-1:1.1/bInterfaceClass"
ln -s "$S/bus/usb/drivers/btusb" "$USBDEV/2-1:1.1/driver"
[[ $(wifi_link_usb_reset_allowed "$USBDEV" rtw89_8922au) == *Bluetooth* ]] || fail 'btusb-bound vendor interface allowed'

# 18. Connected but dead while the backoff holds the resets back: only
#     step 1, every 5 minutes, and nothing for a link that is not there.
reset_world; tick 2; gw_wlan1=no; tick 5
[[ $(recoveries) == 1 ]] || fail 'dead gateway not recovered'
: > "$work/calls"; echo "$((mock_clock + 3000)) 2400" > "$work/run/sentryusb_wifi_link.backoff"
tick 45
n=$(calls | grep -c '^nmcli --wait 30 connection up') || true
[[ $n -ge 3 && $n -le 5 ]] || fail "$n reconnects while waiting for the backoff"
! calls | grep -q '^tee\|rmmod\|chip-reset' || fail 'reset inside the backoff'
[[ $(cat "$work/run/sentryusb_wifi_link.backoff") == *' 2400' ]] || fail 'a reconnect touched the backoff'
reset_world; tick 2; drop; tick 5; : > "$work/calls"; tick 15
[[ -z $(calls | grep -v '^ping') ]] || fail 'reconnect of a link that is not connected'
#     A router that never answered since the start, not even the address
#     lookup: dead, not a router that drops pings.
reset_world; gw_wlan1=no neighbour=FAILED; tick 6
[[ $(recoveries) == 1 ]] && grep -q 'gateway not answering' "$work/log" || fail 'dead link after a restart counted as working'
reset_world; gw_wlan1=no neighbour='lladdr aa:bb:cc:dd:ee:ff STALE'; tick 20
[[ $(recoveries) == 0 ]] || fail 'a router that drops pings counted as dead'
#     No networks at all for half an hour: the adapter is taken for deaf.
reset_world; tick 2; drop; scan_wlan1='' scan_wlan0=''; tick 60
[[ $(recoveries) == 0 ]] || fail 'empty scans acted too early'
tick 12; [[ $(recoveries) == 1 ]] && grep -q 'no networks at all for 30 minutes' "$work/log" || fail 'deaf adapter not recovered'
reset_world; tick 2; drop; scan_wlan0=''
for ((i = 0; i < 8; i++)); do scan_wlan1=''; tick 20; scan_wlan1='Neighbour\n'; tick 5; done
[[ $(recoveries) == 0 ]] || fail 'a place with few networks counted as a deaf adapter'
#     The adapter is known after a restart too: one that is missing since
#     then is reported, and no port is reset while it is not on USB.
reset_world; tick 2; rm -rf "$work/run"; mkdir "$work/run"; cp "$work/saved.state" "$work/kept"
reset_world; mv "$work/kept" "$work/saved.state"; wifi_link_init
drop; rm "$S/class/net/wlan1"; rm -rf "$USBDEV"; nm_states='wlan0:wifi:disconnected\n'; tick 5
grep -q 'USB Wi-Fi adapter 37ad:0104 is not on USB (last seen 2-1 (USB 3))' "$work/log" || fail 'adapter missing since the start'
! calls | grep -q '^tee' || fail 'reset a port while the adapter is not on USB'
#     It came back under another name: that one is recovered.
reset_world; tick 2; drop; mv "$S/class/net/wlan1" "$S/class/net/wlan5"; WIFI_LINK_HEALTHY_SINCE=-1
[[ $(wifi_link_target) == wlan5 ]] || fail "renamed adapter: $(wifi_link_target)"
#     A setup that stopped with an error does not block for ever.
reset_world; : > "$work/SENTRYUSB_SETUP_STARTED"; : > "$work/SENTRYUSB_SETUP_ERROR"; tick 2; drop; tick 5
[[ $(recoveries) == 1 ]] || fail 'a failed setup blocked recovery'
#     Both Wi-Fi watchdogs are started again when they end, less and less often.
eval "$(awk '/^function keep_running / {keep=1} keep {print} keep && /^}/ {exit}' "$root/run/archiveloop" | tr -d '\r')"
grep -qx 'keep_running wifichecker &' "$root/run/archiveloop" && grep -qx 'keep_running wifilinkchecker &' "$root/run/archiveloop" || fail 'Wi-Fi watchdogs not supervised'
reset_world
( runs=0
  dies() { exit 137; }
  sleep() { echo "$1" >> "$work/calls"; runs=$((runs + 1)); [[ $runs -lt 4 ]] || exit 0; }
  keep_running dies )
[[ $(calls | tr '\n' ' ') == '10 20 40 80 ' ]] || fail "supervision: $(calls | tr '\n' ' ')"

# 19. wifi_cycle (a hotspot left over while waiting for home) removes it and
#     brings the saved connection up on the real client interface; it never
#     disconnects, and never names wlan0 when the client is wlan1.
eval "$(awk '/^function wifi_cycle / {keep=1} keep {print} keep && /^}/ {exit}' "$root/run/archiveloop" | tr -d '\r')"
reset_world; tick 2; drop; heal=reconnect; : > "$work/calls"
wifi_cycle
got=$(calls | grep -v '^ping' | tr '\n' '|')
[[ $got == 'nmcli con down SENTRYUSB_AP|nmcli --wait 30 connection up uuid 11111111-1111-1111-1111-111111111111 ifname wlan1|' ]] || fail "wifi_cycle: $got"
grep -q 'wlan1 reconnected' "$work/log" || fail 'wifi_cycle success log'
#     A client already connecting is left alone.
reset_world; tick 2; drop; nm_states='wlan1:wifi:connecting (need-auth)\n'; : > "$work/calls"
wifi_cycle
[[ $(calls | grep -v '^ping' | tr '\n' '|') == 'nmcli con down SENTRYUSB_AP|' ]] || fail 'wifi_cycle disturbed a connection in progress'

echo 'Wi-Fi link watchdog: healthy, short failure, ladder order, backoff, blocks, USB/gadget/Bluetooth safety, interface choice, ICMP, kernel-hint, out-of-range, no-iw, hang, lock, gone-from-bus, dead-link, deaf-adapter and supervision checks passed'

# 20. A stale remembered path: the adapter fell back from USB 3 (2-1) to
#     USB 2 behind the hub (1-1.2) while the 2-1 node lingers after its
#     disconnect (a stuck teardown). The move is logged once, and the reset
#     and the port act on 1-1.2 and 1-1-port2, never on 2-1 or usb2-port1.
move_adapter() {   # $1 yes: leave the old node behind (stuck teardown)
  local new=$S/devices/platform/scb/xhci/usb1/1-1/1-1.2 hubport=$S/devices/platform/scb/xhci/usb1/1-1/1-1:1.0/1-1-port2
  local intf=$new/1-1.2:1.0
  mkdir -p "$intf/net" "$hubport"; echo 0 > "$hubport/disable"
  echo 37ad > "$new/idVendor"; echo 0104 > "$new/idProduct"; echo 1 > "$new/authorized"; echo 00 > "$new/bDeviceClass"
  echo 480 > "$new/speed"; echo 00e04c000001 > "$new/serial"; echo ff > "$intf/bInterfaceClass"
  ln -s ../1-1:1.0/1-1-port2 "$new/port"
  ln -s "$S/bus/usb/drivers/rtw89_8922au" "$intf/driver"
  ln -s "$new" "$S/bus/usb/devices/1-1.2"
  rm -f "$S/class/net/wlan1"
  if [[ $1 == yes ]]; then
    wifi_link_observe_kernel '[ 2000.0] usb 2-1: USB disconnect, device number 3' "$mock_clock" || true
  else
    rm -rf "$USBDEV"; rm -f "$S/bus/usb/devices/2-1"
  fi
  wifi_link_observe_kernel '[ 2001.0] usb 1-1.2: new high-speed USB device number 5 using xhci_hcd' "$mock_clock" || true
  mv "$USBDEV/2-1:1.0/net/wlan1" "$intf/net/wlan1" 2>/dev/null || mkdir -p "$intf/net/wlan1/wireless"
  ln -sfn ../.. "$intf/net/wlan1/device"; echo ac:a7:f1:e7:d8:8c > "$intf/net/wlan1/address"
  ln -s "$intf/net/wlan1" "$S/class/net/wlan1"
}
NEWDEV=$S/devices/platform/scb/xhci/usb1/1-1/1-1.2
NEWPORT=devices/platform/scb/xhci/usb1/1-1/1-1:1.0/1-1-port2
moved_tee() {
  tee() {
    local value; value=$(cat)
    call "tee ${1#"$S"/} $value"
    [[ $1 == "$NEWDEV/authorized" || $1 == "$S/$NEWPORT/disable" ]] || call "BAD: wrote to ${1#"$S"/}"
    [[ $value != 0 || $heal != portreset || $1 != */disable ]] || heal_now
  }
}
reset_world; tick 2; move_adapter yes; tick 3
[[ $(grep -c 'USB Wi-Fi adapter moved from 2-1 (USB 3) to 1-1.2 (USB 2)' "$work/log") == 1 ]] || fail 'move not logged once'
grep -q '^usb_path=.*/1-1/1-1.2$' "$work/run/sentryusb_wifi_link.state" && grep -q '^usb_speed=480$' "$work/run/sentryusb_wifi_link.state" || fail 'move not remembered'
drop; heal=portreset; moved_tee; tick 5
[[ $(recoveries) == 1 ]] || fail 'no recovery after the move'
got=$(calls | grep '^tee' | tr '\n' '|')
[[ $got == "tee ${NEWDEV#"$S"/}/authorized 0|tee ${NEWDEV#"$S"/}/authorized 1|tee $NEWPORT/disable 1|tee $NEWPORT/disable 0|" ]] || fail "moved ladder: $got"
grep -q 'step 2: resetting USB device 1-1.2 (37ad:0104)' "$work/log" || fail 'reset not on the new device'
! grep -q 'resetting USB device 2-1\|usb2-port1' "$work/log" || fail 'acted on the stale 2-1'
#     The lingering 2-1 node is reported once as stuck after a minute.
grep -q 'USB device 2-1 is still present [0-9]* s after its USB disconnect; its driver may be stuck' "$work/log" || fail 'stuck node not reported'
[[ $(grep -c 'USB device 2-1 is still present' "$work/log") == 1 ]] || fail 'stuck node reported more than once'
[[ -s $work/run/sentryusb_wifi_link.stuck ]] || fail 'no stuck hint'
define_tee

# 21. The interface of a node the kernel has disconnected (its port says
#     "not attached") is not reset; the adapter is looked for elsewhere.
reset_world; tick 2; drop
echo 'not attached' > "$S/devices/platform/scb/xhci/usb2/2-0:1.0/usb2-port1/state"
tick 5
! calls | grep -q '^tee' || fail 'reset a disconnected node'
grep -q 'wlan1 still sits on 2-1, which the kernel has disconnected' "$work/log" || fail 'stale live node not logged'

# 22. No action on a device that only looks like the adapter: the same
#     vendor:product with another serial at the remembered place.
reset_world; tick 2; drop; rm "$S/class/net/wlan1"; rm -rf "$USBDEV/2-1:1.0/net"
echo 00e04c999999 > "$USBDEV/serial"; tick 5
! calls | grep -q '^tee' || fail 'reset a device with another serial'
grep -q 'is not on USB' "$work/log" || fail 'other serial not treated as missing'
#     Two candidates and no live interface: neither is reset.
reset_world; tick 2; move_adapter no; mkdir -p "$USBDEV/2-1:1.0"
rm -f "$S/bus/usb/devices/2-1"; ln -s "$USBDEV" "$S/bus/usb/devices/2-1"
echo 37ad > "$USBDEV/idVendor"; echo 0104 > "$USBDEV/idProduct"; echo 00e04c000001 > "$USBDEV/serial"
ln -sfn "$S/bus/usb/drivers/rtw89_8922au" "$USBDEV/2-1:1.0/driver"
rm -f "$S/class/net/wlan1"; drop; tick 5
! calls | grep -q '^tee' || fail 'reset one of two look-alikes'
grep -q 'more than one USB device looks like the Wi-Fi adapter' "$work/log" || fail 'ambiguity not logged'
#     A port whose device is not the adapter is never disabled.
reset_world; tick 2; echo 0bda > "$USBDEV/idVendor"
wifi_link_port_reset wlan1 "$USBDEV" && fail 'port reset for another device'
grep -q 'not resetting USB port usb2-port1: the adapter is not on it now' "$work/log" || fail 'foreign port log'
! calls | grep -q '^tee' || fail 'foreign port touched'
#     The same vendor:product but another serial, passed straight in.
reset_world; tick 2; [[ $WIFI_LINK_A_SERIAL == 00e04c000001 ]] || fail 'serial not remembered'
echo 00e04c999999 > "$USBDEV/serial"
wifi_link_port_reset wlan1 "$USBDEV" && fail 'port reset for a device with another serial'
! calls | grep -q '^tee' || fail 'port of a device with another serial touched'
#     The device became a leftover between the USB reset and the port reset
#     (its disconnect logged, no new device since): the port is not disabled.
reset_world; tick 2
wifi_link_observe_kernel '[ 2000.0] usb 2-1: USB disconnect, device number 3' "$mock_clock" || true
wifi_link_port_reset wlan1 "$USBDEV" && fail 'port reset for a leftover node'
grep -q 'not resetting USB port usb2-port1: the adapter is not on it now' "$work/log" || fail 'leftover port log'
! calls | grep -q '^tee' || fail 'port of a leftover node touched'
#     And the reset goes ahead for the confirmed device itself.
reset_world; tick 2; heal=portreset
wifi_link_port_reset wlan1 "$USBDEV" || fail 'port reset refused for the confirmed adapter'
[[ $(calls | grep '^tee' | tr '\n' '|') == "tee $PORT/disable 1|tee $PORT/disable 0|" ]] || fail "confirmed port reset: $(calls)"
heal=never

# 23. A port is always re-enabled: when the bring-back fails, when the
#     re-enable write hangs (recorded, retried at the next check), and after
#     the loop was killed with the port disabled (record found at start).
reset_world; tick 2; drop; heal=never; tick 5
calls | grep -q "^tee $PORT/disable 0" || fail 'port not re-enabled after a failed bring-back'
[[ ! -e $work/run/sentryusb_wifi_link.port-disabled ]] || fail 'port record left after re-enable'
reset_world
echo "$S/$PORT" > "$work/run/sentryusb_wifi_link.port-disabled"; echo 1 > "$S/$PORT/disable"
tee() { local value; value=$(cat); call "tee ${1#"$S"/} $value"; printf '%s\n' "$value" > "$1"; }
wifi_link_init
[[ $(calls | tr '\n' '|') == "tee $PORT/disable 0|" ]] || fail "port not re-enabled at start: $(calls)"
[[ $(cat "$S/$PORT/disable") == 0 && ! -e $work/run/sentryusb_wifi_link.port-disabled ]] || fail 'restore at start'
#     The re-enable hangs: the record stays and the next check writes it again.
reset_world; tick 2
echo "$S/$PORT" > "$work/run/sentryusb_wifi_link.port-disabled"; echo 1 > "$S/$PORT/disable"
define_tee; hang=yes WIFI_LINK_RESTORE_LIMIT=1
wifi_link_port_restore && fail 'a hung re-enable reported success'
[[ -e $work/run/sentryusb_wifi_link.port-disabled ]] || fail 'record dropped after a hung re-enable'
hang=no; rm -f "$work/run/sentryusb_wifi_link.wedged"
tee() { local value; value=$(cat); call "tee ${1#"$S"/} $value"; printf '%s\n' "$value" > "$1"; }
: > "$work/calls"; tick 1
calls | grep -q "^tee $PORT/disable 0" || fail 'next check did not re-enable the port'
[[ ! -e $work/run/sentryusb_wifi_link.port-disabled ]] || fail 'record kept after the retry'
#     The loop is stopped while the port is disabled: its exit trap re-enables it.
reset_world; tick 2
echo "$S/$PORT" > "$work/run/sentryusb_wifi_link.port-disabled"; echo 1 > "$S/$PORT/disable"
( trap 'wifi_link_port_restore || true' EXIT; exit 0 )
[[ $(cat "$S/$PORT/disable") == 0 ]] || fail 'exit trap did not re-enable the port'
grep -q "trap 'wifi_link_port_restore || true; wifi_pref_exit || true' EXIT" "$root/run/archiveloop" || fail 'wifilinkchecker has no exit trap'
define_tee

# 24. With a preferred adapter (WIFI_PREF_TARGET) and a working backup, only
#     networks the preferred adapter may use count, and step 1 never takes
#     the backup's connection away.
#     a. The only saved network is tied to the built-in Wi-Fi (netplan's
#        "netplan-wlan0-*"): nothing is reset, and that is said once.
reset_world; tick 2; up_wlan0=yes gw_wlan0=yes nm_bound=wlan0; WIFI_PREF_TARGET=wlan1; drop; tick 20
[[ $(recoveries) == 0 ]] || fail 'recovered an adapter that has no network of its own'
! calls | grep -q '^tee\|^rmmod\|^nmcli' || fail "acted without a network of its own: $(calls | grep -v '^ping')"
[[ $(grep -c 'wlan1, but it has no saved network of its own that is free' "$work/log") == 1 ]] || fail 'no-profile note not logged once'
#     b. One unbound network, in use on the built-in Wi-Fi: not taken from it.
reset_world; tick 2; up_wlan0=yes gw_wlan0=yes; WIFI_PREF_TARGET=wlan1
nm_active='11111111-1111-1111-1111-111111111111:wlan0\n'; drop; tick 20
[[ $(recoveries) == 0 ]] || fail 'recovery would take the shared network from the working backup'
! calls | grep -q 'connection up\|device connect' || fail 'moved the shared network off the backup'
#     c. A network of its own (free): recovered, step 1 connects exactly that
#        one on the preferred adapter, never a "device connect" that could
#        pick the backup's.
#        The connection remembered from earlier (WIFI_LINK_UUID) is the one
#        the backup uses now: never that one.
reset_world; tick 2; up_wlan0=yes gw_wlan0=yes; WIFI_PREF_TARGET=wlan1
WIFI_LINK_UUID=33333333-3333-3333-3333-333333333333
nm_active='33333333-3333-3333-3333-333333333333:wlan0\n'; drop; heal=reconnect; tick 5
[[ $(recoveries) == 1 ]] || fail 'preferred adapter with its own network not recovered'
[[ $(calls | grep '^nmcli' | tr '\n' '|') == 'nmcli --wait 30 connection up uuid 11111111-1111-1111-1111-111111111111 ifname wlan1|' ]] || fail "step 1 with a preference: $(calls | grep '^nmcli')"
#     d. A network tied to another MAC address is not the preferred adapter's.
reset_world; tick 2; up_wlan0=yes gw_wlan0=yes; WIFI_PREF_TARGET=wlan1
nmcli_mac='aa:bb:cc:00:00:01'; drop; tick 20
[[ $(recoveries) == 0 ]] || fail 'recovered with only a network tied to another MAC'
nmcli_mac='AC\:A7\:F1\:E7\:D8\:8C'; drop; tick 5
[[ $(recoveries) == 1 ]] || fail 'a network tied to its own MAC (escaped, upper case) did not count'
nmcli_mac=''; WIFI_PREF_TARGET=''

# 25. A USB disconnect that happened before archiveloop started (the boot's
#     USB 3 drop-out) is known from the kernel log: the leftover node is not
#     taken for the adapter, even on a kernel without the port state file.
reset_world; tick 2
boot_dmesg='[    9.5] usb 2-1: USB disconnect, device number 3\n'
wifi_link_init
grep -q '^2-1 9$' "$work/run/sentryusb_wifi_link.gone" || fail "boot disconnect not seeded: $(cat "$work/run/sentryusb_wifi_link.gone" 2>/dev/null)"
wifi_link_usb_stale "$USBDEV" || fail 'leftover from before the start not recognised'
#     A later "new device" under the name clears it; entries the kernel log no
#     longer mentions are kept.
echo '3-1 5' >> "$work/run/sentryusb_wifi_link.gone"
boot_dmesg='[    9.5] usb 2-1: USB disconnect, device number 3\n[   10.0] usb 2-1: new high-speed USB device number 6\n'
wifi_link_init
! grep -q '^2-1 ' "$work/run/sentryusb_wifi_link.gone" || fail 'reconnected device still recorded as gone'
grep -q '^3-1 5$' "$work/run/sentryusb_wifi_link.gone" || fail 'older entry dropped'
boot_dmesg=''

echo 'Wi-Fi link watchdog: healthy, short failure, ladder order, backoff, blocks, USB/gadget/Bluetooth safety, interface choice, ICMP, kernel-hint, out-of-range, no-iw, hang, lock, gone-from-bus, moved, stale, look-alike, port-restore, preferred-adapter networks and boot-time disconnect checks passed'
