#!/bin/bash
# clean_cam_mount (run/archiveloop): one traversal deletes the files fsck
# recovered and short recordings (same files as the two old finds), and the
# boot clean trims only when no trim succeeded in the last 24 h; freespace
# cleans always trim, and every successful cam trim refreshes the stamp.
# shellcheck disable=SC2016,SC2317,SC2034
set -euo pipefail

script=${1:-run/archiveloop}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script"
}
for fn in clean_cam_mount cam_trim_due trim_free_space; do
  src=$(extract "$fn")
  [ -n "$src" ] || { echo "$fn not found in $script" >&2; exit 1; }
  eval "$src"
done
real_trim=$(declare -f trim_free_space)

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
logs=""
log() { logs+="$*"$'\n'; }

CAM_MOUNT="$work/cam"
CAM_CLEANUP_PENDING="$work/pending"
CAM_CLEANUP_DEFERRED="$work/deferred"
CAM_TRIM_STAMP="$work/trim_stamp"
LOG_FILE="$work/log"
ARCHIVE_ALL_STAGES_OK=1
archive_cancel_requested() { return 1; }
ensure_cam_file_is_mounted() { :; }
unmount_cam_file() { :; }
clean_empty_cam_directories() { :; }
clear_cam_cleanup_pending() { :; }
finds=0
archive_run_command() {
  [ "$1" != find ] || { finds=$((finds + 1)); printf '%s\n' "$*" >> "$work/find_args"; }
  "$@"
}
trims=0
trim_free_space() { trims=$((trims + 1)); }

fixture() {
  rm -rf "$CAM_MOUNT"
  mkdir -p "$CAM_MOUNT/TeslaCam/RecentClips" "$CAM_MOUNT/LOST+FOUND"
  : > "$CAM_MOUNT/FSCK0000.REC"
  : > "$CAM_MOUNT/TeslaCam/RecentClips/clip~1.MP4"
  head -c 1000 /dev/zero > "$CAM_MOUNT/TeslaCam/RecentClips/short-front.mp4"
  head -c 200000 /dev/zero > "$CAM_MOUNT/TeslaCam/RecentClips/long-front.mp4"
  head -c 10 /dev/zero > "$CAM_MOUNT/TeslaCam/RecentClips/event.json"
  : > "$CAM_MOUNT/TeslaCam/RecentClips/small.MP4"   # upper-case, no ~N: kept as before
  mkdir -p "$CAM_MOUNT/TeslaCam/FSCK0001.REC"      # a directory: kept as before
  : > "$work/find_args"
  finds=0
  trims=0
}

# One traversal deletes exactly the same files as before.
fixture
clean_cam_mount boot
[ "$finds" = 1 ] || fail "expected one find traversal, got $finds"
for gone in FSCK0000.REC TeslaCam/RecentClips/clip~1.MP4 TeslaCam/RecentClips/short-front.mp4 LOST+FOUND; do
  [ ! -e "$CAM_MOUNT/$gone" ] || fail "$gone should be deleted"
done
for kept in TeslaCam/RecentClips/long-front.mp4 TeslaCam/RecentClips/event.json TeslaCam/RecentClips/small.MP4 TeslaCam/FSCK0001.REC; do
  [ -e "$CAM_MOUNT/$kept" ] || fail "$kept should be kept"
done
grep -qF -- "-type f ( -name FSCK*.REC -o -name *~[0-9].MP4 -o ( -name *.mp4 -size -100000c ) ) -delete" "$work/find_args" ||
  fail "unexpected find arguments: $(cat "$work/find_args")"
[ "$ARCHIVE_ALL_STAGES_OK" = 1 ] || fail "a successful clean cleared ARCHIVE_ALL_STAGES_OK"

# A failing find still marks the stage failed.
fixture
archive_run_command() { [ "$1" != find ] || return 1; "$@"; }
clean_cam_mount boot
[ "$ARCHIVE_ALL_STAGES_OK" = 0 ] || fail "failed find did not clear ARCHIVE_ALL_STAGES_OK"
ARCHIVE_ALL_STAGES_OK=1
archive_run_command() {
  [ "$1" != find ] || { finds=$((finds + 1)); printf '%s\n' "$*" >> "$work/find_args"; }
  "$@"
}

# Boot trim: missing stamp trims; fresh stamp skips; stale or far-future stamp trims.
rm -f "$CAM_TRIM_STAMP"
fixture; clean_cam_mount boot
[ "$trims" = 1 ] || fail "boot without a stamp must trim"
touch "$CAM_TRIM_STAMP"
fixture; clean_cam_mount boot
[ "$trims" = 0 ] || fail "boot with a fresh stamp must not trim"
[[ $logs == *'skipping boot trim'* ]] || fail "boot trim skip not logged"
touch -d '25 hours ago' "$CAM_TRIM_STAMP"
fixture; clean_cam_mount boot
[ "$trims" = 1 ] || fail "boot with a stale stamp must trim"
# A stamp a few hours ahead (clock restored from an older checkpoint on a
# Pi without an RTC) counts as a recent trim.
touch -d '3 hours' "$CAM_TRIM_STAMP"
fixture; clean_cam_mount boot
[ "$trims" = 0 ] || fail "boot with a stamp a few hours ahead must not trim"
touch -d '47 hours' "$CAM_TRIM_STAMP"
fixture; clean_cam_mount boot
[ "$trims" = 0 ] || fail "boot with a stamp under 2 days ahead must not trim"
touch -d '3 days' "$CAM_TRIM_STAMP"
fixture; clean_cam_mount boot
[ "$trims" = 1 ] || fail "boot with a stamp far in the future must trim"

# freespace always trims.
touch "$CAM_TRIM_STAMP"
: > "$CAM_CLEANUP_PENDING"   # bypass the 5-minute throttle
fixture; clean_cam_mount freespace
[ "$trims" = 1 ] || fail "freespace must always trim"
rm -f "$CAM_CLEANUP_PENDING"

# A successful cam trim touches the stamp; a failed one or another mount doesn't.
eval "$real_trim"
findmnt() { echo "$1 /dev/loop9 vfat rw"; }
losetup() { echo /backingfiles/cam_disk.bin; }
filefrag() { echo "x: 3 extents"; }
fstrim() { return "$fstrim_rc"; }
rm -f "$CAM_TRIM_STAMP"
fstrim_rc=1; trim_free_space "$CAM_MOUNT"
[ ! -e "$CAM_TRIM_STAMP" ] || fail "a failed trim touched the stamp"
fstrim_rc=0; trim_free_space "$work/music"
[ ! -e "$CAM_TRIM_STAMP" ] || fail "a music trim touched the cam stamp"
fstrim_rc=0; trim_free_space "$CAM_MOUNT"
[ -e "$CAM_TRIM_STAMP" ] || fail "a successful cam trim did not touch the stamp"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop boot clean tests passed"
