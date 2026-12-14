#!/usr/bin/env bash
# sync_disk_media_to_host keeps the autofs .opts caches for the media
# images unless they are stale (image newer, image gone, cache dated in the
# future), so boots do not re-probe every image before the bind.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
python3 - "$root" "$scratch" <<'PY'
from pathlib import Path
import re, sys
root, scratch = map(Path, sys.argv[1:])
archive = (root/'run/archiveloop').read_text()
fn = re.search(r'^function clear_stale_media_opts_caches \(\) \{.*?^\}', archive, re.M|re.S)[0]
(scratch/'helpers.sh').write_text(fn)
sync = re.search(r'^function sync_disk_media_to_host \(\) \{.*?^\}', archive, re.M|re.S)[0]
assert 'clear_stale_media_opts_caches /backingfiles' in sync, 'sync_disk_media_to_host must use the stale-cache check'
assert 'rm -f "/backingfiles/${img}.opts"' not in sync, 'unconditional cache delete is back'
PY
source "$scratch/helpers.sh"
d="$scratch/backingfiles"
mkdir -p "$d"
fail() { echo "FAIL: $*"; exit 1; }

mk() { # image-age opts-age (touch -d strings; "none" = absent)
  local img=$1 imgt=$2 optt=$3
  rm -f "$d/$img" "$d/$img.opts"
  if [ "$imgt" != none ]; then : > "$d/$img"; touch -d "$imgt" "$d/$img"; fi
  if [ "$optt" != none ]; then echo opts > "$d/$img.opts"; touch -d "$optt" "$d/$img.opts"; fi
}

# Current cache (image older): kept.
mk music_disk.bin '2 hours ago' '1 hour ago'
# Image rewritten since the cache: removed.
mk lightshow_disk.bin '10 minutes ago' '1 hour ago'
# Image gone: removed.
mk boombox_disk.bin none '1 hour ago'
clear_stale_media_opts_caches "$d"
[ -f "$d/music_disk.bin.opts" ] || fail 'current cache removed'
[ ! -e "$d/lightshow_disk.bin.opts" ] || fail 'cache older than its image kept'
[ ! -e "$d/boombox_disk.bin.opts" ] || fail 'cache without image kept'
[ -f "$d/lightshow_disk.bin" ] || fail 'image removed'

# Cache dated in the future (clock stepped back): removed even though the
# image is "older".
mk music_disk.bin '1 hour ago' '+2 hours'
clear_stale_media_opts_caches "$d"
[ ! -e "$d/music_disk.bin.opts" ] || fail 'future-dated cache kept'

# Small skew (under a minute) is tolerated.
mk music_disk.bin '1 hour ago' '+20 seconds'
clear_stale_media_opts_caches "$d"
[ -f "$d/music_disk.bin.opts" ] || fail 'cache a few seconds ahead removed'

# No caches at all: nothing to do, no error.
rm -f "$d"/*.opts
clear_stale_media_opts_caches "$d"

# Running twice is a no-op for a current cache.
mk boombox_disk.bin '3 hours ago' '1 hour ago'
clear_stale_media_opts_caches "$d"
clear_stale_media_opts_caches "$d"
[ -f "$d/boombox_disk.bin.opts" ] || fail 'second run removed a current cache'

# A stale cache that is a directory (old bug left dirs) is removed too.
rm -f "$d/music_disk.bin.opts"; mkdir "$d/music_disk.bin.opts"; touch -d '1 day ago' "$d/music_disk.bin.opts"
touch "$d/music_disk.bin"
clear_stale_media_opts_caches "$d"
[ ! -e "$d/music_disk.bin.opts" ] || fail 'stale directory cache kept'

echo 'media opts cache tests passed'
