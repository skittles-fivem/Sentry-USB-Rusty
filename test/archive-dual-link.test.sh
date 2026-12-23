#!/bin/bash
# Archiving over both Wi-Fi links (run/cifs_archive/archive-dual-link.sh) and
# the link-switch retry of the CIFS archive-clips.sh, in a temp tree: rsync,
# mount, findmnt, nc and the interfaces' byte counters are faked; no network.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(readlink -f "$(mktemp -d)")
export work
cleanup() {
  pkill -9 -f "$work/bin/rsync" 2>/dev/null || true
  rm -rf "${work:?}"
}
trap cleanup EXIT
fail() { echo "FAIL: $*"; echo '--- log'; cat "$work/log" 2>/dev/null || true; echo '--- copies'; sort "$work/copies" 2>/dev/null | head -20 || true; exit 1; }

mkdir -p "$work/bin" "$work/ctl" "$work/tmp"
# ionice -c2 -n7 nice -n19 rsync ...
printf '#!/bin/bash\nshift 2\nexec "$@"\n' > "$work/bin/ionice"
printf '#!/bin/bash\nshift 1\nexec "$@"\n' > "$work/bin/nice"
# The fake rsync "copies" each listed file still in the source (it writes
# its name), adds its size to the byte counter of the link it goes over,
# removes the source and logs a completed-file record. ctl/<w>.fail: exit
# 12 after that many files; ctl/<w>.hang: after that many files, hang and
# ignore TERM (a copy stuck on a dead mount); ctl/<w>.factor: bytes counted
# per byte copied (0: a link that adds nothing).
cat > "$work/bin/rsync" <<'STUB'
#!/bin/bash
work=$RSYNC_WORK
list='' log='' args=()
for a in "$@"; do
  case $a in
    --files-from=*) list=${a#*=} ;;
    --log-file=*) log=${a#*=} ;;
    -*) ;;
    *) args+=("$a") ;;
  esac
done
src=${args[0]%/} dest=${args[1]}
w=main
case $log in *archive-rsync-a.log) w=a ;; *archive-rsync-b.log) w=b ;; esac
if [ "$dest" = "$ARCHIVE_MOUNT" ]; then iface=wlan1; else iface=wlan0; fi
echo "$w $list" >> "$work/rsync-calls"
if [ "$w" = main ] && [ -e "$work/ctl/main.failonce" ]; then rm -f "$work/ctl/main.failonce"; exit "$(cat "$work/ctl/main.rc" 2>/dev/null || echo 12)"; fi
factor=1; [ ! -r "$work/ctl/$w.factor" ] || factor=$(cat "$work/ctl/$w.factor")
n=0
while IFS= read -r f; do
  [ -n "$f" ] || continue
  if [ -r "$work/ctl/$w.hang" ] && [ "$n" -ge "$(cat "$work/ctl/$w.hang")" ]; then
    trap '' TERM
    while :; do sleep 1; done
  fi
  if [ -r "$work/ctl/$w.fail" ] && [ "$n" -ge "$(cat "$work/ctl/$w.fail")" ]; then exit 12; fi
  [ -L "$src/$f" ] || continue
  size=$(stat -L -c %s "$src/$f")
  mkdir -p "$dest/$(dirname "$f")"
  echo "$f" > "$dest/$f"
  rm -f "$src/$f"
  echo "$w $f" >> "$work/copies"
  (
    flock 9
    t=$(cat "$SYSFS/class/net/$iface/statistics/tx_bytes")
    # In one step: a reader must never see it empty (that reads as 0).
    echo $((t + size * factor)) > "$work/tx.new" && mv -f "$work/tx.new" "$SYSFS/class/net/$iface/statistics/tx_bytes"
  ) 9> "$work/tx.lock"
  [ -z "$log" ] || echo "2026/12/20 10:00:00 [1] >f+++++++++ $size $f" >> "$log"
  n=$((n + 1))
  sleep "${RSYNC_DELAY:-0.05}"
done < "$list"
exit 0
STUB
cat > "$work/bin/findmnt" <<'STUB'
#!/bin/bash
# ctl/unmounted: the archive share is not mounted (any more).
case "$*" in
  *--fstab*) echo '//192.168.1.57/Sub/Sentry rw,noauto,credentials=/root/.teslaCamArchiveCredentials,iocharset=utf8,vers=3.1.1' ;;
  *"--mountpoint $ARCHIVE_MOUNT") [ ! -e "$RSYNC_WORK/ctl/unmounted" ] ;;
  *"--mountpoint $ARCHIVE_MOUNT_B"*) [ -L "$ARCHIVE_MOUNT_B" ] ;;
  *) exit 0 ;;
esac
STUB
cat > "$work/bin/mount" <<'STUB'
#!/bin/bash
echo "mount $*" >> "$RSYNC_WORK/mounts"
if [ -e "$RSYNC_WORK/ctl/refuse" ]; then echo 'mount error(13): Permission denied'; exit 32; fi
rm -rf "$ARCHIVE_MOUNT_B"; ln -s "$ARCHIVE_MOUNT" "$ARCHIVE_MOUNT_B"
STUB
cat > "$work/bin/umount" <<'STUB'
#!/bin/bash
echo "umount $*" >> "$RSYNC_WORK/mounts"
eval "last=\${$#}"
if [ "$last" = "$ARCHIVE_MOUNT_B" ]; then rm -f "$ARCHIVE_MOUNT_B"; fi
STUB
# nc -z -w 5 -s <addr> <server> 445: ctl/unreachable-<addr> makes it fail.
printf '#!/bin/bash\n[ ! -e "$RSYNC_WORK/ctl/unreachable-$5" ]\n' > "$work/bin/nc"
printf '#!/bin/bash\necho "3: wlan1    inet 192.168.1.5/24 scope global"\n' > "$work/bin/ip"
# ss: ctl/conn-<addr> is an established SMB connection from that address.
cat > "$work/bin/ss" <<'STUB'
#!/bin/bash
for f in "$RSYNC_WORK"/ctl/conn-*; do
  [ -e "$f" ] || continue
  echo "0 0 ${f##*/conn-}:50000 192.168.1.57:445"
done
STUB
chmod +x "$work/bin/"*
export PATH="$work/bin:$PATH" RSYNC_WORK=$work

export SYSFS=$work/sys WIFI_SYSFS=$work/sys
export ARCHIVE_MOUNT=$work/archive ARCHIVE_MOUNT_B=$work/archive-b ARCHIVE_MOUNT_LOCK=$work/mount.lock
export WIFI_LIVE_STATUS_FILE=$work/wifi_pref.json ARCHIVE_LINKS_FILE=$work/links.json
export ARCHIVE_DUAL_DIR=$work/tmp/archive-dual ARCHIVE_DUAL_LOG_DIR=$work/tmp WIFI_LIVE_SWITCHED_FILE=$work/switched
export ARCHIVE_SYSTEM=cifs ARCHIVE_SERVER=192.168.1.57
export ARCHIVE_DUAL_MIN_BYTES=50000000 ARCHIVE_DUAL_CHUNK_BYTES=8000000 ARCHIVE_DUAL_POLL=0.2
export ARCHIVE_DUAL_BASE_SECONDS=2 ARCHIVE_DUAL_BASE_MIN_SECONDS=1 ARCHIVE_DUAL_TEST_SECONDS=2
export ARCHIVE_DUAL_STALL_SECONDS=60 ARCHIVE_DUAL_KILL_WAIT=30
# Any measured byte counts (a loaded runner may copy little in 2 s); the
# not-measurable case below copies with a link factor of 0.
export ARCHIVE_DUAL_MIN_BASE_BPS=1
log() { printf '%s\n' "$*" >> "$work/log"; }
export -f log
# shellcheck source=/dev/null
source <(sed -n '/^MONITOR_RSYNC_LOG=/,/^function connectionmonitor/p' "$root/run/mounted-archive-monitor.sh" | sed '$d')
# shellcheck source=/dev/null
source "$root/run/cifs_archive/archive-dual-link.sh"

status_live() { # failed_over backup_healthy
  printf '{"setting":"usb-live","preferred":"wlan1","backup":"wlan0","in_use":"wlan1","backup_active":false,"standby":"","reason":"","since":0,"note":"","usb_adapter":"","usb_missing":false,"window_seconds":300,"backup_mode":"live","backup_connected":true,"backup_healthy":%s,"backup_addr":"192.168.1.7","failed_over":%s,"failover_reason":"","failover_since":0}\n' "${2:-true}" "${1:-false}" > "$WIFI_LIVE_STATUS_FILE"
}
# $1 files of 1 MB in event folders of 10 (sparse: no disk space used).
world() {
  local i
  rm -rf "${work:?}/src" "${work:?}/snap" "${work:?}/archive" "${work:?}/archive-b" "${work:?}/sys" "${work:?}/tmp" "$work/ctl"
  rm -f "$work/log" "$work/copies" "$work/rsync-calls" "$work/mounts" "$work/links.json" "$work/switched" "$work/list"
  mkdir -p "$work/snap" "$work/archive" "$work/tmp" "$work/ctl"
  for i in wlan0 wlan1; do mkdir -p "$work/sys/class/net/$i/statistics"; echo 0 > "$work/sys/class/net/$i/statistics/tx_bytes"; done
  for ((i = 0; i < $1; i++)); do
    local f
    f="SentryClips/2026-12-20_10-$((i / 10))/clip-$i.mp4"
    mkdir -p "$work/snap/$(dirname "$f")" "$work/src/$(dirname "$f")"
    truncate -s 1000000 "$work/snap/$f"
    ln -s "$work/snap/$f" "$work/src/$f"
    echo "$f" >> "$work/list"
  done
  status_live
}
left() { find "$work/src" -type l | wc -l; }
copied_once() {
  local dup
  dup=$(cut -d' ' -f2 "$work/copies" | sort | uniq -d)
  [[ -z $dup ]] || fail "copied twice: $dup"
}
# Every clip is still in the source or on the share. Not counted from
# "copies": a fake copy stopped between removing the source and noting it
# there would look like a lost clip.
none_lost() {
  local f
  while IFS= read -r f; do
    [[ -L $work/src/$f || -s $work/archive/$f ]] || fail "lost: $f"
  done < "$work/list"
}
prepass() { ( dual_link_prepass "$work/src" "$work/list" ) || fail 'the first pass failed'; }

# 1. Refusals: no first pass, nothing moved, the reason recorded.
refused() { # expected reason
  prepass
  [[ ! -e $work/rsync-calls ]] || fail "copied although refused ($1)"
  [[ $(left) == "$2" ]] || fail "files moved although refused ($1)"
  grep -q "\"links\":1,.*\"reason\":\"$1" "$work/links.json" || fail "reason ($1): $(cat "$work/links.json" 2>/dev/null)"
}
world 80; TRAVEL_MODE_ACTIVE=1 refused 'Travel Mode is on' 80
world 20; refused 'only 20.0 MB to copy' 20
world 80; status_live true; refused 'the traffic is on the backup adapter' 80
world 80; status_live false false; refused 'wlan0 has no working link' 80
world 80; ARCHIVE_DUAL_LINK=no refused 'turned off' 80
world 80; ARCHIVE_SYSTEM=nfs refused 'only for a CIFS share' 80
world 80; touch "$work/ctl/refuse"; refused 'second connection refused: mount error(13): Permission denied' 80
world 80; touch "$work/ctl/unmounted"; refused 'the share is not mounted' 80
world 80; touch "$work/ctl/conn-192.168.1.7"; refused "the share's connection is on wlan0" 80
#    Not in "Both": silent, nothing recorded.
world 80; sed -i 's/"backup_mode":"live"/"backup_mode":"standby"/' "$WIFI_LIVE_STATUS_FILE"; prepass
[[ ! -e $work/rsync-calls && ! -e $work/links.json && $(left) == 80 ]] || fail 'acted outside Both'
#    A "Both" status left behind after a change of the setting: the setting
#    in the status, and the saved setting, must both say Both.
world 80; sed -i 's/"setting":"usb-live"/"setting":"auto"/' "$WIFI_LIVE_STATUS_FILE"; prepass
[[ ! -e $work/rsync-calls && ! -e $work/links.json && $(left) == 80 ]] || fail 'acted on a stale status'
world 80; ( wifi_pref_mode() { echo auto; }; dual_link_prepass "$work/src" "$work/list" )
[[ ! -e $work/rsync-calls && ! -e $work/links.json && $(left) == 80 ]] || fail 'acted with the setting no longer Both'
echo 'PASS: every refusal leaves the clips to the usual single-link pass'

# 2. Both links faster: both workers copy, each file once, the second mount
#    bound to the backup address, and "2 links" recorded.
world 160
#    Logs of an earlier run are not appended to (they grew forever in /tmp).
printf 'old >f stale\n' | tee "$work/tmp/archive-rsync-a.log" > "$work/tmp/archive-rsync-b.log"
prepass
[[ $(left) == 0 ]] || fail "files left after the first pass: $(left)"
! grep -qs 'old >f stale' "$work/tmp/archive-rsync-a.log" "$work/tmp/archive-rsync-b.log" || fail 'a stale worker log was kept'
copied_once
[[ $(wc -l < "$work/copies") == 160 ]] || fail 'not every file copied'
grep -q '^a ' "$work/copies" && grep -q '^b ' "$work/copies" || fail 'not both links used'
grep -q 'mount -t cifs //192.168.1.57/Sub/Sentry .*-o rw,credentials=/root/.teslaCamArchiveCredentials,iocharset=utf8,vers=3.1.1,srcaddr=192.168.1.7,nosharesock,echo_interval=10' "$work/mounts" || fail "second mount: $(cat "$work/mounts")"
grep -q "umount -f -l $ARCHIVE_MOUNT_B" "$work/mounts" || fail 'second mount left'
grep -q '"links":2,' "$work/links.json" || fail "links: $(cat "$work/links.json")"
grep -q 'Dual-link archive: both links: ' "$work/log" || fail 'both-links log'
[[ ! -e $work/archive/.sentryusbtmp-a ]] || fail 'temp dir left'
echo 'PASS: both links faster: split between two workers, each file copied once'

# 3. Both links not faster (the second link adds nothing): back to one link,
#    logged and recorded; the rest is left to the usual pass.
world 160; echo 0 > "$work/ctl/b.factor"; prepass
grep -q '"links":1,.*"reason":"both links were not faster' "$work/links.json" || fail "not faster: $(cat "$work/links.json")"
grep -q 'Dual-link archive: one link: both links were not faster' "$work/log" || fail 'not-faster log'
copied_once
[[ $(left) -gt 0 ]] || fail 'the first pass went on after both links were not faster'
none_lost
#    The slower link is stopped at once, not after its (big) chunk: it
#    copied only during the 2 s test (40 files at most at 0.05 s each).
[[ $(grep -c '^b ' "$work/copies") -lt 45 ]] || fail "the slow link went on alone: $(grep -c '^b ' "$work/copies") files"
[[ ! -e $work/tmp/archive-dual/skip ]] || fail 'a stopped (not stuck) copy left a skip list'
#    The USB link alone too slow to measure (the share's connection is not
#    on it): one link, the second worker never starts.
world 160; echo 0 > "$work/ctl/a.factor"; prepass
grep -q '"links":1,.*"reason":"wlan1 alone could not be measured' "$work/links.json" || fail "not measured: $(cat "$work/links.json")"
grep -q '^b ' "$work/copies" && fail 'the second worker ran without a measurement'
grep -q 'mount -t cifs' "$work/mounts" || fail 'second mount not tried'
echo 'PASS: not faster: one link at once, logged, the rest left to the usual pass'

# 4. The second link fails mid-chunk: its files go back to the first worker.
world 160; echo 3 > "$work/ctl/b.fail"; prepass
grep -q 'wlan0 copy stopped (rsync 12); its files go back to wlan1' "$work/log" || fail 'b failure log'
copied_once
none_lost
grep -q '^b ' "$work/copies" || fail 'b copied nothing before failing'
#    The rest of its chunk (the folder it was copying) went to the other worker.
folder=$(awk '$1 == "b" {print $2; exit}' "$work/copies"); folder=${folder%/*}
[[ $(grep -c "^a $folder/" "$work/copies") -ge 1 ]] || fail "the failed chunk was not taken over: $(grep "$folder/" "$work/copies")"
[[ $(find "$work/src/$folder" -type l | wc -l) == 0 ]] || fail 'the failed chunk was not finished'
echo 'PASS: a failed link hands its files to the other worker; each copied once'

# 5. The second link's copy is stuck (ignores TERM): its files go on the skip
#    list and are never copied by the other worker meanwhile.
world 160; echo 2 > "$work/ctl/b.hang"; touch "$work/ctl/unreachable-192.168.1.7"
ARCHIVE_DUAL_STALL_SECONDS=1 ARCHIVE_DUAL_KILL_WAIT=1 prepass
[[ -s $work/tmp/archive-dual/skip ]] || fail 'no skip list for a stuck copy'
while IFS= read -r f; do
  grep -qx "a $f" "$work/copies" && fail "a stuck file was copied by the other worker: $f"
  [[ -L $work/src/$f ]] || fail "a skipped file is gone from the source: $f"
done < "$work/tmp/archive-dual/skip"
copied_once
grep -q 'a copy is stuck on a dead connection' "$work/log" || fail 'stuck log'
#    The next run while it still lives: no first pass, the skip list stays.
cp "$work/tmp/archive-dual/skip" "$work/skip.before"
prepass
cmp -s "$work/skip.before" "$work/tmp/archive-dual/skip" || fail 'skip list lost while the stuck copy lives'
grep -q '"reason":"a copy from an earlier run is still stuck"' "$work/links.json" || fail "stuck refusal: $(cat "$work/links.json")"
pkill -9 -f "$work/bin/rsync" 2>/dev/null || true
echo 'PASS: a stuck copy: its files are skipped while it lives, never copied twice at once'

# 5b. A worker never copies onto an unmounted destination (the bare
#     mountpoint on the SD card).
world 160; ( sleep 1.2; touch "$work/ctl/unmounted" ) & prepass; wait
copied_once
n=$(grep -c '^a ' "$work/copies" || true)
none_lost
grep -q 'wlan1 copy stopped (rsync unmounted)' "$work/log" || fail "unmounted stop: $(cat "$work/log")"
[[ $n -lt 160 ]] || fail 'copied on after the share went away'
echo 'PASS: an unmounted share ends its worker'

# 6. archive-clips.sh: the usual pass after the first pass skips what moved
#    and what is on the skip list; nothing is copied twice.
python3 - "$root/run/cifs_archive/archive-clips.sh" "$work" > "$work/clips.sh" <<'PY'
from pathlib import Path
import sys
work = sys.argv[2]
text = Path(sys.argv[1]).read_text()
text = text.replace('/tmp/', work + '/tmp/')
text = text.replace('/root/bin/mounted-archive-monitor.sh', work + '/monitor.sh')
text = text.replace('/root/bin/archive-dual-link.sh', work + '/dual.sh')
sys.stdout.write(text)
PY
cp "$root/run/cifs_archive/archive-dual-link.sh" "$work/dual.sh"
{ sed -n '/^MONITOR_RSYNC_LOG=/,/^function connectionmonitor/p' "$root/run/mounted-archive-monitor.sh" | sed '$d'
  echo 'connectionmonitor() { :; }'; } > "$work/monitor.sh"
export ARCHIVE_DUAL_DIR=$work/tmp/archive-dual
ensure_mountpoint_is_mounted() { echo "ensure $1" >> "$work/mounts"; [ ! -e "$work/ctl/mountfail" ] || touch "$work/ctl/unmounted"; }
export -f ensure_mountpoint_is_mounted
clips() { bash "$work/clips.sh" "$work/src" "$work/list" > /dev/null 2>&1; }
world 160; clips || fail 'archive-clips.sh failed'
[[ $(left) == 0 ]] || fail "archive-clips.sh left files: $(left)"
copied_once
grep -q '^main ' "$work/rsync-calls" || fail 'the usual pass did not run'
world 160; echo 2 > "$work/ctl/b.hang"; touch "$work/ctl/unreachable-192.168.1.7"
ARCHIVE_DUAL_STALL_SECONDS=1 ARCHIVE_DUAL_KILL_WAIT=1 clips || fail 'archive-clips.sh failed with a stuck copy'
pkill -9 -f "$work/bin/rsync" 2>/dev/null || true
copied_once
grep -q "^main $work/tmp/archive-dual/main-list$" "$work/rsync-calls" || fail 'the usual pass did not get the list without the skipped files'
[[ $(left) == $(wc -l < "$work/tmp/archive-dual/skip") ]] || fail 'the usual pass copied skipped files or left others'
echo 'PASS: the usual pass copies the rest and leaves skipped files for the next cycle'

# 7. A Wi-Fi link switch during the usual pass: the share is reconnected and
#    the list copied again; without a switch a failure still fails.
world 10; sed -i 's/"backup_mode":"live"/"backup_mode":"standby"/' "$WIFI_LIVE_STATUS_FILE"
touch "$work/ctl/main.failonce"; echo $(( $(date +%s) + 5 )) > "$work/switched"
clips || fail 'no retry after a link switch'
[[ $(grep -c '^main ' "$work/rsync-calls") == 2 ]] || fail 'not copied again after the switch'
grep -q "umount -f -l $ARCHIVE_MOUNT" "$work/mounts" && grep -q "ensure $ARCHIVE_MOUNT" "$work/mounts" || fail "share not reconnected: $(cat "$work/mounts")"
grep -q 'Wi-Fi link switched during the archive copy (rsync 12); reconnecting the share and copying again (1)' "$work/log" || fail 'switch retry log'
[[ $(left) == 0 ]] || fail 'files left after the retry'
world 10; sed -i 's/"backup_mode":"live"/"backup_mode":"standby"/' "$WIFI_LIVE_STATUS_FILE"
touch "$work/ctl/main.failonce"; echo $(( $(date +%s) - 3600 )) > "$work/switched"
if clips; then fail 'an old switch hid a failure'; fi
[[ $(grep -c '^main ' "$work/rsync-calls") == 1 ]] || fail 'retried without a switch during the copy'
[[ ! -e $work/tmp/archive-link-switch-cut ]] || fail 'a plain failure marked as cut by a switch'
#    A failure that is not a lost connection (rsync 3, say) is not retried
#    and not blamed on the switch.
world 10; touch "$work/ctl/main.failonce"; echo 3 > "$work/ctl/main.rc"; echo $(( $(date +%s) + 5 )) > "$work/switched"
if clips; then fail 'rsync 3 after a switch did not fail'; fi
[[ $(grep -c '^main ' "$work/rsync-calls") == 1 ]] || fail 'retried a non-connection failure'
[[ ! -e $work/tmp/archive-link-switch-cut ]] || fail 'a non-connection failure marked as cut by a switch'
#    A move back from a link that still works ("up") is no reason either.
world 10; touch "$work/ctl/main.failonce"; echo "$(( $(date +%s) + 5 )) wlan0 wlan1 up" > "$work/switched"
if clips; then fail 'an "up" move hid a failure'; fi
[[ $(grep -c '^main ' "$work/rsync-calls") == 1 ]] || fail 'retried after an "up" move'
#    The share does not come back after the switch: the run ends, nothing is
#    copied onto the bare mountpoint, and archiveloop is told it was the
#    switch.
world 10; touch "$work/ctl/main.failonce" "$work/ctl/mountfail"; echo $(( $(date +%s) + 5 )) > "$work/switched"
if clips; then fail 'went on without the share'; fi
[[ $(grep -c '^main ' "$work/rsync-calls") == 1 ]] || fail 'copied again without the share'
[[ $(left) == 10 ]] || fail 'files moved without the share'
[[ -e $work/tmp/archive-link-switch-cut ]] || fail 'switch cut not marked'
grep -q 'The archive share did not come back after the Wi-Fi link switch' "$work/log" || fail 'remount failure log'
echo 'PASS: a link switch mid-copy reconnects the share and copies again; nothing else does'

# 8. The monitor stops rsync (not the script) once a switch left the copy
#    without progress.
sed -e "s#/tmp/#$work/tmp/#g" -e "s#/root/bin/archive-is-reachable.sh#true#" "$root/run/mounted-archive-monitor.sh" > "$work/monitor-real.sh"
# shellcheck source=/dev/null
source "$work/monitor-real.sh"
bash -c "exec -a 'rsync -avhRL --log-file=$work/tmp/archive-rsync-cmd.log' sleep 60" &
fake=$!
rm -f "$work/switched"
ARCHIVE_SWITCH_STALL_SECONDS=0 connectionmonitor $$ &
mon=$!
sleep 1; date +%s > "$work/switched"
for _ in $(seq 1 40); do kill -0 "$fake" 2>/dev/null || break; sleep 0.25; done
kill -0 "$fake" 2>/dev/null && fail 'rsync not stopped after the switch'
kill -0 "$mon" 2>/dev/null || fail 'the monitor ended (it must keep watching the retry)'
kill "$mon" 2>/dev/null || true; wait "$mon" 2>/dev/null || true
grep -q 'Wi-Fi link switched and no file completed' "$work/log" || fail 'monitor switch log'
[[ -e $work/tmp/archive-link-switch-cut ]] || fail 'monitor did not mark the switch cut'
#    A switch before the monitor started but after the copy did (during the
#    first pass) counts when the copy's start is given.
rm -f "$work/tmp/archive-link-switch-cut" "$work/log"
bash -c "exec -a 'rsync -avhRL --log-file=$work/tmp/archive-rsync-cmd.log' sleep 60" &
fake=$!
echo "$(( $(date +%s) - 5 ))" > "$work/switched"
ARCHIVE_SWITCH_STALL_SECONDS=0 connectionmonitor $$ "$(( $(date +%s) - 30 ))" &
mon=$!
for _ in $(seq 1 40); do kill -0 "$fake" 2>/dev/null || break; sleep 0.25; done
kill -0 "$fake" 2>/dev/null && fail 'a switch during the first pass was missed'
kill "$mon" 2>/dev/null || true; wait "$mon" 2>/dev/null || true
#    A move back from a working link ("up") leaves the copy alone.
bash -c "exec -a 'rsync -avhRL --log-file=$work/tmp/archive-rsync-cmd.log' sleep 60" &
fake=$!
rm -f "$work/switched"
ARCHIVE_SWITCH_STALL_SECONDS=0 connectionmonitor $$ &
mon=$!
sleep 1; echo "$(date +%s) wlan0 wlan1 up" > "$work/switched"; sleep 6
kill -0 "$fake" 2>/dev/null || fail 'an "up" move stopped the copy'
kill "$mon" "$fake" 2>/dev/null || true; wait "$mon" 2>/dev/null || true
echo 'PASS: the monitor stops a copy stalled by a link switch away from a failed link and keeps watching'
