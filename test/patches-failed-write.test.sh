#!/usr/bin/env bash
# A runtime patch whose own step fails (a full drive, a killed tool) leaves the
# installed script or service file as it was: an empty script passes bash -n.
# Run in a temp tree with stand-in tools; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() { echo "FAIL: $1" >&2; exit 1; }

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch" <<'PY'
import re, sys
source, work = open(sys.argv[1]).read(), sys.argv[2]
# Heredoc bodies hold lines that end a function's text, so cut at the next
# function or comment block instead.
def function(name):
    start = re.search(r'^' + name + r'\(\) \{.*$', source, re.M).start()
    bodies = [(m.start(), m.end()) for m in re.finditer(r"<< ?'(\w+)'[^\n]*\n.*?\n\1\n", source, re.S)]
    end = next(m.end() for m in re.finditer(r'^\}\n', source[start:], re.M)
               if not any(a < start + m.start() < b for a, b in bodies))
    return source[start:start + end]
text = '\n'.join(map(function, ['with_root_rw', 'write_text_file', 'apply_ble_nonfatal_adv', '_ble_nonfatal_adv_write',
    '_ble_nonfatal_adv_whole', '_archive_mount_lock_write', '_rfkill_unblock_wifi_write', '_rclone_watchdog_write',
    '_mounted_archive_watchdog_write', '_clip_time_age_write', '_snapshot_eviction_write', 'apply_time_sync', '_time_sync_write']))
open(work + '/patch.sh', 'w').write(text.replace('/root/bin/', work + '/bin-root/'))
PY

bin=$scratch/bin; live=$scratch/bin-root; mkdir -p "$bin" "$live"
for tool in mount systemctl sync timedatectl; do printf '#!/bin/sh\nexit 0\n' > "$bin/$tool"; done
printf '#!/bin/sh\necho rw,noatime\n' > "$bin/findmnt"
chmod +x "$bin"/*
export PATH="$bin:$PATH"
log() { echo "$1"; }; warn() { echo "WARN $1" >&2; }; err() { echo "ERROR $1" >&2; }
source "$scratch/patch.sh"
# The drive is full from the Nth write of a script on: what comes out is
# the first lines only (none for LINES_WRITTEN=0).
cat() {
    if [ $# -gt 0 ]; then command cat "$@"; return; fi
    WRITES=$((WRITES + 1))
    if [ "$WRITES" -lt "$FULL_FROM" ]; then command cat; return; fi
    head -n "$LINES_WRITTEN"; return 1
}
no_staged() { [ -z "$(find "$live" "$scratch/etc" -name '*.new' -o -name '*.sentryusb-new' -o -name '*.cta_block')" ] || fail "$1: a staged file is left"; }

# 1. The shipped scripts: a write that stops at once, or after the first
#    lines, for each of a patch's files.
start='    # Candidates = snapshot dirs that actually hold a snap.bin, ordered by'
check() { # function files-it-writes live-file...
    local write=$1 writes=$2 file; shift 2
    for FULL_FROM in $(seq 1 "$writes"); do
        for LINES_WRITTEN in 0 3 9; do
            for file in "$@"; do printf '#!/bin/bash\necho working\n%s\n      find\n    )\n' "$start" > "$file"; cp "$file" "$scratch/$(basename "$file").before"; done
            WRITES=0
            if "$write" > /dev/null 2>&1; then fail "$write: write $FULL_FROM stopped after $LINES_WRITTEN lines and passed"; fi
            for file in "$@"; do cmp -s "$file" "$scratch/$(basename "$file").before" || fail "$write replaced $file with a cut off one"; done
            no_staged "$write"
        done
    done
}
mkdir -p "$scratch/etc"
check _archive_mount_lock_write 2 "$live/connect-archive.sh" "$live/disconnect-archive.sh"
check _rclone_watchdog_write 2 "$live/archive-clips.sh" "$live/archive-is-reachable.sh"
clips=$live/archive-clips.sh
for variant in cifs nfs; do check _mounted_archive_watchdog_write 2 "$clips" "$live/mounted-archive-monitor.sh"; done
f=$live/manage_free_space.sh block=$live/manage_free_space.sh.cta_block
check _snapshot_eviction_write 1 "$f"
check _clip_time_age_write 1 "$f"
helper=$live/unblock-wifi unit=$scratch/etc/rfkill-unblock-wifi.service
check _rfkill_unblock_wifi_write 2 "$helper" "$unit"
# ... and with room on the drive they are written.
FULL_FROM=99 WRITES=0
_archive_mount_lock_write > /dev/null
cmp -s "$live/connect-archive.sh" "$root/run/cifs_archive/connect-archive.sh" || fail 'connect-archive.sh'
_rclone_watchdog_write > /dev/null
sed "s#/root/bin/#$live/#g" "$root/run/rclone_archive/archive-clips.sh" | cmp -s - "$clips" || fail 'the rclone archive-clips.sh'
no_staged 'with room'
unset f block variant clips

# 2. The Bluetooth daemon: edited in a copy that only takes its place whole.
ble=$live/sentryusb-ble.py
printf '%s\n' 'import sys' 'def register_ad_error_cb(error):' '    sys.exit(1)' '' 'def register_app_cb():' '    pass' '' 'main()' > "$ble"
chmod 750 "$ble"; cp -p "$ble" "$scratch/ble.before"
real_python=$(command -v python3); real_sed=$(command -v sed)
# Python dies after it emptied the file, and sed does the first of two steps.
printf '#!/bin/sh\n: > "$2"\nexit 1\n' > "$bin/python3"
printf '#!/bin/sh\necho x >> "%s/seds"\n[ "$(wc -l < "%s/seds")" = 1 ] || exit 4\nexec "%s" "$@"\n' "$scratch" "$scratch" "$real_sed" > "$bin/sed"
chmod +x "$bin/python3" "$bin/sed"; hash -r
if apply_ble_nonfatal_adv > /dev/null 2>&1; then fail 'a failed edit of the Bluetooth daemon passed'; fi
cmp -s "$ble" "$scratch/ble.before" || fail 'a half edited Bluetooth daemon is installed'
no_staged 'Bluetooth daemon'
# sed alone, then Python alone.
rm "$bin/sed"; hash -r
for way in sed python; do
    cp -p "$scratch/ble.before" "$ble"
    [ "$way" = sed ] || { rm "$bin/python3"; hash -r; }
    apply_ble_nonfatal_adv > "$scratch/out" 2>/dev/null || fail "$way"
    grep -qi "applied via $way" "$scratch/out" || fail "$way was not used"
    "$real_python" -c 'import ast, sys; ast.parse(open(sys.argv[1]).read())' "$ble" || fail "$way left a broken daemon"
    grep -q 'legacy btmgmt' "$ble" && ! grep -q 'sys.exit' "$ble" || fail "$way did not patch"
    [ "$(stat -c %a "$ble")" = 750 ] || fail "$way changed the mode"
    no_staged "$way"
done

# 3. The time script and drop-in whose text could not be made.
export SENTRYUSB_NM_DIR=$scratch/etc/NetworkManager SENTRYUSB_SYSTEMD_DIR=$scratch/etc/system SENTRYUSB_RESOLV_CONF=$scratch/etc/resolv.conf
mkdir -p "$SENTRYUSB_NM_DIR/dispatcher.d" "$SENTRYUSB_SYSTEMD_DIR"
script=$SENTRYUSB_NM_DIR/dispatcher.d/60-sentryusb-timesync
printf '#!/bin/bash\necho working\n' > "$script"; chmod 755 "$script"; cp "$script" "$scratch/script.before"
for LINES_WRITTEN in 0 3; do
    FULL_FROM=1 WRITES=0
    if apply_time_sync > /dev/null 2>&1; then fail 'a time script that could not be made passed'; fi
    cmp -s "$script" "$scratch/script.before" || fail 'the time script was replaced'
done

echo "failed writes: ok"
