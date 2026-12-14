#!/bin/bash
# Fix networking on SentryUSB installs that used the old read-only setup,
# where /var/lib/NetworkManager and related dirs were symlinked to /mutable.
# That caused WiFi/AP to fail after reboot when the USB drive wasn't ready.
# Run as root after: /root/bin/remountfs_rw
# Then run this script (e.g. via setup-sentryusb fix_networking). Reboot after.

set -e

function log_progress () {
  if declare -F setup_progress &> /dev/null; then
    setup_progress "fix-readonly-networking: $1"
  else
    echo "fix-readonly-networking: $1"
  fi
}

if [ "$(id -u)" -ne 0 ]; then
  echo "Run as root (e.g. sudo -i)"
  exit 1
fi

# ---- Check if the old broken state is present; skip if already fixed ----
_needs_fix=false
[ -L /var/lib/NetworkManager ] && _needs_fix=true
[ -L /etc/NetworkManager/system-connections ] && _needs_fix=true
[ -L /var/lib/dhcp ] || [ -L /var/lib/dhcpcd ] && _needs_fix=true
readlink -f /etc/resolv.conf 2>/dev/null | grep -q /mutable && _needs_fix=true
readlink -f /etc/resolv.conf 2>/dev/null | grep -q /run/systemd/resolve && _needs_fix=true
systemctl is-active --quiet systemd-resolved 2>/dev/null && _needs_fix=true
grep -w -q "/var/lib/NetworkManager" /etc/fstab || _needs_fix=true
grep -q "LABEL=mutable" /etc/fstab && ! grep "LABEL=mutable" /etc/fstab | grep -q "nofail" && _needs_fix=true
grep -q "LABEL=backingfiles" /etc/fstab && ! grep "LABEL=backingfiles" /etc/fstab | grep -q "nofail" && _needs_fix=true
[ ! -e /etc/tmpfiles.d/resolv-fallback.conf ] && _needs_fix=true
grep -w -q "/var/lib/systemd/rfkill" /etc/fstab || _needs_fix=true

if [ "$_needs_fix" = false ]; then
  log_progress "No fix needed: networking is already using tmpfs / root (not symlinks to /mutable)."
  exit 0
fi

log_progress "Applying networking fix for read-only root..."

# Ensure /mutable is mounted so we can copy from it if needed
if ! findmnt --mountpoint /mutable &> /dev/null; then
  if grep -q 'LABEL=mutable' /etc/fstab; then
    mount /mutable || log_progress "Warning: could not mount /mutable, will create empty dirs where needed"
  fi
fi

# ---- /var/lib/NetworkManager: must be a real dir so tmpfs can mount over it ----
if [ -L /var/lib/NetworkManager ]; then
  log_progress "Replacing /var/lib/NetworkManager symlink with directory"
  rm /var/lib/NetworkManager
  mkdir -p /var/lib/NetworkManager
fi

# ---- NM connection profiles: restore to root so they exist before /mutable mounts ----
if [ -L /etc/NetworkManager/system-connections ]; then
  log_progress "Restoring NetworkManager connection profiles to root FS"
  rm /etc/NetworkManager/system-connections
  if [ -d /mutable/etc/NetworkManager/system-connections ]; then
    cp -a /mutable/etc/NetworkManager/system-connections /etc/NetworkManager/
  else
    mkdir -p /etc/NetworkManager/system-connections
  fi
fi

# ---- DHCP lease dirs: real dirs for tmpfs ----
for d in /var/lib/dhcp /var/lib/dhcpcd; do
  if [ -L "$d" ]; then
    log_progress "Replacing $d symlink with directory"
    rm "$d"
    mkdir -p "$d"
  fi
done

# ---- resolv.conf: point to /tmp (always writable) ----
# Also redirect away from systemd-resolved's stub (/run/systemd/resolve/...)
# because we configure NM with dns=none below and use a dispatcher script
# to populate resolv.conf; systemd-resolved would conflict with that.
_resolv_target=$(readlink -f /etc/resolv.conf 2>/dev/null || true)
if [ "$_resolv_target" != "/tmp/resolv.conf" ]; then
  log_progress "Redirecting resolv.conf to /tmp (was: ${_resolv_target:-empty})"
  # Seed /tmp/resolv.conf with current DNS so resolution keeps working.
  # Try multiple sources: nmcli (NetworkManager), existing resolv.conf, fallback.
  > /tmp/resolv.conf
  if command -v nmcli &>/dev/null; then
    nmcli --terse --fields IP4.DNS dev show 2>/dev/null \
      | sed -n 's/^IP4\.DNS\[.*\]:/nameserver /p' \
      | head -3 >> /tmp/resolv.conf || true
  fi
  if ! grep -q '^nameserver' /tmp/resolv.conf 2>/dev/null; then
    [ -f "$_resolv_target" ] && grep '^nameserver' "$_resolv_target" >> /tmp/resolv.conf 2>/dev/null || true
  fi
  if ! grep -q '^nameserver' /tmp/resolv.conf 2>/dev/null; then
    echo "nameserver 1.1.1.1" >> /tmp/resolv.conf
  fi
  rm -f /etc/resolv.conf 2>/dev/null || true
  ln -sf /tmp/resolv.conf /etc/resolv.conf
fi

# ---- tmpfiles.d: seed /tmp/resolv.conf on every boot ----
# /tmp is a tmpfs that is empty after reboot, so without this rule the
# resolv.conf symlink dangles and DNS breaks.
# Seed with a public DNS fallback so basic resolution works during early boot;
# dhcpcd / NetworkManager will overwrite with DHCP-provided servers (e.g. PiHole)
# once a lease is obtained.
log_progress "Installing tmpfiles.d rule for resolv.conf"
mkdir -p /etc/tmpfiles.d
echo 'f /tmp/resolv.conf 0644 root root - nameserver 1.1.1.1' > /etc/tmpfiles.d/resolv-fallback.conf

# ---- DHCP client hooks to populate /tmp/resolv.conf ----
# On a read-only root, /etc/resolv.conf is a symlink to /tmp/resolv.conf.
# Install hooks for whichever DHCP client is present so DNS gets populated
# when a lease is obtained.  Multiple hooks can coexist harmlessly.

# -- NetworkManager: dns=none + dispatcher --
if command -v nmcli &>/dev/null; then
  log_progress "Configuring NetworkManager DNS handling (dns=none + dispatcher)"
  mkdir -p /etc/NetworkManager/conf.d
  cat > /etc/NetworkManager/conf.d/sentryusb-dns.conf << 'EOF'
[main]
dns=none
EOF

  mkdir -p /etc/NetworkManager/dispatcher.d
  cat > /etc/NetworkManager/dispatcher.d/50-write-resolv-conf << 'DISPATCHER'
#!/bin/bash
# Populate /tmp/resolv.conf with DHCP-provided DNS servers.
case "$2" in
  up|dhcp4-change)
    _servers="${DHCP4_DOMAIN_NAME_SERVERS:-${IP4_NAMESERVERS:-}}"
    if [ -n "$_servers" ]; then
      {
        for _ns in $_servers; do
          echo "nameserver $_ns"
        done
        _domain="${DHCP4_DOMAIN_NAME:-}"
        [ -n "$_domain" ] && echo "search $_domain"
      } > /tmp/resolv.conf
    fi
    ;;
esac
DISPATCHER
  chmod 0755 /etc/NetworkManager/dispatcher.d/50-write-resolv-conf

  # Gives systemd-timesyncd one list of time servers and restarts an
  # unsynced time service when a connection comes up. Same text as
  # setup/pi/nm-timesync.sh.
  cat > /etc/NetworkManager/dispatcher.d/60-sentryusb-timesync << 'TIMESYNC'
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
#    One that answers alone is used: better than no clock. But not when its
#    time is behind what the Pi knows has passed, or years ahead: that one is
#    left out until a later round finds its time right.
# 3. Restarts the time service when a connection comes up and the clock is
#    not synced yet, so it tries at once.
# 4. A synced clock may have its time from a single server that is wrong. So
#    after each new connection the clock is compared once with what several
#    servers agree on, as soon as they answer. Only a clock that is clearly
#    off (5 s) makes a synced time service start over. Only for timesyncd.
# Runs after 50-write-resolv-conf, so names can be looked up.
# Sentry USB's own calls: "sentryusb-rebuild" makes the list for what is
# connected now and restarts nothing; "sentryusb-retry" does 2 and 3 again
# while timesyncd has not synced the clock, and is quiet when that is no use;
# with "long" it takes a lone server only the Pi's saved time speaks against;
# "sentryusb-compare" does 4 when it is still to be done;
# "sentryusb-check" makes the list again, and says "changed", only when the
# servers set on the Pi are not the ones it was made with.
umask 022
iface="${1:-}"
action="${2:-}"
patient="${3:-}"
state=${SENTRYUSB_TIMESYNC_STATE:-/run/sentryusb-timesync}
conf=${SENTRYUSB_TIMESYNCD_CONF:-/etc/systemd/timesyncd.conf}
runtime=${SENTRYUSB_TIMESYNCD_RUNTIME:-/run/systemd/timesyncd.conf.d}
program=${SENTRYUSB_PROGRAM:-/opt/sentryusb/sentryusb}
# Read after the other files, so its empty NTP= line clears what they named
# and the list below holds. They are all in it, and the server looks whether
# they changed (sentryusb-check).
dropin=$runtime/90-sentryusb-dhcp.conf
# There while the clock is still to be compared for this connection; holds how
# often that was tried.
pending=$state/compare
answered=""
wrong=""
doubtful=""
refused=""
clock=""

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

# Asks all servers given at once; sets "answered" to those with the time,
# "wrong" to those whose time is not that of the others, and when no two agree
# "doubtful" to those behind the time the Pi saved and "refused" to those older
# than the program or years ahead. "clock" is right or off when several agree, else empty.
ask() {
  local said
  systemctl -q is-active systemd-timesyncd.service 2>/dev/null || return 0
  [ -x "$program" ] || return 0
  said=$(timeout -k 1 4 "$program" ask-time-servers -- "$@" 2>/dev/null)
  answered=$(sed -n 's/^answered //p' <<< "$said")
  wrong=$(sed -n 's/^wrong //p' <<< "$said")
  doubtful=$(sed -n 's/^doubtful //p' <<< "$said")
  refused=$(sed -n 's/^refused //p' <<< "$said")
  clock=$(sed -n 's/^clock //p' <<< "$said")
  # The saved time may be the wrong one. It must not keep the only server there
  # is away for ever.
  if [ -n "$patient" ] && [ -z "$answered" ]; then answered=$doubtful doubtful=""; fi
}

words() { tr -s ' ' '\n' <<< "$1" | awk NF | sort; }

# The servers set on the Pi that the runtime file was made with.
own_before() { sed -n 's/^# own=//p' "$dropin" 2>/dev/null; }

# Write the runtime file when it is not right. Succeeds only when its list
# changed. Asks the servers with "ask", or when the clock is not synced.
rebuild() {
  local own router offered fallback have out want servers rest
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
  out=$(words "$(sed -n 's/^# left-out=//p' "$dropin" 2>/dev/null)" | grep -Fx -f <(printf '%s\n' "${servers[@]}") | paste -sd ' ' -)
  if [ -n "$answered" ]; then
    mapfile -t servers < <(
      { grep -Fx -f <(printf '%s\n' "${servers[@]}") <<< "$answered"
        printf '%s\n' "${servers[@]}" | grep -vFx -f <(echo "${wrong:- }")
        printf '%s\n' "${servers[@]}"; } | awk 'NF && !seen[$0]++')
  elif [ "$own" = "$(own_before)" ] && [ "$(words "$have $out")" = "$(words "${servers[*]}")" ]; then
    # Nobody was asked or answered: the order from when they did is better.
    read -ra servers <<< "$have $out"
  fi
  # Left out until the next answers say something else: at the end of the list
  # timesyncd would still come to it while the others are silent.
  if [ -n "$answered$doubtful$refused" ]; then
    out=$(printf '%s\n' "$doubtful" "$refused" | awk NF | paste -sd ' ' -)
  fi
  mapfile -t rest < <(printf '%s\n' "${servers[@]}" | grep -vFx -f <(words "${out:--}"))
  if [ "${#rest[@]}" -gt 0 ]; then servers=("${rest[@]}"); else out=""; fi
  want="# Managed by Sentry USB: all time servers in the order they are tried, those that answered first.
# own=$own
# left-out=$out
# gateway=$router
# router=$(paste -sd ' ' - <<< "$offered")
[Time]
NTP=
NTP=${servers[*]}"
  [ "$(cat "$dropin" 2>/dev/null)" != "$want" ] || return 1
  mkdir -p "$runtime" && printf '%s\n' "$want" > "$dropin.new" && mv -f "$dropin.new" "$dropin" || return 1
  [ "$have" != "${servers[*]}" ]
}

# Restart the time service in use.
restart() {
  local unit
  for unit in systemd-timesyncd ntpsec ntp chrony; do
    systemctl -q is-active "$unit.service" 2>/dev/null || continue
    # Several events in a row must not run into systemd's start limit.
    systemctl reset-failed "$unit.service" 2>/dev/null
    systemctl --no-block try-restart "$unit.service" 2>/dev/null
    echo "restarted $unit"
    return 0
  done
}

# Only when the clock is surely not synced.
nudge() { if unsynced; then restart; fi; }

# From now on the clock is to be compared, see 4 above.
compare_later() {
  systemctl -q is-active systemd-timesyncd.service || return 0
  mkdir -p "$state" && echo 0 > "$pending"
} 2>/dev/null

# Compare a synced clock with what several servers agree on. Five rounds at
# most, as elsewhere no two may ever answer; a clock that was off is looked at
# once more.
compare() {
  local tries
  [ -e "$pending" ] || return 0
  systemctl -q is-active systemd-timesyncd.service 2>/dev/null || return 0
  tries=$(cat "$pending" 2>/dev/null)
  [[ "$tries" =~ ^[0-4]$ ]] || tries=4
  rebuild ask
  if [ "$clock" = right ] || [ "$tries" = 4 ]; then rm -f "$pending"; else echo $((tries + 1)) > "$pending"; fi
  if [ "$clock" = off ]; then restart; fi
}

case "$action" in
  up|dhcp4-change)
    one_at_a_time
    # A renewed address is no new connection.
    [ "$action" != up ] || compare_later
    record "$iface" "${DHCP4_NTP_SERVERS:-}"
    rebuild
    nudge
    ;;
  connectivity-change)
    if [ "${CONNECTIVITY_STATE:-}" = FULL ]; then
      one_at_a_time
      if unsynced; then
        rebuild
        nudge
      else
        compare
      fi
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
    compare_later
    rebuild ask
    ;;
  sentryusb-retry)
    systemctl -q is-active systemd-timesyncd.service 2>/dev/null || exit 0
    one_at_a_time
    unsynced || exit 0
    if rebuild ask || [ -n "$answered" ]; then nudge; fi
    ;;
  sentryusb-compare)
    one_at_a_time
    unsynced || compare
    ;;
  sentryusb-check)
    [ -e "$dropin" ] || exit 0
    one_at_a_time
    if [ "$(own_servers | paste -sd ' ' -)" != "$(own_before)" ]; then
      compare_later
      if rebuild ask; then echo changed; fi
    fi
    ;;
esac
exit 0
TIMESYNC
  chmod 0755 /etc/NetworkManager/dispatcher.d/60-sentryusb-timesync
fi

# -- dhcpcd: hook to write DHCP-provided DNS --
# DietPi and Raspberry Pi OS Lite use dhcpcd instead of NetworkManager.
if command -v dhcpcd &>/dev/null; then
  log_progress "Installing dhcpcd hook for resolv.conf"
  mkdir -p /lib/dhcpcd/dhcpcd-hooks
  cat > /lib/dhcpcd/dhcpcd-hooks/90-sentryusb-resolv << 'DHCPHOOK'
# Write DHCP-provided DNS servers to /tmp/resolv.conf.
# /etc/resolv.conf is a symlink to /tmp/resolv.conf on SentryUSB.
if [ -n "${new_domain_name_servers:-}" ]; then
  {
    for ns in $new_domain_name_servers; do
      echo "nameserver $ns"
    done
    [ -n "${new_domain_name:-}" ] && echo "search $new_domain_name"
  } > /tmp/resolv.conf
fi
DHCPHOOK
  chmod 0644 /lib/dhcpcd/dhcpcd-hooks/90-sentryusb-resolv
fi

# -- ifupdown: hook for systems using /etc/network/interfaces + dhclient --
# dhclient normally writes /etc/resolv.conf directly (following the symlink).
# Install a hook as a safety net in case resolvconf intercepts that write.
if [ -d /etc/network ] && ! command -v nmcli &>/dev/null && ! command -v dhcpcd &>/dev/null; then
  log_progress "Installing ifupdown hook for resolv.conf"
  mkdir -p /etc/dhcp/dhclient-exit-hooks.d
  cat > /etc/dhcp/dhclient-exit-hooks.d/sentryusb-resolv << 'DHCLIENTHOOK'
# Write DHCP-provided DNS to /tmp/resolv.conf (SentryUSB read-only root).
if [ -n "${new_domain_name_servers:-}" ]; then
  {
    for ns in $new_domain_name_servers; do
      echo "nameserver $ns"
    done
    [ -n "${new_domain_name:-}" ] && echo "search $new_domain_name"
  } > /tmp/resolv.conf
fi
DHCLIENTHOOK
  chmod 0755 /etc/dhcp/dhclient-exit-hooks.d/sentryusb-resolv
fi

# ---- Time service: let it look up names ----
# It runs with a private /tmp, where /etc/resolv.conf points to nothing.
for unit in systemd-timesyncd ntpsec ntp chrony; do
  for dir in /etc/systemd/system /usr/lib/systemd/system /lib/systemd/system; do
    # An alias (ntp for ntpsec) is a symlink; only real units count.
    if [ -f "$dir/$unit.service" ] && [ ! -L "$dir/$unit.service" ]; then
      mkdir -p "/etc/systemd/system/$unit.service.d"
      cat > "/etc/systemd/system/$unit.service.d/sentryusb-dns.conf" << 'TIMEDNS'
# Managed by Sentry USB: /etc/resolv.conf points into /tmp, which the time
# service must see to look up its servers.
[Service]
PrivateTmp=no
TIMEDNS
      break
    fi
  done
done

# ---- Disable systemd-resolved (conflicts with our resolv.conf management) ----
if systemctl is-active --quiet systemd-resolved 2>/dev/null; then
  log_progress "Disabling systemd-resolved (dispatcher handles DNS directly)"
  systemctl stop systemd-resolved 2>/dev/null || true
  systemctl disable systemd-resolved 2>/dev/null || true
fi

# ---- Unblock Bluetooth + install boot service ----
rfkill unblock bluetooth 2>/dev/null || true

# Install a systemd service that unblocks Bluetooth at every boot.
# On RPi the BT radio starts soft-blocked by default; on a read-only root
# the block is never cleared, breaking BLE (Tesla BLE key).
if [ ! -e /etc/systemd/system/rfkill-unblock-bluetooth.service ]; then
  log_progress "Installing Bluetooth rfkill-unblock boot service"
  cat > /etc/systemd/system/rfkill-unblock-bluetooth.service << 'BTUNIT'
[Unit]
Description=Unblock Bluetooth RF-kill
DefaultDependencies=no
Before=bluetooth.service hciuart.service
After=sysinit.target

[Service]
Type=oneshot
ExecStart=/usr/sbin/rfkill unblock bluetooth

[Install]
WantedBy=multi-user.target
BTUNIT
  systemctl enable rfkill-unblock-bluetooth.service 2>/dev/null || true
fi

# ---- Reload NM config (dns=none + dispatcher) without dropping WiFi ----
# A full restart would kill SSH sessions.  The reboot that follows will
# fully apply the new configuration.
if systemctl is-active --quiet NetworkManager 2>/dev/null; then
  log_progress "Reloading NetworkManager configuration"
  nmcli general reload 2>/dev/null || true
fi

# ---- fstab: tmpfs entries for networking + rfkill (idempotent) ----
for spec in \
  "/var/lib/NetworkManager:nodev,nosuid,mode=0700" \
  "/var/lib/dhcp:nodev,nosuid" \
  "/var/lib/dhcpcd:nodev,nosuid" \
  "/var/lib/systemd/rfkill:nodev,nosuid"
do
  _mountpoint="${spec%%:*}"
  _opts="${spec#*:}"
  if ! grep -w -q "$_mountpoint" /etc/fstab; then
    log_progress "Adding tmpfs fstab entry for $_mountpoint"
    mkdir -p "$_mountpoint"
    echo "tmpfs $_mountpoint tmpfs $_opts 0 0" >> /etc/fstab
  fi
done

# ---- fstab: add nofail to mutable and backingfiles so boot doesn't hang if USB is missing ----
for label in mutable backingfiles; do
  if grep -q "LABEL=$label" /etc/fstab && ! grep "LABEL=$label" /etc/fstab | grep -q "nofail"; then
    log_progress "Adding nofail to LABEL=$label in fstab"
    sed -i "/LABEL=$label/ s/auto,rw/auto,rw,nofail/" /etc/fstab
    sed -i "/LABEL=$label/ s/auto,rw,noatime/auto,rw,noatime,nofail/" /etc/fstab
  fi
done

touch -t 197001010000 /etc/fstab 2>/dev/null || true

log_progress "Done. Reboot for changes to take effect."
exit 0
