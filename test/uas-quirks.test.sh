#!/usr/bin/env bash
# setup-sentryusb's fix_uas_quirks (the shell twin of
# crates/setup/src/uas_quirks.rs) against fake cmdline.txt files. The Rust
# test shell_list_matches_the_rust_list checks that both lists are the same.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() { echo "FAIL: $1"; exit 1; }

# Pull the list and the function out of setup-sentryusb.
awk '/^KNOWN_UAS_QUIRK_DEVICES=\(/{s=1} s{print} s && /^\)/{s=0}
     /^function fix_uas_quirks\(\) \{/{f=1} f{print} f && /^\}/{exit}' \
    "$root/setup/pi/setup-sentryusb" > "$scratch/fn.sh"
grep -q '^function fix_uas_quirks' "$scratch/fn.sh" || fail "fix_uas_quirks is missing"
grep -q '"0781:55b0"' "$scratch/fn.sh" || fail "the SanDisk Portable SSD (0781:55b0) is not on the list"

setup_progress() { echo "$*" >> "$scratch/progress"; }
# shellcheck disable=SC1091
source "$scratch/fn.sh"
CMDLINE_PATH=$scratch/cmdline.txt

ALL="04e8:4001:u,04e8:4011:u,04e8:61f5:u,04e8:6200:u,04e8:6201:u,174c:55aa:u,152d:0578:u,0781:55b0:u"
[ ${#ALL} -eq 95 ] || fail "the full list is ${#ALL} characters, expected 95"

run() { printf '%s\n' "$1" > "$CMDLINE_PATH"; : > "$scratch/progress"; fix_uas_quirks; }

# A fresh cmdline gets every known id, on one line.
run "console=tty1 root=PARTUUID=1 rootwait"
[ "$(cat "$CMDLINE_PATH")" = "console=tty1 root=PARTUUID=1 rootwait usb-storage.quirks=$ALL" ] \
    || fail "fresh cmdline: $(cat "$CMDLINE_PATH")"
[ "$(wc -l < "$CMDLINE_PATH")" -eq 1 ] || fail "cmdline is not one line"

# Already present (any case): nothing changes.
run "rootwait usb-storage.quirks=${ALL^^}"
[ "$(cat "$CMDLINE_PATH")" = "rootwait usb-storage.quirks=${ALL^^}" ] || fail "present: changed"
grep -q "already up to date" "$scratch/progress" || fail "present: no up-to-date message"

# Foreign entries and hand-set flags are kept; only missing ids are added.
run "rootwait usb_storage.quirks=1234:5678:mu,0781:55b0:s ro"
want="rootwait usb-storage.quirks=1234:5678:mu,0781:55b0:s,04e8:4001:u,04e8:4011:u,04e8:61f5:u,04e8:6200:u,04e8:6201:u,174c:55aa:u,152d:0578:u ro"
[ "$(cat "$CMDLINE_PATH")" = "$want" ] || fail "foreign: $(cat "$CMDLINE_PATH")"

# usbcore.quirks naming the same id does not count.
run "rootwait usbcore.quirks=0781:55b0:k"
[ "$(cat "$CMDLINE_PATH")" = "rootwait usbcore.quirks=0781:55b0:k usb-storage.quirks=$ALL" ] \
    || fail "usbcore: $(cat "$CMDLINE_PATH")"

# Over the 127-character kernel limit: left unchanged with a warning.
before="rootwait usb-storage.quirks=1111:1111:u,2222:2222:u,3333:3333:u"
run "$before"
[ "$(cat "$CMDLINE_PATH")" = "$before" ] || fail "limit: changed"
grep -q "kernel limit 127" "$scratch/progress" || fail "limit: no warning"

# Two quirks parameters: left unchanged.
before="usb-storage.quirks=04e8:4001:u rootwait usb_storage.quirks=152d:0578:u"
run "$before"
[ "$(cat "$CMDLINE_PATH")" = "$before" ] || fail "duplicate: changed"
grep -q "more than one" "$scratch/progress" || fail "duplicate: no warning"

echo "uas-quirks: all passed"
