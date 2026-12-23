#!/bin/bash
# Sourced by the cifs, nfs and rsync archive-clips.sh:
#   two_drives_prepass SRC DEST LIST COMMAND [ARGS...]
#
# Removable USB drive mode: footage can wait on both the USB drive and the SD
# card. Read one after the other, the slow SD card (about 22 MB/s) holds up
# everything on the fast SSD. This first pass runs COMMAND (the caller's own
# rsync, with its own options) twice at the same time, once per drive, each
# with only the clips that are on its drive. Every clip is on exactly one
# drive (its link in SRC says which), so none is copied twice.
#
# Safety: like the dual-link pass, this one only ever moves files and never
# decides the outcome. Whatever it leaves (one copy failed, the connection
# dropped, a clip on neither drive) the caller's usual pass then copies one
# after the other as always, and that pass alone reports success or failure.
# Nothing here runs unless both drives have clips to copy.
#
# Both copies append to the caller's --log-file, so its connection watchdog
# counts and stops both. ARCHIVE_TWO_DRIVES=no turns the pass off.
# For CIFS, archive-parallel.sh takes care of both drives; this pass is used
# only when that one is not (a small list, turned off).

TWO_DRIVES_DIR=${ARCHIVE_TWO_DRIVES_DIR:-/tmp/archive-two-drives}
TWO_DRIVES_ACTIVE_FILE=${ACTIVE_STORE_FILE:-/run/sentryusb/active-store}

# $1 source, $2 list: writes $TWO_DRIVES_DIR/usb and /sd, the listed files by
# the drive their link points to. Anything else is in neither.
function two_drives_split {
  : > "$TWO_DRIVES_DIR/usb"
  : > "$TWO_DRIVES_DIR/sd"
  (cd "$1" && xargs -r -d '\n' -a "$2" stat -c $'%N\t%n' -- 2>/dev/null) |
    awk -v dir="$TWO_DRIVES_DIR" '
      {
        tab = index($0, "\t"); quoted = substr($0, 1, tab - 1); name = substr($0, tab + 1)
        at = index(quoted, " -> "); if (!at) next
        target = substr(quoted, at + 5)
        if (index(target, "/tmp/snapshots-usb/") == 1 || index(target, "/backingfiles-usb/snapshots/") == 1) print name > (dir "/usb")
        else if (index(target, "/tmp/snapshots/") == 1 || index(target, "/backingfiles/snapshots/") == 1) print name > (dir "/sd")
      }' || true
}

function two_drives_prepass {
  local src=$1 dest=$2 list=$3 pid_sd rc_sd=0 rc_usb=0 n_sd n_usb
  shift 3
  case "${ARCHIVE_TWO_DRIVES:-auto}" in no|false|off|0) return 0 ;; esac
  # Only in removable drive mode, and not over Travel Mode's slow links.
  [ -e "$TWO_DRIVES_ACTIVE_FILE" ] || return 0
  [ "${TRAVEL_MODE_ACTIVE:-0}" != 1 ] || return 0
  rm -rf "${TWO_DRIVES_DIR:?}"
  mkdir -p "$TWO_DRIVES_DIR" || return 0
  two_drives_split "$src" "$list"
  if [ ! -s "$TWO_DRIVES_DIR/usb" ] || [ ! -s "$TWO_DRIVES_DIR/sd" ]
  then
    rm -rf "${TWO_DRIVES_DIR:?}"
    return 0
  fi
  n_usb=$(wc -l < "$TWO_DRIVES_DIR/usb") n_sd=$(wc -l < "$TWO_DRIVES_DIR/sd")
  if declare -F log > /dev/null; then log "Archive: copying from both drives at once ($n_usb files on the USB drive, $n_sd on the SD card)"; fi
  "$@" --files-from="$TWO_DRIVES_DIR/sd" "$src/" "$dest" > "$TWO_DRIVES_DIR/sd.out" 2>&1 &
  pid_sd=$!
  "$@" --files-from="$TWO_DRIVES_DIR/usb" "$src/" "$dest" > "$TWO_DRIVES_DIR/usb.out" 2>&1 || rc_usb=$?
  wait "$pid_sd" || rc_sd=$?
  # 24: a source vanished (an old snapshot released meanwhile), as in the
  # usual pass.
  if { [ "$rc_usb" != 0 ] && [ "$rc_usb" != 24 ]; } || { [ "$rc_sd" != 0 ] && [ "$rc_sd" != 24 ]; }
  then
    if declare -F log > /dev/null
    then
      log "Archive: copying from both drives at once stopped (USB drive: rsync $rc_usb, SD card: rsync $rc_sd); going on one after the other"
      tail -n 5 "$TWO_DRIVES_DIR/usb.out" "$TWO_DRIVES_DIR/sd.out" 2>/dev/null | while IFS= read -r l; do log "  $l"; done || true
    fi
  fi
  rm -rf "${TWO_DRIVES_DIR:?}"
  return 0
}
