#!/bin/bash
# fix_errors_in_images (run/archiveloop) checks the drive images in
# parallel, each on its own loop device:
#  - the images really are checked concurrently;
#  - each image's log block lands in the real log whole, in the fixed order
#    cam, music, boombox, lightshow;
#  - the reclaim mount is released once, before the workers, and never by a
#    worker (the cam worker may be using it for its own reclaim);
#  - the fsck.exfat --rescue probe runs once, in the parent;
#  - a worker returning IMAGE_STILL_MOUNTED makes the set return it;
#  - an unreleasable reclaim mount stops everything before any fsck;
#  - no scratch directory is left behind, and startup removes leftovers;
#  - a board with less memory than FSCK_PARALLEL_MIN_MEM_KB (or unreadable
#    meminfo) checks them one by one.
# Production functions are extracted and run against stubs.
# shellcheck disable=SC2016,SC2317,SC2034
set -euo pipefail

script=${1:-run/archiveloop}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# The car-drive stores with only the SD one, as without a removable USB drive.
# shellcheck source=run/stores.sh
STORES_RUN_DIR="$work/no-stores" SD_STORE_ROOT="$work/backingfiles" SD_AUTOFS_ROOT="/tmp/snapshots" USB_STORE_ROOT="$work/no-usb"
source "$(dirname "$0")/../run/stores.sh"

extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script"
}
images_dir="$work/backingfiles"
mkdir -p "$images_dir"
for fn in fix_errors_in_images fix_errors_in_image release_exfat_reclaim_mount \
  exfat_fsck_supports_rescue wait_for_loop_detach fsck_parallel_fits_memory; do
  src=$(extract "$fn")
  [ -n "$src" ] || { echo "$fn not found in $script" >&2; exit 1; }
  src=${src//\/sbin\/fsck/test_fsck}
  src=${src//\/backingfiles/$images_dir}
  eval "$src"
done
real_release=$(declare -f release_exfat_reclaim_mount)
eval "${real_release/release_exfat_reclaim_mount/real_release_exfat_reclaim_mount}"

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
bump() { echo x >> "$work/$1"; }
count() { [ -e "$work/$1" ] && wc -l < "$work/$1" | tr -d ' ' || echo 0; }

LOG_FILE="$work/log"
EXFAT_RECLAIM_MOUNT="$work/exfat-reclaim"
EXFAT_RECLAIM_STAMP="$work/exfat-reclaimed"
IMAGE_STILL_MOUNTED=2
FSCK_WORK_PREFIX="$work/tmp/sentryusb-fsck."
FSCK_PARALLEL_MIN_MEM_KB=786432
SYS_BLOCK="$work/sys"
PROC_MEMINFO="$work/meminfo"
printf 'MemTotal:        3884000 kB\nMemFree:          100000 kB\n' > "$PROC_MEMINFO"
mkdir -p "$work/tmp"
log() { printf '%s\n' "$*" >> "$LOG_FILE"; }
timestamp() { while IFS= read -r line; do printf '%s%s\n' "$1" "$line"; done; }
sleep() { :; }

leftover=false
mountpoint() { [ "$2" = "$EXFAT_RECLAIM_MOUNT" ] && [ "$leftover" = true ]; }
umount() { return 32; }
release_exfat_reclaim_mount() {
  [ "${FSCK_SKIP_RECLAIM_RELEASE:-0}" != 1 ] || bump worker_release
  bump release
  real_release_exfat_reclaim_mount "$@"
}
losetup_find_show() {
  local img=${*: -1}
  # Attaches are serialized (FSCK_ATTACH_LOCK): no two at once.
  if [ -n "${FSCK_ATTACH_LOCK:-}" ]; then
    mkdir "$work/attaching" 2>/dev/null || bump concurrent_attach
    command sleep 0.02
    rmdir "$work/attaching" 2>/dev/null || true
  else
    bump unlocked_attach
  fi
  case "${img##*/}" in
    cam_disk.bin) echo /dev/loop11 ;; music_disk.bin) echo /dev/loop12 ;;
    boombox_disk.bin) echo /dev/loop13 ;; lightshow_disk.bin) echo /dev/loop14 ;;
    *) echo /dev/loop15 ;;
  esac
}
losetup() { :; }
fstype=vfat
blkid() { echo "$fstype"; }
fsck.exfat() { bump help; echo '  -s | --rescue        Assign orphaned clusters to files'; }
reclaim_rc=0
reclaim_exfat_lost_found() { bump reclaim; return "$reclaim_rc"; }
fsck_delay=0.3
test_fsck() {
  echo "fsck $1 start"
  command sleep "$fsck_delay"
  echo "fsck $1 done"
}

reset() {
  rm -f "$work"/{release,worker_release,help,reclaim,log,concurrent_attach,unlocked_attach}
  : > "$LOG_FILE"
  leftover=false fstype=vfat reclaim_rc=0 fsck_delay=0.3
  unset EXFAT_FSCK_RESCUE
  rm -f "$images_dir"/*
  for i in "$@"; do : > "$images_dir/${i}_disk.bin"; done
}

# 1. Concurrency: four images at 0.3 s each finish well under 4 x 0.3 s.
reset cam music boombox lightshow
usec() { local t=${EPOCHREALTIME/[.,]/}; echo "$((10#$t))"; }
start=$(usec)
rc=0
fix_errors_in_images || rc=$?
elapsed_ms=$(( ($(usec) - start) / 1000 ))
[ "$rc" = 0 ] || fail "clean images returned $rc"
(( elapsed_ms < 800 )) || fail "4 images took ${elapsed_ms} ms; expected them checked in parallel (< 800 ms)"

# 2. Log blocks: whole, in the fixed order.
order=$(grep -o 'Running fsck on [^ ]*' "$LOG_FILE" | sed 's#.*/##; s#\.\.\.##' | tr '\n' ' ')
[ "$order" = "cam_disk.bin music_disk.bin boombox_disk.bin lightshow_disk.bin " ] || fail "log order: '$order'"
for i in cam music boombox lightshow; do
  block=$(awk -v img="${i}_disk.bin" '
    $0 ~ "Running fsck on .*/" img {on=1}
    on {print}
    on && $0 ~ "Finished fsck on .*/" img {exit}' "$LOG_FILE")
  n=$(printf '%s\n' "$block" | wc -l)
  [ "$n" = 4 ] || fail "$i: log block not contiguous ($n lines): $block"
  [[ $block == *"fsck /dev/loop1"*" start"*"done"* ]] || fail "$i: fsck output missing from its block"
done

# 3. Shared state: one release, in the parent; one --rescue probe.
reset cam music boombox lightshow
fstype=exfat
fix_errors_in_images || fail "exfat cam check failed"
[ "$(count release)" = 1 ] || fail "reclaim mount released $(count release) times, expected once"
[ "$(count worker_release)" = 0 ] || fail "a worker released the reclaim mount"
[ "$(count help)" = 1 ] || fail "fsck.exfat --help ran $(count help) times, expected once"
[ "$(count reclaim)" = 1 ] || fail "expected one reclaim (cam only), got $(count reclaim)"
[ "${EXFAT_FSCK_RESCUE:-}" = yes ] || fail "the --rescue probe was not cached in the parent"
[ "$(count concurrent_attach)" = 0 ] || fail "two workers attached a loop device at the same time"
[ "$(count unlocked_attach)" = 0 ] || fail "a parallel worker attached without the attach lock"

# 4. A cam worker whose reclaim may have left the image mounted.
reset cam music boombox
fstype=exfat reclaim_rc=1
rc=0
fix_errors_in_images || rc=$?
[ "$rc" = "$IMAGE_STILL_MOUNTED" ] || fail "still-mounted cam: returned $rc, expected $IMAGE_STILL_MOUNTED"
grep -q 'Finished fsck on .*boombox_disk.bin' "$LOG_FILE" || fail "other images are still checked (and logged)"

# 5. An ordinary fsck problem (or none) is not returned.
reset cam music
fix_errors_in_image() { [ "${1##*/}" != music_disk.bin ] || return 1; }
fix_errors_in_images || fail "an ordinary fsck problem failed the image set"
eval "$(extract fix_errors_in_image | sed "s#/sbin/fsck#test_fsck#g")"

# 6. An unreleasable reclaim mount: no fsck at all.
reset cam music
leftover=true
rc=0
fix_errors_in_images || rc=$?
[ "$rc" = "$IMAGE_STILL_MOUNTED" ] || fail "stuck reclaim mount: returned $rc"
grep -q 'Running fsck' "$LOG_FILE" && fail "an image was checked while the reclaim mount was stuck"
grep -q 'not checking the disk images' "$LOG_FILE" || fail "stuck reclaim mount not logged"

# 7. No scratch directory is left behind; startup removes leftovers.
leftovers=$(find "$work/tmp" -mindepth 1 | wc -l)
[ "$leftovers" = 0 ] || fail "scratch directories left behind: $(ls "$work/tmp")"
grep -q '^rm -rf "$FSCK_WORK_PREFIX"\* ' "$script" || fail "startup does not remove leftover fsck scratch directories"
stamp_line=$(grep -n '^rm -rf "$FSCK_WORK_PREFIX"\*' "$script" | cut -d: -f1)
workers_line=$(grep -n '^camdiskworkers &' "$script" | cut -d: -f1)
[ "$stamp_line" -lt "$workers_line" ] || fail "leftover cleanup runs after the workers start"

# 8. SENTRYUSB_SERIAL_FSCK=1 keeps the one-by-one loop (each image releases
# the reclaim mount itself).
reset cam music boombox
SENTRYUSB_SERIAL_FSCK=1 fix_errors_in_images || fail "serial mode failed"
[ "$(count release)" = 3 ] || fail "serial mode: expected a release per image, got $(count release)"

# 9. A single image is checked directly (no fork, no scratch directory).
reset cam
fix_errors_in_images || fail "single image failed"
grep -q 'Finished fsck on .*cam_disk.bin' "$LOG_FILE" || fail "single image not checked"

# 10. Low memory (a Zero 2 W, 512 MB) or unreadable meminfo: one by one.
for meminfo in 'MemTotal:         427000 kB' ''; do
  printf '%s\n' "$meminfo" > "$PROC_MEMINFO"
  reset cam music boombox
  fix_errors_in_images || fail "low-memory check failed"
  [ "$(count release)" = 3 ] || fail "low memory ($meminfo): expected the serial loop, got $(count release) releases"
done
rm -f "$PROC_MEMINFO"
reset cam music
fix_errors_in_images || fail "missing meminfo check failed"
[ "$(count release)" = 2 ] || fail "missing meminfo: expected the serial loop"
printf 'MemTotal:         948000 kB\n' > "$PROC_MEMINFO"   # a Pi 3 (1 GB) stays parallel
reset cam music boombox
fix_errors_in_images || fail "Pi 3 memory check failed"
[ "$(count release)" = 1 ] || fail "Pi 3 memory: expected the parallel path"
grep -q '^FSCK_PARALLEL_MIN_MEM_KB=${FSCK_PARALLEL_MIN_MEM_KB:-786432}$' "$script" || fail "memory threshold default changed"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop parallel fsck tests passed"
