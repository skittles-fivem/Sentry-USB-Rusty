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
# dir, removes the source and logs it. <w> is the worker's number (s1, s2: from
# the SD card), or "main" (usual pass), "usb"/"sd" (two drives).
# Its speed follows a model, in MB/s, read again for each file: ctl/per is what
# one worker can do (else $PER, or 20), ctl/total what all can do together (the link).
# ctl/<w>.fail: exit with ctl/<w>.rc (11) after that many files, in every copy
# or, with ctl/<w>.once, only in the first; ctl/hang: every copy stops in the
# middle of a file and ignores TERM. ctl/bad: a clip that can't be read: the
# others are copied, then exit 23. ctl/at-<n>: a command to run once n files
# are copied in all.
cat > "$work/bin/rsync" <<'STUB'
#!/usr/bin/env python3
import fcntl, os, signal, subprocess, sys, time
work = os.environ['work']
ctl = work + '/ctl/'
def read(name, default):
    try:
        with open(ctl + name) as f: return f.read().strip()
    except OSError: return default
opts, args = {}, []
for a in sys.argv[1:]:
    if a.startswith('--'):
        k, _, v = a.partition('='); opts[k] = v
    elif not a.startswith('-'): args.append(a)
src, dest = args[0].rstrip('/'), args[1]
tmp, lst = opts['--temp-dir'], opts['--files-from']
w = tmp.rsplit('/', 1)[1] if '/' in tmp else 'main'
if '/archive-two-drives/' in lst: w = lst.rsplit('/', 1)[1]
with open(work + '/rsync-calls', 'a') as f: f.write(f'{w} {lst}\n')
if not os.path.isdir(f'{dest}/{tmp}'): sys.exit(11)
state = open(work + '/link', 'r+')
def link(size, total):
    # Reserves the link for size bytes and counts them as sent; when it is free.
    fcntl.flock(state, fcntl.LOCK_EX)
    state.seek(0)
    free, tx = state.read().split()
    free = max(float(free), time.time()) + size / total
    tx = int(tx) + size
    state.seek(0); state.truncate(); state.write(f'{free} {tx}'); state.flush()
    counter = work + '/sys/class/net/wlan1/statistics/tx_bytes'
    with open(counter + '.new', 'w') as f: f.write(f'{tx}\n')
    os.replace(counter + '.new', counter)
    fcntl.flock(state, fcntl.LOCK_UN)
    return free
n, bad = 0, False
with open(lst) as f: names = f.read().splitlines()
for f in names:
    s, d = f'{src}/{f}', f'{dest}/{f}'
    if not os.path.islink(s): continue
    if f == read('bad', ''): bad = True; continue
    limit = read(w + '.fail', '')
    if limit and n >= int(limit):
        rc = int(read(w + '.rc', '11'))
        if os.path.exists(ctl + w + '.once'): os.remove(ctl + w + '.fail')
        print('rsync: [receiver] mkstemp failed: Resource temporarily unavailable (11)', file=sys.stderr)
        sys.exit(rc)
    t = f'{dest}/{tmp}/.{os.path.basename(f)}.{os.getpid()}'
    with open(t, 'w') as o: o.write('part\n')
    if os.path.exists(ctl + 'hang'):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        while True: time.sleep(0.5)
    size = os.stat(s).st_size
    per, total = float(read('per', os.environ.get('PER', '20'))) * 1e6, float(read('total', '10000')) * 1e6
    at = time.time()
    for _ in range(10):
        at = max(at + size / 10 / per, link(size // 10, total))
        time.sleep(max(0, at - time.time()))
    # The workers' folders were made before they started.
    if w[-1].isdigit():
        if not os.path.isdir(os.path.dirname(d)): sys.exit(11)
    else: os.makedirs(os.path.dirname(d), exist_ok=True)
    with open(t, 'w') as o: o.write(f + '\n')
    signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGTERM])
    with open(work + '/copies.lock', 'w') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        os.rename(t, d)
        os.remove(s)
        with open(work + '/copies', 'a') as c: c.write(f'{w} {f}\n')
        with open(work + '/copies') as c: done = sum(1 for _ in c)
        if os.path.exists(f'{ctl}at-{done}'): subprocess.run(['bash', f'{ctl}at-{done}'])
    with open(opts['--log-file'], 'a') as o: o.write(f'2026/12/20 10:00:00 [1] >f+++++++++ {size} {f}\n')
    signal.pthread_sigmask(signal.SIG_UNBLOCK, [signal.SIGTERM])
    n += 1
if bad:
    print('rsync: [sender] read errors mapping: Input/output error (5)', file=sys.stderr)
    sys.exit(23)
STUB
# ctl/frozen-findmnt, ctl/frozen-mkdir: no answer to that while it exists.
cat > "$work/bin/findmnt" <<'STUB'
#!/bin/bash
case "$*" in *"--mountpoint $ARCHIVE_MOUNT") while [ -e "$work/ctl/frozen-findmnt" ]; do echo x >> "$work/ctl/waited"; sleep 0.1; done ;; esac
case "$*" in
  *"--mountpoint $ARCHIVE_MOUNT") [ ! -e "$work/ctl/unmounted" ] ;;
  *"--mountpoint /backingfiles") cat "$work/ctl/store" 2>/dev/null || echo /dev/sda2 ;;
  *) exit 1 ;;
esac
STUB
cat > "$work/bin/mkdir" <<'STUB'
#!/bin/bash
case "$*" in *"$ARCHIVE_MOUNT/.sentryusbtmp/"*) while [ -e "$work/ctl/frozen-mkdir" ]; do echo x >> "$work/ctl/waited"; sleep 0.1; done ;; esac
exec /bin/mkdir "$@"
STUB
# Low voltage, now and all the time.
printf '#!/bin/bash\necho "[%%5d.000001] hwmon hwmon3: Undervoltage detected!"\n' > "$work/bin/dmesg"
printf '#!/bin/bash\necho throttled=0x50005\n' > "$work/bin/vcgencmd"
printf '#!/bin/bash\nexit 0\n' > "$work/bin/umount"
chmod +x "$work/bin/"*
export PATH="$work/bin:$PATH"

export ARCHIVE_MOUNT=$work/archive ARCHIVE_SERVER=192.168.1.57 WIFI_SYSFS=$work/sys
export WIFI_LIVE_SWITCHED_FILE=$work/switched WIFI_LIVE_STATUS_FILE=$work/no-status
export ARCHIVE_PARALLEL_DIR=$work/tmp/archive-parallel ARCHIVE_PARALLEL_LOG=$work/tmp/archive-rsync-cmd.log
export ARCHIVE_DUAL_DIR=$work/tmp/archive-dual ARCHIVE_DUAL_LOG_DIR=$work/tmp ARCHIVE_LINKS_FILE=$work/links.json
export ARCHIVE_TWO_DRIVES_DIR=$work/tmp/archive-two-drives ACTIVE_STORE_FILE=$work/active-store
export ARCHIVE_PARALLEL_MEMINFO=$work/meminfo
echo 'MemAvailable: 4000000 kB' > "$work/meminfo"
# Everything about 5 to 20 times faster than on a Pi.
export ARCHIVE_PARALLEL_MIN_MB=200 ARCHIVE_PARALLEL_CHUNK_BYTES=24000000 ARCHIVE_PARALLEL_POLL=0.3
export ARCHIVE_PARALLEL_SETTLE_MS=300 ARCHIVE_PARALLEL_WINDOW_MS=1100 ARCHIVE_PARALLEL_HOLD_MS=1500
export ARCHIVE_PARALLEL_FAIL_GROUP_SECONDS=1
log() { printf '%s\n' "$*" >> "$work/log"; }
ensure_mountpoint_is_mounted() { :; }
export -f log ensure_mountpoint_is_mounted

# archive-clips.sh and its helpers, with their paths in the temp tree.
for f in cifs_archive/archive-clips.sh cifs_archive/archive-dual-link.sh cifs_archive/archive-parallel.sh archive-two-drives.sh mounted-archive-monitor.sh; do
  sed -e "s#/tmp/archive#$work/tmp/archive#g" -e "s#/tmp/rsynclog#$work/tmp/rsynclog#g" -e "s#/tmp/sentryusb#$work/tmp/sentryusb#g" \
    -e "s#/tmp/snapshots-usb/#$work/snap/#g" -e "s#/tmp/snapshots/#$work/sdcard/#g" \
    -e "s#/root/bin/#$work/real/#g" -e 's#"$grace" -lt 30#"$grace" -lt 1#' -e 's#sleep 5$#sleep 1#' \
    -e 's#timeout -k 1 [0-9]* \(findmnt\|mkdir\)#timeout -k 1 1 \1#' "$root/run/$f" > "$work/real/${f##*/}"
done
printf '#!/bin/bash\n[ ! -e "$work/ctl/unreachable" ]\n' > "$work/real/archive-is-reachable.sh"
chmod +x "$work/real/archive-is-reachable.sh"
# shellcheck source=/dev/null
source "$work/real/mounted-archive-monitor.sh"

# $1 files of 4 MB (sparse), 10 per event folder, on the USB drive, then $2 on
# the SD card.
world() {
  pkill -9 -f "$work/bin/rsync" 2>/dev/null || true
  rm -rf "${work:?}"/{src,snap,sdcard,archive,sys,tmp,ctl,log,copies,rsync-calls,switched,list,links.json,active-store}
  mkdir -p "$work/snap" "$work/sdcard" "$work/archive/.sentryusbtmp" "$work/tmp" "$work/ctl" "$work/sys/class/net/wlan1/statistics" "$work/sys/class/net/lo/statistics"
  echo '0 1000' > "$work/link"
  echo 1000 > "$work/sys/class/net/wlan1/statistics/tx_bytes"
  echo 77 > "$work/sys/class/net/lo/statistics/tx_bytes"
  : > "$work/copies"
  total=$(($1 + ${2:-0}))
  if [ "${2:-0}" != 0 ]; then echo /dev/mmcblk0p3 > "$work/ctl/store"; fi
  python3 - "$work" "$1" "$total" <<'PY'
import os, sys
work, usb, total = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
with open(work + '/list', 'w') as names:
    for i in range(total):
        f = f"SentryClips/2026-12-20 10-{i // 10}/it's clip-{i}.mp4"
        real, link = f"{work}/{'snap' if i < usb else 'sdcard'}/{f}", f'{work}/src/{f}'
        for p in real, link: os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(real, 'w') as o: o.truncate(4000000)
        os.symlink(real, link)
        names.write(f + '\n')
PY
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
all_copied() { sound; [[ $(left) == 0 ]] || fail 'files left'; }
says() { grep -qE "$1" "$work/log" || fail "log: $1"; }
# The number at a time in the last "going on with" line, and in the final one.
search() { sed -nE 's/^Archive: going on with ([0-9]+) at a time .*/\1/p' "$work/log"; }
final() { sed -nE 's/^Archive: copied [0-9]+ files, ([0-9]+) at a time, .*/\1/p' "$work/log"; }
# The numbers chosen depend on measured speeds, and a busy test machine is far
# from exact: such a check has three tries. What concerns the files has not.
tries() {
  local _
  for _ in 1 2 3; do if "$@"; then return 0; fi; done
  fail "$1"
}

# 1. Each worker is slow and the link is fast: up to 24, every file once.
up_to_24() {
  world 1000; prepass
  all_copied; [[ $(by 25) == 0 ]] || fail 'more than 24'
  [[ $(search) -ge 16 && $(final) -ge 16 && $(by 24) -gt 0 ]]
}
tries up_to_24
says '^Archive: going on with [0-9]+ at a time \(MB/s by clips at a time: 1: [0-9.]+, 2: [0-9.]+, 4: [0-9.]+, 8: [0-9.]+, 12: [0-9.]+, 16: [0-9.]+(, 24: [0-9.]+)?\)$'
says '^Archive: copied 1000 files, [0-9]+ at a time, at [0-9.]+ MB/s \(MB/s by clips at a time: 1: '
[[ $(wc -l < "$work/log") == 2 ]] || fail 'two log lines'
! grep -qi voltage "$work/log" || fail 'low voltage'
! grep -qE 'dmesg|vcgencmd|throttled' "$root"/run/cifs_archive/*.sh || fail 'asks for low voltage'
echo 'PASS: slow copies on a fast link: up to 24 at a time, also at low voltage'

#    The setting, and little memory, set the most.
#    A number that is set is used at once and never changed, also for a small list.
world 200; PER=40 ARCHIVE_PARALLEL_CLIPS=7 prepass
all_copied; [[ $(by 7) -gt 0 && $(by 8) == 0 ]] || fail 'not the number that was set'
[[ $(cat "$work/log") == 'Archive: copying 7 at a time (limit: set to 7)'$'\n''Archive: copied 200 files, 7 at a time, at '*' MB/s (limit: set to 7)' ]] || fail 'the log of a set number'
world 300; PER=40 ARCHIVE_PARALLEL_CLIPS=24 prepass
all_copied; [[ $(by 24) -gt 0 && $(by 25) == 0 ]] || fail 'not 24 as set'
world 40; PER=40 ARCHIVE_PARALLEL_CLIPS=4 prepass
all_copied; [[ $(by 4) -gt 0 ]] || fail 'a small list with a set number'
world 20; PER=40 ARCHIVE_PARALLEL_CLIPS=12 prepass
all_copied; [[ $(by 12) -gt 0 && $(by 13) == 0 ]] || fail 'a few clips with a larger set number'
world 3; PER=40 ARCHIVE_PARALLEL_CLIPS=3 prepass
all_copied; [[ $(by 1) == 1 && $(by 2) == 1 && $(by 3) == 1 ]] || fail 'three clips, three at a time'
#    With both drives the number is the total, and the USB drive's clips get all
#    of it once the SD card's are done.
world 200 4; PER=40 ARCHIVE_PARALLEL_CLIPS=6 prepass
all_copied; [[ $(by s1) -gt 0 && $(by 6) -gt 0 && $(by 7) == 0 ]] || fail 'the total with both drives'
world 60 2; PER=40 ARCHIVE_PARALLEL_CLIPS=2 prepass
all_copied; [[ $(by s1) == 2 && $(by 2) -gt 0 && $(by 3) == 0 ]] || fail 'two at a time with both drives'
world 60 60; PER=40 ARCHIVE_PARALLEL_CLIPS=4 prepass
all_copied; [[ $(by s2) -gt 0 && $(by 2) -gt 0 && $(by 5) == 0 ]] || fail 'four at a time with both drives'
#    A failed copy: half as many, then the set number again.
fixed_failure() {
  world 800; echo 40 > "$work/ctl/per"; echo 3 > "$work/ctl/7.fail"; touch "$work/ctl/7.once"
  ARCHIVE_PARALLEL_CLIPS=8 ARCHIVE_PARALLEL_FAIL_RESET_SECONDS=4 prepass
  all_copied; says 'a copy failed .* going on with 4 at a time$'
  [[ $(final) == 8 && $(by 9) == 0 ]]
}
tries fixed_failure
echo 'MemAvailable: 100000 kB' > "$work/meminfo"
little_memory() {
  world 300; PER=40 prepass
  all_copied; [[ $(by 7) == 0 ]] || fail 'more than the memory allows'
  says 'limit: little free memory\)$'
  [[ $(by 6) -gt 0 ]]
}
tries little_memory
world 200; PER=40 ARCHIVE_PARALLEL_CLIPS=12 prepass
all_copied; [[ $(by 6) -gt 0 && $(by 7) == 0 ]] || fail 'a set number with little memory'
echo 'MemAvailable: 4000000 kB' > "$work/meminfo"
echo 'PASS: the setting and little memory limit it'

# 2. Two already fill the link: stays there, but for a try now and then.
a_full_link() {
  world 160; echo 32 > "$work/ctl/total"; prepass
  all_copied; [[ $(search) == 2 && $(final) -le 4 && $(by 4) -lt 50 && $(by 9) == 0 ]]
}
tries a_full_link
echo 'PASS: a full link: no more than needed'

# 3. The link gets faster, or slower, during the run.
a_faster_link() {
  world 900; echo 32 > "$work/ctl/total"; echo 'echo 1000 > "$work/ctl/total"' > "$work/ctl/at-80"; prepass
  all_copied; [[ $(search) == 2 && $(by 12) -gt 0 ]]
}
tries a_faster_link
a_slower_link() {
  world 1100; echo 'echo 90 > "$work/ctl/total"' > "$work/ctl/at-600"; prepass
  all_copied; [[ $(search) -ge 16 && $(final) -le 8 ]]
}
tries a_slower_link
#    Everything stands still for a while: that does not count.
a_short_stall() {
  world 600; echo 'sleep 1.5' > "$work/ctl/at-20"; echo 'sleep 1.5' > "$work/ctl/at-60"; prepass
  all_copied; [[ $(search) -ge 12 ]]
}
tries a_short_stall
echo 'PASS: follows the speed of the link'

# 4. One failed copy (11, 23): its clips go back, fewer at a time, all copied.
one_failure() {
  world 450; echo 40 > "$work/ctl/per"; echo 3 > "$work/ctl/7.fail"; touch "$work/ctl/7.once"; echo $1 > "$work/ctl/7.rc"; prepass
  all_copied
  ! grep -q stopped "$work/log" || fail 'one failure ended the pass'
  grep -qE "^Archive: a copy failed \\(rsync $1: .*Resource temporarily unavailable.*\\); its clips are tried again, going on with 4 at a time$" "$work/log" || return 1
  [[ $(final) -le 4 && $(tail -n 60 "$work/copies" | grep -cE '^([5-9]|1[0-9]|2[0-4]) ') == 0 ]] || fail 'not fewer after a failure'
}
tries one_failure 11
tries one_failure 23
#    A clip that can't be read is not the link's fault: the rest goes on as fast
#    as before, and that clip waits for the usual pass.
a_bad_clip() {
  world 700; head -n 1 "$work/list" > "$work/ctl/bad"; prepass
  sound; [[ $(left) == 1 ]] || fail 'only the bad clip must be left'
  ! grep -q stopped "$work/log" || fail 'one bad clip ended the pass'
  [[ $(grep -c 'a copy failed (rsync 23' "$work/log") == 1 ]] || fail 'the second failure of a clip counts'
  says '^Archive: a clip failed twice \(rsync 23: .*Input/output error \(5\)\) and waits for the usual pass; the others may go up to 24 at a time again$'
  [[ $(final) -ge 12 ]]
}
tries a_bad_clip
#    The share doesn't answer for a while: no failure, also not when it takes
#    longer than the time a check or a new temp folder has.
a_frozen_share() {
  world 500; echo 40 > "$work/ctl/per"; echo "(touch \"\$work/ctl/frozen-$1\"; sleep 4; rm \"\$work/ctl/frozen-$1\") &" > "$work/ctl/at-100"; prepass
  all_copied
  ! grep -qE 'failed|stopped' "$work/log" || fail 'a slow answer counts as a failure'
  [[ -e $work/ctl/waited ]]
}
tries a_frozen_share mkdir
tries a_frozen_share findmnt
#    When it stays that way, the pass ends as after any stall.
world 500; echo 'touch "$work/ctl/frozen-mkdir"' > "$work/ctl/at-90"
ARCHIVE_PARALLEL_STALL_SECONDS=3 prepass
sound; says 'stopped: no progress for [0-9]+ s; going on one at a time$'
#    Later it may be more again.
more_again() {
  world 800; echo 40 > "$work/ctl/per"; echo 3 > "$work/ctl/7.fail"; touch "$work/ctl/7.once"; ARCHIVE_PARALLEL_FAIL_RESET_SECONDS=4 prepass
  all_copied; [[ $(grep -c 'a copy failed' "$work/log") == 1 && $(final) -ge 8 ]]
}
tries more_again
#    Two at the same moment are one failure.
world 150 100; for w in s1 s2; do echo 1 > "$work/ctl/$w.fail"; touch "$work/ctl/$w.once"; done
PER=60 ARCHIVE_PARALLEL_FAIL_GROUP_SECONDS=3 prepass
all_copied; [[ $(grep -c 'a copy failed' "$work/log") == 1 ]] || fail 'two failures at once count twice'
#    Again and again: the pass ends, what is left stays in the source.
world 500; echo 40 > "$work/ctl/per"; for w in 1 2 3 4; do echo 3 > "$work/ctl/$w.fail"; done; prepass
sound; [[ $(left) -gt 100 ]] || fail 'the pass went on after many failures'
says 'stopped: a copy failed \(rsync 11: .*\), for the third time; going on one at a time$'
[[ $(wc -l < "$work/log") -le 4 ]] || fail 'too many log lines'
#    The share went away: never onto the bare mountpoint.
world 300; echo 40 > "$work/ctl/per"; echo 'touch "$work/ctl/unmounted"' > "$work/ctl/at-20"; prepass
sound; [[ $(copied) -lt 120 ]] || fail 'copied on without the share'
says 'stopped: a copy failed \(share not there\); going on one at a time$'
echo 'PASS: a failed copy is tried again with fewer at a time; many end the pass'

# 5. A stall: all copies are ended, also one that ignores TERM.
world 500; echo 'touch "$work/ctl/hang"' > "$work/ctl/at-90"
ARCHIVE_PARALLEL_STALL_SECONDS=2 prepass
sound; [[ $(by 2) -gt 0 ]] || fail 'only one worker stalled'
says 'stopped: no progress for [0-9]+ s; going on one at a time$'
#    A Wi-Fi link switch ends it too.
world 400; echo 'date +%s > "$work/switched"' > "$work/ctl/at-30"; prepass
sound; [[ $(left) -gt 0 ]] || fail 'went on after a link switch'
says 'stopped: the Wi-Fi link switched'
echo 'PASS: a stall or a link switch ends every copy'

# 6. Not used, and the log says why.
refused() {
  prepass
  [[ ! -e $work/rsync-calls && $(left) == "$total" ]] || fail "ran: $1"
  [[ $(cat "$work/log") == "Archive: not copying several clips at a time: $1" ]] || fail "reason: $1"
}
world 40; refused 'only 160 MB to copy'
world 80; TRAVEL_MODE_ACTIVE=1 refused 'Travel Mode is on'
for off in no off 0 1; do world 80; ARCHIVE_PARALLEL_CLIPS=$off refused "turned off (ARCHIVE_PARALLEL_CLIPS=$off)"; done
world 1; truncate -s 900000000 "$(readlink "$work/src/$(cat "$work/list")")"; refused 'only one file to copy'
world 100; date +%s > "$work/switched"; AGO=5 refused 'the Wi-Fi link has just switched'
world 100; touch "$work/ctl/unmounted"; refused 'the share is not mounted'
[[ ! -e $work/archive/SentryClips ]] || fail 'wrote to an unmounted share'
world 60; rm "$work"/src/SentryClips/*/*; prepass; [[ ! -e $work/log ]] || fail 'nothing to copy: nothing to say'
echo 'PASS: the reason when it is not used'

# 7. The SD card: 2 at a time at most, alone or next to the USB drive.
world 0 200; PER=50 prepass
all_copied; [[ $(by 2) -gt 0 && $(by 3) == 0 ]] || fail 'more than two from the SD card'
says 'going on with 2 at a time .*limit: clips on the SD card\)$'
which_drive() { # says "only the SD card's workers copied the SD card's files"
  local f w
  while read -r w f; do
    case $w:$(readlink "$work/all/$f") in s[12]:"$work/sdcard/"*|[0-9]*:"$work/snap/"*) ;; *) fail "worker $w copied $f" ;; esac
  done < "$work/copies"
}
both() { world "$1" "$2"; rm -rf "${work:?}/all"; cp -a "$work/src" "$work/all"; }
both_drives() {
  both 800 100; prepass
  all_copied; which_drive
  [[ $(by s1) -gt 0 && $(by s2) -gt 0 && $(by 23) == 0 ]] || fail 'both drives at once'
  [[ $(by 10) -gt 0 ]]
}
tries both_drives
says '^Archive: copying from both drives at once \(800 files on the USB drive, 100 on the SD card, those 2 at a time\)$'
#    The search starts at 2 from the USB drive, next to those 2.
says '\(MB/s by clips at a time: 4: '
#    A step is judged by all copies: 6% more is enough from 4 to 6, not from 2 to 4.
step() {
  (
    . "$work/real/archive-parallel.sh"
    parallel_waiting() { :; }
    declare -A speeds=()
    steps=(1 2 4 8) i=2 top=3 best=1 mode=up again=no ref=1000 searching=yes alive=4 alive_sd=$1 seen_sd=$1
    from_ms=1000 from_tx=0 now_ms=2000 tx=1060 since_ms=0 settle_ms=0 window_ms=1000
    parallel_tune; echo "$i"
  )
}
[[ $(step 2) == 3 && $(step 0) == 2 ]] || fail 'the bar for a step'
#    One of the SD card's copies fails: tried again, still from there.
both 150 60; echo 60 > "$work/ctl/per"; echo 1 > "$work/ctl/s2.fail"; touch "$work/ctl/s2.once"; prepass
all_copied; which_drive; says 'its clips are tried again'
#    Not both at once (ARCHIVE_TWO_DRIVES=no): 2 for everything.
both 150 50; PER=50 ARCHIVE_TWO_DRIVES=no prepass
all_copied; [[ $(by 2) -gt 0 && $(by 3) == 0 && $(by s1) == 0 ]] || fail 'ARCHIVE_TWO_DRIVES=no'
#    The system's own store is not an SD card.
both 0 300; echo /dev/nvme0n1p3 > "$work/ctl/store"; prepass
all_copied; [[ $(by 3) -gt 0 ]] || fail 'not an SD card'
echo 'PASS: the SD card: 2 at a time, also next to the USB drive'

# 8. In archive-clips.sh: the usual pass copies the rest and decides.
#    Run as archiveloop does.
export ARCHIVE_CONTROL_DIR=$work/control
mkdir -p "$ARCHIVE_CONTROL_DIR"
# shellcheck source=/dev/null
source "$root/run/archive-control.sh"
export PER=100
clips() { archive_run_command bash "$work/real/archive-clips.sh" "$work/src" "$work/list" > /dev/null 2>&1; }
world 300; for w in 1 2 3 4; do echo 3 > "$work/ctl/$w.fail"; done; clips || fail 'archive-clips.sh failed'
all_copied; [[ $(by main) -gt 0 && $(by 1) -gt 0 ]] || fail 'the usual pass did not finish'
world 300; for w in 1 2 3 4 main; do echo 3 > "$work/ctl/$w.fail"; done
if clips; then fail 'the usual pass failed, the run did not'; fi
sound
#    A copy of the dual-link pass is stuck, or failed on this connection.
world 80; mkdir -p "$ARCHIVE_DUAL_DIR"; head -n 5 "$work/list" > "$ARCHIVE_DUAL_DIR/skip"
bash -c "exec -a 'rsync --log-file=$work/tmp/archive-rsync-b.log' sleep 60" & stuck=$!
sleep 0.2; clips || fail 'archive-clips.sh with a skip list'
kill "$stuck"; wait "$stuck" 2>/dev/null || true
[[ $(by main) == 75 && $(left) == 5 ]] || fail 'skipped files must wait, the rest one at a time'
says 'not copying several clips at a time: a copy of the dual-link pass failed or is stuck'
dual() { # a dual-link pass that leaves the state $1 behind
  printf 'dual_link_prepass() { mkdir -p "$ARCHIVE_DUAL_DIR"; %s; }\n' "$1" > "$work/real/archive-dual-link.sh"
}
world 80; dual 'echo 12 > "$ARCHIVE_DUAL_DIR/a.failed"'; clips || fail 'after a failed dual-link copy'
[[ $(by main) == 80 ]] || fail 'ran after a failed dual-link copy'
says 'not copying several clips at a time: a copy of the dual-link pass failed or is stuck'
world 80; dual ':'; clips || fail 'after a dual-link pass'
all_copied; [[ $(by main) == 0 ]] || fail 'must copy what the dual-link pass left'
#    Clips on both drives: this pass copies them, the two-drives pass only when
#    this one is not used.
world 100 40; echo usb > "$ACTIVE_STORE_FILE"; clips || fail 'with clips on both drives'
all_copied; [[ $(by usb) == 0 && $(by sd) == 0 && $(by main) == 0 && $(by s1) -gt 0 ]] || fail 'both drives in one pass'
world 20 20; echo usb > "$ACTIVE_STORE_FILE"; echo 5 > "$work/ctl/sd.fail"
clips || fail 'a small list, with clips on both drives'
all_copied; [[ $(by usb) == 20 && $(by sd) == 5 && $(by main) == 15 ]] || fail 'two drives first, then the usual pass'
#    One at a time is one, with clips on both drives too.
for one in 1 no; do
  world 20 20; echo usb > "$ACTIVE_STORE_FILE"; ARCHIVE_PARALLEL_CLIPS=$one clips || fail 'one at a time'
  all_copied; [[ $(by main) == 40 ]] || fail "more than one at a time ($one)"
done
#    Nor again after the usual pass reconnected the share.
world 80; echo 'date +%s > "$work/switched"' > "$work/ctl/at-30"; clips || fail 'with a link switch'
all_copied
echo 'PASS: with the usual, dual-link and two-drives passes'
unset PER

# 9. The connection monitor kills a dead run, and the user cancels one: no
#    copy or worker is left behind.
gone() {
  for _ in $(seq 40); do pgrep -f "$work/real/archive-clips.sh|$work/bin/rsync" > /dev/null || return 0; sleep 0.25; done
  pgrep -af "$work/" || true
  fail "$1: something still runs"
}
world 600; echo 'touch "$work/ctl/hang"' > "$work/ctl/at-90"; touch "$work/ctl/unreachable"
rc=0; ARCHIVE_STALL_GRACE_SECONDS=3 clips || rc=$?
[[ $rc != 0 ]] || fail 'a killed run must fail'
gone 'monitor'; sound; says 'connection dead'
[[ $(by main) == 0 ]] || fail 'copied on after the kill'
archive_cycle_begin
world 600; echo 'touch "$ARCHIVE_CONTROL_DIR/archive-cycle-cancel-$ARCHIVE_CYCLE_ID"' > "$work/ctl/at-90"
rc=0; clips || rc=$?
[[ $rc == 125 ]] || fail "cancel: $rc"
gone 'cancel'; sound; [[ $(left) -gt 100 ]] || fail 'went on after the cancel'
archive_cycle_end || true
#    Only the script itself is killed: the workers notice.
world 600; bash "$work/real/archive-clips.sh" "$work/src" "$work/list" > /dev/null 2>&1 & script=$!
sleep 4; [[ $(copied) -gt 0 ]] || fail 'not started'
kill -9 "$script"; wait "$script" 2>/dev/null || true
for _ in $(seq 40); do running || break; sleep 0.25; done
sound; [[ $(left) -gt 0 ]] || fail 'workers went on alone'
pkill -9 -f "$work/real/archive-clips.sh" 2>/dev/null || true
echo 'PASS: no copy outlives a kill or a cancel'

# 10. The real rsync, with several workers, and the power cut at any moment:
#     what is on the share under its own name is complete, and the next run
#     (with the source as it was: the removals are only in RAM) copies all.
if [ -n "$rsync_real" ]; then
  mv "$work/bin/rsync" "$work/bin/rsync.fake"
  printf '#!/bin/bash\nexec "%s" --bwlimit="${BWLIMIT:-0}" "$@"\n' "$rsync_real" > "$work/bin/rsync"
  chmod +x "$work/bin/rsync"
  world 0
  total=120
  mkdir -p "$work/src"
  for ((i = 0; i < total; i++)); do
    f="SavedClips/event $((i / 7))/c$i.mp4"; mkdir -p "$work/snap/${f%/*}" "$work/src/${f%/*}"
    head -c 2000000 /dev/urandom > "$work/snap/$f"; ln -s "$work/snap/$f" "$work/src/$f"; echo "$f" >> "$work/list"
  done
  echo 'missing/gone.mp4' >> "$work/list"
  cp -a "$work/src" "$work/before"
  # Ever faster, so that each worker seems to pay off.
  ( t=1 k=100000; while :; do t=$((t + k)) k=$((k * 5 / 4 < 100000000 ? k * 5 / 4 : k)); echo $t > "$work/tx.new"; mv "$work/tx.new" "$work/sys/class/net/wlan1/statistics/tx_bytes"; sleep 0.05; done ) & ticker=$!
  export ARCHIVE_PARALLEL_CHUNK_BYTES=6000000 ARCHIVE_PARALLEL_SETTLE_MS=0 ARCHIVE_PARALLEL_WINDOW_MS=100 ARCHIVE_PARALLEL_POLL=0.1
  complete() {
    (cd "$work/archive" && find . -name .sentryusbtmp -prune -o -type f -exec cmp -- {} "$work/snap/{}" \;) || fail 'contents differ'
  }
  leftovers=0
  for wait in 0.7 1.1 1.5 1.9 2.3; do
    BWLIMIT=4000 setsid bash "$work/real/archive-clips.sh" "$work/src" "$work/list" > /dev/null 2>&1 & script=$!
    sleep "$wait"
    kill -9 -- "-$script" 2>/dev/null || true
    wait "$script" 2>/dev/null || true
    [ -z "$(find "$work/archive/.sentryusbtmp" -type f)" ] || leftovers=$((leftovers + 1))
    complete
    while IFS= read -r f; do
      [ -L "$work/src/$f" ] || [ -e "$work/archive/$f" ] || [[ $f == missing/* ]] || fail "lost: $f"
    done < "$work/list"
    rm -rf "${work:?}/src"; cp -a "$work/before" "$work/src"
  done
  [[ $leftovers -gt 0 ]] || fail 'no copy was cut in the middle'
  clips || fail 'the run after a power cut'
  [[ $(left) == 0 ]] || fail 'real rsync left files'
  complete
  [[ $(find "$work/archive" -type f | wc -l) == "$total" ]] || fail 'other files on the share'
  # And without a cut before.
  rm -rf "${work:?}/src" "${work:?}/archive"; cp -a "$work/before" "$work/src"; mkdir -p "$work/archive/.sentryusbtmp"; rm -f "$work/log" "$ARCHIVE_PARALLEL_LOG"
  BWLIMIT=10000 prepass
  kill "$ticker"; wait "$ticker" 2>/dev/null || true
  [[ $(left) == 0 ]] || fail 'real rsync left files'
  complete
  [[ $(find "$work/archive" -type f | wc -l) == "$total" ]] || fail 'other files on the share'
  says 'copied 120 files, [0-9]+ at a time'
  mv "$work/bin/rsync.fake" "$work/bin/rsync"
  echo 'PASS: the real rsync, and a power cut at any moment'
fi

# 11. The same rsync options as the usual pass, and the setup's copy of
#     archive-clips.sh in step.
opts() { grep -A3 'nice -n19 rsync -avhRL' "$1" | grep -oE -- '--[a-z-]+[a-z]' | grep -vE 'files-from|stats' | sort -u; }
diff <(opts "$root/run/cifs_archive/archive-parallel.sh") <(opts "$root/run/cifs_archive/archive-clips.sh") || fail 'options differ'
diff <(sed -n "/<<'CIFSCLIPS_EOF'/,/^CIFSCLIPS_EOF/p" "$root/setup/pi/apply-runtime-patches.sh" | sed '1d;$d') "$root/run/cifs_archive/archive-clips.sh" || fail 'the copy in apply-runtime-patches.sh differs'
echo 'archive-parallel tests passed'
