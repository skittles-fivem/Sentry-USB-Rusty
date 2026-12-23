#!/usr/bin/env bash
# The snapshot scripts as shipped in run/ (an update installs exactly these in
# /root/bin) and the store asked for: --store=usb, a USB snapshot's path, and
# no argument while the car is on the USB drive go to the sentryusb program
# with every argument; the SD drive is never touched for them. What they can't
# handle fails, never exit 0. The SD drive's own runs stay with the scripts.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail () { echo "FAIL: $*" >&2; exit 1; }

snaps=$work/snapshots
autofs=$work/autofs
farm=$work/mutable/TeslaCam
mkdir -p "$snaps" "$autofs" "$work/bin" "$farm/RecentClips/2026-10-30" "$farm/SavedClips/evt"
: > "$work/mutable/.recentclips_events_purged"
: > "$work/cam_disk.bin"
# The USB store's own paths stay as they are; the SD ones go to the fixture.
paths () {
  sed -e "s@/backingfiles-usb@%USB%@g" -e "s@/tmp/snapshots-usb@%USBAUTO%@g" \
      -e "s@/backingfiles@$work@g" -e "s@/tmp/snapshots@$autofs@g" -e "s@/mutable@$work/mutable@g" \
      -e "s@/root/bin@$work/bin@g" -e "s@/tmp/\.sentryusb-@$work/.sentryusb-@g" \
      -e "s@/opt/sentryusb/sentryusb@$work/opt/sentryusb@g" -e "s@/run/sentryusb/active-store@$work/active-store@g" \
      -e "s@%USB%@/backingfiles-usb@g" -e "s@%USBAUTO%@/tmp/snapshots-usb@g"
}
for s in make_snapshot.sh release_snapshot.sh manage_free_space.sh
do
  paths < "$root/run/$s" > "$work/bin/$s"
  chmod +x "$work/bin/$s"
done
stub () { printf '#!/bin/bash\n%s\n' "$2" > "$work/bin/$1"; chmod +x "$work/bin/$1"; }
stub ionice 'while [[ ${1:-} == -* ]]; do [[ $1 == -p ]] && exit 0; shift 2; done; exec "$@"'
stub cp 'args=(); for a; do [[ $a == --reflink=* ]] || args+=("$a"); done; echo "cp ${args[*]}" >> "$CALLS"; exec /bin/cp "${args[@]}"'
stub fsck 'echo "fsck $*" >> "$CALLS"'
stub systemctl 'exit 0'
stub losetup 'exit 0'
stub umount 'exit 0'
stub findmnt 'exit 1'
# The program: what it was called with, and the exit status asked for.
stub fake-sentryusb 'printf "sentryusb FLOCKED=%s:" "${FLOCKED:-}" >> "$CALLS"; printf " %s" "$@" >> "$CALLS"; echo >> "$CALLS"; exit "${FAKE_EXIT:-0}"'
mkdir "$work/opt"
cp "$work/bin/fake-sentryusb" "$work/opt/sentryusb"
export PATH=$work/bin:$PATH CALLS=$work/calls LOG_FILE=$work/log LOG=$work/log
log () { echo "$*" >> "$LOG"; }
losetup_find_show () { echo /dev/fakeloop; }
export -f log losetup_find_show
unset FLOCKED SENTRYUSB_BINARY ACTIVE_STORE_FILE || true

run () {  # EXPECTED_STATUS SCRIPT ARG...: run it, and that is how it ends
  local want=$1 rc=0
  shift
  : > "$CALLS"
  "$work/bin/$1" "${@:2}" > "$work/out" 2>&1 || rc=$?
  [ "$rc" = "$want" ] || fail "$* ended with $rc, not $want: $(cat "$work/out")"
}
called () { [ "$(cat "$CALLS")" = "$1" ] || fail "called: $(cat "$CALLS"), wanted: $1"; }
no_sd_snapshot () { [ -z "$(ls -A "$snaps")" ] || fail "the SD drive was used: $(ls "$snaps")"; }

# ── The USB drive ──
run 0 make_snapshot.sh --store=usb nofsck
called "sentryusb FLOCKED=: snapshot make --store=usb --store=usb nofsck"
run 0 make_snapshot.sh nofsck --store usb
called "sentryusb FLOCKED=: snapshot make --store=usb nofsck --store usb"
# Clips refresh holds the lock and says so; the program reads the same word.
FLOCKED=$work/bin/make_snapshot.sh run 0 make_snapshot.sh --store=usb
called "sentryusb FLOCKED=$work/bin/make_snapshot.sh: snapshot make --store=usb --store=usb"
run 0 manage_free_space.sh --store=usb 12345
called "sentryusb FLOCKED=: space manage --store=usb 12345"
for name in /backingfiles-usb/snapshots/snap-000007 usb/snap-000007
do
  run 0 release_snapshot.sh "$name"
  called "sentryusb FLOCKED=: snapshot release usb/snap-000007"
done
# No store named: the drive the car is on (archiveloop's hourly snapshot).
echo usb > "$work/active-store"
run 0 make_snapshot.sh
called "sentryusb FLOCKED=: snapshot make --store=usb"
# The program's failure is the script's.
FAKE_EXIT=1 run 1 make_snapshot.sh --store=usb nofsck
FAKE_EXIT=75 run 75 manage_free_space.sh --store=usb 12345
FAKE_EXIT=1 run 1 release_snapshot.sh usb/snap-000007
# No program at all.
rm "$work/opt/sentryusb"
PATH=$work/bin:/usr/bin:/bin run 127 make_snapshot.sh --store=usb nofsck
PATH=$work/bin:/usr/bin:/bin run 127 manage_free_space.sh --store=usb 12345
PATH=$work/bin:/usr/bin:/bin run 127 release_snapshot.sh /backingfiles-usb/snapshots/snap-000007
# A store or option nobody knows.
run 2 make_snapshot.sh --store=tape nofsck
run 2 make_snapshot.sh --store=
run 2 make_snapshot.sh --store
run 2 make_snapshot.sh --stroe=usb
run 2 manage_free_space.sh --store=tape 12345
run 1 release_snapshot.sh something
no_sd_snapshot
rm "$work/active-store"

# ── The SD drive, with the script's own lock ──
clip () {  # SNAP NAME
  mkdir -p "$autofs/$1/TeslaCam/RecentClips"
  echo data > "$autofs/$1/TeslaCam/RecentClips/$2"
}
clip snap-000000 2026-10-30_20-00-00-front.mp4
run 0 make_snapshot.sh
[ -e "$snaps/snap-000000/snap.bin.toc" ] || fail "no SD snapshot: $(cat "$LOG")"
grep -q '^fsck ' "$CALLS" || fail "the default run did not check the copy"
[ ! -e "$snaps/snap-000000/fallback" ] || fail "marked as fallback without the mode"
grep -q sentryusb "$CALLS" && fail "the SD drive went to the program"
clip snap-000001 2026-10-30_20-01-00-front.mp4
run 0 make_snapshot.sh nofsck
grep -q '^fsck ' "$CALLS" && fail "nofsck checked the copy"
[ -e "$snaps/snap-000001/snap.bin.toc" ] || fail "no second SD snapshot"
# Removable mode with the car on the SD drive: a fallback snapshot.
echo sd > "$work/active-store"
clip snap-000002 2026-10-30_20-02-00-front.mp4
run 0 make_snapshot.sh
[ -e "$snaps/snap-000002/fallback" ] || fail "SD snapshot in removable mode not marked"
# The SD drive while the car is on the USB one; identical to the last: that
# one gets the mark.
echo usb > "$work/active-store"
rm "$snaps/snap-000002/fallback"
clip snap-000003 2026-10-30_20-02-00-front.mp4
touch -r "$autofs/snap-000002/TeslaCam/RecentClips/"*.mp4 "$autofs/snap-000003/TeslaCam/RecentClips/"*.mp4
run 0 make_snapshot.sh --store=sd --fallback nofsck
[ ! -e "$snaps/snap-000003" ] || fail "an identical snapshot was kept"
[ -e "$snaps/snap-000002/fallback" ] || fail "the newest SD snapshot was not marked"
grep -q '^fsck ' "$CALLS" && fail "nofsck after --store checked the copy"

# Releasing an SD snapshot leaves the links into the USB drive's snapshot of
# the same number alone.
mkdir -p "$farm/SavedClips/evt"
ln -sfn "/backingfiles-usb/snapshots/snap-000001/mnt/TeslaCam/SavedClips/evt/a.mp4" "$farm/SavedClips/evt/a.mp4"
ln -sfn "/tmp/snapshots-usb/snap-000001/TeslaCam/SavedClips/evt/b.mp4" "$farm/SavedClips/evt/b.mp4"
[ -L "$farm/RecentClips/2026-10-30/2026-10-30_20-01-00-front.mp4" ] || fail "no link into the SD snapshot"
run 0 release_snapshot.sh "$snaps/snap-000001"
[ ! -e "$snaps/snap-000001" ] || fail "not released"
[ -L "$farm/SavedClips/evt/a.mp4" ] && [ -L "$farm/SavedClips/evt/b.mp4" ] || fail "USB links removed with an SD snapshot"
[ ! -L "$farm/RecentClips/2026-10-30/2026-10-30_20-01-00-front.mp4" ] || fail "SD link left"

# The SD cleanup named explicitly: the same as without a name.
run 0 manage_free_space.sh --store=sd 1
run 0 manage_free_space.sh 1
grep -q sentryusb "$CALLS" && fail "the SD cleanup went to the program"

echo "snapshot-scripts-store tests passed"
