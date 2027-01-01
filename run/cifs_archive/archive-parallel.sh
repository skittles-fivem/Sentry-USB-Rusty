#!/bin/bash
# Sourced by archive-clips.sh (CIFS) in a subshell:
#   parallel_prepass SRC LIST STARTED   (STARTED: epoch the copy began)
#
# MOUNTED_ARCHIVE_PARALLEL: several clips at once over the share's one usual
# connection. One rsync copies one clip after the other, and the pauses
# between them (flush, close, rename, open) cost about half the speed of a
# fast link. Here several workers take small chunks of the clip list from a
# queue, each chunk claimed by an atomic rename, and copy them with the same
# rsync as the usual pass, each through its own temp dir.
#
# Measured, not assumed, by the network's tx bytes: 1 at a time, then 2, 4, 8,
# 12, 16 and 24, for as long as a step is worth it: 10% faster for twice as
# many, less for a smaller step, 5% at least. A step that is not, measured
# twice, is taken back. From then on one step up and one step down are tried in
# turn, 30 s later at first, then ever less often (4 min), sooner when the
# speed changes; fewer at a time are kept when they are less than 5% slower. A
# time in which nothing was sent is not measured.
#
# Clips on the SD card (slow, and the car may be writing to it): 2 at a time
# at most. With clips on both drives the SD card's have a queue and 2 workers
# of their own, next to the search for the USB drive's, which then starts at 2:
# one copy more among three is too small a step to measure.
#
# Safety: like the dual-link pass, this one only ever moves files and never
# decides the outcome; whatever it leaves, the usual pass copies as always.
# After a failed copy what is left of its chunk goes back in line (once), and
# it goes on with half as many or fewer, and no more than that (or 2) for 5
# minutes. Clips that fail a second time wait for the usual pass; when rsync got
# through all the others (23), they were at fault and not the link, and it may be
# as many as before again.
# The third failure within that time, or a share that is gone, ends the pass
# once the others have finished their chunk. A share that only answers slowly is
# no failure. No progress for 30 s or a Wi-Fi
# link switch ends it at once (unfinished clips keep their source). All
# workers log to the usual pass's --log-file, so its connection monitor counts
# and stops all of them.
#
# Not used in Travel Mode or for less than 500 MB; the log says why.
# ARCHIVE_PARALLEL_CLIPS (Settings > Footage & Archive > Clips uploaded at
# once): "auto", or a number from 2 to 24 that is used as it is, without the
# search and also for less than 500 MB. Little memory, clips on the SD card and
# failed copies still lower it. "no" or 1 turns the pass off.
# $PARALLEL_DIR.ran tells archive-clips.sh that it ran.

PARALLEL_DIR=${ARCHIVE_PARALLEL_DIR:-/tmp/archive-parallel}
PARALLEL_RSYNC_LOG=${ARCHIVE_PARALLEL_LOG:-/tmp/archive-rsync-cmd.log}
PARALLEL_SYS=${WIFI_SYSFS:-/sys}
# Inside the usual pass's temp dir, which every run empties.
PARALLEL_TMP=.sentryusbtmp

function parallel_log {
  if declare -F log > /dev/null; then log "Archive: $*"; fi
}

function parallel_not_used {
  parallel_log "not copying several clips at a time: $1"
  rm -rf "${PARALLEL_DIR:?}"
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

# 124 or 137: no answer in time.
function parallel_mounted {
  timeout -k 1 5 findmnt -n -t cifs --mountpoint "$ARCHIVE_MOUNT" > /dev/null 2>&1
}

# From "sizes" (size<TAB>clip in $1): the clips read from the system's own
# store, when that is an SD card, go to sizes-sd, all others to sizes-usb.
function parallel_split {
  : > "$PARALLEL_DIR/sd"
  : > "$PARALLEL_DIR/sizes-sd"
  : > "$PARALLEL_DIR/sizes-usb"
  if [[ $(findmnt -n -o SOURCE --mountpoint /backingfiles 2> /dev/null) == /dev/mmcblk* ]]; then
    (cd "$1" && cut -f2- "$PARALLEL_DIR/sizes" | xargs -r -d '\n' stat -c $'%N\t%n' -- 2> /dev/null) |
      awk '{
        tab = index($0, "\t"); quoted = substr($0, 1, tab - 1); at = index(quoted, " -> "); if (!at) next
        target = substr(quoted, at + 5)
        if (index(target, "/tmp/snapshots/") == 1 || index(target, "/backingfiles/snapshots/") == 1) print substr($0, tab + 1)
      }' > "$PARALLEL_DIR/sd" || true
  fi
  awk -v dir="$PARALLEL_DIR" '
    FILENAME == dir "/sd" { sd[$0] = 1; next }
    substr($0, index($0, "\t") + 1) in sd { print > (dir "/sizes-sd"); next }
    { print > (dir "/sizes-usb") }' "$PARALLEL_DIR/sd" "$PARALLEL_DIR/sizes"
}

# The clips of $1 in chunks $2/00001..., in the list's order: 100 MB (or 50
# files) at most, ever smaller towards the end (but no less than a third of
# that), so that all workers finish at about the same time. With $3 workers set
# by the user the chunks of a short list are smaller, so that each gets some.
function parallel_make_queue {
  mkdir -p "$2"
  awk -F'\t' -v most="${ARCHIVE_PARALLEL_CHUNK_BYTES:-100000000}" -v workers="${3:-0}" -v dir="$2" '
    NR == FNR { left += $1; next }
    FNR == 1 { least = most / 3; if (workers && left / (2 * workers) < least) least = left / (2 * workers) }
    {
      if (n == 0 || count >= 50 || (acc > 0 && acc + $1 > max)) {
        if (n) close(out)
        n++; acc = 0; count = 0; out = sprintf("%s/%05d", dir, n)
        max = left / 48; if (max > most) max = most; if (max < least) max = least
      }
      print substr($0, index($0, "\t") + 1) > out; acc += $1; count++; left -= $1
    }' "$1" "$1"
}

# The clips' folders, made once up front: two rsyncs creating one at the same
# moment could fail on it.
function parallel_make_folders {
  cut -f2- "$PARALLEL_DIR/sizes" | sed -n 's|/[^/]*$||p' | sort -u > "$PARALLEL_DIR/folders"
  (cd "$ARCHIVE_MOUNT" && timeout -k 1 60 xargs -r -d '\n' -a "$PARALLEL_DIR/folders" mkdir -p --) 2> /dev/null
}

# Chunks are waiting in queue $1.
function parallel_waiting {
  compgen -G "$PARALLEL_DIR/$1/*" > /dev/null
}

# What is left of the failed chunk of worker $1 goes back in queue $2, first
# in line.
function parallel_put_back {
  local rest="$PARALLEL_DIR/$1.rest" f
  while IFS= read -r f; do
    if [ -L "$3/$f" ] || [ -e "$3/$f" ]; then printf '%s\n' "$f"; fi
  done < "$PARALLEL_DIR/$1.current" > "$rest"
  if [ -s "$rest" ]; then mv "$rest" "$PARALLEL_DIR/$2/00000-again-$1-$(date +%s%N)"; fi
}

# Worker $1 (1, 2, ... or s1, s2) copying from $2: one chunk of queue $3 after
# the other until the queue is empty, $3.want says fewer workers, the pass
# stops, or a copy fails (but goes on when it was a chunk's second time).
function parallel_worker {
  local id=$1 src=$2 queue=$3 cur="$PARALLEL_DIR/$1.current" c rc want msg
  while [ ! -e "$PARALLEL_DIR/stop" ]; do
    read -r want 2> /dev/null < "$PARALLEL_DIR/$queue.want" || want=''
    [ "${id#s}" -le "${want:-99}" ] || return 0
    # The script was killed: nobody waits for this copy any more.
    kill -0 "$$" 2> /dev/null || return 1
    # Never onto the bare mountpoint (the SD card, when the root is writable).
    # No answer in time is no failure: ask again, until the pass stops.
    rc=0
    parallel_mounted || rc=$?
    case $rc in
      0) ;;
      124|137) continue ;;
      *)
        touch "$PARALLEL_DIR/gone"
        echo 'share not there' > "$PARALLEL_DIR/$id.failed"
        return 1 ;;
    esac
    timeout -k 1 10 mkdir -p "$ARCHIVE_MOUNT/$PARALLEL_TMP/$id" 2> /dev/null || rc=$?
    case $rc in
      0) ;;
      124|137) continue ;;
      *)
        echo 'no temp folder on the share' > "$PARALLEL_DIR/$id.failed"
        return 1 ;;
    esac
    for c in "$PARALLEL_DIR/$queue"/*; do
      if mv "$c" "$cur" 2> /dev/null; then break; fi
      c=''
    done
    [ -n "$c" ] || return 0
    rc=0
    ionice -c2 -n7 nice -n19 rsync -avhRL --no-o --no-g --remove-source-files --temp-dir="$PARALLEL_TMP/$id" --no-perms --omit-dir-times \
      --log-file="$PARALLEL_RSYNC_LOG" --log-file-format='%i %b %n%L' --ignore-missing-args \
      --files-from="$cur" "$src/" "$ARCHIVE_MOUNT" > "$PARALLEL_DIR/$id.out" 2>&1 || rc=$?
    if [ "$rc" != 0 ] && [ "$rc" != 24 ]; then
      msg="rsync $rc: $(grep -m 1 '^rsync' "$PARALLEL_DIR/$id.out" 2> /dev/null | cut -c1-160)"
      # A clip that fails twice waits for the usual pass.
      case $c in
        */00000-again-*)
          if [ "$rc" = 23 ]; then echo "$msg" > "$PARALLEL_DIR/$id.twice"; fi ;;
        *)
          parallel_put_back "$id" "$queue" "$src"
          echo "$msg" > "$PARALLEL_DIR/$id.failed"
          return 1 ;;
      esac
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

# The functions below work on parallel_prepass's variables.

# Forgets the workers in "pids" that have ended and counts the others.
function parallel_count {
  local id
  alive=0 alive_sd=0
  for id in "${!pids[@]}"; do
    if ! kill -0 "${pids[$id]}" 2> /dev/null; then unset "pids[$id]"; continue; fi
    case $id in s*) alive_sd=$((alive_sd + 1)) ;; *) alive=$((alive + 1)) ;; esac
  done
}

# $2 workers for queue $1, named $3 and a number: starts the missing ones;
# those too many end after their chunk.
function parallel_set {
  local k
  echo "$2" > "$PARALLEL_DIR/$1.want"
  # Right after a failure none is started.
  if [ "$fails" != 0 ] && [ $((now - failed_at)) -lt "$fail_group" ]; then return 0; fi
  for ((k = 1; k <= $2; k++)); do
    if [ -z "${pids[$3$k]:-}" ] && parallel_waiting "$1"; then
      parallel_worker "$3$k" "$src" "$1" 2> /dev/null &
      pids[$3$k]=$!
    fi
  done
}

# The speeds measured, by the number of clips at a time.
function parallel_tried {
  local k out=''
  for k in $(printf '%s\n' "${!speeds[@]}" | sort -n); do out+="${out:+, }$k: $(parallel_mbps "${speeds[$k]}")"; done
  printf '%s' "${out:+MB/s by clips at a time: $out}" "${limit:+${out:+; }limit: $limit}"
}

# A copy has failed: about half as many from now on, and no more for a while.
# Several failures at about the same time count as one.
function parallel_failure {
  local msg half
  msg=$(cat "$PARALLEL_DIR"/*.failed 2> /dev/null | head -n 1)
  rm -f "${PARALLEL_DIR:?}"/*.failed
  [ -z "$why" ] || return 0
  if [ -e "$PARALLEL_DIR/gone" ]; then why="a copy failed ($msg)"; return 0; fi
  if [ "$fails" != 0 ] && [ $((now - failed_at)) -lt "$fail_group" ]; then return 0; fi
  fails=$((fails + 1)) failed_at=$now
  if [ "$fails" -ge 3 ]; then why="a copy failed ($msg), for the third time"; return 0; fi
  half=$((steps[i] / 2))
  while [ "$i" -gt 0 ] && [ "${steps[i]}" -gt "$half" ]; do i=$((i - 1)); done
  if [ "$sd_max" -gt 1 ]; then sd_max=1; fi
  top=$i best=$i mode=hold dir=up held=0 from_ms=0 hold_ms=$first_hold_ms due_ms=$((now_ms + first_hold_ms))
  if [ "$top" = 0 ] && [ "$last" -gt 0 ] && [ "$fixed" = no ]; then top=1; fi
  parallel_log "a copy failed ($msg); its clips are tried again, going on with $((steps[i] + sd_max)) at a time"
}

# Clips have failed again, while rsync copied the others: not the link's fault,
# so what the first failure took away is given back.
function parallel_failed_twice {
  local msg
  msg=$(cat "$PARALLEL_DIR"/*.twice 2> /dev/null | head -n 1)
  rm -f "${PARALLEL_DIR:?}"/*.twice
  if [ -n "$why" ] || { [ "$top" = "$last" ] && [ "$sd_max" = "$sd_most" ]; }; then return 0; fi
  top=$last sd_max=$sd_most
  if [ "$mode" = hold ]; then due_ms=$now_ms dir=up; fi
  parallel_log "a clip failed twice ($msg) and waits for the usual pass; the others may go up to $((steps[last] + sd_max)) at a time again"
}

# Measures the speed, and changes "i" (the step in use) by it.
function parallel_tune {
  local n=${steps[i]} speed bar
  # The SD card's workers came or went: speeds from before don't compare.
  if [ "$alive_sd" != "$seen_sd" ]; then seen_sd=$alive_sd mode=hold held=0 from_ms=0 since_ms=$now_ms; fi
  # Measured only while exactly the workers wanted run (one that was taken
  # back first finishes its chunk), and not at the end.
  if [ "$alive" != "$n" ] || ! parallel_waiting queue; then from_ms=0 since_ms=$now_ms; return 0; fi
  if [ "$from_ms" = 0 ]; then
    if [ $((now_ms - since_ms)) -ge "$settle_ms" ]; then from_ms=$now_ms from_tx=$tx; fi
    return 0
  fi
  [ $((now_ms - from_ms)) -ge "$window_ms" ] || return 0
  speed=$(((tx - from_tx) * 1000 / (now_ms - from_ms)))
  from_ms=$now_ms from_tx=$tx
  [ "$speed" -gt 0 ] || return 0
  speeds[$((n + alive_sd))]=$speed

  case $mode in
    hold)
      best=$i ref=$speed
      if [ "$held" = 0 ]; then
        held=$speed held_ms=$now_ms
      elif [ $((speed * 4)) -lt $((held * 3)) ] || [ $((speed * 3)) -gt $((held * 4)) ]; then
        # The link or the server got slower or faster.
        if [ $((held_ms + first_hold_ms)) -lt "$due_ms" ]; then
          hold_ms=$first_hold_ms due_ms=$((held_ms + first_hold_ms)) dir=up
        fi
      fi
      [ "$now_ms" -ge "$due_ms" ] || return 0
      from_i=$i
      if [ "$i" -lt "$top" ] && { [ "$dir" = up ] || [ "$i" = 0 ]; }; then
        mode=up again=no i=$((i + 1)) from_ms=0 since_ms=$now_ms
        return 0
      elif [ "$i" -gt 0 ] && [ "$searching" = no ]; then
        mode=down i=$((i - 1)) from_ms=0 since_ms=$now_ms
        return 0
      fi ;;
    up)
      bar=$((10 * (n - steps[i - 1]) / (steps[i - 1] + alive_sd)))
      if [ "$bar" -lt 5 ]; then bar=5; fi
      if [ $((speed * 100)) -ge $((ref * (100 + bar))) ]; then
        ref=$speed best=$i again=no from_ms=0 since_ms=$now_ms
        if [ "$i" -lt "$top" ]; then i=$((i + 1)); return 0; fi
      elif [ "$again" = no ]; then
        # Measured a second time before it is taken back: one slow moment
        # must not decide.
        again=yes
        return 0
      else
        i=$((i - 1)) from_ms=0 since_ms=$now_ms
      fi ;;
    down)
      from_ms=0 since_ms=$now_ms
      if [ $((speed * 100)) -ge $((ref * 95)) ]; then
        if [ "$speed" -gt "$ref" ]; then ref=$speed; fi
        best=$i
        if [ "$i" -gt 0 ]; then i=$((i - 1)); return 0; fi
      else
        i=$((i + 1))
      fi ;;
  esac
  # A search has ended: stay here for a while, longer when nothing changed.
  if [ "$searching" = yes ] || [ "$i" != "$from_i" ]; then
    hold_ms=$first_hold_ms dir=up
  else
    hold_ms=$((hold_ms * 2 < first_hold_ms * 8 ? hold_ms * 2 : first_hold_ms * 8))
    if [ "$mode" = up ]; then dir=down; else dir=up; fi
  fi
  mode=hold held=0 due_ms=$((now_ms + hold_ms))
  if [ "$searching" = yes ]; then
    searching=no
    parallel_log "going on with $((steps[i] + alive_sd)) at a time ($(parallel_tried))"
  fi
}

# The steps up to $1 at a time.
function parallel_steps {
  local k
  steps=()
  for k in 1 2 4 8 12 16 24; do
    if [ "$k" -lt "$1" ]; then steps+=("$k"); fi
  done
  steps+=("$1")
}

# A set number: back to it once a failure is over, and all of it for the USB
# drive once the SD card's clips are done.
function parallel_keep_set {
  local held=no
  if [ "$top" != "$last" ] || { [ "$last" = 0 ] && [ "$fails" != 0 ]; }; then held=yes; fi
  if [ "$sd_most" != 0 ] && [ "$alive_sd" = 0 ] && ! parallel_waiting queue-sd; then
    parallel_steps "$total"
    last=$((${#steps[@]} - 1)) sd_max=0 sd_most=0
    if [ "$held" = no ]; then top=$last; fi
  fi
  if [ "$held" = no ]; then i=$last best=$last; fi
}

function parallel_prepass {
  local src=$1 list=$2 started=$3 max=${ARCHIVE_PARALLEL_CLIPS:-auto} poll=${ARCHIVE_PARALLEL_POLL:-2}
  local settle_ms=${ARCHIVE_PARALLEL_SETTLE_MS:-2000} window_ms=${ARCHIVE_PARALLEL_WINDOW_MS:-6000}
  local stall=${ARCHIVE_PARALLEL_STALL_SECONDS:-30} first_hold_ms=${ARCHIVE_PARALLEL_HOLD_MS:-30000}
  local fail_group=${ARCHIVE_PARALLEL_FAIL_GROUP_SECONDS:-10} fail_reset=${ARCHIVE_PARALLEL_FAIL_RESET_SECONDS:-300}
  local fixed=no limit='' total bytes mem k why='' end_now=no sd_max=0 sd_most
  local steps=() i=0 best=0 top last mode=hold dir=up searching=yes again=no from_i=0 ref=0 held=0 held_ms=0 hold_ms=$first_hold_ms due_ms=0
  local now now_ms since_ms from_ms=0 from_tx=0 t0_ms tx tx0 seen_tx files files0 seen_files seen_at ms speed
  local fails=0 failed_at=0 alive=0 alive_sd=0 seen_sd
  local -A pids=() speeds=()

  rm -rf "${PARALLEL_DIR:?}"
  mkdir -p "$PARALLEL_DIR" || return 0
  (cd "$src" && xargs -r -d '\n' -a "$list" stat -L -c $'%s\t%n' -- 2> /dev/null) > "$PARALLEL_DIR/sizes" || true
  # Nothing left to copy (the dual-link pass has copied everything).
  if [ ! -s "$PARALLEL_DIR/sizes" ]; then rm -rf "${PARALLEL_DIR:?}"; return 0; fi
  bytes=$(awk -F'\t' '{ s += $1 } END { printf "%d", s / 1000000 }' "$PARALLEL_DIR/sizes")
  case "$max" in
    no|false|off|0|1) parallel_not_used "turned off (ARCHIVE_PARALLEL_CLIPS=$max)"; return 0 ;;
    [2-9]|1[0-9]|2[0-4]) fixed=yes limit="set to $max" ;;
    *) max=24 ;;
  esac
  if [ "${TRAVEL_MODE_ACTIVE:-0}" = 1 ]; then parallel_not_used 'Travel Mode is on'; return 0; fi
  if [ "$fixed" = no ] && [ "$bytes" -lt "${ARCHIVE_PARALLEL_MIN_MB:-500}" ]; then parallel_not_used "only $bytes MB to copy"; return 0; fi
  # One copy (rsync's three processes) takes about 3 MB of its own. 8 MB for
  # each, with its shell, out of half the free memory.
  mem=$(awk '$1 == "MemAvailable:" { print int($2 / 16000) }' "${ARCHIVE_PARALLEL_MEMINFO:-/proc/meminfo}" 2> /dev/null) || mem=''
  if [ -n "$mem" ] && [ "$mem" -lt "$max" ]; then
    max=$((mem > 2 ? mem : 2)) limit='little free memory'
  fi
  total=$max
  parallel_split "$src"
  k=usb
  if [ -s "$PARALLEL_DIR/sizes-sd" ]; then
    case "${ARCHIVE_TWO_DRIVES:-auto}" in no|false|off|0) k='' ;; esac
    if [ -n "$k" ] && [ -s "$PARALLEL_DIR/sizes-usb" ]; then
      # Of the most at a time, 2 (or 1) are for the SD card.
      sd_max=$((max >= 4 ? 2 : 1))
      max=$((max - sd_max))
      parallel_make_queue "$PARALLEL_DIR/sizes-sd" "$PARALLEL_DIR/queue-sd" "$([ "$fixed" = no ] || echo "$sd_max")"
    else
      max=2 total=2 limit='clips on the SD card' k=''
    fi
  fi
  parallel_make_queue "$PARALLEL_DIR/sizes${k:+-usb}" "$PARALLEL_DIR/queue" "$([ "$fixed" = no ] || echo "$total")"
  if [ "$sd_max" = 0 ] && [ ! -e "$PARALLEL_DIR/queue/00002" ]; then parallel_not_used 'only one file to copy'; return 0; fi
  # After a link switch the usual pass has to reconnect the share first.
  if mounted_link_switched_since "$started" 2> /dev/null; then parallel_not_used 'the Wi-Fi link has just switched'; return 0; fi
  if ! parallel_mounted; then parallel_not_used 'the share is not mounted'; return 0; fi
  if ! parallel_make_folders; then parallel_not_used 'could not make the folders on the share'; return 0; fi

  parallel_steps "$max"
  last=$((${#steps[@]} - 1)) top=$last sd_most=$sd_max seen_sd=$sd_max
  if [ "$sd_max" != 0 ]; then
    if [ "$last" -gt 1 ]; then i=1 best=1; fi
    parallel_log "copying from both drives at once ($(wc -l < "$PARALLEL_DIR/sizes-usb") files on the USB drive, $(wc -l < "$PARALLEL_DIR/sizes-sd") on the SD card, those $sd_max at a time)"
  fi
  if [ "$fixed" = yes ]; then
    i=$last best=$last
    parallel_log "copying $((steps[i] + sd_max)) at a time (limit: $limit)"
  fi
  touch "$PARALLEL_DIR.ran"
  t0_ms=$(date +%s%3N) tx0=$(parallel_tx) files0=$(parallel_done_files)
  now=$((t0_ms / 1000)) since_ms=$t0_ms seen_at=$now seen_tx=$tx0 seen_files=$files0
  parallel_set queue "${steps[i]}" ''
  parallel_set queue-sd "$sd_max" s

  while :; do
    sleep "$poll"
    # First who has ended, then why: a worker says so before it ends.
    parallel_count
    now_ms=$(date +%s%3N) tx=$(parallel_tx) files=$(parallel_done_files)
    now=$((now_ms / 1000))
    if [ "$fails" != 0 ] && [ $((now - failed_at)) -ge "$fail_reset" ]; then fails=0 top=$last sd_max=$sd_most; fi
    if compgen -G "$PARALLEL_DIR/*.twice" > /dev/null; then parallel_failed_twice; fi
    if compgen -G "$PARALLEL_DIR/*.failed" > /dev/null; then parallel_failure; fi
    if [ -n "$why" ]; then touch "$PARALLEL_DIR/stop"; fi
    if [ "$alive" = 0 ] && [ "$alive_sd" = 0 ]; then
      if [ -n "$why" ] || { ! parallel_waiting queue && ! parallel_waiting queue-sd; }; then break; fi
    fi
    # A few keep-alive packets are no progress.
    if [ "${files:-0}" != "${seen_files:-0}" ] || [ "$tx" -lt "$seen_tx" ] || [ $((tx - seen_tx)) -ge 1000000 ]; then
      seen_files=$files seen_tx=$tx seen_at=$now
    else
      # A stall says nothing about the number of workers: measure again.
      from_ms=0 since_ms=$now_ms
    fi
    if [ $((now - seen_at)) -ge "$stall" ]; then
      why="no progress for $((now - seen_at)) s" end_now=yes
    elif mounted_link_switched_since "$started" 2> /dev/null; then
      why='the Wi-Fi link switched' end_now=yes
    elif ! kill -0 "$$" 2> /dev/null; then
      end_now=yes
    fi
    if [ "$end_now" = yes ]; then parallel_stop_now "${pids[@]}"; break; fi
    [ -z "$why" ] || continue
    if [ "$fixed" = no ]; then
      parallel_tune
    else
      parallel_keep_set
    fi
    parallel_set queue "${steps[i]}" ''
    parallel_set queue-sd "$sd_max" s
  done

  ms=$(($(date +%s%3N) - t0_ms)) files=$(parallel_done_files)
  speed=$((($(parallel_tx) - tx0) * 1000 / (ms > 0 ? ms : 1)))
  k=$(parallel_tried)
  parallel_log "copied $((${files:-0} - ${files0:-0})) files, $((steps[best] + sd_max)) at a time, at $(parallel_mbps "$speed") MB/s (${k:-too short to measure})${why:+; stopped: $why; going on one at a time}"
  (cd "$ARCHIVE_MOUNT/$PARALLEL_TMP" 2> /dev/null && timeout -k 1 15 rm -rf $(seq "$total") s1 s2) 2> /dev/null || true
  rm -rf "${PARALLEL_DIR:?}"
  return 0
}
