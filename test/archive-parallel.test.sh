#!/bin/bash
# Several clips at once over one connection (run/cifs_archive/
# archive-parallel.sh) and its place in the CIFS archive-clips.sh, in a temp
# tree: rsync, findmnt, dmesg, vcgencmd and the network's byte counters are
# faked; no network.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(readlink -f "$(mktemp -d)")
export work
rsync_real=$(command -v rsync)
cleanup() {
  pkill -9 -f "$work/" 2>/dev/null || true
  rm -rf "${work:?}"
}
trap cleanup EXIT
fail() { echo "FAIL: $*"; echo '--- log'; cat "$work/log" 2>/dev/null || true; echo '--- copies'; tail -n 5 "$work/copies" 2>/dev/null || true; exit 1; }

mkdir -p "$work/bin" "$work/real"
printf '#!/bin/bash\nshift 2\nexec "$@"\n' > "$work/bin/ionice"
printf '#!/bin/bash\nshift 1\nexec "$@"\n' > "$work/bin/nice"
# The fake rsync copies each listed file still in the source through its temp
# dir, 0.05 s each, counts its size as sent, removes the source and logs it.
# <w> is the worker's number, or "main" (usual pass), "usb"/"sd" (two drives).
# ctl/<w>.fail: exit with ctl/<w>.rc (11) after that many files; ctl/hang: every
# copy stops in the middle of a file and ignores TERM; ctl/shared:
# all workers share one speed. ctl/at-<n>: a command to run once
# n files are copied in all; ctl/at-<w>-<n>: once worker w copied n.
cat > "$work/bin/rsync" <<'STUB'
#!/bin/bash
list='' log='' tmp='' args=()
for a in "$@"; do
  case $a in
    --files-from=*) list=${a#*=} ;;
    --log-file=*) log=${a#*=} ;;
    --temp-dir=*) tmp=${a#*=} ;;
    -*) ;;
    *) args+=("$a") ;;
  esac
done
src=${args[0]%/} dest=${args[1]}
w=main
case $tmp in */*) w=${tmp##*/} ;; esac
case $list in */two-drives/*|*/archive-two-drives/*) w=${list##*/} ;; esac
echo "$w $list" >> "$work/rsync-calls"
[ -d "$dest/$tmp" ] || exit 11
n=0
while IFS= read -r f; do
  [ -L "$src/$f" ] || continue
  if [ -r "$work/ctl/$w.fail" ] && [ "$n" -ge "$(cat "$work/ctl/$w.fail")" ]; then
    echo 'rsync: [receiver] mkstemp failed: Resource temporarily unavailable (11)' >&2
    exit "$(cat "$work/ctl/$w.rc" 2>/dev/null || echo 11)"
  fi
  t="$dest/$tmp/.${f##*/}.$$"
  echo part > "$t"
  if [ -e "$work/ctl/hang" ]; then
    trap '' TERM
    while :; do sleep 0.5; done
  fi
  # Held until the next file: the time around the copy is shared, too.
  if [ -e "$work/ctl/shared" ]; then exec 8> "$work/speed.lock"; flock 8; fi
  sleep 0.05
  size=$(stat -L -c %s "$src/$f")
  # The workers' folders were made before they started.
  case $w in [0-9]*) [ -d "$dest/${f%/*}" ] || exit 11 ;; *) mkdir -p "$dest/${f%/*}" ;; esac
  echo "$f" > "$t"
  (
    trap '' TERM
    flock 9
    mv "$t" "$dest/$f"
    rm "$src/$f"
    echo "$w $f" >> "$work/copies"
    tx=$work/sys/class/net/wlan1/statistics/tx_bytes
    echo $(($(cat "$tx") + size)) > "$tx.new"; mv "$tx.new" "$tx"
    for at in "$work/ctl/at-$(wc -l < "$work/copies")" "$work/ctl/at-$w-$(grep -c "^$w " "$work/copies")"; do
      [ ! -e "$at" ] || . "$at"
    done
  ) 9> "$work/tx.lock"
  echo "2026/12/20 10:00:00 [1] >f+++++++++ $size $f" >> "$log"
  exec 8>&-
  n=$((n + 1))
done < "$list"
exit 0
STUB
cat > "$work/bin/findmnt" <<'STUB'
#!/bin/bash
case "$*" in
  *"--mountpoint $ARCHIVE_MOUNT") [ ! -e "$work/ctl/unmounted" ] ;;
  *"--mountpoint /backingfiles") cat "$work/ctl/store" 2>/dev/null || echo /dev/sda2 ;;
  *) exit 1 ;;
esac
STUB
printf '#!/bin/bash\ncat "$work/ctl/dmesg" 2>/dev/null || true\n' > "$work/bin/dmesg"
# Low voltage since the start of the Pi, but not now.
printf '#!/bin/bash\necho "throttled=$(cat "$work/ctl/throttled" 2>/dev/null || echo 0x50000)"\n' > "$work/bin/vcgencmd"
printf '#!/bin/bash\nexit 0\n' > "$work/bin/umount"
chmod +x "$work/bin/"*
export PATH="$work/bin:$PATH"

export ARCHIVE_MOUNT=$work/archive ARCHIVE_SERVER=192.168.1.57 WIFI_SYSFS=$work/sys
export WIFI_LIVE_SWITCHED_FILE=$work/switched WIFI_LIVE_STATUS_FILE=$work/no-status
export ARCHIVE_PARALLEL_DIR=$work/tmp/archive-parallel ARCHIVE_PARALLEL_LOG=$work/tmp/archive-rsync-cmd.log
export ARCHIVE_DUAL_DIR=$work/tmp/archive-dual ARCHIVE_DUAL_LOG_DIR=$work/tmp ARCHIVE_LINKS_FILE=$work/links.json
export ARCHIVE_TWO_DRIVES_DIR=$work/tmp/archive-two-drives ACTIVE_STORE_FILE=$work/active-store
export ARCHIVE_PARALLEL_MIN_BYTES=50000000 ARCHIVE_PARALLEL_CHUNK_BYTES=7000000 ARCHIVE_PARALLEL_POLL=0.2
export ARCHIVE_PARALLEL_SETTLE_MS=300 ARCHIVE_PARALLEL_WINDOW_MS=1500
# A loaded runner is far from exact: wide margins, both where a worker adds its
# full speed and where it adds none (150 there).
export ARCHIVE_PARALLEL_GAIN_PERCENT=105
log() { printf '%s\n' "$*" >> "$work/log"; }
ensure_mountpoint_is_mounted() { :; }
export -f log ensure_mountpoint_is_mounted

# archive-clips.sh and its helpers, with their paths in the temp tree.
for f in cifs_archive/archive-clips.sh cifs_archive/archive-dual-link.sh cifs_archive/archive-parallel.sh archive-two-drives.sh mounted-archive-monitor.sh; do
  sed -e "s#/tmp/archive#$work/tmp/archive#g" -e "s#/tmp/rsynclog#$work/tmp/rsynclog#g" -e "s#/tmp/sentryusb#$work/tmp/sentryusb#g" \
    -e "s#/root/bin/#$work/real/#g" -e 's#"$grace" -lt 30#"$grace" -lt 1#' -e 's#sleep 5$#sleep 1#' "$root/run/$f" > "$work/real/${f##*/}"
done
printf '#!/bin/bash\n[ ! -e "$work/ctl/unreachable" ]\n' > "$work/real/archive-is-reachable.sh"
chmod +x "$work/real/archive-is-reachable.sh"
# shellcheck source=/dev/null
source "$work/real/mounted-archive-monitor.sh"

world() { # files of 1 MB (sparse), 10 per event folder
  local i f
  pkill -9 -f "$work/bin/rsync" 2>/dev/null || true
  rm -rf "${work:?}"/{src,snap,archive,sys,tmp,ctl,log,copies,rsync-calls,switched,list,links.json,active-store}
  mkdir -p "$work/snap" "$work/archive/.sentryusbtmp" "$work/tmp" "$work/ctl" "$work/sys/class/net/wlan1/statistics" "$work/sys/class/net/lo/statistics"
  echo 1000 > "$work/sys/class/net/wlan1/statistics/tx_bytes"
  echo 77 > "$work/sys/class/net/lo/statistics/tx_bytes"
  : > "$work/copies"
  for ((i = 0; i < $1; i++)); do
    f="SentryClips/2026-12-20 10-$((i / 10))/it's clip-$i.mp4"
    [ -d "$work/src/${f%/*}" ] || mkdir -p "$work/snap/${f%/*}" "$work/src/${f%/*}"
    truncate -s 1000000 "$work/snap/$f"
    ln -s "$work/snap/$f" "$work/src/$f"
    printf '%s\n' "$f" >> "$work/list"
  done
  total=$1
}
left() { find "$work/src" -type l | wc -l; }
copied() { wc -l < "$work/copies"; }
by() { grep -c "^$1 " "$work/copies" || true; }
running() { pgrep -f "$work/bin/rsync" > /dev/null; }
# Every file is either complete on the share or still in the source, and none
# was copied twice; no copy runs any more.
sound() {
  local dup
  ! running || fail 'a copy still runs'
  dup=$(cut -d' ' -f2- "$work/copies" | sort | uniq -d)
  [[ -z $dup ]] || fail "copied twice: $dup"
  [[ $(($(left) + $(copied))) == "$total" ]] || fail "files lost: $(left) left, $(copied) copied of $total"
  ! grep -rqx part "$work/archive/SentryClips" 2>/dev/null || fail 'a half-written file under its final name'
}
prepass() {
  (
    set -eu
    . "$work/real/archive-parallel.sh"
    parallel_prepass "$work/src" "$work/list" "$(($(date +%s) - ${AGO:-0}))"
  ) || fail 'the first pass failed'
  [[ ! -e $ARCHIVE_PARALLEL_DIR ]] || fail 'work folder left'
  [[ -z $(ls "$work/archive/.sentryusbtmp") ]] || fail 'temp folder left'
}
says() { grep -qE "$1" "$work/log" || fail "log: $1"; }

# 1. Each worker adds speed: up to the most allowed, every file once.
world 260; ARCHIVE_PARALLEL_CLIPS=3 prepass
sound; [[ $(left) == 0 ]] || fail 'files left'
for w in 1 2 3; do [[ $(by $w) -gt 0 ]] || fail "worker $w copied nothing"; done
[[ $(by 4) == 0 ]] || fail 'more workers than allowed'
says '^Archive: copied 260 files, up to 3 at a time, at [0-9.]+ MB/s \([0-9.]+ MB/s one at a time\)$'
[[ $(wc -l < "$work/log") == 1 ]] || fail 'one log line'
#    An event folder may be split, its clips are still copied once.
[[ $(cut -d' ' -f1 <(grep '10-[0-9]*/' "$work/copies") | sort -u | wc -l) == 3 ]] || fail 'not split'
echo 'PASS: faster with each worker: more at once, up to the cap, each file once'

# 2. The second worker adds nothing: taken back, the first one goes on alone.
world 130; touch "$work/ctl/shared"; ARCHIVE_PARALLEL_GAIN_PERCENT=150 prepass
sound; [[ $(left) == 0 ]] || fail 'files left'
[[ $(by 2) -gt 0 && $(by 3) == 0 ]] || fail 'more workers although not faster'
[[ $(tail -n 30 "$work/copies" | grep -c '^1 ') == 30 ]] || fail 'the second worker went on'
says 'up to 1 at a time'
echo 'PASS: not faster: the last worker is taken back'

#    Everything stands still for a while as the second worker is measured: that
#    does not count against it.
world 260; echo 'sleep 1.5' > "$work/ctl/at-2-10"; ARCHIVE_PARALLEL_CLIPS=3 prepass
sound; [[ $(left) == 0 ]] || fail 'files left'
[[ $(by 3) -gt 0 ]] || fail 'a short stall ended the adding'
#    Taken back while the share was slow, tried again later.
world 260; touch "$work/ctl/shared"; echo 'rm "$work/ctl/shared"' > "$work/ctl/at-90"
ARCHIVE_PARALLEL_CLIPS=2 ARCHIVE_PARALLEL_GAIN_PERCENT=150 ARCHIVE_PARALLEL_RETRY_MS=500 prepass
sound; [[ $(left) == 0 ]] || fail 'files left'
[[ $(tail -n 40 "$work/copies" | grep -c '^2 ') -gt 5 ]] || fail 'not tried again'
says 'up to 2 at a time'
echo 'PASS: a slow moment does not keep the rest at fewer clips at once'

# 3. A failed copy (11, 23): the others finish their chunk, the pass ends.
for rc in 11 23; do
  world 260; echo 3 > "$work/ctl/2.fail"; echo $rc > "$work/ctl/2.rc"; prepass
  sound; [[ $(left) -gt 0 ]] || fail 'the pass went on after a failed copy'
  says "stopped: a copy failed \\(rsync $rc: .*Resource temporarily unavailable.*\\); going on one at a time"
done
#    The share went away: never onto the bare mountpoint.
world 200; echo 'touch "$work/ctl/unmounted"' > "$work/ctl/at-20"; prepass
sound; [[ $(copied) -lt 60 ]] || fail 'copied on without the share'
says 'share not there'
world 100; touch "$work/ctl/unmounted"; prepass
[[ ! -e $work/rsync-calls && ! -e $work/archive/SentryClips ]] || fail 'wrote to an unmounted share'
echo 'PASS: a failed copy ends the pass; what is left stays in the source'

# 4. A stall: all copies are ended, also one that ignores TERM.
world 260; echo 'touch "$work/ctl/hang"' > "$work/ctl/at-90"
ARCHIVE_PARALLEL_STALL_SECONDS=2 prepass
sound; [[ $(by 2) -gt 0 ]] || fail 'only one worker stalled'
says 'stopped: no progress for [0-9]+ s'
#    A Wi-Fi link switch ends it too; one before the pass keeps it out.
world 260; echo 'date +%s > "$work/switched"' > "$work/ctl/at-30"; prepass
sound; [[ $(left) -gt 0 ]] || fail 'went on after a link switch'
says 'stopped: the Wi-Fi link switched'
world 100; date +%s > "$work/switched"; AGO=5 prepass
[[ ! -e $work/rsync-calls ]] || fail 'ran on a dead connection'
echo 'PASS: a stall or a link switch ends every copy'

# 5. Low voltage. Long before this archive: no matter. Now, or during it: one
#    at a time.
up=$(cut -d. -f1 /proc/uptime)
uv() { printf '[%5d.000001] hwmon hwmon3: %s\n' "$1" "$2" >> "$work/ctl/dmesg"; }
world 80; uv $((up - 500)) 'Undervoltage detected!'; uv $((up - 490)) 'Voltage normalised'; prepass
[[ $(left) == 0 && $(by 1) -gt 0 ]] || fail 'low voltage of long ago counted'
refused() {
  prepass
  [[ ! -e $work/rsync-calls && $(left) == "$total" ]] || fail "ran: $1"
}
world 80; uv $((up - 500)) 'Undervoltage detected!'; refused 'low voltage that has not ended'
says '^Archive: low voltage: copying one clip at a time$'
world 80; echo 0x50005 > "$work/ctl/throttled"; refused 'low voltage now'
world 80; uv $((up - 100)) 'Undervoltage detected!'; uv $((up - 98)) 'Voltage normalised'; AGO=120 refused 'low voltage since the copy began'
world 260
printf '[%5d.5] hwmon hwmon3: Undervoltage detected!\n[%5d.5] hwmon hwmon3: Voltage normalised\n' "$((up + 1))" "$((up + 3))" > "$work/uv"
echo 'cp "$work/uv" "$work/ctl/dmesg"' > "$work/ctl/at-60"; prepass
sound; [[ $(copied) -lt 130 ]] || fail 'went on at low voltage'
says 'stopped: low voltage; going on one at a time'
echo 'PASS: low voltage now or during the archive, not before it'

# 6. Not used: small, Travel Mode, turned off, one big file.
world 40; refused 'a small backlog'
world 80; TRAVEL_MODE_ACTIVE=1 refused 'Travel Mode'
for off in no off 0 1; do world 80; ARCHIVE_PARALLEL_CLIPS=$off refused "off ($off)"; done
[[ ! -e $work/log ]] || fail 'said something'
#    Clips on the SD card: two at once at most.
world 200; echo /dev/mmcblk0p3 > "$work/ctl/store"
( set -eu; . "$work/real/archive-parallel.sh"; mkdir -p "$PARALLEL_DIR" "$work/links"
  printf '1\ta\n' > "$PARALLEL_DIR/sizes"
  ln -sfn /tmp/snapshots/snap-1/a "$work/links/a"; parallel_from_sd "$work/links"
  ln -sfn /tmp/snapshots-usb/snap-1/a "$work/links/a"; ! parallel_from_sd "$work/links"
  ln -sfn /backingfiles/snapshots/snap-1/a "$work/links/a"; parallel_from_sd "$work/links"
  echo /dev/sda2 > "$work/ctl/store"; ! parallel_from_sd "$work/links" ) || fail 'which clips are on the SD card'
( set -eu; . "$work/real/archive-parallel.sh"; parallel_from_sd() { :; }
  parallel_prepass "$work/src" "$work/list" "$(date +%s)" )
sound; [[ $(by 2) -gt 0 && $(by 3) == 0 ]] || fail 'more than two from the SD card'
echo 'PASS: small lists, Travel Mode, the off switch and the SD card'

# 7. In archive-clips.sh: the usual pass copies the rest and decides.
#    Run as archiveloop does.
export ARCHIVE_CONTROL_DIR=$work/control
mkdir -p "$ARCHIVE_CONTROL_DIR"
# shellcheck source=/dev/null
source "$root/run/archive-control.sh"
clips() { archive_run_command bash "$work/real/archive-clips.sh" "$work/src" "$work/list" > /dev/null 2>&1; }
world 200; echo 3 > "$work/ctl/2.fail"; clips || fail 'archive-clips.sh failed'
sound; [[ $(left) == 0 && $(by main) -gt 0 && $(by 1) -gt 0 ]] || fail 'the usual pass did not finish'
world 200; echo 3 > "$work/ctl/2.fail"; echo 0 > "$work/ctl/main.fail"
if clips; then fail 'the usual pass failed, the run did not'; fi
sound
#    A copy of the dual-link pass is stuck, or failed on this connection.
world 80; mkdir -p "$ARCHIVE_DUAL_DIR"; head -n 5 "$work/list" > "$ARCHIVE_DUAL_DIR/skip"
bash -c "exec -a 'rsync --log-file=$work/tmp/archive-rsync-b.log' sleep 60" & stuck=$!
sleep 0.2; clips || fail 'archive-clips.sh with a skip list'
kill "$stuck"; wait "$stuck" 2>/dev/null || true
[[ $(by main) == 75 && $(left) == 5 ]] || fail 'skipped files must wait, the rest one at a time'
dual() { # a dual-link pass that leaves the state $1 behind
  printf 'dual_link_prepass() { mkdir -p "$ARCHIVE_DUAL_DIR"; %s; }\n' "$1" > "$work/real/archive-dual-link.sh"
}
world 80; dual 'echo 12 > "$ARCHIVE_DUAL_DIR/a.failed"'; clips || fail 'after a failed dual-link copy'
[[ $(by main) == 80 ]] || fail 'ran after a failed dual-link copy'
world 80; dual ':'; clips || fail 'after a dual-link pass'
sound; [[ $(by 1) == 80 || $(by 2) -gt 0 ]] || fail 'must copy what the dual-link pass left'
#    Clips on both drives: that pass copies, this one stays out.
world 80; echo usb > "$ACTIVE_STORE_FILE"
cat > "$work/real/split" <<'SPLIT'
two_drives_split() { head -n 40 "$2" > "$TWO_DRIVES_DIR/usb"; tail -n +41 "$2" > "$TWO_DRIVES_DIR/sd"; }
SPLIT
cp "$work/real/archive-two-drives.sh" "$work/two.orig"; cat "$work/real/split" >> "$work/real/archive-two-drives.sh"
echo 5 > "$work/ctl/sd.fail"
clips || fail 'with clips on both drives'
sound; [[ $(by usb) == 40 && $(by sd) == 5 && $(by main) == 35 ]] || fail 'two drives first, then the usual pass'
#    The next run, with one drive, uses this pass again.
cp "$work/two.orig" "$work/real/archive-two-drives.sh"
world 80; touch "$work/tmp/archive-two-drives.ran"; echo usb > "$ACTIVE_STORE_FILE"; clips || fail 'one drive'
sound; [[ $(by main) == 0 ]] || fail 'not used with clips on one drive'
#    Nor again after the usual pass reconnected the share.
world 80; echo 'date +%s > "$work/switched"' > "$work/ctl/at-30"; clips || fail 'with a link switch'
sound; [[ $(left) == 0 ]] || fail 'left files after a link switch'
echo 'PASS: with the usual, dual-link and two-drives passes'

# 8. The connection monitor kills a dead run, and the user cancels one: no
#    copy or worker is left behind.
gone() {
  for _ in $(seq 40); do pgrep -f "$work/real/archive-clips.sh|$work/bin/rsync" > /dev/null || return 0; sleep 0.25; done
  pgrep -af "$work/" || true
  fail "$1: something still runs"
}
world 400; echo 'touch "$work/ctl/hang"' > "$work/ctl/at-90"; touch "$work/ctl/unreachable"
rc=0; ARCHIVE_STALL_GRACE_SECONDS=3 clips || rc=$?
[[ $rc != 0 ]] || fail 'a killed run must fail'
gone 'monitor'; sound; says 'connection dead'
[[ $(by main) == 0 ]] || fail 'copied on after the kill'
archive_cycle_begin
world 400; echo 'touch "$ARCHIVE_CONTROL_DIR/archive-cycle-cancel-$ARCHIVE_CYCLE_ID"' > "$work/ctl/at-90"
rc=0; clips || rc=$?
[[ $rc == 125 ]] || fail "cancel: $rc"
gone 'cancel'; sound; [[ $(left) -gt 100 ]] || fail 'went on after the cancel'
archive_cycle_end || true
#    Only the script itself is killed: the workers notice.
world 400; bash "$work/real/archive-clips.sh" "$work/src" "$work/list" > /dev/null 2>&1 & script=$!
sleep 3; [[ $(copied) -gt 0 ]] || fail 'not started'
kill -9 "$script"; wait "$script" 2>/dev/null || true
for _ in $(seq 20); do running || break; sleep 0.25; done
sound; [[ $(left) -gt 0 ]] || fail 'workers went on alone'
pkill -9 -f "$work/real/archive-clips.sh" 2>/dev/null || true
echo 'PASS: no copy outlives a kill or a cancel'

# 9. The real rsync, with several workers: right contents, empty temp folder.
if [ -n "$rsync_real" ]; then
  world 0
  mv "$work/bin/rsync" "$work/bin/rsync.fake"
  total=120
  for ((i = 0; i < total; i++)); do
    f="SavedClips/event $((i / 7))/c$i.mp4"; mkdir -p "$work/snap/${f%/*}" "$work/src/${f%/*}"
    head -c 2000000 /dev/urandom > "$work/snap/$f"; ln -s "$work/snap/$f" "$work/src/$f"; echo "$f" >> "$work/list"
  done
  echo 'missing/gone.mp4' >> "$work/list"
  # Ever faster, so that each worker seems to pay off.
  ( t=1 k=100000; while :; do t=$((t + k)) k=$((k * 5 / 4)); echo $t > "$work/tx.new"; mv "$work/tx.new" "$work/sys/class/net/wlan1/statistics/tx_bytes"; sleep 0.05; done ) & ticker=$!
  ARCHIVE_PARALLEL_SETTLE_MS=0 ARCHIVE_PARALLEL_WINDOW_MS=100 ARCHIVE_PARALLEL_POLL=0.1 prepass
  kill "$ticker"; wait "$ticker" 2>/dev/null || true
  [[ $(left) == 0 ]] || fail 'real rsync left files'
  (cd "$work/snap" && find . -type f -exec cmp -- {} "$work/archive/{}" \;) || fail 'contents differ'
  [[ $(find "$work/archive" -type f | wc -l) == "$total" ]] || fail 'other files on the share'
  says 'copied 120 files, up to [2-6] at a time'
  mv "$work/bin/rsync.fake" "$work/bin/rsync"
  echo 'PASS: the real rsync'
fi

# 10. The same rsync options as the usual pass.
opts() { grep -A3 'nice -n19 rsync -avhRL' "$1" | grep -oE -- '--[a-z-]+[a-z]' | grep -vE 'files-from|stats' | sort -u; }
diff <(opts "$root/run/cifs_archive/archive-parallel.sh") <(opts "$root/run/cifs_archive/archive-clips.sh") || fail 'options differ'
echo 'archive-parallel tests passed'
