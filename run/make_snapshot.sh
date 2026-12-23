#!/bin/bash -eu

if [ "${BASH_SOURCE[0]}" != "$0" ]
then
  echo "${BASH_SOURCE[0]} must be executed, not sourced"
  return 1 # shouldn't use exit when sourced
fi

# Which car drive to snapshot: --store=sd|usb, else the one the car is on
# (/run/sentryusb/active-store, only there in removable USB drive mode). This
# script handles the SD drive. The USB drive's snapshots are made by the
# sentryusb program, which takes that drive's own lock. A store this script
# does not know is an error, never a snapshot of the wrong drive.
ACTIVE_STORE_FILE=${ACTIVE_STORE_FILE:-/run/sentryusb/active-store}
store="" mode="" fallback=false want_store=false
for arg in "$@"
do
  if [ "$want_store" = true ]
  then
    store=${arg:-none} want_store=false
    continue
  fi
  case "$arg" in
    --store) want_store=true ;;
    --store=*) store=${arg#--store=}; store=${store:-none} ;;
    --fallback) fallback=true ;;
    --*) echo "error: make_snapshot.sh: unknown option $arg" >&2; exit 2 ;;
    *) mode=${mode:-$arg} ;;
  esac
done
[ "$want_store" = false ] || store=none
if [ -z "$store" ]
then
  { read -r store < "$ACTIVE_STORE_FILE"; } 2>/dev/null || true
  [ "$store" = usb ] || store=sd
fi
case "$store" in
  sd) ;;
  usb)
    sentryusb=${SENTRYUSB_BINARY:-/opt/sentryusb/sentryusb}
    [ -x "$sentryusb" ] || sentryusb=sentryusb
    exec "$sentryusb" snapshot make --store=usb "$@"
    ;;
  *) echo "error: make_snapshot.sh: --store must be sd or usb, got $store" >&2; exit 2 ;;
esac

if [ "${FLOCKED:-}" != "$0" ]
then
  mkdir -p /backingfiles/snapshots
  # The store was decided above: the wait for the lock must not change it.
  if FLOCKED="$0" flock -E 99 /backingfiles/snapshots "$0" --store=sd "$@" || case "$?" in
  99) echo "failed to lock snapshots dir"
      exit 99
      ;;
  *)  exit $?
      ;;
  esac
  then
    # success
    exit 0
  fi
fi

# The car's USB reads and writes share this SSD and must win: run the whole
# snapshot (copy, scan, links) at the lowest best-effort I/O and CPU
# priority. Applied in place so the flock taken above stays held.
ionice -c2 -n7 -p $$ >/dev/null 2>&1 || true
renice -n 19 -p $$ >/dev/null 2>&1 || true

# Place one link to TARGET inside DIR. LINK_FILL_ONLY=1 leaves an existing
# link alone, so re-linking an older recovered snapshot can't undo newer
# targets (-L is tested first so an existing link is never followed into
# autofs). Failures are counted: a snapshot only stops owing links once
# every link landed.
function place_snapshot_link {
  local target=$1
  local dir=$2
  local dest="$dir/${target##*/}"
  if [ "${LINK_FILL_ONLY:-0}" = 1 ] && { [ -L "$dest" ] || [ -e "$dest" ]; }
  then
    return 0
  fi
  if { [ -d "$dir" ] || mkdir -p "$dir"; } && ln -sfT -- "$target" "$dest"
  then
    LINKS_MADE=$((LINKS_MADE + 1))
  else
    LINK_FAILURES=$((LINK_FAILURES + 1))
  fi
}

# Whether something is mounted at $1 (an autofs snapshot mountpoint).
function snapshot_mounted () {
  grep -q " $1 " /proc/mounts 2>/dev/null
}

# Unmount a snapshot's autofs mountpoint ($1), lazily if it's busy. Unmount by
# mountpoint: the autofs map mounts the image at an offset, so "umount
# <image file>" doesn't find the mount and silently leaves it up.
function unmount_snapshot_mount () {
  snapshot_mounted "$1" || return 0
  umount "$1" 2>/dev/null || umount -l "$1" 2>/dev/null || true
}

# Whether the mount at $1 shows image $2: the loop device behind it must be
# backed by that very file (same inode). A mount left from an earlier image in
# the same slot shows the old, deleted file, and a file list read through it
# would make a new snapshot look identical to the last one. When $1 isn't a
# loop mount (or losetup can't tell), there's nothing to check: true.
function snapshot_mount_is_current () {
  local mnt=$1 image=$2 src ino
  src=$(awk -v m="$mnt" '$2 == m { s = $1 } END { print s }' /proc/mounts 2>/dev/null)
  case "$src" in /dev/loop*) ;; *) return 0 ;; esac
  ino=$(losetup -n -O BACK-INO "$src" 2>/dev/null | tr -d ' ') || return 0
  [ -n "$ino" ] || return 0
  [ "$ino" = "$(stat -c %i "$image" 2>/dev/null)" ]
}

function linksnapshotfiletorecents {
  local file=$1
  local curmnt=$2
  local finalmnt=$3
  local recents=/mutable/TeslaCam/RecentClips

  filename=${file##/*/}
  if [[ ! "$filename" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}.* ]]
  then
    return
  fi

  filedate=${filename:0:10}
  place_snapshot_link "${file/"$curmnt"/$finalmnt}" "$recents/$filedate"
}

function make_links_for_snapshot {
  local saved=/mutable/TeslaCam/SavedClips
  local sentry=/mutable/TeslaCam/SentryClips
  local track=/mutable/TeslaCam/TeslaTrackMode
  LINK_FAILURES=0
  LINKS_MADE=0
  mkdir -p $saved $sentry || LINK_FAILURES=$((LINK_FAILURES + 1))
  local curmnt="$1"
  local finalmnt="$2"
  log "making links for $curmnt, retargeted to $finalmnt"
  local restore_nullglob
  restore_nullglob=$(shopt -p nullglob)
  shopt -s nullglob
  for f in "$curmnt/TeslaCam/RecentClips/"*
  do
    #log "linking $f"
    linksnapshotfiletorecents "$f" "$curmnt" "$finalmnt"
  done
  # link files that were moved to SavedClips into their event folder ONLY.
  # Deliberately NOT cross-linked into RecentClips — events belong in the
  # Saved tab. Mixing them into Recent made the Recent tab look like it held
  # continuous footage going back weeks when it was really just events.
  for f in "$curmnt/TeslaCam/SavedClips"/*/*
  do
    local eventfolder=${f%/*}
    local eventtime=${eventfolder##/*/}
    place_snapshot_link "${f/$curmnt/$finalmnt}" "$saved/$eventtime"
  done
  # and the same for SentryClips — event folder ONLY, never RecentClips.
  for f in "$curmnt/TeslaCam/SentryClips/"*/*
  do
    local eventfolder=${f%/*}
    local eventtime=${eventfolder##/*/}
    place_snapshot_link "${f/$curmnt/$finalmnt}" "$sentry/$eventtime"
  done
  # and finally the TrackMode files
  for f in "$curmnt/TeslaTrackMode/"*
  do
    place_snapshot_link "$f" "$track"
  done
  $restore_nullglob
  if [ "$LINK_FAILURES" -gt 0 ]
  then
    log "ERROR: $LINK_FAILURES link(s) for $curmnt could not be made"
    return 1
  fi
  log "made all links for $curmnt"
}

# Rebuild symlinks in /mutable/TeslaCam for all existing completed snapshots
# whose links have gone missing (e.g. after a setup re-run wiped them).
# Only snapshots with a .toc file are considered complete.
function rebuild_all_snapshot_links {
  local snapshotsdir=/backingfiles/snapshots
  local rebuilt=0

  if ! stat "$snapshotsdir"/snap-*/snap.bin.toc > /dev/null 2>&1
  then
    return
  fi

  for tocfile in "$snapshotsdir"/snap-*/snap.bin.toc
  do
    local snapdir
    snapdir=$(dirname "$tocfile")
    local snapname
    snapname=$(basename "$snapdir")
    local snapmnt="/tmp/snapshots/$snapname"

    # Skip if snap.bin is missing (incomplete cleanup)
    if [ ! -e "$snapdir/snap.bin" ]
    then
      continue
    fi

    # Ensure the mnt symlink exists (auto.sentryusb creates it on access,
    # but make_links_for_snapshot needs it as the link target)
    if [ ! -e "$snapdir/mnt" ]
    then
      ln -s "$snapmnt" "$snapdir/mnt"
    fi

    # Check whether this snapshot still has symlinks in /mutable/TeslaCam.
    # If none exist, the links were lost and need rebuilding.
    if find /mutable/TeslaCam/ -lname "*/${snapname}/*" \
         ! -lname '/backingfiles-usb/*' ! -lname '/tmp/snapshots-usb/*' -print -quit 2>/dev/null | grep -q .
    then
      continue
    fi

    # Verify the snapshot can actually be mounted before attempting to
    # rebuild links. If autofs can't mount it (corrupt image, missing
    # loop device, etc.) skip it rather than crashing the archiveloop.
    if ! ls "$snapmnt/" > /dev/null 2>&1
    then
      log "WARNING: cannot mount $snapname, skipping symlink rebuild"
      continue
    fi

    log "rebuilding symlinks for $snapname"
    if ! make_links_for_snapshot "$snapmnt" "$snapdir/mnt" 2>/dev/null
    then
      log "WARNING: failed to rebuild symlinks for $snapname, skipping"
      continue
    fi
    rebuilt=$((rebuilt + 1))
  done

  if [ "$rebuilt" -gt 0 ]
  then
    log "rebuilt symlinks for $rebuilt snapshot(s)"
  fi
}

# One-time cleanup: remove Saved/Sentry event cross-links that earlier
# versions dropped into /mutable/TeslaCam/RecentClips/<date>/. Genuine
# continuous-footage links point at .../RecentClips/...; the stray event
# links point at .../SavedClips/... or .../SentryClips/.... Discriminate on
# the symlink's stored target with a SINGLE-level readlink (not readlink -f)
# so we never trigger an autofs snapshot mount. Date folders left empty
# afterwards (days that held only events) are pruned. Idempotent: a second
# run finds nothing to remove.
function purge_event_links_from_recentclips {
  local recents=/mutable/TeslaCam/RecentClips
  [ -d "$recents" ] || return 0
  log "purging Saved/Sentry cross-links from RecentClips"
  local link
  while IFS= read -r -d '' link
  do
    case "$(readlink "$link")" in
      */SavedClips/*|*/SentryClips/*) rm -f "$link" ;;
    esac
  done < <(find "$recents" -type l -print0)
  # drop date folders left empty (those days were only events)
  find "$recents" -mindepth 1 -type d -empty -delete 2>/dev/null || true
}

# A committed snapshot that still owes links carries snap.bin.relink_pending:
# its producer writes it before linking and removes it once every link
# landed, and the boot-time TOC rebuild sets it on a recovered snapshot. A
# power cut can keep a snapshot's state on /backingfiles but lose links just
# written to /mutable, so once per boot the newest snapshot is marked as
# owing links, and any snapshot whose links were just (re)made
# (snap.bin.relink_verify) is checked once more. Each run makes the links of
# at most two snapshots: the newest debt and the oldest one, so a backlog
# can't starve across short trips. The newest
# committed snapshot gets a full re-link; an older one only gets its missing
# links filled in, so newer targets stay. Each failure adds a line to the
# marker; a snapshot is skipped for the rest of that boot, and given up on
# after five.
RELINK_BOOT_MARKED=/tmp/.sentryusb-relink-boot-marked
RELINK_FAILED_THIS_BOOT=/tmp/.sentryusb-relink-failed
function mark_relinks_for_this_boot {
  [ ! -e "$RELINK_BOOT_MARKED" ] || return 0
  local d newest=""
  for d in /backingfiles/snapshots/snap-*/snap.bin.relink_verify
  do
    [ -e "$d" ] || continue
    local pending=${d%_verify}_pending
    { [ -e "$pending" ] || : > "$pending"; } && rm -f "$d"
  done
  for d in $(ls -d /backingfiles/snapshots/snap-* 2>/dev/null | LC_ALL=C sort -r)
  do
    if [ -e "$d/snap.bin" ] && [ -e "$d/snap.bin.toc" ]
    then
      newest=$d
      break
    fi
  done
  if [ -n "$newest" ] && [ ! -e "$newest/snap.bin.relink_pending" ] &&
     [ ! -e "$newest/snap.bin.relink_gave_up" ]
  then
    : > "$newest/snap.bin.relink_pending" || return 0
  fi
  : > "$RELINK_BOOT_MARKED"
}

function relink_pending_snapshot {
  mark_relinks_for_this_boot
  local d newest="" first="" second=""
  for d in $(ls -d /backingfiles/snapshots/snap-* 2>/dev/null | LC_ALL=C sort -r)
  do
    [ -e "$d/snap.bin" ] && [ -e "$d/snap.bin.toc" ] || continue
    [ -n "$newest" ] || newest=$d
    [ -e "$d/snap.bin.relink_pending" ] || continue
    if grep -qxF -- "${d##*/}" "$RELINK_FAILED_THIS_BOOT" 2>/dev/null
    then
      continue
    fi
    if [ -z "$first" ]
    then
      first=$d
    else
      second=$d
    fi
  done
  [ -n "$first" ] || return 0
  relink_snapshot "$first" "$newest"
  [ -z "$second" ] || relink_snapshot "$second" "$newest"
}

function relink_snapshot {
  local snapdir=$1 newest=$2 fill=0
  local name=${snapdir##*/}
  [ "$snapdir" = "$newest" ] || fill=1
  if [ "$fill" = 1 ]
  then
    log "filling in missing links for $name"
  else
    log "re-making links for $name"
  fi
  if { [ -L "$snapdir/mnt" ] || [ -e "$snapdir/mnt" ] || ln -s "/tmp/snapshots/$name" "$snapdir/mnt"; } &&
     ls "/tmp/snapshots/$name/" > /dev/null 2>&1 &&
     LINK_FILL_ONLY=$fill make_links_for_snapshot "/tmp/snapshots/$name" "$snapdir/mnt"
  then
    # Links just made get checked once more after the next boot, in case a
    # power cut takes them with it.
    if [ "$LINKS_MADE" -gt 0 ] && ! : > "$snapdir/snap.bin.relink_verify"
    then
      log "WARNING: could not schedule a re-check of $name; keeping its links owed"
      return 0
    fi
    rm -f "$snapdir/snap.bin.relink_pending"
  else
    echo "$name" >> "$RELINK_FAILED_THIS_BOOT"
    date >> "$snapdir/snap.bin.relink_pending"
    if [ "$(wc -l < "$snapdir/snap.bin.relink_pending")" -ge 5 ]
    then
      mv -f "$snapdir/snap.bin.relink_pending" "$snapdir/snap.bin.relink_gave_up"
      log "WARNING: giving up on the links for $name after 5 failed attempts"
    else
      log "WARNING: links for $name are incomplete, will retry next boot"
    fi
  fi
}

# The snapshot this run committed (its folder), if it kept one.
COMMITTED_SNAPSHOT=""

function snapshot {
  # since taking a snapshot doesn't take much extra space, do that first,
  # before cleaning up old snapshots to maintain free space.
  # Highest slot from snapshot DIRECTORY names, not snap.bin presence:
  # a leftover snap dir whose bin was lost must still hold the
  # high-water mark, and "no snap.bin anywhere" must not restart
  # numbering at 0 while snap dirs exist (a restarted sequence beneath
  # a stale high slot is what broke age assumptions fleet-wide).
  # Matches the Rust picker (usb_gadget/snapshot.rs).
  local oldnum=-1
  local newnum=0
  local maxdir
  maxdir=$(LC_ALL=C find /backingfiles/snapshots -mindepth 1 -maxdepth 1 \
             -type d -name 'snap-*' 2>/dev/null |
           grep -E '/snap-[0-9]+$' | LC_ALL=C sort | tail -1)
  if [ -n "$maxdir" ]
  then
    oldnum=$(basename "$maxdir" | tr -c -d '[:digit:]' | sed 's/^0*//')
    oldnum=${oldnum:-0}
    newnum=$((oldnum + 1))
  fi
  local oldname
  local newsnapdir
  oldname=/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/snap.bin

  # check that the previous snapshot is complete (TOC committed AND the
  # bin still present — aligned with the Rust picker's abandonment test)
  if [ "$oldnum" != "-1" ] && { [ ! -e "${oldname}.toc" ] || [ ! -e "$oldname" ]; }
  then
    # Never wipe a dir with something mounted under it (a stuck autofs
    # mnt); skip the reuse and just append after it instead.
    if grep -q "/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/" /proc/mounts 2>/dev/null || \
       grep -q "/tmp/snapshots/snap-$(printf "%06d" "$oldnum")" /proc/mounts 2>/dev/null
    then
      log "previous snapshot snap-$(printf "%06d" "$oldnum") incomplete but mounted — appending instead of reusing"
      oldnum=$((oldnum - 1))
      oldname=/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/snap.bin
    elif [ -e "$oldname" ]
    then
      # The image survived but its TOC didn't (a scan failed, or power was
      # cut before the TOC was written). The car has likely overwritten
      # that footage by now, so the image may be the only copy: keep it for
      # the boot-time TOC rebuild instead of wiping it.
      log "previous snapshot snap-$(printf "%06d" "$oldnum") has no TOC — keeping its image for recovery, appending"
      oldnum=$((oldnum - 1))
      oldname=/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/snap.bin
    else
      log "previous snapshot was incomplete, deleting"
      rm -rf "$(dirname "$oldname")"
      newnum=$((oldnum))
      oldnum=$((oldnum - 1))
      oldname=/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/snap.bin
    fi
  fi
  log "slot pick: picker=bash max_seen=${maxdir:-none} prev=$oldnum next=$newnum"

  newsnapdir=/backingfiles/snapshots/snap-$(printf "%06d" $newnum)
  newsnapmnt=/tmp/snapshots/snap-$(printf "%06d" $newnum)

  local newsnapname=$newsnapdir/snap.bin
  log "taking snapshot of cam disk in $newsnapdir"
  # A discarded run reuses this slot number. If its autofs mount is still up,
  # it shows the old (deleted) image, not the one about to be taken.
  if snapshot_mounted "$newsnapmnt"
  then
    log "unmounting a leftover mount of $newsnapmnt before reusing the slot"
    unmount_snapshot_mount "$newsnapmnt"
  fi

  if mount | grep /backingfiles/cam_disk.bin
  then
    echo "snapshot already mounted"
  fi

  SNAPDIR=$(dirname "$newsnapname")
  if [ ! -d "$SNAPDIR" ]
  then
    mkdir -p "$SNAPDIR"
  fi

  if [ -e "$newsnapname" ]
  then
    umount "$newsnapmnt" || true
    rm -rf "$newsnapname"
  fi

  # When this snapshot was taken (the copy below captures the car's drive as
  # of now), for the snapshot log.
  local started
  started=$(date +%s)

  # make a copy-on-write snapshot of the current image, at the lowest
  # best-effort I/O and CPU priority so it yields to the car's USB I/O
  ionice -c2 -n7 nice -n19 cp --reflink=always /backingfiles/cam_disk.bin "$newsnapname"
  # at this point we have a snapshot of the cam image, which is completely
  # independent of the still in-use image exposed to the car

  # create loopback and scan the partition table, this will create an additional
  # loop device in addition to the main loop device, e.g. /dev/loop0 and
  # /dev/loop0p1

  # Use -p repair arg. It works with vfat and exfat.
  LOOP=$(losetup_find_show -P "$newsnapname")
  PARTLOOP=${LOOP}p1

  if [ "$1" = "fsck" ]
  then
    fsck "$PARTLOOP" -- -p || true
  fi

  losetup -d "$LOOP"

  # if needed, manually mount the image and check/fix timestamps
  if [ "$(getconf LONG_BIT)" = "32" ] && [ "$(. /etc/os-release && echo "${VERSION_ID:-}")" = "12" ]
  then
    local -r tmpmnt=$(mktemp -d)
    /root/bin/mountimage "$newsnapname" "$tmpmnt" rw
    find "$tmpmnt" -newerat 20380101 | xargs -r touch
    umount "$tmpmnt"
    rmdir "$tmpmnt"
  fi

  while ! systemctl --quiet is-active autofs
  do
    log "waiting for autofs to be active"
    sleep 1
  done
  log "took snapshot"

  # The live footage is captured; now make links an earlier run still owes.
  relink_pending_snapshot

  # check whether this snapshot is actually different from the previous one.
  # errexit is off inside this function (it runs under `if !`), so check the
  # scan explicitly: a partial TOC would hide clips from later re-pointing.
  if ! find "$newsnapmnt" -type f -printf '%s %P\n' > "${newsnapname}.toc_"
  then
    log "ERROR: could not list files in $newsnapmnt; keeping the image without a TOC"
    rm -f "${newsnapname}.toc_"
    return 1
  fi
  # The list must come from this image, not a mount left from an earlier one.
  if ! snapshot_mount_is_current "$newsnapmnt" "$newsnapname"
  then
    log "ERROR: $newsnapmnt showed an older image; remounting and listing again"
    unmount_snapshot_mount "$newsnapmnt"
    if ! find "$newsnapmnt" -type f -printf '%s %P\n' > "${newsnapname}.toc_" ||
       ! snapshot_mount_is_current "$newsnapmnt" "$newsnapname"
    then
      log "ERROR: could not list this snapshot's own files; keeping the image without a TOC"
      rm -f "${newsnapname}.toc_"
      return 1
    fi
  fi
  log "comparing new snapshot with $oldname"
  local newcount oldcount=0
  newcount=$(wc -l < "${newsnapname}.toc_")
  [ ! -e "${oldname}.toc" ] || oldcount=$(wc -l < "${oldname}.toc")
  # An empty listing after a snapshot that had files is a mount or scan that
  # read nothing, not a car that deleted everything: "identical" would
  # discard footage the image may hold. Keep the image for the boot-time TOC
  # rebuild instead, like a failed scan.
  if [ "$newcount" -eq 0 ] && [ "$oldcount" -gt 0 ]
  then
    log "ERROR: new snapshot lists no files (the previous one had $oldcount); keeping the image without a TOC"
    rm -f "${newsnapname}.toc_"
    return 1
  fi
  # The TOC compares names and sizes. Also compare the newest file
  # modification time (kept beside each committed TOC in .newest), so a clip
  # rewritten in place with the same name and size can't pass as identical.
  # Skipped when the previous snapshot predates .newest files.
  local newnewest oldnewest="" modified=false
  newnewest=$(find "$newsnapmnt" -type f -printf '%T@\n' 2>/dev/null | sort -n | tail -1)
  [ ! -s "${oldname}.newest" ] || oldnewest=$(cat "${oldname}.newest" 2>/dev/null)
  if [ -n "$oldnewest" ] && [ -n "$newnewest" ] &&
     awk -v a="$newnewest" -v b="$oldnewest" 'BEGIN { exit !(a + 0 > b + 0) }'
  then
    modified=true
  fi
  if [[ ! -e "${oldname}.toc" ]] || diff "${oldname}.toc" "${newsnapname}.toc_" | grep -qe '^>' || [ "$modified" = true ]
  then
    if [ "$modified" = true ] && [[ -e "${oldname}.toc" ]] && ! diff "${oldname}.toc" "${newsnapname}.toc_" | grep -qe '^>'
    then
      log "a file was modified in place since the previous snapshot (same names and sizes); keeping this one"
    fi
    # Commit the TOC first, then link. The links stay marked as owed until
    # they all land, so a stop in between gets them made by a later run.
    if ! : > "${newsnapname}.relink_pending" ||
       ! mv "${newsnapname}.toc_" "${newsnapname}.toc"
    then
      log "ERROR: could not commit the TOC for $newsnapdir"
      return 1
    fi
    COMMITTED_SNAPSHOT=$newsnapdir
    [ -z "$newnewest" ] || printf '%s\n' "$newnewest" > "${newsnapname}.newest" 2>/dev/null || true
    # Log when it was taken (kept after the snapshot is released, for the
    # archive status file's snapshot list). Best effort.
    printf '%s\t%s\t1\n' "$(basename "$newsnapdir")" "$started" >> /mutable/snapshot_log.tsv 2>/dev/null || true
    # The car auto-deletes Sentry events when the cam disk fills, so we
    # cannot tell user deletions apart from firmware cleanup. Don't sync
    # deletions from the cam disk into snapshot symlinks.
    if { [ -L "$newsnapdir/mnt" ] || ln -s "$newsnapmnt" "$newsnapdir/mnt"; } &&
       make_links_for_snapshot "$newsnapmnt" "$newsnapdir/mnt"
    then
      rm -f "${newsnapname}.relink_pending"
    fi
  else
    # Say when the car last wrote to its drive: an identical snapshot means
    # it wrote no new or longer clip since the previous snapshot.
    local camwrite
    camwrite=$(date -d "@$(stat -c %Y /backingfiles/cam_disk.bin 2>/dev/null || echo 0)" '+%F %T' 2>/dev/null || echo unknown)
    log "new snapshot is identical to previous one ($newcount files; the car last wrote to its drive at $camwrite), discarding"
    # Log the run too ("-": no snapshot kept), so a stretch with nothing new
    # to keep still shows regular runs rather than a missed snapshot.
    printf '%s\t%s\t0\n' "-" "$started" >> /mutable/snapshot_log.tsv 2>/dev/null || true
    /root/bin/release_snapshot.sh "$newsnapdir"
    # Leave no mount behind for the next run to read in this slot.
    unmount_snapshot_mount "$newsnapmnt"
    rm -rf "$newsnapdir"
  fi
}

# Removable USB drive mode: the SD drive is the fallback, and archiveloop
# archives the RecentClips of its snapshots by this mark (FALLBACK_MARKER in
# usb_gadget/snapshot.rs). With --fallback also when the run was discarded as
# identical: the newest snapshot then holds the same footage.
function mark_fallback_snapshot {
  local dir=$COMMITTED_SNAPSHOT d
  if [ -z "$dir" ] && [ "$fallback" = true ]
  then
    for d in /backingfiles/snapshots/snap-*
    do
      if [ -e "$d/snap.bin" ] && [ -e "$d/snap.bin.toc" ]; then dir=$d; fi
    done
  fi
  [ -n "$dir" ] || return 0
  : > "$dir/fallback" || log "WARNING: could not mark ${dir##*/} as the SD fallback drive's snapshot"
}

status=0
if ! snapshot "${mode:-fsck}"
then
  log "failed to take snapshot"
  status=1
elif [ "$fallback" = true ] || [ -e "$ACTIVE_STORE_FILE" ]
then
  mark_fallback_snapshot
fi

# Only rebuild missing symlinks when explicitly requested via flag file.
# The flag is created by configure.sh when a setup re-run is detected on
# an existing install, signalling that symlinks may have been lost.
if [ -e /mutable/.rebuild_snapshot_symlinks ]
then
  rebuild_all_snapshot_links
  rm -f /mutable/.rebuild_snapshot_symlinks
fi

# One-time sweep of legacy Saved/Sentry cross-links out of RecentClips.
# Self-guarded by a persistent marker so it runs once per device after the
# update that stopped creating them, then never again. Runs under the same
# /backingfiles/snapshots flock as the rest of this script, so it can't
# race the linker above.
if [ ! -e /mutable/.recentclips_events_purged ]
then
  purge_event_links_from_recentclips
  touch /mutable/.recentclips_events_purged
fi

exit "$status"
