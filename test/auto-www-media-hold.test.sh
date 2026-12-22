#!/usr/bin/env bash
# auto.www refuses media mounts while archiveloop holds the images
# (/run/sentryusb-media-held), on fresh installs (run/auto.www) and, through
# the runtime patch apply_auto_www_media_hold, on installed Pis. It mounts the
# images read-only (apply_auto_www_read_only on installed Pis). Run against
# fake files with stubbed tools; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$root/run/auto.www" "$scratch" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
fn = re.search(r'^apply_auto_www_media_hold\(\) \{.*?^\}', source, re.M | re.S)
assert fn, 'apply_auto_www_media_hold is missing'
block = re.search(r"^AUTO_WWW_HOLD_BLOCK='.*?^'\n", source, re.M | re.S)
assert block, 'AUTO_WWW_HOLD_BLOCK is missing'
assert re.search(r'^run_patch apply_auto_www_media_hold$', source, re.M), 'the patch is not in the run list'
ro = re.search(r"^AUTO_WWW_READ_ONLY_BLOCK=.*?^apply_auto_www_read_only\(\) \{.*?^\}", source, re.M | re.S)
root_rw = re.search(r'^with_root_rw\(\) \{.*?^\}', source, re.M | re.S)
assert ro and root_rw, 'apply_auto_www_read_only or with_root_rw is missing'
assert re.search(r'^run_patch apply_auto_www_read_only$', source, re.M), 'the read-only patch is not in the run list'
open(sys.argv[3] + '/patch.sh', 'w').write(block[0] + fn[0] + '\n' + root_rw[0] + '\n' + ro[0] + '\n')
# The installed map from before this change: run/auto.www without the block.
shipped = open(sys.argv[2]).read()
hold = block[0].split("'", 1)[1].rsplit("'", 1)[0]
assert hold in shipped, 'run/auto.www does not carry the same block as the patch'
old = shipped.replace(hold + '\n', '', 1)
cut = old.index('# Read-only: the web app')
old = old[:cut] + 'cat "$optfile"\n'
assert '/run/sentryusb-media-held' not in old
open(sys.argv[3] + '/auto.www.old', 'w').write(old)
PY
# archiveloop creates the same file auto.www checks.
grep -q '^WWW_MEDIA_HOLD=${WWW_MEDIA_HOLD:-/run/sentryusb-media-held}$' "$root/run/archiveloop"

bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; : > "$calls"
cat > "$bin/findmnt" <<'STUB'
#!/bin/sh
echo "ro,noatime"
STUB
cat > "$bin/mount" <<STUB
#!/bin/sh
echo "mount \$*" >> "$calls"
STUB
cat > "$bin/sync" <<'STUB'
#!/bin/sh
exit 0
STUB
chmod +x "$bin"/*
export PATH="$bin:$PATH"
log() { echo "[patches] $1"; }
err() { echo "[patches] ERROR $1" >&2; }
source "$scratch/patch.sh"

map=$scratch/auto.www
export SENTRYUSB_AUTO_WWW=$map

# 1. No map: not applicable, root untouched.
apply_auto_www_media_hold | grep -q 'not applicable'
[ ! -s "$calls" ]

# 2. An installed map without the block becomes exactly the fresh-install
#    map, written with root unlocked and locked again, executable.
cp "$scratch/auto.www.old" "$map"; chmod 644 "$map"
apply_auto_www_media_hold | grep -q 'refuses media mounts while archiveloop holds the images'
apply_auto_www_read_only | grep -q 'mounts the media drives read-only'
cmp -s "$map" "$root/run/auto.www" || { diff "$map" "$root/run/auto.www" >&2; exit 1; }
[ -x "$map" ]
[ ! -e "$map.sentryusb-new" ]
[ "$(head -1 "$calls")" = 'mount -o remount,rw /' ]
[ "$(tail -1 "$calls")" = 'mount -o remount,ro /' ]

# 3. Running again changes nothing and leaves root alone.
: > "$calls"
apply_auto_www_media_hold | grep -q 'already patched'
apply_auto_www_read_only | grep -q 'already patched'
[ ! -s "$calls" ]

# 4. Something that is not a script is left alone, with an error.
printf 'Music -fstype=vfat :/x\n' > "$map"
rc=0; apply_auto_www_media_hold 2>/dev/null || rc=$?
[ "$rc" = 1 ]
rc=0; apply_auto_www_read_only 2>/dev/null || rc=$?
[ "$rc" = 1 ]
[ "$(cat "$map")" = 'Music -fstype=vfat :/x' ]

# 5. The map itself: with the hold it prints nothing and fails; without it
#    it answers as before. Paths rewritten into the scratch folder.
sed -e "s@/run/sentryusb-media-held@$scratch/held@" -e "s@/backingfiles@$scratch/bf@g" \
    -e "s@/root/bin/mountoptsforimage@$bin/mountoptsforimage@" "$root/run/auto.www" > "$scratch/map.sh"
mkdir -p "$scratch/bf"; : > "$scratch/bf/music_disk.bin"
cat > "$bin/mountoptsforimage" <<'STUB'
#!/bin/sh
echo vfat utf8,offset=1048576
STUB
chmod +x "$bin/mountoptsforimage"
: > "$scratch/held"
rc=0; out=$(dash "$scratch/map.sh" Music) || rc=$?
[ "$rc" = 1 ] && [ -z "$out" ]
rm "$scratch/held"
out=$(dash "$scratch/map.sh" Music)
[ "$out" = "-fstype=vfat,ro,utf8,offset=1048576 :$scratch/bf/music_disk.bin" ]

echo "auto.www media hold: ok"
