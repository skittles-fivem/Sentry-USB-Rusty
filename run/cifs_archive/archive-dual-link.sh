#!/bin/bash
# Sourced by archive-clips.sh (CIFS) in a subshell: dual_link_prepass SRC LIST.
#
# MOUNTED_ARCHIVE_DUAL_LINK: archiving over both Wi-Fi links at once, with
# the live Wi-Fi backup on (Settings > Network > Preferred Wi-Fi adapter:
# Both). The USB adapter carries the archive share's usual mount; a second
# mount of the same share (/run/sentryusb-archive-b) is bound to the built-in
# adapter's address (srcaddr=; archiveloop's per-address routing rule sends
# its traffic out of that adapter). Two workers take chunks of the clip list
# (about 256 MB, an event folder kept whole where it can be) from one queue,
# each chunk claimed by an atomic rename, and copy them with the same rsync
# as the usual pass: whole files through a temp dir, the source removed only
# once a file is complete on the share.
#
# Measured, not assumed: the USB link alone first (60 s or 128 MB), then
# both (120 s), from the interfaces' tx byte counters. Both links together
# less than 15% faster than the USB link alone (or the USB link alone too
# slow to measure: the share's connection is not on it): the second worker
# is stopped at once (its unfinished files stay in the source), the first
# one after its chunk, and the usual pass copies the rest over the USB
# link; tried again on the next archive run. A second mount the server
# refuses, a backup without a working link, the traffic on the backup (USB
# link failed), the share's connection on the backup's address, Travel
# Mode, a small backlog (under 1 GB) or a copy of the last run still stuck:
# no first pass at all.
#
# Safety: this pass only ever moves files; whatever it leaves, the usual
# pass copies as always (a file already moved is gone from the source and
# skipped). A worker whose link fails stops, and the rest of its chunk goes
# back in the queue for the other one. A copy that won't die (stuck on a
# dead mount) gets its files on /tmp/archive-dual/skip, which the usual pass
# leaves alone while that copy is alive (also in later cycles), so a file is
# never written by two copies at once. A destination that is not a mounted
# CIFS share is never written to (no copy onto the bare mountpoint).
# What the run used is written to /run/sentryusb_archive_links.json for the
# web UI: {"links":1|2,"bps":…,"single_bps":…,"reason":"…","at":…}.

DUAL_DIR=${ARCHIVE_DUAL_DIR:-/tmp/archive-dual}
DUAL_STATUS=${WIFI_LIVE_STATUS_FILE:-/run/sentryusb_wifi_pref.json}
DUAL_LINKS=${ARCHIVE_LINKS_FILE:-/run/sentryusb_archive_links.json}
# Under /run (tmpfs): the root file system is read-only.
DUAL_MOUNT_B=${ARCHIVE_MOUNT_B:-/run/sentryusb-archive-b}
DUAL_LOCK=${ARCHIVE_MOUNT_LOCK:-/tmp/sentryusb_archive_mount.lock}
DUAL_SYS=${WIFI_SYSFS:-/sys}
DUAL_LOG_DIR=${ARCHIVE_DUAL_LOG_DIR:-/tmp}

function dual_log {
  if declare -F log > /dev/null; then log "Dual-link archive: $*"; fi
}

# A string, number or true/false field of the one-line status JSON.
function dual_field {
  sed -nE "s/.*\"$1\":(\"([^\"]*)\"|([A-Za-z0-9.-]+)).*/\2\3/p" "$DUAL_STATUS" 2>/dev/null | head -n 1
}

function dual_tx {
  local v=0
  read -r v 2>/dev/null < "$DUAL_SYS/class/net/$1/statistics/tx_bytes" || v=0
  [[ $v =~ ^[0-9]+$ ]] || v=0
  printf '%s\n' "$v"
}

function dual_mbps {
  awk -v b="$1" 'BEGIN { printf "%.1f", b / 1000000 }'
}

# $1 links, $2 bytes/s, $3 bytes/s of the USB link alone, $4 why (one link).
function dual_record {
  local why=${4//\"/\'}
  { printf '{"links":%s,"bps":%s,"single_bps":%s,"reason":"%s","at":%s}\n' "$1" "${2:-0}" "${3:-0}" "$why" "$(date +%s)" \
      > "$DUAL_LINKS.tmp" && mv -f "$DUAL_LINKS.tmp" "$DUAL_LINKS"; } 2>/dev/null || true
}

# "size<TAB>path" of each listed file still in the source.
function dual_sizes {
  (cd "$1" && xargs -r -d '\n' -a "$2" stat -L -c $'%s\t%n' -- 2>/dev/null) || true
}

# $1 source, $2 list. 0: go; 1: refused (reason on stdout); 2: not in
# "Both" (nothing to say). Sets DUAL_A_IF, DUAL_B_IF, DUAL_B_ADDR.
function dual_gate {
  local bytes min
  # The status file says "Both" only while archiveloop's live checker runs
  # in that mode; the saved setting is checked too, so a status left from
  # before a change never starts a dual pass in another mode.
  [ "$(dual_field setting)" = usb-live ] && [ "$(dual_field backup_mode)" = live ] || return 2
  if declare -F wifi_pref_mode > /dev/null && [ "$(wifi_pref_mode)" != usb-live ]; then return 2; fi
  case "${ARCHIVE_DUAL_LINK:-auto}" in
    no|false|off|0) echo 'turned off (ARCHIVE_DUAL_LINK)'; return 1 ;;
  esac
  [ "${ARCHIVE_SYSTEM:-cifs}" = cifs ] || { echo 'only for a CIFS share'; return 1; }
  [ "${TRAVEL_MODE_ACTIVE:-0}" != 1 ] || { echo 'Travel Mode is on'; return 1; }
  [ "$(dual_field failed_over)" = false ] || { echo 'the traffic is on the backup adapter'; return 1; }
  DUAL_A_IF=$(dual_field preferred) DUAL_B_IF=$(dual_field backup) DUAL_B_ADDR=$(dual_field backup_addr)
  [ -n "$DUAL_A_IF" ] && [ -n "$DUAL_B_IF" ] || { echo 'only one Wi-Fi adapter'; return 1; }
  [ "$(dual_field backup_healthy)" = true ] || { echo "$DUAL_B_IF has no working link"; return 1; }
  [[ $DUAL_B_ADDR =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || { echo "$DUAL_B_IF has no address"; return 1; }
  [ "$(dual_field in_use)" = "$DUAL_A_IF" ] || { echo "the traffic is not on $DUAL_A_IF"; return 1; }
  [ -n "${ARCHIVE_MOUNT:-}" ] || { echo 'no archive mount'; return 1; }
  dual_mounted "$ARCHIVE_MOUNT" || { echo 'the share is not mounted'; return 1; }
  if dual_conn_from "$DUAL_B_ADDR"; then
    echo "the share's connection is on $DUAL_B_IF (it moves back at the next connect)"
    return 1
  fi
  dual_sizes "$1" "$2" > "$DUAL_DIR/sizes"
  bytes=$(awk -F'\t' '{ s += $1 } END { printf "%d", s }' "$DUAL_DIR/sizes")
  min=${ARCHIVE_DUAL_MIN_BYTES:-1000000000}
  [ "$bytes" -ge "$min" ] || { echo "only $(dual_mbps "$bytes") MB to copy"; return 1; }
  return 0
}

# Chunks of about ARCHIVE_DUAL_CHUNK_BYTES (256 MB) in queue/00001...,
# a folder only split past four times that.
function dual_make_queue {
  awk -F'\t' -v max="${ARCHIVE_DUAL_CHUNK_BYTES:-256000000}" -v dir="$DUAL_DIR/queue" '
    {
      d = $2; if (d ~ /\//) sub(/\/[^\/]*$/, "", d); else d = "."
      if (n == 0 || (acc >= max && d != last) || acc >= 4 * max) {
        if (out != "") close(out)
        n++; acc = 0; out = sprintf("%s/%05d", dir, n)
      }
      print $2 > out; acc += $1; last = d
    }' "$DUAL_DIR/sizes"
  # The folders, made once up front: two rsyncs creating one at the same
  # moment could fail on it.
  awk -F'\t' '$2 ~ /\// { d = $2; sub(/\/[^\/]*$/, "", d); print d }' "$DUAL_DIR/sizes" | sort -u |
    while IFS= read -r d; do timeout -k 1 10 mkdir -p "$ARCHIVE_MOUNT/$d" 2>/dev/null || true; done
}

# $1 is a mounted CIFS share (never copy onto the bare mountpoint).
function dual_mounted {
  timeout -k 1 5 findmnt -n -t cifs --mountpoint "$1" > /dev/null 2>&1
}

# An established SMB connection to the archive server from address $1
# (only when the server is an address and ss is there).
function dual_conn_from {
  local server=${ARCHIVE_SERVER:-}
  [[ $server =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || return 1
  command -v ss > /dev/null 2>&1 || return 1
  timeout -k 1 5 ss -tnH state established "( dport = :445 )" 2>/dev/null |
    awk -v a="$1" -v s="$server" '{ l = $(NF - 1); p = $NF; sub(/:[0-9]+$/, "", l); sub(/:[0-9]+$/, "", p)
      if (l == a && p == s) f = 1 } END { exit !f }'
}

# A copy of a dual worker still alive (a stuck one from an earlier run).
function dual_copy_alive {
  pgrep -f 'rsync .*--log-file=.*/archive-rsync-[ab]\.log' > /dev/null 2>&1
}

function dual_mount_b {
  local src opts rc
  read -r src opts < <(findmnt --fstab -n -o SOURCE,OPTIONS --mountpoint "$ARCHIVE_MOUNT" 2>/dev/null) || true
  [ -n "${src:-}" ] && [ -n "${opts:-}" ] || { echo 'the share is not in /etc/fstab'; return 1; }
  opts=$(printf '%s\n' "$opts" | tr ',' '\n' | grep -vE '^(noauto|auto|_netdev|nofail|user|users|x-systemd\..*)$' | paste -sd, -)
  mkdir -p "$DUAL_MOUNT_B" 2>/dev/null || { echo "cannot create $DUAL_MOUNT_B"; return 1; }
  rc=0
  (
    flock -w 30 210 || exit 3
    if findmnt --mountpoint "$DUAL_MOUNT_B" > /dev/null 2>&1; then
      timeout 10 umount -f -l "$DUAL_MOUNT_B" > /dev/null 2>&1 || true
    fi
    timeout 15 mount -t cifs "$src" "$DUAL_MOUNT_B" -o "$opts,srcaddr=$DUAL_B_ADDR,nosharesock,echo_interval=10"
  ) 210> "$DUAL_LOCK" > "$DUAL_DIR/mount.err" 2>&1 || rc=$?
  if [ "$rc" = 3 ]; then echo 'the archive mount is busy'; return 1; fi
  if [ "$rc" != 0 ]; then
    echo "second connection refused: $(tr '\n' ' ' < "$DUAL_DIR/mount.err" | cut -c1-120)"
    return 1
  fi
  # The same share: a folder made through the first mount is there.
  local probe
  probe=$(awk -F'\t' '$2 ~ /\// { d = $2; sub(/\/[^\/]*$/, "", d); print d; exit }' "$DUAL_DIR/sizes")
  if [ -n "$probe" ] && ! timeout -k 1 10 test -d "$DUAL_MOUNT_B/$probe"; then
    echo 'the second mount does not show the same share'
    return 1
  fi
  return 0
}

function dual_unmount_b {
  (
    flock -w 30 210 || exit 0
    findmnt --mountpoint "$DUAL_MOUNT_B" > /dev/null 2>&1 || exit 0
    timeout 10 umount -f -l "$DUAL_MOUNT_B" > /dev/null 2>&1 || true
  ) 210> "$DUAL_LOCK" || true
}

# One worker: $1 name (a, b), $2 mount. Claims chunks until the queue is
# empty or it is told to stop; a failed copy ends it (its chunk stays in
# <name>.current for the parent to hand on).
function dual_worker {
  local name=$1 dest=$2 cur="$DUAL_DIR/$1.current" c rc claimed
  while [ ! -e "$DUAL_DIR/$name.stop" ]; do
    # Never onto the bare mountpoint (the SD card, when the root is
    # writable): a share that went away ends this worker.
    if ! dual_mounted "$dest"; then
      echo 'unmounted' > "$DUAL_DIR/$name.failed"
      return 1
    fi
    timeout -k 1 10 mkdir -p "$dest/.sentryusbtmp-$name" 2>/dev/null || true
    claimed=no
    for c in "$DUAL_DIR"/queue/*; do
      [ -e "$c" ] || break
      if mv "$c" "$cur" 2> /dev/null; then claimed=yes; break; fi
    done
    [ "$claimed" = yes ] || break
    # Told to stop while claiming: the chunk goes back untouched.
    if [ -e "$DUAL_DIR/$name.stop" ]; then
      mv "$cur" "$c" 2> /dev/null || true
      break
    fi
    rc=0
    ionice -c2 -n7 nice -n19 rsync -avhRL --no-o --no-g --remove-source-files --temp-dir=".sentryusbtmp-$name" --no-perms --omit-dir-times \
      --log-file="$DUAL_LOG_DIR/archive-rsync-$name.log" --log-file-format='%i %b %n%L' --ignore-missing-args \
      --files-from="$cur" "$DUAL_SRC/" "$dest" >> "$DUAL_DIR/$name.out" 2>&1 || rc=$?
    if [ "$rc" != 0 ] && [ "$rc" != 24 ]; then
      echo "$rc" > "$DUAL_DIR/$name.failed"
      return 1
    fi
    cat "$cur" >> "$DUAL_DIR/$name.done"
    rm -f "$cur"
  done
  return 0
}

# The files of a stopped worker's chunk still in the source go back in the
# queue (first in line), or, while its copy may still run, on the skip list.
function dual_hand_on {
  local name=$1 to=$2 cur="$DUAL_DIR/$1.current" f out
  [ -s "$cur" ] || return 0
  # Built outside the queue folder: a worker could claim a half-written file.
  local tmp="$DUAL_DIR/handon-$name.tmp"
  if [ "$to" = skip ]; then out="$DUAL_DIR/skip"; else out="$DUAL_DIR/queue/00000r$name$(date +%s%N)"; fi
  while IFS= read -r f; do
    if [ -L "$DUAL_SRC/$f" ] || [ -e "$DUAL_SRC/$f" ]; then printf '%s\n' "$f"; fi
  done < "$cur" > "$tmp"
  if [ -s "$tmp" ]; then
    if [ "$to" = skip ]; then cat "$tmp" >> "$out"; rm -f "$tmp"; else mv "$tmp" "$out"; fi
  else
    rm -f "$tmp"
  fi
  rm -f "$cur"
}

function dual_progress {
  grep -c ' >f' "$DUAL_LOG_DIR/archive-rsync-$1.log" 2>/dev/null || true
}

function dual_kill {
  pkill -f "rsync .*--log-file=$DUAL_LOG_DIR/archive-rsync-$1\\.log" 2> /dev/null || true
}

# Stops worker $1 (pid $2) now: its rsync is ended, then up to
# ARCHIVE_DUAL_KILL_WAIT (30) s for it to go. 1 when it would not.
function dual_stop_now {
  local name=$1 pid=$2 i wait=${ARCHIVE_DUAL_KILL_WAIT:-30}
  touch "$DUAL_DIR/$name.stop"
  dual_kill "$name"
  for ((i = 0; i < wait * 5; i++)); do
    kill -0 "$pid" 2> /dev/null || return 0
    # Every second from 2 s on: also a copy the worker started just before
    # it saw the stop file.
    [ "$i" -lt 10 ] || [ $((i % 5)) != 0 ] || pkill -9 -f "rsync .*--log-file=$DUAL_LOG_DIR/archive-rsync-$name\\.log" 2> /dev/null || true
    sleep 0.2
  done
  kill -0 "$pid" 2> /dev/null || return 0
  return 1
}

function dual_reachable_from {
  local server=${ARCHIVE_SERVER:-}
  [ -n "$server" ] || return 0
  command -v nc > /dev/null 2>&1 || return 0
  timeout 6 nc -z -w 5 -s "$1" "$server" 445 > /dev/null 2>&1
}

function dual_link_prepass {
  local src=$1 list=$2 why rc now
  local pid_a='' pid_b='' a_done=no b_done=no phase=base t0 t1 m0 m1 ms tx_a0 tx_a1 tx_b1 base_bps=0 both_bps=0 links=1
  local a_prog=0 b_prog=0 a_last b_last p stall=${ARCHIVE_DUAL_STALL_SECONDS:-60} poll=${ARCHIVE_DUAL_POLL:-2}
  local base_secs=${ARCHIVE_DUAL_BASE_SECONDS:-60} test_secs=${ARCHIVE_DUAL_TEST_SECONDS:-120} stuck_a=no stuck_b=no a_addr
  DUAL_SRC=$src
  # A copy left stuck by an earlier run still holds files: its skip list
  # stays (archive-clips.sh leaves them out) and no first pass runs.
  if dual_copy_alive; then
    dual_log 'one link: a copy from an earlier run is still stuck; its files wait'
    dual_record 1 0 0 'a copy from an earlier run is still stuck'
    return 0
  fi
  rm -rf "${DUAL_DIR:?}"
  # rsync appends to its --log-file, and these live in RAM-backed /tmp next
  # to (not in) DUAL_DIR: a stale log would grow every run and seed
  # dual_progress's completed-file count. Kept above while a copy is stuck.
  rm -f "$DUAL_LOG_DIR"/archive-rsync-{a,b}.log
  mkdir -p "$DUAL_DIR/queue" || return 0
  rc=0
  dual_gate "$src" "$list" > "$DUAL_DIR/gate" || rc=$?
  why=$(cat "$DUAL_DIR/gate" 2> /dev/null)
  if [ "$rc" = 2 ]; then return 0; fi
  if [ "$rc" != 0 ]; then
    dual_log "one link: $why"
    dual_record 1 0 0 "$why"
    return 0
  fi
  dual_make_queue
  if ! why=$(dual_mount_b); then
    dual_log "one link: $why"
    dual_record 1 0 0 "$why"
    dual_unmount_b
    rm -rf "${DUAL_DIR:?}/queue"
    return 0
  fi
  a_addr=$(timeout 2 ip -4 -o addr show dev "$DUAL_A_IF" 2> /dev/null | awk '{for (i = 1; i < NF; i++) if ($i == "inet") {split($(i + 1), a, "/"); print a[1]; exit}}') || a_addr=''
  dual_log "copying over $DUAL_A_IF first, then measuring $DUAL_A_IF and $DUAL_B_IF together"
  t0=$(date +%s) m0=$(date +%s%3N) tx_a0=$(dual_tx "$DUAL_A_IF") a_last=$t0 b_last=$t0
  dual_worker a "$ARCHIVE_MOUNT" &
  pid_a=$!
  while :; do
    sleep "$poll"
    now=$(date +%s)
    # A worker that ended: done, or failed (its chunk goes to the other one).
    if [ "$a_done" = no ] && ! kill -0 "$pid_a" 2> /dev/null; then
      wait "$pid_a" 2> /dev/null || true
      a_done=yes
      if [ -e "$DUAL_DIR/a.failed" ]; then dual_log "$DUAL_A_IF copy stopped (rsync $(cat "$DUAL_DIR/a.failed")); its files go on"; dual_hand_on a queue; fi
    fi
    if [ -n "$pid_b" ] && [ "$b_done" = no ] && ! kill -0 "$pid_b" 2> /dev/null; then
      wait "$pid_b" 2> /dev/null || true
      b_done=yes
      if [ -e "$DUAL_DIR/b.failed" ]; then dual_log "$DUAL_B_IF copy stopped (rsync $(cat "$DUAL_DIR/b.failed")); its files go back to $DUAL_A_IF"; dual_hand_on b queue; fi
    fi
    if [ "$a_done" = yes ] && { [ -z "$pid_b" ] || [ "$b_done" = yes ]; }; then break; fi
    # Progress and stalls, per worker and per link.
    p=$(dual_progress a); if [ "$p" != "$a_prog" ]; then a_prog=$p a_last=$now; fi
    p=$(dual_progress b); if [ "$p" != "$b_prog" ]; then b_prog=$p b_last=$now; fi
    if [ "$a_done" = no ] && [ $((now - a_last)) -ge "$stall" ] &&
       { [ $((now - a_last)) -ge 300 ] || { [ -n "$a_addr" ] && ! dual_reachable_from "$a_addr"; }; }; then
      dual_log "$DUAL_A_IF copy made no progress for $((now - a_last)) s; stopping it"
      dual_stop_now a "$pid_a" || { stuck_a=yes; dual_hand_on a skip; a_done=yes; }
      a_last=$now
    fi
    if [ -n "$pid_b" ] && [ "$b_done" = no ] && [ $((now - b_last)) -ge "$stall" ] &&
       { [ $((now - b_last)) -ge 300 ] || ! dual_reachable_from "$DUAL_B_ADDR"; }; then
      dual_log "$DUAL_B_IF copy made no progress for $((now - b_last)) s; stopping it"
      dual_stop_now b "$pid_b" || { stuck_b=yes; dual_hand_on b skip; b_done=yes; }
      b_last=$now
    fi
    # The live backup moved the traffic: the first mount's connection is
    # dead; the usual pass reconnects it. The second worker drains.
    if [ "$a_done" = no ] && mounted_link_switched_since "$t0" 2> /dev/null; then
      dual_log "Wi-Fi link switched; stopping the $DUAL_A_IF copy (the usual pass reconnects)"
      dual_stop_now a "$pid_a" || { stuck_a=yes; dual_hand_on a skip; a_done=yes; }
    fi
    case $phase in
      base)
        if [ "$a_done" = yes ]; then continue; fi
        if [ $((now - t0)) -ge "$base_secs" ] ||
           { [ $((now - t0)) -ge "${ARCHIVE_DUAL_BASE_MIN_SECONDS:-15}" ] && [ $(( $(dual_tx "$DUAL_A_IF") - tx_a0 )) -ge "${ARCHIVE_DUAL_BASE_BYTES:-128000000}" ]; }; then
          ms=$(( $(date +%s%3N) - m0 ))
          base_bps=$(( ($(dual_tx "$DUAL_A_IF") - tx_a0) * 1000 / (ms > 0 ? ms : 1) ))
          if [ "$base_bps" -lt "${ARCHIVE_DUAL_MIN_BASE_BPS:-200000}" ]; then
            # Next to nothing went out of the USB adapter: the share's
            # connection is not on it (or it barely works), so no
            # comparison would mean anything.
            why="$DUAL_A_IF alone could not be measured ($(dual_mbps "$base_bps") MB/s)"
            dual_log "one link: $why"
            touch "$DUAL_DIR/a.stop"
            phase=stopping
            continue
          fi
          t1=$now m1=$(date +%s%3N) tx_a1=$(dual_tx "$DUAL_A_IF") tx_b1=$(dual_tx "$DUAL_B_IF") b_last=$now
          dual_worker b "$DUAL_MOUNT_B" &
          pid_b=$!
          phase=dual
        fi
        ;;
      dual)
        if [ $((now - t1)) -ge "$test_secs" ]; then
          ms=$(( $(date +%s%3N) - m1 ))
          both_bps=$(( ($(dual_tx "$DUAL_A_IF") - tx_a1 + $(dual_tx "$DUAL_B_IF") - tx_b1) * 1000 / (ms > 0 ? ms : 1) ))
          if [ $((both_bps * 100)) -lt $((base_bps * ${ARCHIVE_DUAL_GAIN_PERCENT:-115})) ]; then
            why="both links were not faster ($(dual_mbps "$both_bps") MB/s vs $(dual_mbps "$base_bps") MB/s over $DUAL_A_IF alone)"
            dual_log "one link: $why"
            touch "$DUAL_DIR/a.stop"
            # The slower link must not finish a big chunk alone: its copy
            # stops now; what it had not finished stays in the source for
            # the usual pass.
            if [ "$b_done" = no ]; then
              if dual_stop_now b "$pid_b"; then rm -f "$DUAL_DIR/b.current"; else stuck_b=yes; dual_hand_on b skip; fi
              b_done=yes
            fi
            links=1 phase=stopping
          else
            dual_log "both links: $(dual_mbps "$both_bps") MB/s ($(dual_mbps "$base_bps") MB/s over $DUAL_A_IF alone)"
            links=2 why='' phase=keep
          fi
        fi
        ;;
    esac
  done
  # Measured over what actually ran (a short backlog may end the test early).
  if [ "$phase" = dual ] && [ -n "$pid_b" ]; then
    ms=$(( $(date +%s%3N) - m1 ))
    if [ "$ms" -gt 0 ]; then
      both_bps=$(( ($(dual_tx "$DUAL_A_IF") - tx_a1 + $(dual_tx "$DUAL_B_IF") - tx_b1) * 1000 / ms ))
    fi
    if [ $((both_bps * 100)) -ge $((base_bps * ${ARCHIVE_DUAL_GAIN_PERCENT:-115})) ]; then links=2 why=''; else
      why="both links were not faster ($(dual_mbps "$both_bps") MB/s vs $(dual_mbps "$base_bps") MB/s over $DUAL_A_IF alone)"; fi
  elif [ "$phase" = base ]; then
    why=${why:-"the first pass ended before both links were measured"}
  fi
  [ "$links" = 2 ] || [ -n "$why" ] || why='one link'
  dual_record "$links" "$both_bps" "$base_bps" "$why"
  rm -rf "${DUAL_DIR:?}/queue"
  # A temp dir is only cleaned on a connection no copy is stuck on.
  [ "$stuck_a" = yes ] || timeout -k 1 15 rm -rf "$ARCHIVE_MOUNT/.sentryusbtmp-a" 2> /dev/null || true
  [ "$stuck_b" = yes ] || timeout -k 1 15 rm -rf "$DUAL_MOUNT_B/.sentryusbtmp-b" 2> /dev/null || true
  if [ "$stuck_a" = yes ] || [ "$stuck_b" = yes ]; then
    dual_log "a copy is stuck on a dead connection; its files wait until it has ended"
  fi
  dual_unmount_b
  return 0
}
