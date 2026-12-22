#!/usr/bin/env bash
# The snapshot autofs map picks its store from the name it was called by:
# auto.sentryusb serves /tmp/snapshots from the SD store, the symlink
# auto.sentryusb-usb serves /tmp/snapshots-usb from the USB store. Runs on
# fake store roots; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

command -v dash > /dev/null || { echo "SKIP: dash not installed"; exit 0; }

cp "$root/run/auto.sentryusb" "$scratch/auto.sentryusb"; chmod +x "$scratch/auto.sentryusb"
ln -s auto.sentryusb "$scratch/auto.sentryusb-usb"
export SENTRYUSB_SD_STORE_ROOT=$scratch/sd SENTRYUSB_USB_STORE_ROOT=$scratch/usb

for s in sd usb
do
  mkdir -p "$scratch/$s/snapshots/snap-000001/mnt"
  : > "$scratch/$s/snapshots/snap-000001/snap.bin"
  echo "-fstype=exfat,ro :$scratch/$s/snapshots/snap-000001/snap.bin" > "$scratch/$s/snapshots/snap-000001/snap.bin.opts"
done

# 1. The plain name serves the SD store and links its mnt into /tmp/snapshots.
out=$(dash "$scratch/auto.sentryusb" snap-000001)
[ "$out" = "-fstype=exfat,ro :$scratch/sd/snapshots/snap-000001/snap.bin" ] || { echo "sd map: $out"; exit 1; }
[ "$(readlink "$scratch/sd/snapshots/snap-000001/mnt")" = /tmp/snapshots/snap-000001 ]

# 2. The -usb name serves the USB store and links into /tmp/snapshots-usb.
out=$("$scratch/auto.sentryusb-usb" snap-000001)
[ "$out" = "-fstype=exfat,ro :$scratch/usb/snapshots/snap-000001/snap.bin" ] || { echo "usb map: $out"; exit 1; }
[ "$(readlink "$scratch/usb/snapshots/snap-000001/mnt")" = /tmp/snapshots-usb/snap-000001 ]

# 3. Names that are not snapshots are refused.
if dash "$scratch/auto.sentryusb" ../etc > /dev/null 2>&1; then echo "accepted a non-snapshot name"; exit 1; fi

# 4. A missing image in a store that is not mounted (the USB drive is away)
#    fails the lookup and releases nothing.
if "$scratch/auto.sentryusb-usb" snap-000099 > /dev/null 2>&1; then echo "served a missing image"; exit 1; fi

echo "auto-sentryusb-usb: ok"
