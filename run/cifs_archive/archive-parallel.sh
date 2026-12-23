#!/bin/bash
# Sourced by archive-clips.sh (CIFS) in a subshell:
#   parallel_prepass SRC LIST STARTED   (STARTED: epoch the copy began)
#
# MOUNTED_ARCHIVE_PARALLEL: several clips at once over the share's one usual
# connection. One rsync copies one clip after the other, and the pauses
# between them (flush, close, rename, open) cost about half the speed of a
# fast link. Here several workers take small chunks of the clip list from one
# queue, each chunk claimed by an atomic rename, and copy them with the same
# rsync as the usual pass, each through its own temp dir.
#
# Measured, not assumed: one worker first, then one more at a time, up to 6,
# for as long as each makes the network's tx bytes at least 10% faster. The
# first one that does not is taken back and tried again a minute later, as the
# share may only have been slow for a moment. A time in which nothing was sent
# is not measured.
#
# Safety: like the dual-link pass, this one only ever moves files and never
# decides the outcome; whatever it leaves, the usual pass copies as always. A
# failed copy ends the pass once the others have finished their chunk. No
# progress for 30 s, a Wi-Fi link switch or low voltage ends it at once
# (unfinished clips keep their source). All workers log to the usual pass's
# --log-file, so its connection monitor counts and stops all of them.
#
# Low voltage now, or since a minute before the copy began (as the drive
# watcher counts it, from the kernel log): one at a time for this run. The
# firmware's "since boot" flags don't count, they stay until the next start.
#
# Clips on the SD card (the car may be writing to it): two at once at most.
# Not used in Travel Mode or for less than 500 MB. ARCHIVE_PARALLEL_CLIPS sets
# the most clips at once; "no" (or 1) turns the pass off.

PARALLEL_DIR=${ARCHIVE_PARALLEL_DIR:-/tmp/archive-parallel}
PARALLEL_RSYNC_LOG=${ARCHIVE_PARALLEL_LOG:-/tmp/archive-rsync-cmd.log}
PARALLEL_SYS=${WIFI_SYSFS:-/sys}
# Inside the usual pass's temp dir, which every run empties.
PARALLEL_TMP=.sentryusbtmp

function parallel_log {
  if declare -F log > /dev/null; then log "Archive: $*"; fi
}

# Bytes sent over all network interfaces.
function parallel_tx {
  local f v sum=0
  for f in "$PARALLEL_SYS"/class/net/*/statistics/tx_bytes; do
    [[ $f != */lo/statistics/* ]] || continue
    read -r v 2> /dev/null < "$f" || continue
    if [[ $v =~ ^[0-9]+$ ]]; then sum=$((sum + v)); fi
  done
  printf '%s\n' "$sum"
}

function parallel_mbps {
  awk -v b="$1" 'BEGIN { printf "%.1f", b / 1000000 }'
}

# Files completed so far, all workers together.
function parallel_done_files {
  grep -c ' >f' "$PARALLEL_RSYNC_LOG" 2> /dev/null || true
}

# Low voltage now, or since $1 (seconds after the start of the kernel).
function parallel_low_voltage {
  local flags
  if timeout -k 1 3 dmesg 2> /dev/null | awk -v since="$1" '
    /Undervoltage detected/ { low = 1; t = $0; sub(/^\[ */, "", t); if (t + 0 >= since) seen = 1 }
    /Voltage normali[sz]ed/ { low = 0 }
    END { exit !(low || seen) }'
  then
    return 0
  fi
  # Bit 0 is low voltage right now.
  flags=$(timeout -k 1 2 vcgencmd get_throttled 2> /dev/null) || return 1
  flags=${flags#throttled=}
  [[ $flags =~ ^0x[0-9a-fA-F]+$ ]] && [ $((flags & 1)) = 1 ]
}

function parallel_mounted {
  timeout -k 1 5 findmnt -n -t cifs --mountpoint "$ARCHIVE_MOUNT" > /dev/null 2>&1
}

# Clips of $1 are read from the system's own store, and that is an SD card.
function parallel_from_sd {
  [[ $(findmnt -n -o SOURCE --mountpoint /backingfiles 2> /dev/null) == /dev/mmcblk* ]] || return 1
  (cd "$1" && cut -f2- "$PARALLEL_DIR/sizes" | xargs -r -d '\n' readlink -- 2> /dev/null) |
    grep -E '^(/tmp|/backingfiles)/snapshots/' > /dev/null
}

# Chunks of about 200 MB (or 50 files) in queue/00001..., in the list's order.
function parallel_make_queue {
  awk -F'\t' -v max="${ARCHIVE_PARALLEL_CHUNK_BYTES:-200000000}" -v dir="$PARALLEL_DIR/queue" '
    {
      if (n == 0 || count >= 50 || (acc > 0 && acc + $1 > max)) {
        if (n) close(out)
        n++; acc = 0; count = 0; out = sprintf("%s/%05d", dir, n)
      }
      print substr($0, index($0, "\t") + 1) > out; acc += $1; count++
    }' "$PARALLEL_DIR/sizes"
}

# The clips' folders, made once up front: two rsyncs creating one at the same
# moment could fail on it.
function parallel_make_folders {
  cut -f2- "$PARALLEL_DIR/sizes" | sed -n 's|/[^/]*$||p' | sort -u > "$PARALLEL_DIR/folders"
  (cd "$ARCHIVE_MOUNT" && timeout -k 1 60 xargs -r -d '\n' -a "$PARALLEL_DIR/folders" mkdir -p --) 2> /dev/null
}

# Worker $1 copying from $2: chunk after chunk until the queue is empty, it is
# told to stop, or a copy fails.
function parallel_worker {
  local id=$1 src=$2 cur="$PARALLEL_DIR/$1.current" c rc claimed
  while [ ! -e "$PARALLEL_DIR/stop" ] && [ ! -e "$PARALLEL_DIR/$id.stop" ]; do
    # The script was killed: nobody waits for this copy any more.
    kill -0 "$$" 2> /dev/null || return 1
    # Never onto the bare mountpoint (the SD card, when the root is writable).
    if ! parallel_mounted || ! timeout -k 1 10 mkdir -p "$ARCHIVE_MOUNT/$PARALLEL_TMP/$id" 2> /dev/null; then
      echo 'share not there' > "$PARALLEL_DIR/failed"
      return 1
    fi
    claimed=no
    for c in "$PARALLEL_DIR"/queue/*; do
      if mv "$c" "$cur" 2> /dev/null; then claimed=yes; break; fi
    done
    [ "$claimed" = yes ] || return 0
    rc=0
    ionice -c2 -n7 nice -n19 rsync -avhRL --no-o --no-g --remove-source-files --temp-dir="$PARALLEL_TMP/$id" --no-perms --omit-dir-times \
      --log-file="$PARALLEL_RSYNC_LOG" --log-file-format='%i %b %n%L' --ignore-missing-args \
      --files-from="$cur" "$src/" "$ARCHIVE_MOUNT" > "$PARALLEL_DIR/$id.out" 2>&1 || rc=$?
    if [ "$rc" != 0 ] && [ "$rc" != 24 ]; then
      echo "rsync $rc: $(grep -m 1 '^rsync' "$PARALLEL_DIR/$id.out" 2> /dev/null | cut -c1-160)" > "$PARALLEL_DIR/failed"
      return 1
    fi
  done
  return 0
}

function parallel_kill {
  pkill "$1" -f "rsync .*--log-file=${PARALLEL_RSYNC_LOG//./\\.}" 2> /dev/null || true
}

# How many of the workers $@ still run.
function parallel_alive {
  local pid n=0
  for pid in "$@"; do
    if kill -0 "$pid" 2> /dev/null; then n=$((n + 1)); fi
  done
  printf '%s\n' "$n"
}

# Ends the workers $@ now. A killed copy can't put a clip in place or remove
# its source any more, also when it is still stuck in the kernel.
function parallel_stop_now {
  local i
  touch "$PARALLEL_DIR/stop"
  parallel_kill -TERM
  for ((i = 0; i < 60; i++)); do
    [ "$(parallel_alive "$@")" != 0 ] || return 0
    # From 2 s on, every second: also one that had just been started.
    if [ "$i" -ge 10 ] && [ $((i % 5)) = 0 ]; then parallel_kill -KILL; fi
    sleep 0.2
  done
  kill -KILL "$@" 2> /dev/null || true
}

function parallel_prepass {
  local src=$1 list=$2 started=$3 max=${ARCHIVE_PARALLEL_CLIPS:-auto} poll=${ARCHIVE_PARALLEL_POLL:-2}
  local settle_ms=${ARCHIVE_PARALLEL_SETTLE_MS:-2000} window_ms=${ARCHIVE_PARALLEL_WINDOW_MS:-8000}
  local stall=${ARCHIVE_PARALLEL_STALL_SECONDS:-30} gain=${ARCHIVE_PARALLEL_GAIN_PERCENT:-110}
  local retry_ms=${ARCHIVE_PARALLEL_RETRY_MS:-60000}
  local up low_since bytes n=1 adding=yes why='' pids=() speed prev=0 base=0
  local now now_ms added_ms from_ms=0 from_tx=0 t0_ms tx tx0 seen_tx files files0 seen_files last ms
  case "$max" in
    no|false|off|0|1) return 0 ;;
    *[!0-9]*|'') max=6 ;;
  esac
  [ "${TRAVEL_MODE_ACTIVE:-0}" != 1 ] || return 0
  rm -rf "${PARALLEL_DIR:?}"
  mkdir -p "$PARALLEL_DIR/queue" || return 0
  (cd "$src" && xargs -r -d '\n' -a "$list" stat -L -c $'%s\t%n' -- 2> /dev/null) > "$PARALLEL_DIR/sizes" || true
  bytes=$(awk -F'\t' '{ s += $1 } END { printf "%d", s }' "$PARALLEL_DIR/sizes")
  parallel_make_queue
  if [ "$bytes" -lt "${ARCHIVE_PARALLEL_MIN_BYTES:-500000000}" ] || [ ! -e "$PARALLEL_DIR/queue/00002" ]; then
    rm -rf "${PARALLEL_DIR:?}"
    return 0
  fi
  read -r up _ < /proc/uptime
  low_since=$((${up%.*} - ($(date +%s) - started) - 60))
  if parallel_low_voltage "$low_since"; then
    parallel_log 'low voltage: copying one clip at a time'
    rm -rf "${PARALLEL_DIR:?}"
    return 0
  fi
  if [ "$max" -gt 2 ] && parallel_from_sd "$src"; then max=2; fi
  # After a link switch the usual pass has to reconnect the share first.
  if mounted_link_switched_since "$started" 2> /dev/null || ! parallel_mounted || ! parallel_make_folders; then
    rm -rf "${PARALLEL_DIR:?}"
    return 0
  fi

  t0_ms=$(date +%s%3N) tx0=$(parallel_tx) files0=$(parallel_done_files)
  added_ms=$t0_ms last=$((t0_ms / 1000)) seen_tx=$tx0 seen_files=$files0
  parallel_worker 1 "$src" 2> /dev/null &
  pids+=("$!")
  while :; do
    sleep "$poll"
    [ "$(parallel_alive "${pids[@]}")" != 0 ] || break
    if [ -z "$why" ] && [ -e "$PARALLEL_DIR/failed" ]; then
      why="a copy failed ($(cat "$PARALLEL_DIR/failed"))" adding=no
      touch "$PARALLEL_DIR/stop"
    fi
    now_ms=$(date +%s%3N) tx=$(parallel_tx) files=$(parallel_done_files)
    now=$((now_ms / 1000))
    # A few keep-alive packets are no progress.
    if [ "${files:-0}" != "${seen_files:-0}" ] || [ "$tx" -lt "$seen_tx" ] || [ $((tx - seen_tx)) -ge 1000000 ]; then
      seen_files=$files seen_tx=$tx last=$now
    elif [ "$from_ms" != 0 ]; then
      # A stall says nothing about the number of workers: measure again.
      from_ms=0 added_ms=$now_ms
    fi
    if [ $((now - last)) -ge "$stall" ]; then
      why="no progress for $((now - last)) s"
    elif mounted_link_switched_since "$started" 2> /dev/null; then
      why='the Wi-Fi link switched'
    elif parallel_low_voltage "$low_since"; then
      why='low voltage'
    elif kill -0 "$$" 2> /dev/null; then
      [ "$adding" = yes ] || continue
      # The last chunks are running: nothing left to measure.
      if [ "$(parallel_alive "${pids[@]}")" -lt "$n" ]; then adding=no; continue; fi
      if [ "$from_ms" = 0 ]; then
        # Not while a worker that was taken back finishes its chunk.
        if [ $((now_ms - added_ms)) -ge "$settle_ms" ] && [ "$(parallel_alive "${pids[@]}")" = "$n" ]; then
          from_ms=$now_ms from_tx=$tx
        fi
        continue
      fi
      [ $((now_ms - from_ms)) -ge "$window_ms" ] || continue
      speed=$(((tx - from_tx) * 1000 / (now_ms - from_ms)))
      if [ "$n" = 1 ]; then
        base=$speed
      elif [ $((speed * 100)) -lt $((prev * gain)) ]; then
        touch "$PARALLEL_DIR/$n.stop"
        # Later: the speed without it afresh, then with it.
        n=$((n - 1)) prev=0 from_ms=0 added_ms=$((now_ms + retry_ms))
        continue
      fi
      prev=$speed
      if [ "$speed" -le 0 ] || [ "$n" -ge "$max" ]; then adding=no; continue; fi
      n=$((n + 1)) added_ms=$now_ms from_ms=0
      rm -f "$PARALLEL_DIR/$n.stop"
      parallel_worker "$n" "$src" 2> /dev/null &
      pids[n - 1]=$!
      continue
    fi
    parallel_stop_now "${pids[@]}"
    break
  done
  if [ -z "$why" ] && [ -e "$PARALLEL_DIR/failed" ]; then why="a copy failed ($(cat "$PARALLEL_DIR/failed"))"; fi

  ms=$(($(date +%s%3N) - t0_ms)) files=$(parallel_done_files)
  speed=$((($(parallel_tx) - tx0) * 1000 / (ms > 0 ? ms : 1)))
  if [ "$base" -gt 0 ]; then base=" ($(parallel_mbps "$base") MB/s one at a time)"; else base=''; fi
  parallel_log "copied $((${files:-0} - ${files0:-0})) files, up to $n at a time, at $(parallel_mbps "$speed") MB/s$base${why:+; stopped: $why; going on one at a time}"
  (cd "$ARCHIVE_MOUNT/$PARALLEL_TMP" 2> /dev/null && timeout -k 1 15 rm -rf $(seq "$max")) 2> /dev/null || true
  rm -rf "${PARALLEL_DIR:?}"
  return 0
}
