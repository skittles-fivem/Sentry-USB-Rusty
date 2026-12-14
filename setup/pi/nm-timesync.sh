#!/bin/bash
# Managed by Sentry USB. NetworkManager runs this when a connection changes.
# 1. Hands the time server the router offers (DHCP) to systemd-timesyncd:
#    many routers block outbound UDP 123 but answer time requests themselves.
#    It goes into a file under /run, gone after a restart, and only while no
#    time server is set on the Pi (the Time server setting or a file someone
#    wrote): those win. The usual internet servers follow it, as a fallback.
# 2. Restarts the time service when a connection comes up and the clock is
#    not synced yet, so it tries at once. A synced one is never restarted.
# Runs after 50-write-resolv-conf, so names can be looked up.
# "sentryusb-rebuild" (Sentry USB's own call) does part 1 for what is
# connected now.
umask 022
iface="${1:-}"
action="${2:-}"
state=${SENTRYUSB_TIMESYNC_STATE:-/run/sentryusb-timesync}
conf=${SENTRYUSB_TIMESYNCD_CONF:-/etc/systemd/timesyncd.conf}
runtime=${SENTRYUSB_TIMESYNCD_RUNTIME:-/run/systemd/timesyncd.conf.d}
# Read after 50-local.conf and the like, so a server added by hand is first.
dropin=$runtime/90-sentryusb-dhcp.conf

# Remember the time servers ($2) the router offers on interface $1.
record() {
  local name=${1//[^A-Za-z0-9_.-]/_} server list=""
  set -f
  for server in $2; do
    [[ "$server" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || continue
    case "$server" in 0.*|127.*|22[4-9].*|2[3-5][0-9].*) continue ;; esac
    list="$list $server"
  done
  set +f
  if [ -n "$list" ]; then
    mkdir -p "$state" && echo "$list" > "$state/dhcp-$name"
  else
    rm -f "$state/dhcp-$name"
  fi
}

# Write, replace or remove the runtime file. Succeeds only when it changed.
rebuild() {
  local servers fallback want
  servers=$(cat "$state"/dhcp-* 2>/dev/null | tr -s ' ' '\n' | awk 'NF && !seen[$0]++' | paste -sd ' ' -)
  if grep -Eqs '^[[:space:]]*NTP[[:space:]]*=[[:space:]]*[^[:space:]]' "$conf" "$conf.d"/*.conf; then
    servers=""
  fi
  if [ -z "$servers" ]; then
    [ -e "$dropin" ] || return 1
    rm -f "$dropin"
    return 0
  fi
  # A server set in a file turns the built-in list off, so name it here too:
  # a router may offer a time server that does not answer.
  fallback=$(timeout 5 timedatectl show-timesync -p FallbackNTPServers --value 2>/dev/null)
  [ -n "$fallback" ] || fallback="0.debian.pool.ntp.org 1.debian.pool.ntp.org 2.debian.pool.ntp.org 3.debian.pool.ntp.org"
  want="# Managed by Sentry USB: the time server the router offers, then the usual ones.
[Time]
NTP=$servers
NTP=$fallback"
  [ "$(cat "$dropin" 2>/dev/null)" != "$want" ] || return 1
  mkdir -p "$runtime" && printf '%s\n' "$want" > "$dropin.new" && mv -f "$dropin.new" "$dropin"
}

# Restart the time service in use, only when the clock is surely not synced.
nudge() {
  local unit
  [ "$(timeout 5 timedatectl show -p NTPSynchronized --value 2>/dev/null)" = no ] || return 0
  for unit in systemd-timesyncd ntpsec ntp chrony; do
    systemctl -q is-active "$unit.service" 2>/dev/null || continue
    # Several events in a row must not run into systemd's start limit.
    systemctl reset-failed "$unit.service" 2>/dev/null
    systemctl --no-block try-restart "$unit.service" 2>/dev/null
    return 0
  done
}

case "$action" in
  up|dhcp4-change)
    record "$iface" "${DHCP4_NTP_SERVERS:-}"
    rebuild
    nudge
    ;;
  connectivity-change)
    if [ "${CONNECTIVITY_STATE:-}" = FULL ]; then nudge; fi
    ;;
  down)
    record "$iface" ""
    if rebuild; then nudge; fi
    ;;
  sentryusb-rebuild)
    if offered=$(timeout 5 nmcli -t -f GENERAL.DEVICE,DHCP4 device show 2>/dev/null); then
      rm -f "$state"/dhcp-*
      device=""
      while IFS= read -r line; do
        case "$line" in
          GENERAL.DEVICE:*) device=${line#*:} ;;
          DHCP4.OPTION*:ntp_servers\ =\ *) record "$device" "${line#*:ntp_servers = }" ;;
        esac
      done <<< "$offered"
    fi
    rebuild
    ;;
esac
exit 0
