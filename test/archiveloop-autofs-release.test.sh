#!/bin/bash
# The web UI's autofs media mounts (Music, LightShow, Boombox under
# /var/www/html/fs, mounted read-write by auto.www) are never left mounted
# across an image check or a presentation (run/archiveloop):
#  - the disconnect unmounts them while the car still has its drives, and
#    again once the gadget is down, before the first fsck; the connect
#    unmounts them after the gadget is released, before the check;
#  - a busy one is retried (1 s apart, holders logged) and then stops
#    everything: on the disconnect the gadget is left with the car, on the
#    connect no fsck and no bind; rc 1, never unmounted lazily;
#  - from the first release on, auto.www is held off (the hold file), until
#    the gadget lock is let go, however that ends;
#  - a mount released at the boot connect (made after the clean's check)
#    brings the second check back; one that lands before the bind stops it;
#  - nothing mounted means no umount at all, and the mount table is read
#    instead of stat-ing the paths (a lookup would mount them);
#  - the connect no longer pre-mounts them with ls before the bind;
#  - a disconnect within GADGET_MIN_BOUND_SECONDS of the bind waits out the
#    rest first.
# shellcheck disable=SC2016,SC2317,SC2034
set -euo pipefail

script=${1:-run/archiveloop}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script"
}
for fn in release_www_media_mounts path_is_mounted disconnect_usb_drives_from_host_locked \
  connect_usb_drives_to_host_locked drive_images_attached www_media_hold www_media_unhold \
  www_media_mounted log_mount_holders lock_chime_request lock_chime_randomize \
  record_gadget_bound wait_out_min_bound_time with_gadget_lock; do
  src=$(extract "$fn")
  [ -n "$src" ] || { echo "$fn not found in $script" >&2; exit 1; }
  src=${src//\/root\/bin\/disable_gadget.sh/test_disable_gadget}
  src=${src//\/root\/bin\/enable_gadget.sh/test_enable_gadget}
  eval "$src"
done

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }

LOG_FILE="$work/log"
log() { printf '%s\n' "$*" >> "$LOG_FILE"; }
removable_mode() { return 1; }
event() { printf '%s\n' "$*" >> "$work/events"; }
events() { tr '\n' ' ' < "$work/events" 2>/dev/null || true; }

WWW_MEDIA_FS="$work/does-not-exist/fs"   # never touched: only the table is read
PROC_MOUNTS="$work/mounts"
USB_GADGET_DIR="$work/no-gadget"
CAM_MEDIA_SYNC_STAMP="$work/media_stamp"
EXFAT_RECLAIM_STAMP="$work/reclaim_stamp"
IMAGES_CHECKED_GADGET_DOWN=0
BOOT_SINGLE_CHECK=0
WWW_MEDIA_HOLD="$work/media-held"
WWW_MEDIA_UMOUNT_TRIES=5
GADGET_BOUND_STAMP="$work/bound-uptime"
GADGET_MIN_BOUND_SECONDS=5
GADGET_CYCLE_LOCK="$work/gadget.lock"

status_led_archive() { :; }
clear_archive_status() { :; }
usb_storage_ready() { return 0; }
usb_gadget_is_active() { return 0; }
boot_mark() { :; }
recover_one_snapshot_toc() { :; }
sync_disk_media_to_host() { :; }
sync_user_media_to_cam() { :; }
record_cam_media_sync_success() { :; }
curl() { :; }
sleep() { event "sleep $*"; }
losetup() { :; }
fuser() { echo "fuser $*" >> "$LOG_FILE"; }
ls() { event "ls $*"; }
# Hooks: a mount that appears while the gadget is disabled, or after the
# check (an auto.www mount already under way when the hold began).
mount_on_disable=""
mount_on_fsck=""
test_disable_gadget() { event disable; [ -z "$mount_on_disable" ] || add_mount "$mount_on_disable"; }
test_enable_gadget() { event enable; }
fix_errors_in_images() {
  event fsck
  [ -e "$WWW_MEDIA_HOLD" ] || event "fsck-without-hold"
  [ -z "$mount_on_fsck" ] || add_mount "$mount_on_fsck"
}
# umount_rc: fail every time; umount_fail_times: fail that many times first.
umount_rc=0
umount_fail_times=0
umount() {
  event "umount $*"
  [ "$umount_rc" = 0 ] || return "$umount_rc"
  if [ "$umount_fail_times" -gt 0 ]; then umount_fail_times=$((umount_fail_times - 1)); return 32; fi
  local target=${*: -1}
  grep -v " $target " "$PROC_MOUNTS" > "$PROC_MOUNTS.new" || true
  mv "$PROC_MOUNTS.new" "$PROC_MOUNTS"
}
add_mount() { echo "/dev/loop9 $WWW_MEDIA_FS/$1 vfat rw,relatime 0 0" >> "$PROC_MOUNTS"; }
# The autofs trigger itself plus, optionally, mounted media images.
table() {
  echo "/etc/auto.www $WWW_MEDIA_FS autofs rw,relatime,fd=6 0 0" > "$PROC_MOUNTS"
  echo "/dev/mmcblk0p3 /backingfiles xfs rw 0 0" >> "$PROC_MOUNTS"
  local d
  for d in "$@"; do
    echo "/dev/loop7 $WWW_MEDIA_FS/$d vfat rw,relatime 0 0" >> "$PROC_MOUNTS"
  done
}
reset() {
  rm -f "$work/events" "$WWW_MEDIA_HOLD" "$GADGET_BOUND_STAMP"; : > "$LOG_FILE"
  umount_rc=0 umount_fail_times=0 mount_on_disable="" mount_on_fsck=""
  IMAGES_CHECKED_GADGET_DOWN=0
  table "$@"
}

# 1. Disconnect: Music and Boombox are unmounted while the car still has
# its drives, before the gadget is released and the check runs; the hold is
# in place for the check.
reset Music Boombox
disconnect_usb_drives_from_host_locked || fail "disconnect failed"
[ "$(events)" = "umount -- $WWW_MEDIA_FS/Music umount -- $WWW_MEDIA_FS/Boombox disable fsck " ] ||
  fail "disconnect order: $(events)"
grep -q "$WWW_MEDIA_FS/" "$PROC_MOUNTS" && fail "a media mount is still in the table"
grep -q " $WWW_MEDIA_FS autofs" "$PROC_MOUNTS" || fail "the autofs trigger itself was unmounted"
[ -e "$WWW_MEDIA_HOLD" ] || fail "no hold file after the release"

# 2. Nothing mounted: no umount at all (the hold is still taken).
reset
disconnect_usb_drives_from_host_locked || fail "disconnect with nothing mounted failed"
[ "$(events)" = "disable fsck " ] || fail "nothing mounted: $(events)"
[ -e "$WWW_MEDIA_HOLD" ] || fail "nothing mounted: no hold file"

# 3. A busy mount on the disconnect: retried 5 times 1 s apart with its
# holders logged once, then rc 1 with the gadget left alone (the car keeps
# its drives), no fsck, never lazily.
reset LightShow
umount_rc=32
rc=0
disconnect_usb_drives_from_host_locked || rc=$?
[ "$rc" = 1 ] || fail "busy media mount: disconnect returned $rc, expected 1"
[[ "$(events)" != *fsck* ]] || fail "busy media mount: an image was checked: $(events)"
[[ "$(events)" != *disable* ]] || fail "busy media mount: the gadget was taken from the car: $(events)"
[[ "$(events)" != *"-l"* ]] || fail "busy media mount: lazy unmount used"
[ "$(grep -o "umount -- $WWW_MEDIA_FS/LightShow" "$work/events" | wc -l)" = 5 ] ||
  fail "busy media mount: expected 5 umount tries: $(events)"
[ "$(grep -c '^sleep 1$' "$work/events")" = 4 ] || fail "busy media mount: expected 4 waits of 1 s: $(events)"
[ "$(grep -c "^fuser -vm $WWW_MEDIA_FS/LightShow" "$LOG_FILE")" = 1 ] || fail "busy media mount: holders not logged once"
grep -q "ERROR: $WWW_MEDIA_FS/LightShow is busy; not checking or presenting the drives" "$LOG_FILE" ||
  fail "busy media mount not logged"
grep -q "leaving the drives with the car" "$LOG_FILE" || fail "busy media mount: disconnect outcome not logged"

# 3b. Busy for two tries, then free: the disconnect goes on.
reset Music
umount_fail_times=2
disconnect_usb_drives_from_host_locked || fail "briefly busy media mount: disconnect failed"
[ "$(events)" = "umount -- $WWW_MEDIA_FS/Music sleep 1 umount -- $WWW_MEDIA_FS/Music sleep 1 umount -- $WWW_MEDIA_FS/Music disable fsck " ] ||
  fail "briefly busy media mount: $(events)"

# 3c. A mount that lands while the gadget is being released (auto.www had
# begun it before the hold) is unmounted before the check.
reset
mount_on_disable=Boombox
disconnect_usb_drives_from_host_locked || fail "disconnect with a late mount failed"
[ "$(events)" = "disable umount -- $WWW_MEDIA_FS/Boombox fsck " ] || fail "late mount on disconnect: $(events)"

# 4. Connect (not after a disconnect): unmounted before the check and the bind.
reset Music
connect_usb_drives_to_host_locked || fail "connect failed"
[ "$(events)" = "disable umount -- $WWW_MEDIA_FS/Music fsck enable " ] || fail "connect order: $(events)"
[ -s "$GADGET_BOUND_STAMP" ] || fail "connect did not record the bind time"

# 5. Connect with a busy mount: retried, then no fsck, no bind, rc 1.
reset Music
umount_rc=16
rc=0
connect_usb_drives_to_host_locked || rc=$?
[ "$rc" = 1 ] || fail "busy media mount: connect returned $rc, expected 1"
[[ "$(events)" != *fsck* && "$(events)" != *enable* ]] || fail "busy media mount: connect went on: $(events)"
[ "$(grep -o "umount -- $WWW_MEDIA_FS/Music" "$work/events" | wc -l)" = 5 ] || fail "busy connect: expected 5 tries"

# 6. Boot connect after the clean (flag set, gadget gone) with a media mount
# made after the clean's check: it is unmounted and the images are checked
# again before the bind.
reset Boombox
IMAGES_CHECKED_GADGET_DOWN=1
connect_usb_drives_to_host_locked || fail "boot connect failed"
[ "$(events)" = "umount -- $WWW_MEDIA_FS/Boombox fsck enable " ] || fail "boot connect order: $(events)"
grep -q "a web UI media mount appeared after the first check" "$LOG_FILE" || fail "re-check reason not logged"

# 6b. The same with nothing mounted: the second check is skipped.
reset
IMAGES_CHECKED_GADGET_DOWN=1
connect_usb_drives_to_host_locked || fail "boot connect (nothing mounted) failed"
[ "$(events)" = "enable " ] || fail "boot connect with nothing mounted: $(events)"

# 6c. A mount that lands after the check, before the bind: not presented.
reset
mount_on_fsck=Music
rc=0
connect_usb_drives_to_host_locked || rc=$?
[ "$rc" = 1 ] || fail "mount before the bind: connect returned $rc, expected 1"
[[ "$(events)" != *enable* ]] || fail "mount before the bind: drive presented: $(events)"
grep -q "a web UI media mount appeared before the bind" "$LOG_FILE" || fail "mount before the bind not logged"

# 7. The connect never pre-mounts the media with ls.
reset
connect_usb_drives_to_host_locked || fail "connect failed"
[[ "$(events)" != *ls* ]] || fail "connect still lists the media directories: $(events)"
grep -q 'ls "/var/www/html/fs/' "$script" && fail "archiveloop still pre-triggers the autofs media mounts"

# 8. A media path with a mount of type autofs (a trigger, not the image) is
# not unmounted.
reset
echo "/etc/auto.www $WWW_MEDIA_FS/Music autofs rw 0 0" >> "$PROC_MOUNTS"
release_www_media_mounts || fail "autofs trigger entry treated as busy"
[ ! -e "$work/events" ] || fail "an autofs trigger was unmounted: $(events)"

# 9. The hold lasts for the gadget lock hold: the check ran with it, and it
# is gone once the lock is let go, on success and on failure.
reset Music
with_gadget_lock disconnect_usb_drives_from_host_locked || fail "locked disconnect failed"
[[ "$(events)" != *fsck-without-hold* ]] || fail "the check ran without the hold"
[ ! -e "$WWW_MEDIA_HOLD" ] || fail "hold file left after the lock was let go"
reset Music
umount_rc=32
rc=0
with_gadget_lock disconnect_usb_drives_from_host_locked || rc=$?
[ "$rc" = 1 ] || fail "locked busy disconnect returned $rc"
[ ! -e "$WWW_MEDIA_HOLD" ] || fail "hold file left after a failed disconnect"
# Re-entrant use (already holding the lock) leaves it to the outer holder.
reset
GADGET_LOCK_HELD=1
with_gadget_lock disconnect_usb_drives_from_host_locked || fail "re-entrant disconnect failed"
[ -e "$WWW_MEDIA_HOLD" ] || fail "a re-entrant call dropped the outer holder's hold"
GADGET_LOCK_HELD=
# The lock-chime request started in the background does not keep fd 209.
grep -q '^  lock_chime_request 209>&- &$' "$script" || fail "background lock-chime request inherits the gadget lock fd"

# 10. A disconnect right after the bind waits out the rest of the minimum.
reset
read -r up _ < /proc/uptime
awk -v u="$up" 'BEGIN { printf "%.2f\n", u - 2 }' > "$GADGET_BOUND_STAMP"
disconnect_usb_drives_from_host_locked || fail "early disconnect failed"
[[ "$(events)" =~ ^sleep\ (2\.9|3\.0)\ disable\ fsck\ $ ]] || fail "early disconnect did not wait ~3 s first: $(events)"
grep -q "waiting .* s before disconnecting" "$LOG_FILE" || fail "early disconnect wait not logged"
# Long after the bind (or with no bind recorded): no wait.
reset
awk -v u="$up" 'BEGIN { printf "%.2f\n", u - 60 }' > "$GADGET_BOUND_STAMP"
disconnect_usb_drives_from_host_locked || fail "late disconnect failed"
[ "$(events)" = "disable fsck " ] || fail "late disconnect waited: $(events)"
grep -q '^GADGET_MIN_BOUND_SECONDS=${GADGET_MIN_BOUND_SECONDS:-5}$' "$script" || fail "minimum bound time default changed"
grep -q '^WWW_MEDIA_UMOUNT_TRIES=${WWW_MEDIA_UMOUNT_TRIES:-5}$' "$script" || fail "umount tries default changed"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop autofs release tests passed"
