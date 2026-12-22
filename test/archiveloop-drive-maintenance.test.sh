#!/bin/bash
# Removable USB drive mode in run/archiveloop: work on a drive image while
# the car has no drive (clean_cam_mount, copy_music_files) against a drive
# switch, and the free-space cleanup that is owed per drive. Functions are
# loaded with eval and run against stubs, with the real gadget lock and the
# real run/archive-control.sh; never touches the real system.
# shellcheck disable=SC2034,SC2016,SC2329
set -euo pipefail

script=${1:-run/archiveloop}
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script"
}
for f in with_gadget_lock drive_down_work drive_move_to_sd_waiting clean_cam_mount copy_music_files \
         ensure_cam_file_is_mounted ensure_music_file_is_mounted cam_cleanup_stores cam_cleanup_owed \
         cam_cleanup_is_elsewhere mark_cam_cleanup_pending clear_cam_cleanup_pending note_cycle_store cycle_snapshot_failed cycle_snapshot_taken \
         snapshot_before_cleanup boot_clean_and_connect unmount_cam_file unmount_music_file
do
  src=$(extract "$f")
  [ -n "$src" ] || { echo "$f not found in $script" >&2; exit 1; }
  src=${src//\/root\/bin\/make_snapshot.sh/snapshot_stub}
  src=${src//\/root\/bin\/copy-music.sh/$work/copy-music}
  src=${src//\/tmp\/last_clean_time/$work/last_clean_time}
  src=${src//\/tmp\/rmcandidates/$work/rmcandidates}
  eval "$src"
done

export STORES_RUN_DIR=$work/run ARCHIVE_CONTROL_DIR=$work/control
mkdir -p "$STORES_RUN_DIR" "$ARCHIVE_CONTROL_DIR"
export SD_STORE_ROOT=$work/sd USB_STORE_ROOT=$work/usb
# shellcheck source=run/stores.sh
source "$root/run/stores.sh"
# shellcheck source=run/archive-control.sh
source "$root/run/archive-control.sh"
CAM_MOUNT=$work/cam MUSIC_MOUNT=$work/music
LOG_FILE=$work/log
GADGET_CYCLE_LOCK=$work/gadget.lock
CAM_CLEANUP_PENDING=$work/pending CAM_CLEANUP_DEFERRED=$work/deferred CAM_SNAPSHOT_OWED=$work/snapshot-owed
SD_FALLBACK_UNSAVED=$work/unsaved
REMOVABLE_USB_DRIVE=true DATA_DRIVE=""
ARCHIVE_CYCLE_STORE=sd
ARCHIVE_ALL_STAGES_OK=1
ARCHIVE_STAGE_FAILURE_FILE=$work/stage-failed

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
calls=$work/calls
ops() { grep -v '^log ' "$calls" | tr '\n' ';'; }
log() { echo "log $*" >> "$calls"; }
boot_mark() { :; }
www_media_unhold() { :; }
disconnect_usb_drives_from_host() { with_gadget_lock eval 'echo disconnect >> "$calls"'; }
ensure_mountpoint_is_mounted_with_retry() { echo "mount $1 $(active_store)" >> "$calls"; }
unmount_mount_point() { echo "unmount $1" >> "$calls"; }
trim_free_space() { :; }
clean_empty_cam_directories() { :; }
timeout() { shift 3; "$@"; }
snapshot_stub() { echo "snapshot $*" >> "$calls"; }
sync() { :; }
# A full drive: every clip goes until there are 20 GB, i.e. all of them.
python3() { [ "$1" = -c ] || { command python3 "$@"; return; }
  local code=$2; shift 2
  command python3 -c 'import os
class Fs: f_bfree = f_frsize = 1
os.statvfs = lambda path: Fs
'"$code" "$@"
}

reset() {
  : > "$calls"
  rm -rf "$CAM_MOUNT" "$CAM_CLEANUP_PENDING" "$SD_FALLBACK_UNSAVED" "$work/last_clean_time" "$DRIVE_SWITCH_REQUEST" "$ARCHIVE_STAGE_FAILURE_FILE"
  mkdir -p "$CAM_MOUNT/TeslaCam/SavedClips/e1" "$MUSIC_MOUNT"
  head -c 200000 /dev/zero > "$CAM_MOUNT/TeslaCam/SavedClips/e1/a.mp4"
  echo "usb 1 ok req=1" > "$DRIVE_SWITCH_DONE"
  echo "${1:-usb}" > "$ACTIVE_STORE_FILE"
  note_cycle_store
}
clip=$CAM_MOUNT/TeslaCam/SavedClips/e1/a.mp4

# 1. A switch asked for during the clean waits for the unmount, and a move to
#    the SD drive stops the clean's running command.
reset usb
mark_cam_cleanup_pending
slow=$work/bin; mkdir -p "$slow"
printf '#!/bin/bash\necho find-start >> "%s"\nsleep 20\necho find-end >> "%s"\n' "$calls" "$calls" > "$slow/find"
chmod +x "$slow/find"
t=$SECONDS
( PATH=$slow:$PATH; clean_cam_mount freespace || true ) & cleaner=$!
for _ in $(seq 50); do grep -q '^find-start' "$calls" && break; sleep 0.1; done
echo sd > "$ACTIVE_STORE_FILE"
( with_gadget_lock eval 'echo switch >> "$calls"' ) & switcher=$!
sleep 0.5
grep -q '^switch' "$calls" && fail "a switch ran while the Pi had the drive image mounted: $(ops)"
echo "sd 5" > "$DRIVE_SWITCH_REQUEST"
wait "$cleaner"; wait "$switcher"
[ $((SECONDS - t)) -lt 12 ] || fail "the car waited for the whole clean"
[[ "$(ops)" == *"find-start;unmount $CAM_MOUNT;switch;"* ]] || fail "order was: $(ops)"
[ -e "$clip" ] || fail "a clean that was stopped deleted a clip"
grep -q "usb" "$CAM_CLEANUP_PENDING" || fail "a stopped cleanup is no longer owed"

# 2. The same for the music copy.
reset usb
printf '#!/bin/bash\necho copy-start >> "%s"\nsleep 20\n' "$calls" > "$work/copy-music"
chmod +x "$work/copy-music"
rc=0
( copy_music_files ) & copier=$!
for _ in $(seq 50); do grep -q '^copy-start' "$calls" && break; sleep 0.1; done
( with_gadget_lock eval 'echo switch >> "$calls"' ) & switcher=$!
sleep 0.4
echo "sd 6" > "$DRIVE_SWITCH_REQUEST"
wait "$copier" || rc=$?
wait "$switcher"
[ "$rc" = 125 ] || fail "a stopped music copy returned $rc"
[[ "$(ops)" == *"copy-start;unmount $MUSIC_MOUNT;switch;"* ]] || fail "music order was: $(ops)"

# 3. The cleanup was earned by archiving the USB drive's clips; the car is on
#    the SD drive now: nothing is deleted there, and it stays owed.
reset usb
mark_cam_cleanup_pending
echo sd > "$ACTIVE_STORE_FILE"
clean_cam_mount freespace || fail "a cleanup for the other drive counts as a failure"
[ -e "$clip" ] || fail "the USB drive's cleanup deleted a clip on the SD drive"
grep -q '^disconnect' "$calls" && fail "the car lost its drive for nothing"
[ "$(cat "$CAM_CLEANUP_PENDING")" = "pending usb" ] || fail "marker: $(cat "$CAM_CLEANUP_PENDING")"
cam_cleanup_is_elsewhere 0 || fail "the archive would have cleaned the SD drive"
# At boot the same: an ordinary boot clean.
has_cam_disk() { load_active_store; }
boot_clean_and_connect_locked() { echo "boot $1" >> "$calls"; }
boot_clean_and_connect
grep -qx 'boot boot' "$calls" || fail "boot on the SD drive did: $(ops)"
echo usb > "$ACTIVE_STORE_FILE"
boot_clean_and_connect
grep -qx 'boot freespace' "$calls" || fail "boot on the USB drive forgot its cleanup"

# 4. Same drive, no switch since this cycle's snapshot: cleaned as always.
reset usb
mark_cam_cleanup_pending
clean_cam_mount freespace || fail "the cleanup failed"
[ ! -e "$clip" ] || fail "the archived clip was not cleaned"
grep -q '^snapshot' "$calls" && fail "an extra snapshot without a reason"
[ ! -e "$CAM_CLEANUP_PENDING" ] || fail "still owed after the cleanup"

# 5. A switch since, or the SD fallback: a snapshot first, with the car's
#    drive down and before the mount.
reset usb
mark_cam_cleanup_pending
echo "usb 9 ok req=9" > "$DRIVE_SWITCH_DONE"
clean_cam_mount freespace || fail "the cleanup after a switch failed"
[[ "$(ops)" == "disconnect;snapshot --store=usb nofsck;mount "* ]] || fail "after a switch: $(ops)"
[ ! -e "$clip" ] || fail "not cleaned after its snapshot"
reset sd
: > "$SD_FALLBACK_UNSAVED"
mark_cam_cleanup_pending
clean_cam_mount freespace || fail "the cleanup of the SD fallback failed"
[[ "$(ops)" == "disconnect;snapshot --store=sd nofsck;mount "* ]] || fail "on the SD fallback: $(ops)"

#    The same when this cycle's own snapshot failed.
reset usb
mark_cam_cleanup_pending
cycle_snapshot_failed "ERROR: make_snapshot.sh failed (exit 1)"
clean_cam_mount freespace || fail "the cleanup after a failed cycle snapshot failed"
[[ "$(ops)" == "disconnect;snapshot --store=usb nofsck;mount "* ]] || fail "after a failed cycle snapshot: $(ops)"
[ "$(grep -c '/root/bin/make_snapshot.sh && cycle_snapshot_taken || cycle_snapshot_failed "ERROR: ' "$script")" = "$(grep -c '^ *note_cycle_store$' "$script")" ] ||
  fail "a cycle snapshot's failure is not noted everywhere"

# 6. That snapshot fails: nothing is deleted and the cleanup stays owed.
reset sd
: > "$SD_FALLBACK_UNSAVED"
mark_cam_cleanup_pending
snapshot_stub() { return 1; }
clean_cam_mount freespace && fail "a cleanup without its snapshot counts as done"
[ -e "$clip" ] || fail "a clip was deleted without a snapshot"
[ "$(cat "$CAM_CLEANUP_PENDING")" = "pending sd" ] || fail "no longer owed after a failed snapshot"
snapshot_stub() { echo "snapshot $*" >> "$calls"; }

# 7. The car moves on between the check and the mount: not worked on.
reset usb
eval "real_$(declare -f ensure_mountpoint_is_mounted_with_retry)"
ensure_mountpoint_is_mounted_with_retry() { echo "mount $1" >> "$calls"; echo sd > "$ACTIVE_STORE_FILE"; }
mark_cam_cleanup_pending
clean_cam_mount freespace && fail "cleaned while the car was moving"
[ -e "$clip" ] || fail "a clip was deleted while the car was moving"
[[ "$(ops)" == *"unmount $CAM_MOUNT;" ]] || fail "left mounted: $(ops)"
eval "$(declare -f real_ensure_mountpoint_is_mounted_with_retry | sed '1s/real_//')"

# 8. Marker: both drives, cleared one by one; an old one means the SD drive.
reset usb
mark_cam_cleanup_pending
ARCHIVE_CYCLE_STORE=sd; mark_cam_cleanup_pending; mark_cam_cleanup_pending
[ "$(cat "$CAM_CLEANUP_PENDING")" = "pending usb sd" ] || fail "both drives: $(cat "$CAM_CLEANUP_PENDING")"
clear_cam_cleanup_pending sd
[ "$(cat "$CAM_CLEANUP_PENDING")" = "pending usb" ] || fail "after the SD drive: $(cat "$CAM_CLEANUP_PENDING")"
clear_cam_cleanup_pending usb
[ ! -e "$CAM_CLEANUP_PENDING" ] || fail "marker left after both"
echo pending > "$CAM_CLEANUP_PENDING"
load_active_store
cam_cleanup_owed && fail "an old marker counts for the USB drive"
echo sd > "$ACTIVE_STORE_FILE"; load_active_store
cam_cleanup_owed || fail "an old marker is not the SD drive's"

# 9. A failed stage inside the lock reaches the cycle.
reset usb
clean_empty_cam_directories() { return 1; }
clean_cam_mount || true
[ -e "$ARCHIVE_STAGE_FAILURE_FILE" ] || fail "a failed stage was lost in the lock's subshell"
clean_empty_cam_directories() { :; }

# 10. Without the mode: the lock around the work too ("Connect USB" waits for
#     the unmount), no extra snapshot, the marker as it always was.
reset
rm -f "$ACTIVE_STORE_FILE"; REMOVABLE_USB_DRIVE=false
: > "$SD_FALLBACK_UNSAVED"
mark_cam_cleanup_pending
[ "$(cat "$CAM_CLEANUP_PENDING")" = pending ] || fail "marker outside the mode: $(cat "$CAM_CLEANUP_PENDING")"
eval "real_$(declare -f with_gadget_lock)"
with_gadget_lock() { echo "lock" >> "$calls"; real_with_gadget_lock "$@"; }
clean_cam_mount freespace || fail "the cleanup outside the mode failed"
[ "$(ops)" = "lock;lock;disconnect;mount $CAM_MOUNT sd;unmount $CAM_MOUNT;" ] || fail "outside the mode: $(ops)"
[ ! -e "$clip" ] && [ ! -e "$CAM_CLEANUP_PENDING" ] || fail "outside the mode: not cleaned"
owed_clip() { mkdir -p "${clip%/*}"; head -c 200000 /dev/zero > "$clip"; echo pending > "$CAM_CLEANUP_PENDING"; : > "$calls"; }
for job in clean music; do
  owed_clip
  printf '#!/bin/bash\necho work-start >> "%s"\nsleep 1\n' "$calls" | tee "$slow/find" > "$work/copy-music"
  ( PATH=$slow:$PATH; if [ "$job" = clean ]; then clean_cam_mount || true; else copy_music_files || true; fi ) & worker=$!
  for _ in $(seq 50); do grep -q '^work-start' "$calls" && break; sleep 0.1; done
  flock -n "$GADGET_CYCLE_LOCK" true && fail "outside the mode: the $job let go of the lock with the image mounted"
  wait "$worker"
  flock -n "$GADGET_CYCLE_LOCK" true || fail "outside the mode: the $job kept the lock"
done
# After a failed cycle snapshot (also over a restart): its own snapshot first,
# without the option the bash make_snapshot.sh doesn't know.
rm -f "$DRIVE_SWITCH_DONE"
owed_clip
cycle_snapshot_failed "ERROR: make_snapshot.sh failed (exit 1)"
snapshot_stub() { echo "snapshot $*" >> "$calls"; return 1; }
clean_cam_mount freespace && fail "outside the mode: a cleanup without its snapshot counts as done"
[ -e "$clip" ] && [ -e "$CAM_CLEANUP_PENDING" ] || fail "outside the mode: a clip no snapshot holds was deleted"
snapshot_stub() { echo "snapshot $*" >> "$calls"; }
owed_clip
clean_cam_mount freespace || fail "outside the mode: the cleanup after a failed cycle snapshot failed"
[[ "$(ops)" == *"disconnect;snapshot nofsck;mount "* ]] || fail "outside the mode, after a failed cycle snapshot: $(ops)"
[ ! -e "$clip" ] || fail "outside the mode: not cleaned after its snapshot"
owed_clip
clean_cam_mount freespace || fail "outside the mode: the next cleanup failed"
grep -q '^snapshot' "$calls" && fail "outside the mode: a snapshot although the last one worked"
cycle_snapshot_failed "ERROR: make_snapshot.sh failed (exit 1)"
cycle_snapshot_taken
[ ! -e "$CAM_SNAPSHOT_OWED" ] || fail "a snapshot that worked is still owed"
# Turned off with the USB drive's cleanup still owed: not on the SD card.
echo "pending usb" > "$CAM_CLEANUP_PENDING"; : > "$calls"
boot_clean_and_connect
grep -qx 'boot boot' "$calls" || fail "the USB drive's cleanup ran on the SD card after the mode was turned off"

if [ "$failures" -gt 0 ]; then echo "$failures failure(s)"; exit 1; fi
echo "archiveloop-drive-maintenance: ok"
