#!/bin/bash
# Copying from the USB drive and the SD card at the same time
# (run/archive-two-drives.sh), in a temp tree with a fake rsync.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(readlink -f "$(mktemp -d)")
trap 'rm -rf "${work:?}"' EXIT
fail() { echo "FAIL: $*"; cat "$work/calls" "$work/log" 2>/dev/null || true; exit 1; }

mkdir -p "$work/run" "$work/ctl"
export work ARCHIVE_TWO_DRIVES_DIR="$work/two" ACTIVE_STORE_FILE="$work/run/active-store"
# The fake rsync moves each listed link still in the source. ctl/<drive>.rc:
# fail with that code after one file. ctl/meet: wait until the other copy runs
# too (proof that both run at once).
cat > "$work/rsync" <<'STUB'
#!/bin/bash
for a in "$@"; do case $a in --files-from=*) list=${a#*=} ;; esac; done
src=${*: -2:1} dest=${*: -1}
who=main; case $list in */usb) who=usb ;; */sd) who=sd ;; esac
echo "$who $*" >> "$work/calls"
touch "$work/ctl/started.$who"
if [ -e "$work/ctl/meet" ] && [ "$who" != main ]; then
  other=usb; [ "$who" != usb ] || other=sd
  for _ in $(seq 100); do [ ! -e "$work/ctl/started.$other" ] || break; sleep 0.05; done
  [ -e "$work/ctl/started.$other" ] || exit 99
fi
n=0
while IFS= read -r f; do
  [ -L "$src$f" ] || continue
  if [ -e "$work/ctl/$who.rc" ] && [ "$n" -ge 1 ]; then exit "$(cat "$work/ctl/$who.rc")"; fi
  mkdir -p "$(dirname "$dest/$f")"
  echo "$who" >> "$dest/$f"
  rm "$src$f"
  n=$((n + 1))
done < "$list"
STUB
chmod +x "$work/rsync"

world() {
  rm -rf "$work/src" "$work/dest" "$work/ctl"/* "$work/calls" "$work/log"
  mkdir -p "$work/src/SentryClips/a b" "$work/src/RecentClips/d" "$work/dest"
  local i
  for i in 1 2 3; do
    ln -s "/tmp/snapshots-usb/snap-000001/mnt/TeslaCam/u$i.mp4" "$work/src/SentryClips/a b/it's u$i.mp4"
    ln -s "/tmp/snapshots/snap-000009/mnt/TeslaCam/s$i.mp4" "$work/src/RecentClips/d/s$i.mp4"
  done
  echo trigger > "$work/src/plain"
  (cd "$work/src" && find . -mindepth 1 ! -type d | sed 's|^\./||' | sort) > "$work/list"
  echo usb > "$ACTIVE_STORE_FILE"
}
prepass() {
  (
    set -eu
    log() { echo "$*" >> "$work/log"; }
    . "$root/run/archive-two-drives.sh"
    two_drives_prepass "$work/src" "$work/dest" "$work/list" "$work/rsync" --opt "x y"
  ) || fail 'the first pass must never fail the run'
}
moved() { grep -rlx "$1" "$work/dest" 2>/dev/null | wc -l; }

# 1. Both drives have clips: two copies at once, each with its own clips.
world; touch "$work/ctl/meet"; prepass
[ "$(wc -l < "$work/calls")" = 2 ] || fail 'two copies'
[ "$(moved usb)" = 3 ] && [ "$(moved sd)" = 3 ] || fail 'each clip once, from its own drive'
grep -q -- '--opt x y --files-from=' "$work/calls" || fail "the caller's own options"
[ -e "$work/src/plain" ] && [ ! -e "$work/dest/plain" ] || fail 'a file on neither drive waits for the usual pass'
[ ! -e "$ARCHIVE_TWO_DRIVES_DIR" ] || fail 'cleaned up'

# 2. One copy fails: the other finishes; what is left stays in the source for
# the usual pass, and the run goes on.
world; echo 12 > "$work/ctl/sd.rc"; prepass
[ "$(moved usb)" = 3 ] && [ "$(moved sd)" = 1 ] || fail 'the good copy finishes'
[ "$(find "$work/src/RecentClips" -type l | wc -l)" = 2 ] || fail 'the rest waits in the source'
grep -q 'one after the other' "$work/log" || fail 'said so'

# 3. Nothing runs: one drive only, mode off, Travel Mode, turned off.
none() { prepass; [ ! -e "$work/calls" ] || fail "$1"; }
world; rm "$work"/src/RecentClips/d/*; none 'only the USB drive has clips'
world; rm "$ACTIVE_STORE_FILE"; none 'not in removable drive mode'
world; TRAVEL_MODE_ACTIVE=1 none 'Travel Mode'
world; ARCHIVE_TWO_DRIVES=no none 'turned off'

# 4. Every backend that uses rsync calls it before its usual pass.
for v in cifs nfs rsync; do
  f="$root/run/${v}_archive/archive-clips.sh"
  a=$(grep -n 'two_drives_prepass "\$1"' "$f" | cut -d: -f1); b=$(grep -n -- '--files-from="\$' "$f" | cut -d: -f1 | head -1)
  [ -n "$a" ] && [ "$a" -lt "$b" ] || fail "$v"
done
echo 'archive-two-drives tests passed'
