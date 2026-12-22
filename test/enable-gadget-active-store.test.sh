#!/bin/bash
# run/enable_gadget.sh: LUN 0 is the active store's car drive (removable USB
# drive mode), the media images always the SD ones; without an active-store
# file, or without stores.sh, everything is as before. Runs the script with
# its paths rewritten into a fixture tree; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }

mkdir -p "$work/bin" "$work/sd" "$work/usb" "$work/run"
for i in cam music lightshow; do echo "$i" > "$work/sd/${i}_disk.bin"; done
echo usbcam > "$work/usb/cam_disk.bin"
printf 'isPi5() { false; }\nisPi4() { true; }\nisPi3() { false; }\nisPi2() { false; }\nCAM_SIZE=40G\n' > "$work/envsetup.sh"
# configfs makes lun.0 with the function: do the same.
cat > "$work/bin/mkdir" <<'S'
#!/bin/bash
/bin/mkdir "$@"
case "${*: -1}" in */functions/mass_storage.0) /bin/mkdir -p "${*: -1}/lun.0" ;; esac
S
cat > "$work/bin/findmnt" <<S
#!/bin/bash
case "\$*" in
  *configfs*) echo "$work/configfs" ;;
  *"$work/usb"*) [ ! -e "$work/usb-away" ] ;;
esac
S
printf '#!/bin/bash\nexit 0\n' > "$work/bin/modprobe"
printf '#!/bin/bash\ncase "$1" in /sys/class/udc) echo fake.udc ;; *) exec /usr/bin/find "$@" ;; esac\n' > "$work/bin/find"
chmod +x "$work/bin/"*
sed -e "s@source /root/bin/envsetup.sh@source $work/envsetup.sh@" \
    -e "s@/backingfiles@$work/sd@g" "$root/run/enable_gadget.sh" > "$work/enable.sh"

run() {  # STORES_SH
  rm -rf "$work/configfs"; mkdir -p "$work/configfs"
  PATH="$work/bin:$PATH" STORES_SH=$1 STORES_RUN_DIR="$work/run" SD_STORE_ROOT="$work/sd" \
    USB_STORE_ROOT="$work/usb" bash "$work/enable.sh" > "$work/out" 2>&1
}
lun() { cat "$work/configfs/usb_gadget/sentryusb/functions/mass_storage.0/lun.$1/file" 2>/dev/null || true; }

for case in "$root/run/stores.sh" "$work/none"; do
  rm -f "$work/run/active-store"
  run "$case" || fail "enable failed: $(cat "$work/out")"
  [ "$(lun 0)" = "$work/sd/cam_disk.bin" ] || fail "no active store: LUN 0 is $(lun 0)"
  [ "$(lun 1)" = "$work/sd/music_disk.bin" ] || fail "no active store: LUN 1 is $(lun 1)"
done
echo usb > "$work/run/active-store"
run "$root/run/stores.sh" || fail "enable failed on the USB store: $(cat "$work/out")"
[ "$(lun 0)" = "$work/usb/cam_disk.bin" ] || fail "USB store: LUN 0 is $(lun 0)"
[ "$(lun 1)" = "$work/sd/music_disk.bin" ] || fail "USB store: LUN 1 is $(lun 1)"
[ "$(lun 2)" = "$work/sd/lightshow_disk.bin" ] || fail "USB store: LUN 2 is $(lun 2)"
echo sd > "$work/run/active-store"
run "$root/run/stores.sh" || fail "enable failed on the SD store"
[ "$(lun 0)" = "$work/sd/cam_disk.bin" ] || fail "SD store: LUN 0 is $(lun 0)"
# The USB drive is not mounted: nothing is presented from its folder.
echo usb > "$work/run/active-store"; : > "$work/usb-away"
if run "$root/run/stores.sh"; then fail "presented a USB drive that is not mounted"; fi
[ -z "$(lun 0)" ] || fail "LUN 0 set from an unmounted USB drive"

if [ "$failures" -gt 0 ]; then echo "$failures failure(s)"; exit 1; fi
echo "enable-gadget-active-store: ok"
