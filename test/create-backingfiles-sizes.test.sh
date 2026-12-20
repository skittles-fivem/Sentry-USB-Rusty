#!/bin/bash
# Tests for the shell setup's drive sizes (setup/pi/create-backingfiles.sh):
# dehumanize/calc_size read T/TB, lowercase and decimals with the same KB as
# the Rust setup (crates/setup/src/disk_images.rs dehumanize), every format
# accepted before gives the same result, and sizes that don't fit (with the
# snapshot reserve of a 24-hour dashcam drive) are refused, not shrunk.
set -euo pipefail

script=${1:-setup/pi/create-backingfiles.sh}
other=${2:-setup/pi/setup-sentryusb}

extract() {
  awk -v f="$2" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$1"
}
for fn in dehumanize is_percent calc_size safety_padding_kb snapshot_floor_kb space_problem cam_floor_size old_shrink_step old_shrunk_sizes
do
  src=$(extract "$script" "$fn")
  [ -n "$src" ] || { echo "function $fn not found in $script" >&2; exit 1; }
  eval "$src"
done
log_progress() { echo "$*"; }

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }

# The two shell copies of dehumanize are the same.
[ "$(extract "$script" dehumanize)" = "$(extract "$other" dehumanize)" ] \
  || fail "dehumanize differs between $script and $other"

# The old dehumanize, to prove every old format still gives the same bytes.
old_dehumanize() {
  echo $(($(echo "$1" | sed 's/GB/G/;s/MB/M/;s/KB/K/;s/G/*1024M/;s/M/*1024K/;s/K/*1024/')))
}
for size in 30G 4G 4GB 100M 50M 1G 500M 2M 10M 1K 1KB 1048576 0 40G 1100G
do
  [ "$(dehumanize "$size")" = "$(old_dehumanize "$size")" ] || fail "$size changed: $(dehumanize "$size") != $(old_dehumanize "$size")"
done

# calc_size gives KB; the same table as the Rust test sizes_parse_in_every_unit.
while read -r size kb
do
  CAM_SIZE=$size
  got=$(calc_size CAM_SIZE) || { fail "$size failed"; continue; }
  [ "$got" = "$kb" ] || fail "calc_size $size: got $got, want $kb"
done <<'TABLE'
30G 31457280
4GB 4194304
100M 102400
50M 51200
1K 1
1KB 1
1048576 1024
0 0
0.5G 524288
30g 31457280
4gb 4194304
1T 1073741824
1TB 1073741824
1t 1073741824
1tb 1073741824
1.5T 1610612736
1.2T 1288490188
0T 0
1100G 1153433600
.5G 524288
2047G 2146435072
TABLE

# A percentage still means the default size.
CAM_SIZE=50%
[ "$(calc_size CAM_SIZE 2>/dev/null)" = 31457280 ] || fail "50% should be the 30G default"

# A decimal that isn't a size fails instead of giving a number; so do signs,
# exponents, inner spaces and numbers that would overflow 64-bit arithmetic
# (9000000T used to wrap to a negative size).
for bad in 1.2.3T 1.5 abc.T -1T -1G 1E3G "1 T" +5G 1TT 9000000T 99999999999999999999 NaNT
do
  if out=$(dehumanize "$bad" 2>/dev/null) && [ -n "$out" ]; then fail "$bad should fail, got $out"; fi
done

# Surrounding spaces are fine, as in the Rust setup.
[ "$(dehumanize " 40G ")" = $((40 * 1073741824)) ] || fail "' 40G ' should parse"
# A size that can't be read stops setup with a message naming the setting.
CAM_SIZE=1Q
if out=$(calc_size CAM_SIZE 2>&1); then fail "1Q should stop setup"; fi
[[ "$out" == *'CAM_SIZE "1Q" is not a size'* ]] || fail "bad size message: $out"

G=1048576
# Snapshot floor: none below 512 GB; 10 GB + 3% + 4 x 42 GB from there.
[ "$(snapshot_floor_kb $((1861 * G)) $((40 * G)))" = 0 ] || fail "small dashcam has no floor"
[ "$(snapshot_floor_kb $((1861 * G)) $((511 * G)))" = 0 ] || fail "511G has no floor"
[ "$(snapshot_floor_kb $((1861 * G)) $((1100 * G)))" = $((10 * G + 1861 * G / 33 + 168 * G)) ] || fail "1100G floor"

# Padding: 10%, 2-10 GB (as before).
[ "$(safety_padding_kb $((64 * G)))" = $((64 * G / 10)) ] || fail "64G padding"
[ "$(safety_padding_kb $((8 * G)))" = $((2 * G)) ] || fail "8G padding"
[ "$(safety_padding_kb $((2000 * G)))" = $((10 * G)) ] || fail "2000G padding"

# Small drives: as before, only padding.
space_problem $((64 * G)) $((40 * G)) $((40 * G)) $((4 * G)) 0 0 0 >/dev/null || fail "40G+4G should fit on 64G"
avail=$((64 * G - 64 * G / 10))
space_problem $((64 * G)) "$avail" "$avail" 0 0 0 0 >/dev/null || fail "exactly the available space fits"
if out=$(space_problem $((64 * G)) $((avail + 1)) $((avail + 1)) 0 0 0 0); then fail "1 KB too many should be refused"; fi
[[ "$out" == "Disk images need"* && "$out" != *snapshots* ]] || fail "small refusal message: $out"

# 24-hour drive: fits on 2 TB and 1.5 TB, refused on 1 TB and when only the floor is missing.
space_problem $((1861 * G)) $((1100 * G)) $((1100 * G)) $((4 * G)) 0 0 0 >/dev/null || fail "1100G should fit on 2 TB"
space_problem $((1397 * G)) $((1100 * G)) $((1100 * G)) 0 0 0 0 >/dev/null || fail "1100G should fit on 1.5 TB"
if out=$(space_problem $((929 * G)) $((1100 * G)) $((1100 * G)) 0 0 0 0); then fail "1100G on 1 TB should be refused"; fi
[[ "$out" == *"kept free for snapshots"* ]] || fail "24-hour refusal message: $out"
if out=$(space_problem $((1200 * G)) $((1100 * G)) $((1100 * G)) 0 0 0 0); then fail "1100G on 1200G should be refused for the floor"; fi
[[ "$out" == *"10 GB + 3%"* ]] || fail "floor refusal message: $out"

# The floor is judged only when the dashcam drive is made or grown: a 750G
# dashcam drive on a working 1 TB SSD can still change its music drive.
img=$(mktemp); trap 'rm -f "$img"' EXIT
truncate --size=$((750 * G))K "$img"
[ "$(cam_floor_size $((750 * G)) "$img")" = 0 ] || fail "unchanged dashcam drive should not be judged"
[ "$(cam_floor_size $((800 * G)) "$img")" = $((800 * G)) ] || fail "grown dashcam drive should be judged"
[ "$(cam_floor_size $((750 * G)) /nonexistent/cam_disk.bin)" = $((750 * G)) ] || fail "new dashcam drive should be judged"
space_problem $((919 * G)) 0 $((750 * G)) $((8 * G)) 0 0 0 >/dev/null || fail "unchanged 750G on 1 TB should pass"
if space_problem $((919 * G)) $((750 * G)) $((750 * G)) $((8 * G)) 0 0 0 >/dev/null; then fail "new 750G on 1 TB should keep the floor"; fi

# What the old 5% shrink loop gave, so images it shrank are kept as before:
# 60G + 4G on a 64 GiB partition settled on these sizes (3 steps of 5%).
[ "$(old_shrunk_sizes $((64 * G)) $((60 * G)) $((4 * G)) 0 0 0)" = "53941370 4194304 0 0 0" ] \
  || fail "old shrink: $(old_shrunk_sizes $((64 * G)) $((60 * G)) $((4 * G)) 0 0 0)"
[ "$(old_shrunk_sizes $((64 * G)) $((40 * G)) $((4 * G)) 0 0 0)" = "$((40 * G)) $((4 * G)) 0 0 0" ] || fail "no shrink when it fits"
if old_shrunk_sizes $((29 * G)) $((40 * G)) $((4 * G)) 0 0 0 >/dev/null; then fail "30G + 4G minimums don't fit on 29 GiB"; fi
grep -q 'if shrunk=$(old_shrunk_sizes' "$script" || fail "images shrunk by an earlier setup are not accepted"

# Over 2 TiB is refused whatever the space.
if out=$(space_problem $((8000 * G)) $((2048 * G)) $((2048 * G)) 0 0 0 0); then fail "2T image should be refused"; fi
[[ "$out" == *"can't exceed 2 TB"* ]] || fail "2 TB message: $out"

# Oversized sizes are refused before release_all_images, never shrunk.
grep -q 'reduce_size' "$script" && fail "the shrink loop should be gone"
space_line=$(grep -n 'if ! problem=$(space_problem' "$script" | cut -d: -f1)
release_line=$(grep -n '^release_all_images$' "$script" | cut -d: -f1)
[ -n "$space_line" ] && [ -n "$release_line" ] && [ "$space_line" -lt "$release_line" ] \
  || fail "the space check must run before release_all_images"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "create-backingfiles sizes: all tests passed"
