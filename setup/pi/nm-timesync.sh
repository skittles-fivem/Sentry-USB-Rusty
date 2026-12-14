#!/bin/bash
# Managed by Sentry USB. NetworkManager runs this when a connection changes.
# 1. Gives systemd-timesyncd one list of time servers, in this order: those
#    set on the Pi (a file someone wrote, the Time server setting), the main
#    gateway, what the router offers (DHCP), then internet servers of several
#    operators, the last ones by address for when names cannot be looked up.
#    It goes into a file under /run, gone after a restart; files on the disk
#    are only read.
# 2. timesyncd asks one server at a time and waits 10 s for a silent one. So
#    while the clock is not synced all are asked at once first (Sentry USB's
#    program, 2.5 s at most), and those that answer go to the front; one whose
#    time is not that of the others goes to the end. Without the program or an
#    answer the order stays as it is, or is the plain one for a new list.
# 3. Restarts the time service when a connection comes up and the clock is
#    not synced yet, so it tries at once. A synced one is never restarted.
# Runs after 50-write-resolv-conf, so names can be looked up.
# Sentry USB's own calls: "sentryusb-rebuild" makes the list for what is
# connected now and restarts nothing; "sentryusb-retry" does 2 and 3 again
# while timesyncd has not synced the clock, and is quiet when that is no use;
# "sentryusb-check" makes the list again, and says "changed", only when the
# servers set on the Pi are not the ones it was made with.
umask 022
iface="${1:-}"
action="${2:-}"
state=${SENTRYUSB_TIMESYNC_STATE:-/run/sentryusb-timesync}
conf=${SENTRYUSB_TIMESYNCD_CONF:-/etc/systemd/timesyncd.conf}
runtime=${SENTRYUSB_TIMESYNCD_RUNTIME:-/run/systemd/timesyncd.conf.d}
program=${SENTRYUSB_PROGRAM:-/opt/sentryusb/sentryusb}
# Read after the other files, so its empty NTP= line clears what they named
# and the list below holds. They are all in it, and the server looks whether
# they changed (sentryusb-check).
dropin=$runtime/90-sentryusb-dhcp.conf
answered=""
wrong=""

# Several events, the server and archiveloop may call this at once.
one_at_a_time() {
  mkdir -p "$state" && exec 9> "$state/lock" && flock -w 20 9
} 2>/dev/null

unsynced() {
  [ "$(timeout 5 timedatectl show -p NTPSynchronized --value 2>/dev/null)" = no ]
}

# Those of the words given that are addresses a time server can have.
addresses() {
  local word
  set -f
  for word in $1; do
    [[ "$word" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || continue
    case "$word" in 0.*|127.*|22[4-9].*|2[3-5][0-9].*) continue ;; esac
    echo "$word"
  done
  set +f
}

# Remember the time servers ($2) the router offers on interface $1.
record() {
  local name=${1//[^A-Za-z0-9_.-]/_} list
  list=$(addresses "$2" | paste -sd ' ' -)
  if [ -n "$list" ]; then
    mkdir -p "$state" && echo "$list" > "$state/dhcp-$name"
  else
    rm -f "$state/dhcp-$name"
  fi
}

# The gateway of the default route that is used first.
gateway() {
  local found
  found=$(ip -4 route show default 2>/dev/null | awk '
    / (linkdown|dead)( |$)/ { next }
    { via = ""; metric = 0
      for (i = 1; i < NF; i++) {
        if ($i == "via") via = $(i + 1)
        if ($i == "metric") metric = $(i + 1) + 0
      }
      if (via != "" && (best == "" || metric < low)) { best = via; low = metric } }
    END { print best }')
  [ -n "$found" ] || case "$action" in up|dhcp4-change) found=${IP4_GATEWAY:-} ;; esac
  addresses "$found"
}

# The servers set on the Pi, read the way systemd does: the main file, then
# the others by name, one in /etc instead of the same name in /run; an empty
# NTP= clears those before it. After the Time server setting its file repeats
# the usual ones, which belong at the end.
own_servers() {
  local file name files=()
  [ ! -r "$conf" ] || files+=("$conf")
  while IFS= read -r name; do
    file=$conf.d/$name
    [ -e "$file" ] || file=$runtime/$name
    [ ! -r "$file" ] || [ "$file" = "$dropin" ] || files+=("$file")
  done < <(for file in "$conf.d"/*.conf "$runtime"/*.conf; do [ ! -e "$file" ] || echo "${file##*/}"; done | LC_ALL=C sort -u)
  awk '
    FNR == 1 { section = ""; lines = 0 }
    { gsub(/^[ \t]+|[ \t\r]+$/, "") }
    /^\[/ { section = $0; next }
    section == "[Time]" && /^NTP[ \t]*=/ {
      sub(/^NTP[ \t]*=[ \t]*/, "")
      if ($0 == "") { count = 0; next }
      if (FILENAME ~ /\/60-sentryusb-time-server\.conf$/ && lines++) next
      for (i = 1; i <= NF; i++) if ($i ~ /^[A-Za-z0-9:][A-Za-z0-9_.:%-]*$/) list[count++] = $i
    }
    END { for (i = 0; i < count; i++) print list[i] }' "${files[@]}" /dev/null
}

# Asks all servers given at once; sets "answered" to those with the time, and
# "wrong" to those whose time is not that of the others.
ask() {
  local said
  systemctl -q is-active systemd-timesyncd.service 2>/dev/null || return 0
  [ -x "$program" ] || return 0
  said=$(timeout -k 1 4 "$program" ask-time-servers -- "$@" 2>/dev/null)
  answered=$(sed -n 's/^answered //p' <<< "$said")
  wrong=$(sed -n 's/^wrong //p' <<< "$said")
}

words() { tr -s ' ' '\n' <<< "$1" | sort; }

# The servers set on the Pi that the runtime file was made with.
own_before() { sed -n 's/^# own=//p' "$dropin" 2>/dev/null; }

# Write the runtime file when it is not right. Succeeds only when its list
# changed. Asks the servers with "ask", or when the clock is not synced.
rebuild() {
  local own router offered fallback have want servers
  own=$(own_servers | paste -sd ' ' -)
  router=$(gateway)
  offered=$(cat "$state"/dhcp-* 2>/dev/null | tr -s ' ' '\n')
  fallback=$(timeout 5 timedatectl show-timesync -p FallbackNTPServers --value 2>/dev/null)
  [ -n "$fallback" ] || fallback="0.debian.pool.ntp.org 1.debian.pool.ntp.org 2.debian.pool.ntp.org 3.debian.pool.ntp.org"
  # The addresses are Cloudflare's and NIST's, for when no name works yet.
  mapfile -t servers < <({
    tr -s ' ' '\n' <<< "$own"
    echo "$router"
    echo "$offered"
    tr -s ' ' '\n' <<< "$fallback"
    printf '%s\n' time.cloudflare.com time.google.com time.nist.gov 162.159.200.1 129.6.15.28
  } | awk 'NF && !seen[$0]++')
  if [ "${1:-}" = ask ] || unsynced; then ask "${servers[@]}"; fi
  have=$(sed -n 's/^NTP=\(.\)/\1/p' "$dropin" 2>/dev/null)
  if [ -n "$answered" ]; then
    mapfile -t servers < <(
      { grep -Fx -f <(printf '%s\n' "${servers[@]}") <<< "$answered"
        printf '%s\n' "${servers[@]}" | grep -vFx -f <(echo "${wrong:- }")
        printf '%s\n' "${servers[@]}"; } | awk 'NF && !seen[$0]++')
  elif [ "$own" = "$(own_before)" ] && [ "$(words "$have")" = "$(words "${servers[*]}")" ]; then
    # Nobody was asked or answered: the order from when they did is better.
    read -ra servers <<< "$have"
  fi
  want="# Managed by Sentry USB: all time servers in the order they are tried, those that answered first.
# own=$own
# gateway=$router
# router=$(paste -sd ' ' - <<< "$offered")
[Time]
NTP=
NTP=${servers[*]}"
  [ "$(cat "$dropin" 2>/dev/null)" != "$want" ] || return 1
  mkdir -p "$runtime" && printf '%s\n' "$want" > "$dropin.new" && mv -f "$dropin.new" "$dropin" || return 1
  [ "$have" != "${servers[*]}" ]
}

# Restart the time service in use, only when the clock is surely not synced.
nudge() {
  local unit
  unsynced || return 0
  for unit in systemd-timesyncd ntpsec ntp chrony; do
    systemctl -q is-active "$unit.service" 2>/dev/null || continue
    # Several events in a row must not run into systemd's start limit.
    systemctl reset-failed "$unit.service" 2>/dev/null
    systemctl --no-block try-restart "$unit.service" 2>/dev/null
    echo "restarted $unit"
    return 0
  done
}

case "$action" in
  up|dhcp4-change)
    one_at_a_time
    record "$iface" "${DHCP4_NTP_SERVERS:-}"
    rebuild
    nudge
    ;;
  connectivity-change)
    if [ "${CONNECTIVITY_STATE:-}" = FULL ] && unsynced; then
      one_at_a_time
      rebuild
      nudge
    fi
    ;;
  down)
    one_at_a_time
    record "$iface" ""
    if rebuild; then nudge; fi
    ;;
  sentryusb-rebuild)
    one_at_a_time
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
    rebuild ask
    ;;
  sentryusb-retry)
    systemctl -q is-active systemd-timesyncd.service 2>/dev/null || exit 0
    one_at_a_time
    unsynced || exit 0
    if rebuild ask || [ -n "$answered" ]; then nudge; fi
    ;;
  sentryusb-check)
    [ -e "$dropin" ] || exit 0
    one_at_a_time
    if [ "$(own_servers | paste -sd ' ' -)" != "$(own_before)" ] && rebuild ask; then echo changed; fi
    ;;
esac
exit 0
