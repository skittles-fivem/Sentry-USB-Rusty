#!/bin/bash
# The drive-data.json copy on an rsync or rclone archive (the drive history a
# reflashed Pi has nowhere else) is never replaced by an empty one, and the
# first sync of a new installation keeps the copy it finds there.
# shellcheck disable=SC2034,SC2317
set -uo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*"; exit 1; }

code=$(awk '/^SKIP_REGEN_SYNC=false/ {keep=1} /^# Backup config after/ {exit} keep {print}' "$root/run/post-archive-process.sh")
[ -n "$code" ] || fail 'sync code not found'
log() { :; }
drive_data_size_guard_ok() { return 0; }
update_drive_data_sync_cache() { echo v2:1 > "$DRIVE_DATA_SYNC_CACHE"; }
curl() {
  case "$*" in
    */api/drives/stats*) [ -n "$drives" ] && echo "{\"drives_count\":$drives}" ;;
    *export-for-sync*) echo "$drives drives" > "$DRIVE_DATA_JSON" ;;
  esac
}
rsync() { printf '%s\n' "$*" >> "$work/calls"; }
rclone() { printf '%s\n' "$*" >> "$work/calls"; }
ARCHIVE_REACHABLE=true LAST_REACHABLE_EXISTS=false LAST_DRIVES_COUNT=0
API_URL=http://api ARCHIVE_CYCLE_QUERY=""
DRIVE_DATA_JSON=$work/mirror.json DRIVE_DATA_SYNC_CACHE=$work/cache
sync_cycle() { : > "$work/calls"; eval "$code"; }

for kind in rsync rclone; do
  unset RSYNC_SERVER RSYNC_USER RSYNC_PATH RCLONE_DRIVE RCLONE_PATH
  if [ "$kind" = rsync ]; then RSYNC_SERVER=nas RSYNC_USER=pi RSYNC_PATH=/cam; else RCLONE_DRIVE=drive RCLONE_PATH=cam; fi
  rm -f "$DRIVE_DATA_SYNC_CACHE" "$DRIVE_DATA_JSON"

  # No drives, or no answer about them: nothing is sent, old mirror or not.
  for drives in 0 ""; do
    sync_cycle
    [ ! -s "$work/calls" ] || fail "$kind: an empty store was synced: $(cat "$work/calls")"
    echo old > "$DRIVE_DATA_JSON"
  done

  # First sync with drives: the copy on the archive is kept beside the new one.
  drives=2
  sync_cycle
  grep -q -- '--suffix[= ]\.before-[0-9]' "$work/calls" || fail "$kind: the first sync does not keep the old copy: $(cat "$work/calls")"
  [ "$kind" = rclone ] || grep -q -- '--backup ' "$work/calls" || fail 'rsync ignores --suffix without --backup'

  # Later ones just replace it.
  drives=3
  sync_cycle
  [ -s "$work/calls" ] || fail "$kind: new drives were not synced"
  ! grep -q -- '--suffix' "$work/calls" || fail "$kind: every sync keeps a copy"
done
unset -f rsync

# The rsync options do what is meant here.
if command -v rsync > /dev/null; then
  mkdir "$work/share"
  echo good > "$work/share/drive-data.json"
  echo new-one > "$DRIVE_DATA_JSON"
  rsync -a --backup --suffix=.before-1 "$DRIVE_DATA_JSON" "$work/share/drive-data.json" || fail 'rsync'
  [ "$(cat "$work/share/drive-data.json" "$work/share/drive-data.json.before-1")" = $'new-one\ngood' ] || fail 'rsync did not keep the old copy'
fi
echo 'drive data archive sync tests passed'
