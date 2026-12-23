#!/bin/bash
# The image check attaches a drive image at its partition's offset, and only
# falls back to a partition scan when the offset can't be read.
set -euo pipefail
cd "$(dirname "$0")/.."
extract() { awk -v fn="$1" '$0 ~ "^function " fn " \\(\\)" {p=1} p {print} p && /^}/ {exit}' run/archiveloop; }
command -v sfdisk >/dev/null || { echo "skip: no sfdisk"; exit 0; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
IMAGE_STILL_MOUNTED=75 LOG_FILE=$tmp/log FSCK_SKIP_RECLAIM_RELEASE=1 EXFAT_RECLAIM_STAMP=$tmp/stamp
touch "$EXFAT_RECLAIM_STAMP"
log() { :; }
timestamp() { cat; }
wait_for_loop_detach() { :; }
losetup() { echo "losetup $*" >> "$tmp/calls"; }
losetup_find_show() { echo "attach $*" >> "$tmp/calls"; echo /dev/loop9; }
test_fsck() { echo "fsck $*" >> "$tmp/calls"; }
eval "$(extract image_partition_offset)"
eval "$(extract fix_errors_in_image | sed 's#/sbin/fsck#test_fsck#g')"

expect() { diff <(printf '%s\n' "$@") "$tmp/calls" || { echo "FAIL"; exit 1; }; : > "$tmp/calls"; }
image=$tmp/cam_disk.bin
truncate -s 64M "$image"
echo type=7 | sfdisk -q "$image"
[ "$(image_partition_offset "$image")" = 1048576 ] || { echo "FAIL: offset"; exit 1; }
fix_errors_in_image "$image"
expect "attach -o 1048576 $image" "fsck /dev/loop9 -- -p" "losetup -d /dev/loop9"

truncate -s 0 "$image"
if image_partition_offset "$image"; then echo "FAIL: offset of an empty image"; exit 1; fi
fix_errors_in_image "$image"
expect "attach -P $image" "fsck /dev/loop9p1 -- -p" "losetup -d /dev/loop9"
echo "ok"
