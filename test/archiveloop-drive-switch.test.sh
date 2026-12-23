#!/bin/bash
# Removable USB drive mode in run/archiveloop: the drive-switch executor
# (drive_switch_locked, release_usb_store_mounts, drive_switch_watcher), the
# storage readiness checks that follow the active store, and the archive
# list filters (away USB store, fallback RecentClips). Functions are loaded
# with eval and run against stubs; never touches the real system.
# shellcheck disable=SC2034,SC2016
set -euo pipefail

script=${1:-run/archiveloop}
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script"
}
for f in drive_switch_locked drive_switch_answer release_usb_store_mounts release_usb_store_mounts_bounded \
         note_sd_fallback_in_use note_car_store sync_sd_store keep_sd_fallback_before_reuse presented_cam_image \
         tidy_sd_fallback tidy_sd_fallback_locked sd_fallback_untidy image_loops car_image_free \
         drive_switch_watcher wait_for_active_store \
         uptime_ms has_cam_disk usb_storage_ready archive_list_add_fallback_recents \
         archive_list_hold_away_store sortfile prunefile backingfiles_space snapshot_reserve_bytes \
         freespace_pass_other_store auto_delete_verified_snapshots newest_snapshot_toc
do
  src=$(extract "$f")
  [ -n "$src" ] || { echo "$f not found in $script" >&2; exit 1; }
  src=${src//\/root\/bin\/disable_gadget.sh/disable_stub}
  src=${src//\/root\/bin\/make_snapshot.sh/snapshot_stub}
  src=${src//\/sys\/kernel\/config\/usb_gadget\/sentryusb\/configs\/c.1\/mass_storage.0\/lun.0\/file/$work/lun0}
  eval "$src"
done

export STORES_RUN_DIR=$work/run
mkdir -p "$STORES_RUN_DIR"
export SD_STORE_ROOT=$work/sd USB_STORE_ROOT=$work/usb
export SD_AUTOFS_ROOT=$work/snapshots USB_AUTOFS_ROOT=$work/snapshots-usb
# shellcheck source=run/stores.sh
source "$root/run/stores.sh"
export PROC_MOUNTS=$work/mounts
CAM_MOUNT=/mnt/cam
LOG_FILE=$work/log
REMOVABLE_USB_DRIVE=true
DATA_DRIVE=""
SD_FALLBACK_UNSAVED=$work/unsaved
EXFAT_RECLAIM_STAMP=$work/reclaim
USB_RELEASE_WAIT=3
CAR_IMAGE_FREE_WAIT_TENTHS=2
sdcam=$SD_STORE_ROOT/cam_disk.bin
usbcam=$USB_STORE_ROOT/cam_disk.bin
mkdir -p "$SD_STORE_ROOT" "$USB_STORE_ROOT"
echo data > "$sdcam"
echo data > "$usbcam"

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }

calls=$work/calls
log() { echo "log $*" >> "$calls"; }
status_led_archive() { :; }
release_www_media_mounts() { :; }
wait_out_min_bound_time() { :; }
usb_gadget_is_active() { [ -s "$work/lun0" ]; }
snapshot_space_guard() { :; }
disable_stub() { echo "disable" >> "$calls"; rm -f "$work/lun0"; }
snapshot_stub() { echo "snapshot $*" >> "$calls"; }
timeout() { shift 3; "$@"; }
fix_errors_in_image() { echo "fsck $1" >> "$calls"; }
connect_ok=(true)
connect_usb_drives_to_host_locked() {
  load_active_store
  echo "connect $ACTIVE_STORE" >> "$calls"
  local ok=${connect_ok[0]}
  [ "${#connect_ok[@]}" -le 1 ] || connect_ok=("${connect_ok[@]:1}")
  [ "$ok" = true ] || return 1
  [ "$ACTIVE_STORE" != sd ] || keep_sd_fallback_before_reuse
  echo "$ACTIVE_CAM_IMAGE" > "$work/lun0"
  note_car_store "$ACTIVE_STORE"
}
connect_usb_at_startup() { echo "connect-retry" >> "$calls"; }
umount() { echo "umount $*" >> "$calls"; }
losetup() {
  case "$*" in
    "-l -n -O NAME,BACK-MAJ:MIN,BACK-INO") cat "$work/loops" 2>/dev/null || true ;;
    "-n -O BACK-FILE /dev/loop3") echo " $USB_STORE_ROOT/cam_disk.bin" ;;
    *) echo "losetup $*" >> "$calls" ;;
  esac
}
cam_loop=/dev/loop3
findmnt() {
  case "$*" in
    *"--mountpoint $CAM_MOUNT"*) [ -n "$cam_loop" ] && echo "$cam_loop" ;;
    *) return 0 ;;
  esac
}

ops() { grep -v '^log ' "$calls" | tr '\n' ';'; }

# 1. Away: a request to SD unplugs the car, lets go of the USB store in
#    order (autofs snapshot mounts, the cam loop on it, the store), never
#    checks it, and connects the SD drive.
: > "$calls"
echo "$usbcam" > "$work/lun0"
echo sd > "$ACTIVE_STORE_FILE"
printf '%s\n' "x $USB_AUTOFS_ROOT/snap-000001 vfat ro 0 0" "y $USB_STORE_ROOT xfs rw 0 0" "z $SD_STORE_ROOT xfs rw 0 0" > "$PROC_MOUNTS"
drive_switch_locked 77
want="disable;umount -l $USB_AUTOFS_ROOT/snap-000001;umount -l /mnt/cam;losetup -d /dev/loop3;umount $USB_STORE_ROOT;connect sd;"
[ "$(ops)" = "$want" ] || fail "switch to SD did: $(ops)"
read -r st _ res rest < "$DRIVE_SWITCH_DONE"
[ "$st $res" = "sd ok" ] || fail "done file: $st $res"
[[ $rest == "req=77 detach_ms="*" reconnect_ms="*" car_gap_ms="* ]] || fail "request id or timings missing: $rest"
[ -e "$SD_FALLBACK_UNSAVED" ] || fail "footage on the SD fallback was not noted as still to keep"

# 1b. The car already has the SD drive (an archive cycle got there first):
#     its drive is not cycled again, and the USB store is still let go.
: > "$calls"
drive_switch_locked 78
grep -q "^disable\|^connect" "$calls" && fail "a car that already has the drive was cycled: $(ops)"
grep -q "^umount $USB_STORE_ROOT" "$calls" || fail "the USB store was kept mounted"
[[ "$(cat "$DRIVE_SWITCH_DONE")" == "sd "*" ok req=78 "* ]] || fail "no answer when nothing had to change"

# 1c. An unmount that hangs on a dead drive does not hold the car's drive back.
: > "$calls"
echo "$usbcam" > "$work/lun0"
eval "real_$(declare -f release_usb_store_mounts)"
release_usb_store_mounts() { sleep 5; }
USB_RELEASE_WAIT=0
t=$SECONDS
drive_switch_locked 79
[ $((SECONDS - t)) -lt 4 ] || fail "a hung unmount delayed the switch"
[[ "$(ops)" == *"connect sd;"* ]] || fail "no SD drive after a hung unmount"
eval "$(declare -f real_release_usb_store_mounts | sed '1s/real_//')"
USB_RELEASE_WAIT=3

# 2. Back: the car gets the USB drive first; the SD drive's check and its
#    snapshot wait until it has it.
: > "$calls"
echo usb > "$ACTIVE_STORE_FILE"
cam_loop=""
drive_switch_locked 80
want="disable;connect usb;"
[ "$(ops)" = "$want" ] || fail "switch back did: $(ops)"
read -r st _ res _ < "$DRIVE_SWITCH_DONE"
[ "$st $res" = "usb ok" ] || fail "done file after switch back: $st $res"
with_gadget_lock() { "$@"; }
tidy_sd_fallback
want="disable;connect usb;snapshot --store=sd --fallback nofsck;fsck $sdcam;"
[ "$(ops)" = "$want" ] || fail "tidying the SD fallback did: $(ops)"
[ ! -e "$SD_FALLBACK_UNSAVED" ] || fail "the kept fallback footage is still marked unsaved"
image_checked sd || fail "the SD fallback is not marked ready"
# Nothing recorded there since: no second check, no second snapshot.
: > "$calls"
tidy_sd_fallback
[ -z "$(ops)" ] || fail "an untouched SD fallback was tidied again: $(ops)"
# Written since: checked again.
sleep 0.02; echo more >> "$sdcam"
image_checked sd && fail "a written image still counts as checked"
# The snapshot failed: the footage stays marked as still to keep.
: > "$SD_FALLBACK_UNSAVED"
snapshot_stub() { return 1; }
: > "$calls"
tidy_sd_fallback
[ -e "$SD_FALLBACK_UNSAVED" ] || fail "a failed fallback snapshot was forgotten"
grep -q "^fsck" "$calls" && fail "the only copy was repaired before a snapshot kept it"
sd_fallback_untidy || fail "a failed fallback snapshot is not tried again"
snapshot_stub() { echo "snapshot $*" >> "$calls"; }
# The snapshot is not known to be on the card: still to keep.
sync() { [ "$1 $2" = "-f $SD_STORE_ROOT" ] || return 0; echo "sync" >> "$calls"; return "$sync_rc"; }
sync_rc=1
: > "$calls"
tidy_sd_fallback
[ "$(ops)" = "snapshot --store=sd --fallback nofsck;sync;" ] || fail "after a failed sync: $(ops)"
[ -e "$SD_FALLBACK_UNSAVED" ] || fail "footage marked as kept before its snapshot was on the card"
sync_rc=0
# The car went back to the SD drive meanwhile: its image is left alone.
: > "$calls"
echo "$sdcam" > "$work/lun0"
tidy_sd_fallback
[ -z "$(ops)" ] || fail "the SD drive was tidied while the car has it: $(ops)"
rm -f "$SD_FALLBACK_UNSAVED"

# 2b. The SD drive's check fails: its footage is in a snapshot all the same.
echo "$usbcam" > "$work/lun0"
sleep 0.02; echo more >> "$sdcam"; : > "$SD_FALLBACK_UNSAVED"; : > "$calls"
eval "ok_$(declare -f fix_errors_in_image)"
fix_errors_in_image() { return 1; }
tidy_sd_fallback
grep -q "^snapshot --store=sd --fallback" "$calls" || fail "no snapshot when the SD check fails"
[ ! -e "$SD_FALLBACK_UNSAVED" ] || fail "kept footage still marked unsaved after a failed check"
sd_fallback_untidy || fail "a failed SD check is not tried again"
eval "$(declare -f ok_fix_errors_in_image | sed '1s/ok_//')"

# 2c. An SD image the Pi still has attached is not checked.
loop_of() { local d i; read -r d i < <(stat -c '%d %i' "$1"); echo "/dev/loop9 $(( (d >> 8) & 0xfff )):$(( (d & 0xff) | ((d >> 12) & 0xfff00) )) $i"; }
loop_of "$sdcam" > "$work/loops"
: > "$calls"
tidy_sd_fallback
grep -q "^fsck" "$calls" && fail "an attached SD image was checked"
# ...and other files on a loop device don't matter.
loop_of "$usbcam" > "$work/loops"
: > "$calls"
tidy_sd_fallback
grep -q "^fsck $sdcam" "$calls" || fail "another file's loop held the SD check back"
rm -f "$work/loops"

# 2d. Back to the USB drive while the Pi still has its image: the car keeps
#     the SD drive and nothing is unplugged.
echo "$sdcam" > "$work/lun0"
loop_of "$usbcam" > "$work/loops"
: > "$calls"
drive_switch_locked 82 && fail "switched to an image the Pi still has"
grep -q "^disable\|^connect" "$calls" && fail "an image in use: did $(ops)"
rm -f "$work/loops"

# 2e. An SD recording that was never kept is kept before the car gets that
#     drive again.
echo "$usbcam" > "$work/lun0"
echo sd > "$ACTIVE_STORE_FILE"
: > "$SD_FALLBACK_UNSAVED"; note_car_store usb
: > "$calls"
drive_switch_locked 83
[[ "$(ops)" == *"snapshot --store=sd --fallback nofsck;"* ]] || fail "the earlier SD recording was not kept: $(ops)"
[ "$(cat "$work/lun0")" = "$sdcam" ] || fail "no SD drive after keeping its recording"
[ -e "$SD_FALLBACK_UNSAVED" ] || fail "the new SD recording is not marked as still to keep"
# That snapshot didn't reach the card: kept again at the next chance.
echo left > "$SD_FALLBACK_UNSAVED"
sync_rc=1
connect_usb_drives_to_host_locked
grep -qx left "$SD_FALLBACK_UNSAVED" || fail "an earlier SD recording marked as kept before its snapshot was on the card"
[ "$(cat "$work/lun0")" = "$sdcam" ] || fail "a failed sync kept the SD drive from the car"
sync_rc=0
connect_usb_drives_to_host_locked
# In use all along: no snapshot at every reconnect.
: > "$calls"
connect_usb_drives_to_host_locked
grep -q "^snapshot" "$calls" && fail "a snapshot at every reconnect on the SD drive"
rm -f "$SD_FALLBACK_UNSAVED"

# 3. A USB image that can't be presented: back to SD, reported as failed.
: > "$calls"
echo usb > "$ACTIVE_STORE_FILE"
connect_ok=(false true)
drive_switch_locked 81
[ "$(active_store)" = sd ] || fail "active store stayed usb after a failed USB connect"
[[ "$(ops)" == *"connect usb;connect sd;" ]] || fail "failed switch back did: $(ops)"
read -r st _ res _ < "$DRIVE_SWITCH_DONE"
[ "$st $res" = "sd failed" ] || fail "done file after a failed switch: $st $res"
connect_ok=(true)

# 4. The watcher acts on a request only, and only removes the one it did.
: > "$calls"
with_gadget_lock() {
  echo "locked $*" >> "$calls"
  if [ -e "$work/supersede" ]; then rm -f "$work/supersede"; echo "sd 2" > "$DRIVE_SWITCH_REQUEST"; fi
}
rm -f "$DRIVE_SWITCH_REQUEST"
DRIVE_SWITCH_POLL=0.1
( drive_switch_watcher ) & pid=$!
sleep 0.5
[ ! -s "$calls" ] || fail "no request, but the watcher acted: $(ops)"
: > "$work/supersede"
echo "sd 1" > "$DRIVE_SWITCH_REQUEST"
sleep 0.8
kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null || true
grep -q "^locked drive_switch_locked 1$" "$calls" || fail "the watcher ignored a request"
grep -q "^locked drive_switch_locked 2$" "$calls" || fail "a newer request was dropped with the older one"
[ ! -e "$DRIVE_SWITCH_REQUEST" ] || fail "the request was not removed after the switch"

# 4b. Boot with the USB drive and footage left on the SD drive: the watcher
#     looks before the car has its drive, and tidies once it has.
echo usb > "$ACTIVE_STORE_FILE"
rm -f "$work/lun0"
: > "$SD_FALLBACK_UNSAVED"
with_gadget_lock() { "$@"; }
: > "$calls"
( drive_switch_watcher ) & pid=$!
sleep 0.6
grep -q "^snapshot" "$calls" && fail "tidied before the car had its drive"
echo "$usbcam" > "$work/lun0"
sleep 1.2
kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null || true
grep -q "^snapshot --store=sd --fallback" "$calls" || fail "the footage left on the SD drive was not kept after the boot connect"
[ ! -e "$SD_FALLBACK_UNSAVED" ] || fail "still marked unsaved after the boot tidy"

# 5. Storage readiness follows the active store.
mkdir -p "$SD_STORE_ROOT" "$USB_STORE_ROOT"
echo data > "$SD_STORE_ROOT/cam_disk.bin"
echo sd > "$ACTIVE_STORE_FILE"
has_cam_disk || fail "SD car drive not seen"
usb_storage_ready || fail "SD storage not ready"
echo usb > "$ACTIVE_STORE_FILE"
rm -f "$usbcam"
has_cam_disk && fail "USB car drive seen while missing"
usb_storage_ready && fail "USB storage ready without its image"
echo data > "$USB_STORE_ROOT/cam_disk.bin"
has_cam_disk || fail "USB car drive not seen"
usb_storage_ready || fail "USB storage not ready"
rm -f "$ACTIVE_STORE_FILE"
[ "$(active_store)" = sd ] || fail "a missing active-store file is not sd"

# 6. Boot: no watcher answer in time means SD.
saved_whole_number() { local v="${!1-}"; case "$v" in ''|*[!0-9]*) echo "$2" ;; *) echo "$v" ;; esac; }
for t in :20 40:50 5:20 999:130 junk:20; do
  unset ACTIVE_STORE_WAIT; USB_DRIVE_BOOT_WAIT=${t%:*}
  echo sd > "$ACTIVE_STORE_FILE"
  wait_for_active_store
  [ "$ACTIVE_STORE_WAIT" = "${t#*:}" ] || fail "USB_DRIVE_BOOT_WAIT=${t%:*}: waits $ACTIVE_STORE_WAIT s"
done
rm -f "$ACTIVE_STORE_FILE"
ACTIVE_STORE_WAIT=0
: > "$calls"
wait_for_active_store
grep -q "using the SD drive" "$calls" || fail "no answer was not logged as SD"
REMOVABLE_USB_DRIVE=false
rm -f "$ACTIVE_STORE_FILE"
: > "$calls"
wait_for_active_store
[ ! -s "$calls" ] || fail "wait_for_active_store acted outside removable mode"
REMOVABLE_USB_DRIVE=true

# 7. Archive list: links into an away USB store are held back and counted;
#    fallback RecentClips are added when enabled.
lower=$work/TeslaCam
mkdir -p "$lower/SavedClips/e1" "$lower/RecentClips/2026-12-01"
ln -s "$USB_AUTOFS_ROOT/snap-000001/TeslaCam/SavedClips/e1/a.mp4" "$lower/SavedClips/e1/a.mp4"
ln -s "$SD_AUTOFS_ROOT/snap-000001/TeslaCam/SavedClips/e1/b.mp4" "$lower/SavedClips/e1/b.mp4"
ln -s "$SD_AUTOFS_ROOT/snap-000002/TeslaCam/RecentClips/c.mp4" "$lower/RecentClips/2026-12-01/c.mp4"
ln -s "$SD_AUTOFS_ROOT/snap-000001/TeslaCam/RecentClips/d.mp4" "$lower/RecentClips/2026-12-01/d.mp4"
ln -s "$USB_AUTOFS_ROOT/snap-000002/TeslaCam/RecentClips/e.mp4" "$lower/RecentClips/2026-12-01/e.mp4"
mkdir -p "$SD_STORE_ROOT/snapshots/snap-000001" "$SD_STORE_ROOT/snapshots/snap-000002"
: > "$SD_STORE_ROOT/snapshots/snap-000002/fallback"
list=$work/list
printf '%s\n' SavedClips/e1/a.mp4 SavedClips/e1/b.mp4 > "$list"
ARCHIVE_RECENTCLIPS=false
archive_list_add_fallback_recents "$lower" "$list"
grep -qx 'RecentClips/2026-12-01/c.mp4' "$list" || fail "fallback RecentClips not added"
grep -q 'd.mp4\|e.mp4' "$list" && fail "non-fallback RecentClips added"
ARCHIVE_FALLBACK_RECENTCLIPS=false
printf '%s\n' SavedClips/e1/a.mp4 > "$list"
archive_list_add_fallback_recents "$lower" "$list"
grep -q 'RecentClips' "$list" && fail "fallback RecentClips added with the setting off"
ARCHIVE_FALLBACK_RECENTCLIPS=true
printf '%s\n' SavedClips/e1/a.mp4 SavedClips/e1/b.mp4 > "$list"
printf '%s\n' "z $SD_STORE_ROOT xfs rw 0 0" > "$PROC_MOUNTS"
: > "$calls"
archive_list_hold_away_store "$lower" "$list"
[ "$(cat "$list")" = SavedClips/e1/b.mp4 ] || fail "away list: $(tr '\n' ' ' < "$list")"
[ "$ARCHIVE_WAITING_FOR_USB" = 1 ] || fail "waiting count $ARCHIVE_WAITING_FOR_USB"
grep -q "Waiting for the USB drive: 1 file" "$calls" || fail "waiting not logged"
grep -q "ERROR\|failed" "$calls" && fail "waiting files counted as a failure"
# The same with the mode turned off and after a restart (no runtime files):
# the links stay, and must not count as files to archive on every cycle.
printf '%s\n' SavedClips/e1/a.mp4 SavedClips/e1/b.mp4 > "$list"
rm -rf "$STORES_RUN_DIR"
REMOVABLE_USB_DRIVE=false
removable_mode && fail "mode still on"
archive_list_hold_away_store "$lower" "$list" 2> "$work/err"
[ "$(cat "$list")" = SavedClips/e1/b.mp4 ] || fail "away list with the mode off: $(tr '\n' ' ' < "$list")"
[ -L "$lower/SavedClips/e1/a.mp4" ] || fail "a link into the away store was removed"
[ ! -s "$work/err" ] || fail "with the mode off: $(cat "$work/err")"
REMOVABLE_USB_DRIVE=true
mkdir -p "$STORES_RUN_DIR"
# Mounted: nothing held back.
printf '%s\n' SavedClips/e1/a.mp4 SavedClips/e1/b.mp4 > "$list"
printf '%s\n' "y $USB_STORE_ROOT xfs rw 0 0" > "$PROC_MOUNTS"
archive_list_hold_away_store "$lower" "$list"
[ "$(wc -l < "$list")" = 2 ] || fail "a mounted USB store's links were held back"

# 8. The drive the car is not on: its own reserve, its own snapshots.
stat() {
  case "$*" in
    *"$SD_STORE_ROOT/cam_disk.bin"*) echo "1000000 4096 1000" ;;
    *) echo "1000000000 4096 900000000" ;;
  esac
}
run_space_manager() { echo "space $5" >> "$calls"; }
printf '%s\n' "y $USB_STORE_ROOT xfs rw 0 0" "z $SD_STORE_ROOT xfs rw 0 0" > "$PROC_MOUNTS"
echo usb > "$ACTIVE_STORE_FILE"; : > "$calls"
freespace_pass_other_store
[ "$(ops)" = "space sd;" ] || fail "a full inactive SD drive was not cleaned: $(ops)"
echo sd > "$ACTIVE_STORE_FILE"; : > "$calls"
freespace_pass_other_store
[ -z "$(ops)" ] || fail "a USB drive with room was cleaned: $(ops)"
unset -f stat
archive_auto_delete_enabled() { :; }
ARCHIVE_VERIFY_LEDGER=$work/ledger; echo x > "$ARCHIVE_VERIFY_LEDGER"
auto_delete_verified_snapshots_in() { echo "autodelete $1" >> "$calls"; }
: > "$calls"
auto_delete_verified_snapshots
[ "$(ops)" = "autodelete $SD_STORE_ROOT/snapshots;autodelete $USB_STORE_ROOT/snapshots;" ] || fail "auto-delete looked at: $(ops)"
printf '%s\n' "z $SD_STORE_ROOT xfs rw 0 0" > "$PROC_MOUNTS"; : > "$calls"
auto_delete_verified_snapshots
[ "$(ops)" = "autodelete $SD_STORE_ROOT/snapshots;" ] || fail "auto-delete looked at an away drive: $(ops)"

if [ "$failures" -gt 0 ]; then echo "$failures failure(s)"; exit 1; fi
echo "archiveloop-drive-switch: ok"
