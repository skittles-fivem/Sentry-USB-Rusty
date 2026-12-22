#!/bin/bash
# Boot clean + connect (run/archiveloop) checks the drive images once, with
# the gadget lock held from the clean through the bind:
#  - the boot path runs fix_errors_in_images once, under the lock;
#  - a failed umount (or an image still attached, at the clean's check or
#    after it) brings the second pass back, and the skip covers one connect;
#  - a normal (non-boot) connect still checks the images;
#  - nested with_gadget_lock calls don't deadlock;
#  - a failed boot connect falls back to the normal retrying path;
#  - the lock-chime request before the bind is bounded in time;
#  - a loop device that detaches within the poll window still lets the
#    second pass be skipped; one that stays is logged and checked again;
#  - the boot connect skips its redundant disable_gadget only while the
#    gadget directory is absent, and never sleeps after the bind;
#  - snapshot TOC recovery is not part of the connect (it runs after the
#    boot snapshot, outside the lock, at low I/O priority);
#  - a failed connect never leaves the skip or the boot-sync flag set for a
#    later connect in the same lock hold;
#  - wait_for_loop_detach waits up to 1 s for a detached loop to let go.
# Production functions are extracted and run against stubs; nothing touches
# a real gadget, loop device or mount.
# shellcheck disable=SC2016,SC2317,SC2034
set -euo pipefail

script=${1:-run/archiveloop}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script"
}
for fn in with_gadget_lock run_bounded disconnect_usb_drives_from_host \
  disconnect_usb_drives_from_host_locked drive_images_attached \
  boot_clean_and_connect_locked boot_clean_and_connect cam_cleanup_owed cam_cleanup_stores connect_usb_drives_to_host \
  connect_usb_drives_to_host_locked connect_usb_at_startup unmount_mount_point \
  unmount_cam_file ensure_cam_file_is_mounted clean_cam_mount cam_trim_due \
  release_www_media_mounts path_is_mounted log_attached_drive_images boot_sync_media_mounted \
  www_media_hold www_media_unhold www_media_mounted log_mount_holders lock_chime_request \
  lock_chime_randomize record_gadget_bound wait_out_min_bound_time wait_for_loop_detach; do
  src=$(extract "$fn")
  [ -n "$src" ] || { echo "$fn not found in $script" >&2; exit 1; }
  src=${src//\/root\/bin\/disable_gadget.sh/test_disable_gadget}
  src=${src//\/root\/bin\/enable_gadget.sh/test_enable_gadget}
  eval "$src"
done

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }

LOG_FILE="$work/log"
: > "$LOG_FILE"
# Subshells (the lock holder) can't update counters in this shell: use files.
log() { printf '%s\n' "$*" >> "$LOG_FILE"; }
count() { [ -e "$work/$1" ] && wc -l < "$work/$1" | tr -d ' ' || echo 0; }
bump() { echo x >> "$work/$1"; }

GADGET_CYCLE_LOCK="$work/gadget.lock"
CAM_MOUNT="$work/cam"
CAM_CLEANUP_PENDING="$work/cleanup_pending"
CAM_CLEANUP_DEFERRED="$work/cleanup_deferred"
CAM_MEDIA_SYNC_STAMP="$work/media_stamp"
EXFAT_RECLAIM_STAMP="$work/reclaim_stamp"
CAM_TRIM_STAMP="$work/trim_stamp"
mkdir -p "$CAM_MOUNT"
USB_GADGET_DIR="$work/gadget"
WWW_MEDIA_FS="$work/fs"
PROC_MOUNTS="$work/mounts"
: > "$PROC_MOUNTS"
DRIVE_IMAGES_DETACH_WAIT_TENTHS=15
WWW_MEDIA_HOLD="$work/media-held"
WWW_MEDIA_UMOUNT_TRIES=5
GADGET_BOUND_STAMP="$work/bound-uptime"
GADGET_MIN_BOUND_SECONDS=5

# Lock state seen by a different process, from inside the stubs.
lock_is_held() { ! flock -n "$GADGET_CYCLE_LOCK" true; }

status_led_archive() { :; }
clear_archive_status() { :; }
usb_storage_ready() { return 0; }
boot_mark() { :; }
archive_cancel_requested() { return 1; }
removable_mode() { return 1; }
archive_stop_requested() { archive_cancel_requested; }
archive_run_command() { "$@"; }
clean_empty_cam_directories() { :; }
trim_free_space() { bump trim; }
clear_cam_cleanup_pending() { :; }
sync_disk_media_to_host() { :; }
sync_user_media_to_cam() { :; }
sync_disk_media_to_host_mounted() { :; }
sync_user_media_to_cam_mounted() { :; }
clear_stale_media_opts_caches() { :; }
record_cam_media_sync_success() { :; }
# TOC recovery is no longer part of the connect.
recover_one_snapshot_toc() { bump toc; }
wait_for_usb_storage() { bump wait_storage; }
sleep() { echo "$*" >> "$work/sleeps"; if [ "${REAL_SLEEP:-0}" = 1 ]; then command sleep "$@"; fi; }
ls() { :; }
curl() { :; }
has_cam_disk() { return 0; }
test_disable_gadget() { bump disable; return 0; }
enable_result=0
test_enable_gadget() {
  bump enable
  lock_is_held || bump enable_unlocked
  [ "$(cat "$work/enable_result" 2>/dev/null || echo 0)" = 0 ] || return 1
  : > "$work/active"
}
usb_gadget_is_active() { [ -e "$work/active" ]; }
fix_errors_in_images() {
  bump fsck
  lock_is_held || bump fsck_unlocked
}
ensure_mountpoint_is_mounted_with_retry() { bump mount; }
umount() {
  bump umount
  case "$*" in
    *-l*) return 0 ;;
    *) return "$(cat "$work/umount_result" 2>/dev/null || echo 0)" ;;
  esac
}
# Lists $work/losetup's back files; the diagnostic's NAME,BACK-FILE,AUTOCLEAR
# query gets a loop name and autoclear column too.
default_losetup() {
  case "$*" in
    *NAME*) sed 's#^#/dev/loop5 #; s#$# 1#' "$work/losetup" 2>/dev/null || true ;;
    *) cat "$work/losetup" 2>/dev/null || true ;;
  esac
}
losetup() { default_losetup "$@"; }

reset() {
  rm -f "$work"/{fsck,fsck_unlocked,disable,enable,enable_unlocked,mount,umount,trim,active,umount_result,losetup,enable_result,wait_storage,sleeps,losetup_calls,toc}
  rm -f "$WWW_MEDIA_HOLD" "$GADGET_BOUND_STAMP"
  rm -rf "$USB_GADGET_DIR"
  : > "$LOG_FILE"
}

# Run "$@" with a 10 s deadline (a deadlock would hang forever).
bounded() {
  ( "$@" ) &
  local pid=$! i
  for i in $(seq 100); do
    kill -0 "$pid" 2>/dev/null || break
    command sleep 0.1
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill -9 "$pid" 2>/dev/null || true
    return 124
  fi
  wait "$pid"
}

# 1. Boot: one fsck pass, under the lock, then the bind (also under it).
reset
rc=0
bounded boot_clean_and_connect || rc=$?
[ "$rc" = 0 ] || fail "boot clean+connect failed or deadlocked (rc=$rc)"
[ "$(count fsck)" = 1 ] || fail "boot ran fix_errors_in_images $(count fsck) times, expected 1"
[ "$(count fsck_unlocked)" = 0 ] || fail "an image check ran without the gadget lock"
[ "$(count enable_unlocked)" = 0 ] || fail "the bind ran without the gadget lock"
# The clean released the gadget; with no gadget directory left the connect
# does not run disable_gadget.sh a second time.
[ "$(count disable)" = 1 ] || fail "expected only the clean's disable_gadget (got $(count disable))"
grep -q 'USB gadget already released' "$LOG_FILE" || fail "skipped second disable not logged"
[ "$(count enable)" = 1 ] || fail "expected one bind"
grep -q 'skipping second fsck' "$LOG_FILE" || fail "skip not logged"
lock_is_held && fail "lock still held after boot"
[ "$(count toc)" = 0 ] || fail "TOC recovery ran inside the boot connect"
[ ! -e "$WWW_MEDIA_HOLD" ] || fail "media hold left after the boot lock hold"
# B1: no fixed wait after the bind (nothing else sleeps on this path).
grep -qx 5 "$work/sleeps" 2>/dev/null && fail "connect still sleeps 5 s after the bind"
[ ! -s "$work/sleeps" ] || fail "unexpected sleeps on the boot path: $(tr '\n' ' ' < "$work/sleeps")"

# 1b. A gadget directory present at the connect (something re-created it):
# the connect disables it again, as before.
reset
test_disable_gadget() { bump disable; [ "$(count disable)" != 1 ] || mkdir -p "$USB_GADGET_DIR"; return 0; }
bounded boot_clean_and_connect || fail "boot with a gadget dir failed"
[ "$(count disable)" = 2 ] || fail "gadget dir present: expected the connect to disable again (got $(count disable))"
[ "$(count fsck)" = 1 ] || fail "gadget dir present: expected 1 fsck pass, got $(count fsck)"
test_disable_gadget() { bump disable; return 0; }

# 2. A failed plain umount (lazy umount succeeds) brings back the second pass.
reset
echo 1 > "$work/umount_result"
bounded boot_clean_and_connect || fail "boot with lazy umount failed"
[ "$(count fsck)" = 2 ] || fail "failed umount: expected 2 fsck passes, got $(count fsck)"
[ "$(count fsck_unlocked)" = 0 ] || fail "failed umount: a check ran without the lock"

# 3. An image still attached to a loop device brings back the second pass.
reset
printf '/backingfiles/cam_disk.bin\n' > "$work/losetup"
bounded boot_clean_and_connect || fail "boot with attached image failed"
[ "$(count fsck)" = 2 ] || fail "attached image: expected 2 fsck passes, got $(count fsck)"

grep -q 'still attached to a loop device after 1.5 s' "$LOG_FILE" || fail "attached image: diagnostic not logged"
grep -q 'attached: .*cam_disk.bin' "$LOG_FILE" || fail "attached image: holder line not logged"
[ "$(grep -cx 0.1 "$work/sleeps")" -ge 15 ] || fail "attached image: expected the 0.1 s poll, sleeps: $(sort "$work/sleeps" | uniq -c | tr '\n' ' ')"

# 3a. A loop still detaching (listed for the first 3 polls, then gone)
# still lets the connect skip the second pass.
reset
losetup() {
  echo x >> "$work/losetup_calls"
  [ "$(count losetup_calls)" -gt 3 ] || echo /backingfiles/cam_disk.bin
}
bounded boot_clean_and_connect || fail "boot with a detaching loop failed"
[ "$(count fsck)" = 1 ] || fail "detaching loop: expected 1 fsck pass, got $(count fsck)"
grep -q 'skipping second fsck' "$LOG_FILE" || fail "detaching loop: skip not logged"
grep -q 'still attached' "$LOG_FILE" && fail "detaching loop: diagnostic logged although it detached"
losetup() { default_losetup "$@"; }

# 3b. losetup itself failing counts as attached.
reset
losetup() { return 1; }
bounded boot_clean_and_connect || fail "boot with failing losetup failed"
[ "$(count fsck)" = 2 ] || fail "losetup failure: expected 2 fsck passes, got $(count fsck)"
losetup() { default_losetup "$@"; }

# 3c. Each attached-image guard on its own. An image attached after the
# clean's check (here: during the clean, after the flag was set) must bring
# the connect's own check back (connect-side guard alone).
reset
trim_free_space() { bump trim; : > "$work/attach_now"; }
losetup() { [ ! -e "$work/attach_now" ] || echo /backingfiles/music_disk.bin; }
bounded boot_clean_and_connect || fail "boot with image attached after the check failed"
[ "$(count trim)" = 1 ] || fail "3c fixture: the boot clean did not reach the trim"
[ "$(count fsck)" = 2 ] || fail "image attached after the clean's check: expected 2 fsck passes, got $(count fsck)"
rm -f "$work/attach_now"
# An image attached while the clean checked (gone again by the connect) must
# keep the flag unset (disconnect-side guard alone).
reset
: > "$work/attached_until_trim"
trim_free_space() { bump trim; rm -f "$work/attached_until_trim"; }
losetup() { [ ! -e "$work/attached_until_trim" ] || echo /backingfiles/cam_disk.bin; }
bounded boot_clean_and_connect || fail "boot with image attached during the check failed"
[ "$(count fsck)" = 2 ] || fail "image attached during the clean's check: expected 2 fsck passes, got $(count fsck)"
trim_free_space() { bump trim; }
losetup() { default_losetup "$@"; }

# 3d. The skip covers one connect only: a later connect in the same lock
# hold (and process) checks the images again.
reset
boot_then_connect() {
  boot_clean_and_connect_locked boot && rm -f "$work/active" &&
    connect_usb_drives_to_host_locked
}
bounded with_gadget_lock boot_then_connect || fail "boot then connect failed"
[ "$(count fsck)" = 2 ] || fail "a later connect reused the boot skip ($(count fsck) passes, expected 2)"

# 4. A non-boot connect still checks the images, even after a boot-style
# disconnect in the same process.
reset
bounded connect_usb_drives_to_host || fail "normal connect failed"
[ "$(count fsck)" = 1 ] || fail "normal connect: expected 1 fsck pass, got $(count fsck)"
# Without BOOT_SINGLE_CHECK a disconnect + connect in one hold checks twice.
reset
plain_cycle() {
  disconnect_usb_drives_from_host_locked && connect_usb_drives_to_host_locked
}
bounded with_gadget_lock plain_cycle || fail "plain disconnect+connect failed"
[ "$(count fsck)" = 2 ] || fail "non-boot disconnect+connect skipped a check ($(count fsck) passes)"

# 5. A clean that never reaches the disconnect (cleanup deferred) leaves the
# connect's own check in place.
reset
: > "$CAM_CLEANUP_DEFERRED"
bounded boot_clean_and_connect || fail "boot with deferred cleanup failed"
[ "$(count fsck)" = 1 ] || fail "deferred cleanup: connect must check the images itself"
[ "$(count disable)" = 1 ] || fail "deferred cleanup: expected only the connect's disable"
rm -f "$CAM_CLEANUP_DEFERRED"

# 6. A failed mount after the check brings the second pass back.
reset
ensure_mountpoint_is_mounted_with_retry() { bump mount; return 1; }
bounded boot_clean_and_connect || fail "boot with failed mount should still connect"
[ "$(count fsck)" = 2 ] || fail "failed mount: expected 2 fsck passes, got $(count fsck)"
ensure_mountpoint_is_mounted_with_retry() { bump mount; }

# 7. Nested with_gadget_lock in the same holder runs directly; the flag is
# not exported, so a child process never inherits it.
reset
inner() { with_gadget_lock bash -c '[ -z "${GADGET_LOCK_HELD:-}" ]'; }
bounded with_gadget_lock inner || fail "nested lock deadlocked or leaked GADGET_LOCK_HELD to a child"

# 8. run_bounded's worker holds no lock and clears the flag.
reset
REAL_SLEEP=1
bounded with_gadget_lock run_bounded 5 3 bash -c 'exit 0' || fail "run_bounded inside the lock failed"
worker_flag() { [ -z "${GADGET_LOCK_HELD:-}" ]; }
bounded with_gadget_lock run_bounded 5 3 worker_flag || fail "run_bounded worker kept GADGET_LOCK_HELD"
REAL_SLEEP=0

# 9. A failed boot connect falls back to the normal (two-pass) retry path.
reset
echo 1 > "$work/enable_result"
connect_usb_drives_to_host() {
  bump retry_connect
  echo 0 > "$work/enable_result"
  with_gadget_lock connect_usb_drives_to_host_locked
}
rm -f "$work/retry_connect"
bounded boot_clean_and_connect || fail "fallback path failed"
[ "$(count retry_connect)" = 1 ] || fail "fallback did not retry the connect"
[ "$(count wait_storage)" = 1 ] || fail "fallback did not wait for storage"
[ -e "$work/active" ] || fail "fallback did not present the drive"
# boot pass (1) + boot connect's second pass skipped + retry connect's own pass
[ "$(count fsck)" = 2 ] || fail "fallback: expected the retry to check the images again, got $(count fsck)"
# If the failed attempt left the drive bound, the retry is skipped.
reset
echo 1 > "$work/enable_result"
usb_gadget_is_active() { [ -e "$work/active" ] || [ -e "$work/bound_anyway" ]; }
: > "$work/bound_anyway"
rm -f "$work/retry_connect"
bounded boot_clean_and_connect || fail "fallback with bound drive failed"
[ "$(count retry_connect)" = 0 ] || fail "retried although the drive was bound"
rm -f "$work/bound_anyway"

# 10. No cam disk: the normal startup connect.
reset
has_cam_disk() { return 1; }
rm -f "$work/retry_connect"
bounded boot_clean_and_connect || fail "no-cam boot failed"
[ "$(count retry_connect)" = 1 ] || fail "no-cam boot did not use connect_usb_at_startup"
has_cam_disk() { return 0; }

# 11. The lock-chime request before the bind has a time limit.
grep -q 'curl -sf --connect-timeout 1 --max-time 10 -X POST "http://127.0.0.1:${SENTRYUSB_PORT:-80}/api/lockchime/randomize-on-connect"' "$script" ||
  fail "lock-chime curl must be bounded"
grep -q '28) log "Lock chime randomize took over 10 s' "$script" ||
  fail "a lock-chime time-out must be logged"
# The log line must not mark the stage as failed (log() matches "timed out").
grep 'Lock chime randomize took' "$script" | grep -qv 'timed out' ||
  fail "lock-chime time-out log must not use a failure keyword"
if command -v python3 >/dev/null && command -v timeout >/dev/null; then
  port_file="$work/port"
  python3 - "$port_file" <<'PY' &
import socket, sys, time
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(5)
open(sys.argv[1], "w").write(str(s.getsockname()[1]))
conns = []
end = time.time() + 30
while time.time() < end:
    s.settimeout(1)
    try:
        conns.append(s.accept()[0])  # accept and never answer
    except socket.timeout:
        pass
PY
  server=$!
  for _ in $(seq 50); do [ -s "$port_file" ] && break; command sleep 0.1; done
  port=$(cat "$port_file")
  start=$SECONDS
  curl_rc=0
  command curl -sf --connect-timeout 1 --max-time 10 -X POST "http://127.0.0.1:${port}/api/lockchime/randomize-on-connect" > /dev/null 2>&1 || curl_rc=$?
  elapsed=$((SECONDS - start))
  [ "$curl_rc" = 28 ] || fail "wedged server: expected curl's time-limit exit 28, got $curl_rc"
  kill "$server" 2>/dev/null || true
  wait "$server" 2>/dev/null || true
  [ "$elapsed" -le 12 ] || fail "bounded curl took ${elapsed}s against a wedged server"
fi

# 12. TOC recovery runs once, in the main boot path after the boot snapshot,
# outside the gadget lock, at the lowest best-effort I/O priority.
main_boot=$(awk '/^  boot_clean_and_connect$/ {k=1} k {print} k && /^fi$/ {exit}' "$script")
[[ "$main_boot" == *'make_snapshot.sh && cycle_snapshot_taken || cycle_snapshot_failed "ERROR: boot make_snapshot.sh failed'*'recover_snapshot_toc_at_low_priority'* ]] ||
  fail "TOC recovery is not after the boot snapshot"
[ "$(grep -c '^ *recover_snapshot_toc_at_low_priority$' "$script")" = 1 ] || fail "TOC recovery should have one call site"
[ "$(grep -c '^ *recover_one_snapshot_toc$' "$script")" = 1 ] || fail "recover_one_snapshot_toc should only run from the low-priority wrapper"
low=$(extract recover_snapshot_toc_at_low_priority)
[[ "$low" == *'ionice -c2 -n7 -p "$BASHPID"'*'recover_one_snapshot_toc'* ]] || fail "TOC recovery not at low I/O priority"

# 13. A connect that fails in the same lock hold (no subshell between them)
# leaves neither the skip nor the boot-sync flag behind.
reset
printf '/dev/loop7 %s/Music vfat rw 0 0\n' "$WWW_MEDIA_FS" > "$PROC_MOUNTS"
umount() { return 32; }
IMAGES_CHECKED_GADGET_DOWN=1 BOOT_MEDIA_SYNCED=1
GADGET_LOCK_HELD=1
connect_usb_drives_to_host_locked && fail "connect with a busy media mount succeeded"
[ "$IMAGES_CHECKED_GADGET_DOWN" = 0 ] && [ "$BOOT_MEDIA_SYNCED" = 0 ] ||
  fail "busy media mount: flags left set ($IMAGES_CHECKED_GADGET_DOWN/$BOOT_MEDIA_SYNCED)"
: > "$PROC_MOUNTS"
umount() { bump umount; case "$*" in *-l*) return 0 ;; *) return "$(cat "$work/umount_result" 2>/dev/null || echo 0)" ;; esac; }
# fsck2 finding a still-mounted image.
fix_errors_in_images() { return 3; }
IMAGES_CHECKED_GADGET_DOWN=0 BOOT_MEDIA_SYNCED=1
connect_usb_drives_to_host_locked && fail "connect with a still-mounted image succeeded"
[ "$BOOT_MEDIA_SYNCED" = 0 ] || fail "still-mounted image: BOOT_MEDIA_SYNCED left set"
fix_errors_in_images() { bump fsck; lock_is_held || bump fsck_unlocked; }
# The gadget cannot be released.
mkdir -p "$USB_GADGET_DIR"
test_disable_gadget() { return 1; }
IMAGES_CHECKED_GADGET_DOWN=0 BOOT_MEDIA_SYNCED=1
connect_usb_drives_to_host_locked && fail "connect without a released gadget succeeded"
[ "$BOOT_MEDIA_SYNCED" = 0 ] || fail "gadget not released: BOOT_MEDIA_SYNCED left set"
test_disable_gadget() { bump disable; return 0; }
GADGET_LOCK_HELD=
rm -rf "$USB_GADGET_DIR"

# 14. The production detach poll is 1.5 s (tests pin their own value).
grep -q '^DRIVE_IMAGES_DETACH_WAIT_TENTHS=${DRIVE_IMAGES_DETACH_WAIT_TENTHS:-15}$' "$script" ||
  fail "drive_images_attached's production wait changed"

# 15. wait_for_loop_detach: a loop that lets go within the second returns
# quietly; one still bound after 10 polls is logged; a loop already reused
# for another file is not waited for. fix_errors_in_image calls it after a
# successful detach.
reset
SYS_BLOCK="$work/sys"
mkdir -p "$SYS_BLOCK/loop3/loop"
echo /backingfiles/music_disk.bin > "$SYS_BLOCK/loop3/loop/backing_file"
polls=0
sleep() { echo "$*" >> "$work/sleeps"; polls=$((polls + 1)); [ "$polls" -lt 3 ] || : > "$SYS_BLOCK/loop3/loop/backing_file"; }
wait_for_loop_detach /dev/loop3 /backingfiles/music_disk.bin
[ "$(count sleeps)" = 3 ] || fail "detaching loop: expected 3 polls, got $(count sleeps)"
grep -q 'still bound' "$LOG_FILE" && fail "detaching loop logged as still bound"
reset
echo /backingfiles/music_disk.bin > "$SYS_BLOCK/loop3/loop/backing_file"
sleep() { echo "$*" >> "$work/sleeps"; }
wait_for_loop_detach /dev/loop3 /backingfiles/music_disk.bin
[ "$(count sleeps)" = 10 ] || fail "bound loop: expected 10 polls of 0.1 s, got $(count sleeps)"
grep -q 'loop loop3 still bound to /backingfiles/music_disk.bin' "$LOG_FILE" || fail "bound loop not logged"
reset
echo /backingfiles/snapshots/snap-000001/snap.bin > "$SYS_BLOCK/loop3/loop/backing_file"
wait_for_loop_detach /dev/loop3 /backingfiles/music_disk.bin
[ "$(count sleeps)" = 0 ] || fail "reused loop: waited for another file"
grep -q 'wait_for_loop_detach "$loopback" "$image"' "$script" || fail "fix_errors_in_image no longer waits for the detach"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop boot single-fsck tests passed"
