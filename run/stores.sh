# shellcheck shell=bash
# Car-drive stores, sourced by archiveloop and the gadget/snapshot scripts.
# Twin of crates/config/src/stores.rs: keep the two in step.
#
# The "sd" store is /backingfiles, as always. In removable mode
# (REMOVABLE_USB_DRIVE=true, no DATA_DRIVE) the "usb" store /backingfiles-usb
# on a USB SSD holds the primary car drive and its snapshots. The active store
# (the one whose cam_disk.bin is on LUN 0) is one word in ACTIVE_STORE_FILE,
# written by `sentryusb drive-watch`. A missing or unknown file means "sd",
# which is all a non-removable install ever sees.

STORES_RUN_DIR=${STORES_RUN_DIR:-/run/sentryusb}
ACTIVE_STORE_FILE=${ACTIVE_STORE_FILE:-$STORES_RUN_DIR/active-store}
DRIVE_SWITCH_REQUEST=${DRIVE_SWITCH_REQUEST:-$STORES_RUN_DIR/drive-switch-request}
DRIVE_SWITCH_DONE=${DRIVE_SWITCH_DONE:-$STORES_RUN_DIR/drive-switch-done}
SD_STORE_ROOT=${SD_STORE_ROOT:-/backingfiles}
USB_STORE_ROOT=${USB_STORE_ROOT:-/backingfiles-usb}
SD_AUTOFS_ROOT=${SD_AUTOFS_ROOT:-/tmp/snapshots}
USB_AUTOFS_ROOT=${USB_AUTOFS_ROOT:-/tmp/snapshots-usb}

# The active store: "usb" only when the file says exactly that.
function active_store () {
  local word=""
  { read -r word < "$ACTIVE_STORE_FILE"; } 2>/dev/null || true
  if [ "$word" = usb ]; then echo usb; else echo sd; fi
}

function store_root () {
  if [ "${1:-sd}" = usb ]; then echo "$USB_STORE_ROOT"; else echo "$SD_STORE_ROOT"; fi
}

function store_cam_image () {
  echo "$(store_root "${1:-sd}")/cam_disk.bin"
}

function store_snapshots_dir () {
  echo "$(store_root "${1:-sd}")/snapshots"
}

function store_autofs_root () {
  if [ "${1:-sd}" = usb ]; then echo "$USB_AUTOFS_ROOT"; else echo "$SD_AUTOFS_ROOT"; fi
}

# The car drive image of the active store.
function active_cam_image () {
  store_cam_image "$(active_store)"
}

# Fork-free: set ACTIVE_STORE and ACTIVE_CAM_IMAGE from the file.
function load_active_store () {
  local word=""
  { read -r word < "$ACTIVE_STORE_FILE"; } 2>/dev/null || true
  if [ "$word" = usb ]
  then
    ACTIVE_STORE=usb
    ACTIVE_CAM_IMAGE=$USB_STORE_ROOT/cam_disk.bin
  else
    ACTIVE_STORE=sd
    ACTIVE_CAM_IMAGE=$SD_STORE_ROOT/cam_disk.bin
  fi
}

# Removable mode: the flag on and no DATA_DRIVE (config already sourced), or
# the drive watcher is at work (turned on since this shell read the config).
function removable_mode () {
  [ ! -e "$ACTIVE_STORE_FILE" ] || return 0
  case "${REMOVABLE_USB_DRIVE:-false}" in
    true|yes|1|on) [ -z "${DATA_DRIVE:-}" ] ;;
    *) return 1 ;;
  esac
}

# True while the store's root is a mount point (one read of the mount table).
function store_is_mounted () {
  local root src target _rest
  root=$(store_root "${1:-sd}")
  while read -r src target _rest
  do
    [ "$target" = "$root" ] && return 0
  done < "${PROC_MOUNTS:-/proc/self/mounts}"
  return 1
}

# Every store that is mounted, "sd" first; only "sd" outside removable mode.
function mounted_stores () {
  echo sd
  if removable_mode && store_is_mounted usb; then echo usb; fi
}

# "Checked" stamps: a car drive image that passed its check and was not
# written since needs no second check before the car gets it. The stamp is the
# image's size, modification time and inode (stores::image_stamp in Rust);
# any write to the image changes it.
function image_stamp () {
  stat -c '%s %.9Y %i' "$1" 2>/dev/null
}

function image_checked () {
  local saved now
  { read -r saved < "$STORES_RUN_DIR/checked-${1:-sd}"; } 2>/dev/null || return 1
  now=$(image_stamp "$(store_cam_image "${1:-sd}")") || return 1
  [ -n "$saved" ] && [ "$saved" = "$now" ]
}

function record_image_checked () {
  local now
  now=$(image_stamp "$(store_cam_image "${1:-sd}")") || return 0
  { printf '%s\n' "$now" > "$STORES_RUN_DIR/checked-${1:-sd}.tmp" &&
      mv -f "$STORES_RUN_DIR/checked-${1:-sd}.tmp" "$STORES_RUN_DIR/checked-${1:-sd}"; } 2>/dev/null || true
}

# The store a link target belongs to ("sd", "usb", or nothing).
function store_of_link_target () {
  case "$1" in
    "$USB_AUTOFS_ROOT"/*|"$USB_STORE_ROOT"/snapshots/*) echo usb ;;
    "$SD_AUTOFS_ROOT"/*|"$SD_STORE_ROOT"/snapshots/*) echo sd ;;
  esac
}
