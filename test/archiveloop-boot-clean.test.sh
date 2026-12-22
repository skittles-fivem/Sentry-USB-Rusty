#!/bin/bash
# clean_cam_mount (run/archiveloop): one traversal deletes the files fsck
# recovered and short recordings (same files as the two old finds), and the
# boot clean trims only when no trim succeeded in the last 24 h; freespace
# cleans always trim, and every successful cam trim refreshes the stamp.
# The boot trim skips the logging-only filefrag extent counts. At boot the
# connect's two media syncs run inside the clean's single cam mount.
# shellcheck disable=SC2016,SC2317,SC2034
set -euo pipefail

script=${1:-run/archiveloop}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# The car-drive stores with only the SD one, as without a removable USB drive.
# shellcheck source=run/stores.sh
STORES_RUN_DIR="$work/no-stores" SD_STORE_ROOT="$work" SD_AUTOFS_ROOT="/tmp/snapshots" USB_STORE_ROOT="$work/no-usb"
source "$(dirname "$0")/../run/stores.sh"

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
CAM_SNAPSHOT_OWED="$work/snapshot-owed"
CAM_TRIM_STAMP="$work/trim_stamp"
LOG_FILE="$work/log"
ARCHIVE_ALL_STAGES_OK=1
archive_cancel_requested() { return 1; }
removable_mode() { return 1; }
archive_stop_requested() { archive_cancel_requested; }
# The clean runs with the gadget lock held.
GADGET_LOCK_HELD=1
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

# freespace deletes oldest first across the whole drive, also when the list
# is longer than one xargs command line (about 2,000 clips here): files are
# made alternately in two folders, so any per-batch sort mixes the ages. The
# free space is "enough" once half of them are gone; those must be the oldest.
rm -rf "$CAM_MOUNT"
mkdir -p "$CAM_MOUNT/TeslaCam/SentryClips/2026-12-01_10-00-00" "$CAM_MOUNT/TeslaCam/SavedClips/2026-12-01_10-00-00"
for ((i = 0; i < 1000; i++)); do
  printf -v n %05d "$i"
  for d in SentryClips SavedClips; do
    : > "$CAM_MOUNT/TeslaCam/$d/2026-12-01_10-00-00/2026-12-01_10-00-00-clip-$n-front.json"
  done
done
(cd "$CAM_MOUNT" && find . -type f -printf '%C@ %P\n') > "$work/ctimes"
# The delete loop's look at the free space, before each clip.
python3() {
  [ "$1" = -c ] || { command python3 "$@"; return; }
  local code=$2; shift 2
  command python3 -c '
import os
class Fs: f_frsize = 1
looks = 0
def statvfs(path):
    global looks
    looks += 1
    stop = os.environ.get("STOP_AFTER")
    if stop and looks == int(stop): open(os.environ["STOP_FILE"], "w").write("sd 7\n")
    Fs.f_bfree = 30000000000 if looks > 1000 else 0
    return Fs
os.statvfs = statvfs
'"$code" "$@"
}
: > "$CAM_CLEANUP_PENDING"
clean_cam_mount freespace
deleted_max=0 kept_min='' kept=0
while IFS=' ' read -r t p; do
  if [ -e "$CAM_MOUNT/$p" ]; then
    kept=$((kept + 1))
    if [ -z "$kept_min" ] || awk -v a="$t" -v b="$kept_min" 'BEGIN { exit !(a < b) }'; then kept_min=$t; fi
  elif awk -v a="$t" -v b="$deleted_max" 'BEGIN { exit !(a > b) }'; then
    deleted_max=$t
  fi
done < "$work/ctimes"
[ "$kept" = 1000 ] || fail "freespace kept $kept of 2000 files, expected 1000"
awk -v a="$deleted_max" -v b="$kept_min" 'BEGIN { exit !(a <= b) }' ||
  fail "freespace deleted a newer file ($deleted_max) before an older one ($kept_min)"
# A skip by the user, or the car's move to the SD drive, stops it right there.
left() { find "$CAM_MOUNT" -type f | wc -l; }
ARCHIVE_CONTROL_DIR="$work" ARCHIVE_CYCLE_ID=c1 STOP_AFTER=10 STOP_FILE="$work/archive-cycle-cancel-c1"
export STOP_AFTER STOP_FILE
clean_cam_mount freespace
[ "$(left)" = 991 ] || fail "deleted on after the user's skip: $(left) of 1000 left"
rm -f "$STOP_FILE"
STOP_FILE="$work/switch-request" DRIVE_SWITCH_REQUEST="$work/switch-request"
: > "$CAM_CLEANUP_PENDING"
removable_mode() { return 0; }
cam_cleanup_owed() { return 0; }
clean_cam_mount freespace
[ "$(left)" = 982 ] || fail "deleted on while the car waited for the SD drive: $(left) of 991 left"
removable_mode() { return 1; }
unset -f python3 cam_cleanup_owed
unset ARCHIVE_CYCLE_ID STOP_AFTER STOP_FILE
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

# filefrag (the extent counts) runs on normal trims, never on the boot one.
filefrag() { echo x >> "$work/filefrag_calls"; echo "x: 3 extents"; }
rm -f "$work/filefrag_calls"; logs=""
trim_free_space "$CAM_MOUNT"
[ "$(wc -l < "$work/filefrag_calls")" = 2 ] || fail "a normal trim must log both extent counts"
[[ $logs == *'which has 3 extents'* ]] || fail "normal trim lost its extent log"
rm -f "$work/filefrag_calls"; logs=""
BOOT_SINGLE_CHECK=1 trim_free_space "$CAM_MOUNT"
[ ! -e "$work/filefrag_calls" ] || fail "the boot trim ran filefrag"
[[ $logs == *'Trim complete'* ]] || fail "boot trim completion not logged"
BOOT_SINGLE_CHECK=0

# --- Boot media syncs inside the clean's single mount ------------------------
for fn in boot_clean_and_connect_locked clean_and_connect_locked clean_cam_after_archive connect_usb_drives_to_host_locked \
  sync_user_media_to_cam sync_user_media_to_cam_mounted sync_disk_media_to_host \
  sync_disk_media_to_host_mounted boot_sync_media_mounted unmount_mount_point \
  unmount_cam_file release_www_media_mounts path_is_mounted drive_images_attached \
  www_media_hold www_media_unhold www_media_mounted log_mount_holders lock_chime_request \
  lock_chime_randomize record_gadget_bound wait_out_min_bound_time; do
  src=$(extract "$fn")
  [ -n "$src" ] || { echo "$fn not found in $script" >&2; exit 1; }
  src=${src//\/root\/bin\/disable_gadget.sh/test_disable_gadget}
  src=${src//\/root\/bin\/enable_gadget.sh/test_enable_gadget}
  src=${src//\/backingfiles\/cam_disk.bin/$work/cam_disk.bin}
  eval "$src"
done
: > "$work/cam_disk.bin"
USB_GADGET_DIR="$work/no-gadget"
WWW_MEDIA_FS="$work/fs"
PROC_MOUNTS="$work/mounts"; : > "$PROC_MOUNTS"
WWW_MEDIA_HOLD="$work/media-held"
WWW_MEDIA_UMOUNT_TRIES=5
GADGET_BOUND_STAMP="$work/bound-uptime"
GADGET_MIN_BOUND_SECONDS=5
CAM_MEDIA_SYNC_STAMP="$work/media_stamp"
EXFAT_RECLAIM_STAMP="$work/reclaim_stamp"
touch "$CAM_TRIM_STAMP"   # no trim: not what this part is about
bump() { echo x >> "$work/$1"; }
count() { [ -e "$work/$1" ] && wc -l < "$work/$1" | tr -d ' ' || echo 0; }
status_led_archive() { :; }
clear_archive_status() { :; }
usb_storage_ready() { return 0; }
usb_gadget_is_active() { return 0; }
has_cam_disk() { return 0; }
boot_mark() { :; }
recover_one_snapshot_toc() { :; }
sleep() { :; }
losetup() { :; }
test_disable_gadget() { bump disable; }
test_enable_gadget() { bump enable; }
fix_errors_in_images() { bump fsck; }
clear_stale_media_opts_caches() { bump opts; }
record_cam_media_sync_success() { bump record; }
ensure_cam_file_is_mounted() { bump mount; IMAGES_CHECKED_GADGET_DOWN=1; }
ensure_mountpoint_is_mounted() { bump mount; }
umount_rc=0
umount() { bump umount; case "$*" in *-l*) return 0 ;; *) return "$umount_rc" ;; esac; }
user_sync_rc=0
sync_disk_media_to_host_mounted() { bump reverse_sync; }
sync_user_media_to_cam_mounted() { bump user_sync; return "$user_sync_rc"; }
curl_rc=0
curl() { bump curl; return "$curl_rc"; }
reset_boot() {
  rm -f "$work"/{disable,enable,fsck,opts,record,mount,umount,reverse_sync,user_sync,curl,curl_fd209}
  rm -f "$WWW_MEDIA_HOLD" "$GADGET_BOUND_STAMP"
  umount_rc=0 user_sync_rc=0 curl_rc=0 logs="" LOCK_CHIME_PID="" BOOT_MEDIA_SYNCED=0
  rm -f "$CAM_CLEANUP_PENDING" "$CAM_CLEANUP_DEFERRED"
}

# Boot: one mount/umount pair of the cam drive for the clean and both syncs.
reset_boot
boot_clean_and_connect_locked boot || fail "boot clean+connect failed"
[ "$(count mount)" = 1 ] && [ "$(count umount)" = 1 ] ||
  fail "boot: expected 1 cam mount/umount pair, got $(count mount)/$(count umount)"
[ "$(count reverse_sync)" = 1 ] && [ "$(count user_sync)" = 1 ] || fail "boot: each sync must run once"
[ "$(count curl)" = 1 ] || fail "boot: expected one lock-chime request, got $(count curl)"
[ "$(count record)" = 1 ] || fail "boot: the synced inventory was not recorded once"
[ "$(count opts)" = 1 ] || fail "boot: stale media caches not cleared after the unmount"
[ "$(count enable)" = 1 ] || fail "boot: drive not presented"
[[ $logs == *'already synced by the clean'* ]] || fail "boot: connect did not reuse the boot sync"
[ "${BOOT_MEDIA_SYNCED:-0}" = 0 ] || fail "boot: BOOT_MEDIA_SYNCED outlived the connect"
# Order: reverse sync, then the chime wait, then the forward sync.
[[ $logs == *'Reverse-syncing disk media'*'Syncing user media to cam drive'* ]] || fail "boot: sync order wrong"

# After an archive without a music sync: the same single check and mount.
gadget_up=1
usb_gadget_is_active() { [ "$gadget_up" = 1 ]; }
test_disable_gadget() { bump disable; gadget_up=0; }
test_enable_gadget() { bump enable; gadget_up=1; }
ensure_cam_file_is_mounted() { bump mount; gadget_up=0; IMAGES_CHECKED_GADGET_DOWN=1; }
with_gadget_lock() { bump lock; "$@"; }
drive_down_work() { "$@"; }
music_sync_possible() { return 1; }
reachable=1
archive_is_reachable() { [ "$reachable" = 1 ]; }
rm -f "$work/lock"
reset_boot
: > "$CAM_CLEANUP_PENDING"
clean_cam_after_archive || fail "clean+connect after an archive failed"
[ "$(count mount)/$(count umount)/$(count fsck)/$(count enable)/$(count lock)" = 1/1/0/1/1 ] ||
  fail "after an archive: mount/umount/2nd check/enable/lock $(count mount)/$(count umount)/$(count fsck)/$(count enable)/$(count lock)"
[ "$(count user_sync)/$(count curl)/$(count record)" = 1/1/1 ] || fail "after an archive: media syncs"
[ "${BOOT_SINGLE_CHECK:-0}" = 0 ] || fail "BOOT_SINGLE_CHECK outlived the clean"
# A clean that fails still ends in a connect, with its own check and syncs.
reset_boot
: > "$CAM_CLEANUP_PENDING"
eval "saved_$(declare -f ensure_cam_file_is_mounted)"
ensure_cam_file_is_mounted() { gadget_up=0; IMAGES_CHECKED_GADGET_DOWN=0; return 1; }
clean_cam_after_archive && fail "a failed clean counts as done"
[ "$(count enable)/$(count fsck)/$(count user_sync)" = 1/1/1 ] ||
  fail "after a failed clean: enable/fsck/sync $(count enable)/$(count fsck)/$(count user_sync)"
# Nothing was taken from the car (deferred cleanup): its drive is left alone.
reset_boot
: > "$CAM_CLEANUP_DEFERRED"
clean_cam_after_archive || fail "a deferred cleanup counts as a failure"
[ "$(count disable)/$(count enable)" = 0/0 ] || fail "the car's drive was cycled for nothing"
# A music sync follows: the connect is left to it.
eval "$(declare -f saved_ensure_cam_file_is_mounted | sed '1s/saved_//')"
reset_boot
: > "$CAM_CLEANUP_PENDING"
music_sync_possible() { return 0; }
music_sync_due() { return 0; }
clean_cam_after_archive || fail "clean before a music sync failed"
[ "$(count mount)/$(count enable)" = 1/0 ] || fail "the car got its drive for a moment before the music sync"
# The car left while the music share was listed: it keeps its drive, and the
# cleanup stays owed.
reset_boot
gadget_up=1
: > "$CAM_CLEANUP_PENDING"
music_sync_due() { reachable=0; return 0; }
clean_cam_after_archive && fail "a skipped cleanup counts as done"
[ "$(count mount)/$(count disable)" = 0/0 ] && [ "$gadget_up" = 1 ] || fail "the drive was taken from a car that left"
[ -e "$CAM_CLEANUP_PENDING" ] || fail "the skipped cleanup is not owed any more"
reachable=1
usb_gadget_is_active() { return 0; }
test_disable_gadget() { bump disable; }
test_enable_gadget() { bump enable; }
ensure_cam_file_is_mounted() { bump mount; IMAGES_CHECKED_GADGET_DOWN=1; }

# A normal connect keeps today's two mount cycles.
reset_boot
connect_usb_drives_to_host_locked || fail "normal connect failed"
[ "$(count mount)" = 2 ] && [ "$(count umount)" = 2 ] ||
  fail "normal connect: expected 2 mount/umount pairs, got $(count mount)/$(count umount)"
[ "$(count curl)" = 1 ] || fail "normal connect: expected one lock-chime request"

# A failed boot sync leaves the flag unset and the connect does the full path.
reset_boot
user_sync_rc=1
boot_clean_and_connect_locked boot || fail "boot with a failed sync failed"
[ "$(count user_sync)" = 2 ] || fail "failed boot sync: expected the connect to sync again (got $(count user_sync))"
[ "$(count mount)" = 3 ] || fail "failed boot sync: expected the connect's 2 mounts after the clean's (got $(count mount))"
[ "$(count record)" = 0 ] || fail "failed boot sync recorded an inventory"
[[ $logs != *'already synced by the clean'* ]] || fail "failed boot sync: connect skipped its syncs"

# A lazy unmount of the clean's mount clears the flag too.
reset_boot
umount_rc=1
boot_clean_and_connect_locked boot || fail "boot with a lazy umount failed"
[[ $logs != *'already synced by the clean'* ]] || fail "lazy umount: connect skipped its syncs"
[ "$(count opts)" = 1 ] || fail "lazy umount: caches must be cleared by the connect's own sync, once"

# A deferred cleanup (no clean mount) leaves the syncs to the connect, which
# waits for the background chime request instead of sending a second one.
reset_boot
: > "$CAM_CLEANUP_DEFERRED"
boot_clean_and_connect_locked boot || fail "boot with deferred cleanup failed"
[ "$(count mount)" = 2 ] || fail "deferred cleanup: expected the connect's 2 mounts (got $(count mount))"
[ "$(count curl)" = 1 ] || fail "deferred cleanup: expected one chime request, got $(count curl)"
rm -f "$CAM_CLEANUP_DEFERRED"

# curl's time limit (28) is logged; no connection (7) is retried once.
reset_boot
curl_rc=28
boot_clean_and_connect_locked boot || fail "boot with a slow chime request failed"
[[ $logs == *'Lock chime randomize took over 10 s'* ]] || fail "curl time-out not logged"
[ "$(count curl)" = 1 ] || fail "a timed-out chime request was retried"
reset_boot
curl_rc=7
boot_clean_and_connect_locked boot || fail "boot with the server not up failed"
[ "$(count curl)" = 2 ] || fail "a refused chime request should be retried once (got $(count curl))"
[[ $logs == *'Lock chime randomize failed (curl exit 7); syncing the current chime'* ]] ||
  fail "a chime request refused twice is not logged"
# Any other failure is logged too; success logs nothing.
reset_boot
curl_rc=22
boot_clean_and_connect_locked boot || fail "boot with a chime HTTP error failed"
[ "$(count curl)" = 1 ] || fail "an HTTP error was retried"
[[ $logs == *'Lock chime randomize failed (curl exit 22)'* ]] || fail "chime HTTP error not logged"
reset_boot
boot_clean_and_connect_locked boot || fail "boot failed"
[[ $logs != *'Lock chime randomize'* ]] || fail "a successful chime pick logged a failure"
# The normal connect retries a refused request only when it was the boot's
# background one (it waits for that instead of sending its own).
reset_boot
curl_rc=7
connect_usb_drives_to_host_locked || fail "normal connect with the server down failed"
[ "$(count curl)" = 1 ] || fail "normal connect: a refused request was retried"

# The background request does not keep the gadget lock (fd 209): with the
# lock held on 209, the request sees no fd 209.
reset_boot
curl() { bump curl; [ ! -e "/proc/$BASHPID/fd/209" ] || bump curl_fd209; return 0; }
( exec 209> "$work/lock"; boot_clean_and_connect_locked boot ) || fail "boot under a held fd 209 failed"
[ "$(count curl)" = 1 ] || fail "fd 209 check: expected one chime request"
[ "$(count curl_fd209)" = 0 ] || fail "the background chime request inherited the gadget lock fd 209"
curl() { bump curl; return "$curl_rc"; }

# The boot sync only counts when its inventory was recorded: a failed
# record leaves the connect to sync again.
reset_boot
record_cam_media_sync_success() { bump record; return 1; }
boot_clean_and_connect_locked boot || fail "boot with a failed inventory record failed"
[[ $logs != *'already synced by the clean'* ]] || fail "failed record: connect skipped its syncs"
[ "$(count user_sync)" = 2 ] || fail "failed record: expected the connect to sync again (got $(count user_sync))"
record_cam_media_sync_success() { bump record; }

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop boot clean tests passed"
