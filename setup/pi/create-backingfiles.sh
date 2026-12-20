#!/bin/bash -eu

function log_progress () {
  if declare -F setup_progress > /dev/null
  then
    setup_progress "create-backingfiles: $1"
    return
  fi
  echo "create-backingfiles: $1"
}

log_progress "starting"

CAM_SIZE="$1"
MUSIC_SIZE="$2"
LIGHTSHOW_SIZE="$3"
BOOMBOX_SIZE="$4"
# strip trailing slash that shell autocomplete might have added
BACKINGFILES_MOUNTPOINT="${5/%\//}"
USE_EXFAT="$6"
WRAPS_SIZE="${7:-0}"

log_progress "cam: $CAM_SIZE, music: $MUSIC_SIZE, lightshow: $LIGHTSHOW_SIZE, boombox: $BOOMBOX_SIZE, wraps: $WRAPS_SIZE mountpoint: $BACKINGFILES_MOUNTPOINT, exfat: $USE_EXFAT"

function first_partition_offset () {
  local filename="$1"
  local size_in_bytes
  local size_in_sectors
  local sector_size
  local partition_start_sector

  size_in_bytes=$(sfdisk -l -o Size -q --bytes "$1" | tail -1)
  size_in_sectors=$(sfdisk -l -o Sectors -q "$1" | tail -1)
  sector_size=$(( size_in_bytes / size_in_sectors ))
  partition_start_sector=$(sfdisk -l -o Start -q "$1" | tail -1)

  echo $(( partition_start_sector * sector_size ))
}

# Size in bytes. Note that this uses powers-of-two rather than the
# powers-of-ten that are generally used to market storage. Units are
# T/G/M/K with an optional B, in any case; a bare number is bytes. A
# decimal ("1.2T") is cut to whole KB, as the Rust setup does.
# Keep in step with dehumanize in setup-sentryusb and disk_images.rs.
function dehumanize () {
  local size
  size=$(echo "$1" | tr '[:lower:]' '[:upper:]' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//;s/TB/T/;s/GB/G/;s/MB/M/;s/KB/K/')
  # Digits only (no sign, exponent or space), and few enough that the
  # arithmetic below can't overflow.
  if [[ ! "$size" =~ ^([0-9]{1,6}T|[0-9]{1,9}G|[0-9]{1,12}M|[0-9]{1,15}K|[0-9]{0,18}|[0-9]*[.][0-9]*[TGMK])$ ]]
  then
    echo "invalid size: $1" >&2
    return 1
  fi
  if [[ "$size" == *.* ]]
  then
    echo "$size" | awk '
      /^[0-9]*\.[0-9]+[TGMK]$|^[0-9]+\.[0-9]*[TGMK]$/ {
        unit = substr($0, length($0), 1)
        kb = unit == "T" ? 1073741824 : unit == "G" ? 1048576 : unit == "M" ? 1024 : 1
        printf "%.0f\n", int(substr($0, 1, length($0) - 1) * kb) * 1024
        ok = 1
      }
      END { if (!ok) { print "invalid size: " $0 > "/dev/stderr"; exit 1 } }'
    return
  fi
  echo $(($(echo "$size" | sed 's/T/*1024G/;s/G/*1024M/;s/M/*1024K/;s/K/*1024/')))
}

function is_percent() {
  echo "$1" | grep '%' > /dev/null
}

function backingfiles_total_kb () {
  df --output=size --block-size=1K "$BACKINGFILES_MOUNTPOINT/" | tail -n 1
}

# Reserve space for XFS metadata, snapshot COW overhead, and other
# filesystem bookkeeping.  Use 10% of total capped between 2 GB and 10 GB
# so we don't reject valid sizes on smaller SD cards (a fixed 10 GB
# reservation on a 32 GB card left almost no room for drive images).
# All values are in KB.
function safety_padding_kb () {
  local total="$1" padding
  padding=$((total / 10))
  if [ "$padding" -lt 2097152 ]; then
    padding=2097152
  fi
  if [ "$padding" -gt 10485760 ]; then
    padding=10485760
  fi
  echo "$padding"
}

# KB a dashcam drive of $2 KB needs kept free for snapshots on a partition
# of $1 KB: nothing below 512 GB; otherwise archiveloop's cleanup reserve
# (10 GB + 3%) plus 4 hours of car writes at 24-hour recording's ~42 GB an
# hour. Same numbers as snapshot_floor_kb in crates/setup/src/disk_images.rs.
function snapshot_floor_kb () {
  local total="$1" cam="$2"
  if [ "$cam" -lt $((512 * 1048576)) ]
  then
    echo 0
    return
  fi
  echo $((10 * 1048576 + total / 33 + 4 * 42 * 1048576))
}

# Prints why images of the given sizes (KB) don't fit on a partition of $1
# KB, and fails; prints nothing when they fit. $2 is the dashcam size the
# snapshot floor is judged by: 0 when the dashcam drive stays as it is (see
# cam_floor_size). Images are sparse, so this is checked against capacity,
# as the Rust setup does (space_shortfall in disk_images.rs).
function space_problem () {
  local total="$1" cam="$2" size requested=0 floor available
  shift 2
  for size in "$@"
  do
    if [ "$size" -gt $((2 * 1024 * 1048576 - 1024)) ]
    then
      echo "A drive of $((size / 1048576)) GB is too large: an exFAT/FAT drive image uses an MBR partition table and can't exceed 2 TB (2047G). Choose a smaller size."
      return 1
    fi
    requested=$((requested + size))
  done
  floor=$(snapshot_floor_kb "$total" "$cam")
  available=$((total - $(safety_padding_kb "$total")))
  if [ $((requested + floor)) -le "$available" ]
  then
    return 0
  fi
  if [ "$floor" -eq 0 ]
  then
    echo "Disk images need $(( (requested + 1048575) / 1048576 )) GB but backingfiles has only $((available / 1048576)) GB (after safety reserve). Choose smaller drive sizes or a larger data drive."
  else
    echo "Disk images need $(( (requested + 1048575) / 1048576 )) GB, and a dashcam drive this large also needs $(( (floor + 1048575) / 1048576 )) GB kept free for snapshots: with 24-hour recording the car rewrites about 1 TB a day (~42 GB an hour), and the Pi needs room for about 4 hourly snapshots on top of its automatic cleanup reserve (10 GB + 3%), so the car's writes never run out of space. This partition has $((available / 1048576)) GB (after safety reserve). Choose a smaller dashcam size or a larger data drive."
  fi
  return 1
}

# The dashcam size the snapshot floor is judged by: the requested size when
# the dashcam drive is made or grown, else 0. A large dashcam drive that stays
# as it is isn't judged again, so a Pi that works today can still change
# another drive. Same rule as cam_floor_applies in disk_images.rs.
function cam_floor_size () {
  local requested="$1" file="$2" current
  if [ -e "$file" ]
  then
    current=$(($(stat --printf="%s" "$file") / 1024))
    if [ "$requested" -lt $((current + 10240)) ]
    then
      echo 0
      return
    fi
  fi
  echo "$requested"
}

# One step of the old shrink: VALUE less 5%, not below MIN (KB).
function old_shrink_step () {
  if [ "$1" -le "$2" ]; then echo "$1"; return; fi
  local next=$(($1 * 95 / 100))
  if [ "$next" -ge "$2" ]; then echo "$next"; else echo "$2"; fi
}

# The sizes the old setup's 5% shrink loop would have settled on (KB), for
# images an earlier run shrank to fit: "CAM MUSIC LIGHTSHOW BOOMBOX WRAPS".
# Fails when no shrink fits.
function old_shrunk_sizes () {
  local total="$1" cam="$2" music="$3" lightshow="$4" boombox="$5" wraps="$6" available adjusted
  available=$((total - $(safety_padding_kb "$total")))
  while [ $((cam + music + lightshow + boombox + wraps)) -gt "$available" ]
  do
    adjusted=false
    [ "$cam" -le $((30 * 1048576)) ] || adjusted=true
    [ "$music" -le $((4 * 1048576)) ] || adjusted=true
    [ "$lightshow" -le 1048576 ] || adjusted=true
    [ "$boombox" -le 512000 ] || adjusted=true
    [ "$adjusted" = true ] || return 1
    cam=$(old_shrink_step "$cam" $((30 * 1048576)))
    music=$(old_shrink_step "$music" $((4 * 1048576)))
    lightshow=$(old_shrink_step "$lightshow" 1048576)
    boombox=$(old_shrink_step "$boombox" 512000)
  done
  echo "$cam $music $lightshow $boombox $wraps"
}

function calc_size () {
  local requestedsize="${!1}"
  if is_percent "$requestedsize"
  then
    case ${1} in
      CAM_SIZE)
        requestedsize=30G
        ;;
      MUSIC_SIZE)
        requestedsize=4G
        ;;
      BOOMBOX_SIZE)
        requestedsize=100M
        ;;
      LIGHTSHOW_SIZE)
        requestedsize=1G
        ;;
      *)
        log_progress "Percentage-based size no longer supported, use fixed size instead." > /dev/stderr
        exit 1
        ;;
    esac
    log_progress "Percentage-based size no longer supported, using default size of $requestedsize for $1" > /dev/stderr
  fi
  local bytes
  if ! bytes=$(dehumanize "$requestedsize")
  then
    log_progress "$1 \"$requestedsize\" is not a size: use a number with T, G or M (for example 1100G or 1.2T)" > /dev/stderr
    exit 1
  fi
  echo "$(( bytes / 1024 ))"
}

function create_drive () {
  local name="$1"
  local label="$2"
  local size="$3"
  local filename="$4"
  local useexfat="$5"
  local mountpoint=/mnt/"$name"

  if [ "$size" -eq "0" ]
  then
    rm -f "$filename" &> /dev/null
    rm -f "$filename.opts" &> /dev/null
    rmdir "$mountpoint" &> /dev/null || true
    return
  fi

  log_progress "Allocating ${size}K for $filename..."
  rm -f "$filename"
  rm -f "$filename.opts" &> /dev/null
  truncate --size="$size"K "$filename"
  if [ "$useexfat" = true  ]
  then
    echo "type=7" | sfdisk "$filename" > /dev/null
  else
    echo "type=c" | sfdisk "$filename" > /dev/null
  fi

  local partition_offset
  partition_offset=$(first_partition_offset "$filename")

  loopdev=$(losetup_find_show -o "$partition_offset" "$filename")
  udevadm settle --timeout=5 2>/dev/null || true
  log_progress "Creating filesystem with label '$label'"
  if [ "$useexfat" = true  ]
  then
    mkfs.exfat "$loopdev" -L "$label"
  else
    mkfs.vfat "$loopdev" -F 32 -n "$label"
  fi
  losetup -d "$loopdev"
  log_progress "Drive image $filename ready."

  if [ ! -e "$mountpoint" ]
  then
    mkdir "$mountpoint"
  fi
}

function check_for_exfat_support () {
  # First check for built-in ExFAT support
  # If that fails, check for an ExFAT module
  # in this last case exfat doesn't appear
  # in /proc/filesystems if the module is not loaded.
  if grep -q exfat /proc/filesystems &> /dev/null
  then
    return 0;
  elif modprobe -n exfat &> /dev/null
  then
    return 0;
  else
    return 1;
  fi
}

function closeenough () {
  DIFF=$(($1-$2))
  if [ $DIFF -ge 0 ] && [ $DIFF -lt 10240 ]
  then
    true
    return
  elif [ $DIFF -lt 0 ] && [ $DIFF -gt -10240 ]
  then
    true
    return
  fi
  false
}

function image_size_kb () {
  echo $(($(stat --printf="%s" "$1")/1024))
}

function release_all_images () {
  systemctl stop sentryusb-archive || true
  killall archiveloop || true
  /root/bin/disable_gadget.sh || true
  umount -d /mnt/cam || true
  umount -d /mnt/music || true
  umount -d /mnt/lightshow || true
  umount -d /mnt/boombox || true
  umount -d /mnt/wraps || true
  umount -d /backingfiles/snapshots/snap*/mnt || true
}

function image_matches_params () {
  local image_file="$1"
  local requested_image_size="$2"

  if [ "$requested_image_size" -gt 0 ]
  then
    if [ -e "$image_file" ]
    then
      local current_image_size=$(image_size_kb "$image_file")
      if ! closeenough "$requested_image_size" "$current_image_size"
      then
        log_progress "$image_file should be resized (to $requested_image_size from $current_image_size)"
        return 1
      fi
      # TODO check if filesystem matches
    else
      log_progress "$image_file should be created"
      return 1
    fi
  else
    if [ -e "$image_file" ]
    then
      log_progress "$image_file should be deleted"
      return 1
    fi
  fi
  return 0
}

# Check if kernel supports ExFAT
if ! check_for_exfat_support
then
  if [ "$USE_EXFAT" = true ]
  then
    log_progress "kernel does not support ExFAT FS. Reverting to FAT32."
    USE_EXFAT=false
  fi
else
  # install exfatprogs if needed
  if ! hash mkfs.exfat &> /dev/null
  then
    /root/bin/remountfs_rw
    if ! apt install -y exfatprogs
    then
      log_progress "kernel supports ExFAT, but exfatprogs package does not exist."
      if [ "$USE_EXFAT" = true ]
      then
        log_progress "Reverting to FAT32"
        USE_EXFAT=false
      fi
    fi
  fi
fi

# some distros don't include mkfs.vfat
if ! hash mkfs.vfat
then
  apt-get -y install dosfstools
fi

CAM_DISK_FILE_NAME="$BACKINGFILES_MOUNTPOINT/cam_disk.bin"
MUSIC_DISK_FILE_NAME="$BACKINGFILES_MOUNTPOINT/music_disk.bin"
LIGHTSHOW_DISK_FILE_NAME="$BACKINGFILES_MOUNTPOINT/lightshow_disk.bin"
BOOMBOX_DISK_FILE_NAME="$BACKINGFILES_MOUNTPOINT/boombox_disk.bin"
WRAPS_DISK_FILE_NAME="$BACKINGFILES_MOUNTPOINT/wraps_disk.bin"

CAM_DISK_SIZE="$(calc_size CAM_SIZE)"
MUSIC_DISK_SIZE="$(calc_size MUSIC_SIZE)"
LIGHTSHOW_DISK_SIZE="$(calc_size LIGHTSHOW_SIZE)"
BOOMBOX_DISK_SIZE="$(calc_size BOOMBOX_SIZE)"
WRAPS_DISK_SIZE="$(calc_size WRAPS_SIZE)"

# Tesla asks for exFAT on a drive of 1 TB or more (24-hour recording).
if [ "$CAM_DISK_SIZE" -ge $((1000 * 1048576)) ] && [ "${USE_EXFAT:-false}" != true ]
then
  log_progress "WARNING: the $((CAM_DISK_SIZE / 1048576)) GB dashcam drive will be FAT32, not exFAT. For 24-hour recording on a drive of 1 TB or more the car needs exFAT: set USE_EXFAT=true. If it is set, this Pi could not make exFAT (see above)."
fi

# ── Early exit: nothing to do if all images already match ──
if image_matches_params "$CAM_DISK_FILE_NAME" "$CAM_DISK_SIZE" && \
   image_matches_params "$MUSIC_DISK_FILE_NAME" "$MUSIC_DISK_SIZE" && \
   image_matches_params "$LIGHTSHOW_DISK_FILE_NAME" "$LIGHTSHOW_DISK_SIZE" && \
   image_matches_params "$BOOMBOX_DISK_FILE_NAME" "$BOOMBOX_DISK_SIZE" && \
   image_matches_params "$WRAPS_DISK_FILE_NAME" "$WRAPS_DISK_SIZE"
then
  log_progress "No need to update disk images"
  exit 0
fi

# ── Space check ──
# Refuse, before anything is released or deleted, when the sizes don't fit,
# the same way the Rust setup and the wizard's pre-flight do. (This used to
# shrink the drives in 5% steps, which could silently take a 24-hour dashcam
# drive under 1 TB and shrink the music and lightshow drives too.)
BACKINGFILES_TOTAL_KB=$(backingfiles_total_kb)
if ! problem=$(space_problem "$BACKINGFILES_TOTAL_KB" "$(cam_floor_size "$CAM_DISK_SIZE" "$CAM_DISK_FILE_NAME")" \
  "$CAM_DISK_SIZE" "$MUSIC_DISK_SIZE" "$LIGHTSHOW_DISK_SIZE" "$BOOMBOX_DISK_SIZE" "$WRAPS_DISK_SIZE")
then
  # An earlier run of this script shrank the images to fit (it used to,
  # instead of refusing). If they are exactly what that shrink gives, keep
  # them: nothing to do, as before.
  if shrunk=$(old_shrunk_sizes "$BACKINGFILES_TOTAL_KB" "$CAM_DISK_SIZE" "$MUSIC_DISK_SIZE" "$LIGHTSHOW_DISK_SIZE" "$BOOMBOX_DISK_SIZE" "$WRAPS_DISK_SIZE") &&
     read -r _cam _music _lightshow _boombox _wraps <<< "$shrunk" &&
     image_matches_params "$CAM_DISK_FILE_NAME" "$_cam" &> /dev/null &&
     image_matches_params "$MUSIC_DISK_FILE_NAME" "$_music" &> /dev/null &&
     image_matches_params "$LIGHTSHOW_DISK_FILE_NAME" "$_lightshow" &> /dev/null &&
     image_matches_params "$BOOMBOX_DISK_FILE_NAME" "$_boombox" &> /dev/null &&
     image_matches_params "$WRAPS_DISK_FILE_NAME" "$_wraps" &> /dev/null
  then
    log_progress "The drive images were shrunk to fit this partition by an earlier setup (${_cam}K / ${_music}K / ${_lightshow}K / ${_boombox}K / ${_wraps}K); keeping them"
    exit 0
  fi
  log_progress "$problem"
  exit 1
fi

# ── Apply changes ──
# If we get here, one or more of the images need to be created, deleted, or
# updated.  The approach is simple: if a drive image doesn't match the
# requested size, delete it and create a fresh one.  The user already
# confirmed data loss through the wizard's destructive-change warning, so
# there is no benefit in attempting a fragile in-place resize via fatresize
# (which can't handle exFAT at all and is unreliable for large FAT32 changes).

# Shut down everything that might be using any of the drive images.
release_all_images

# Determine which drives need recreation so we know what to clean up.
CAM_CHANGED=false
for pair in \
  "cam:$CAM_DISK_SIZE:$CAM_DISK_FILE_NAME" \
  "music:$MUSIC_DISK_SIZE:$MUSIC_DISK_FILE_NAME" \
  "lightshow:$LIGHTSHOW_DISK_SIZE:$LIGHTSHOW_DISK_FILE_NAME" \
  "boombox:$BOOMBOX_DISK_SIZE:$BOOMBOX_DISK_FILE_NAME" \
  "wraps:$WRAPS_DISK_SIZE:$WRAPS_DISK_FILE_NAME"
do
  IFS=: read -r _name _size _file <<< "$pair"
  if ! image_matches_params "$_file" "$_size" &> /dev/null; then
    if [ "$_name" = "cam" ]; then CAM_CHANGED=true; fi
  fi
done

# Interactive confirmation when running from a terminal.
if [ -t 0 ]
then
  read -r -p 'Drive images will be recreated. Proceed? (yes/cancel) ' answer
  case ${answer:0:1} in
    y|Y )
    ;;
    * )
      log_progress "aborting"
      exit 1
    ;;
  esac
fi

# Recreate each drive that doesn't match.  Drives that already match are
# left untouched — image_matches_params returned true for them during the
# early-exit check and again here, so create_drive is never called.
for pair in \
  "cam:CAM:$CAM_DISK_SIZE:$CAM_DISK_FILE_NAME" \
  "music:MUSIC:$MUSIC_DISK_SIZE:$MUSIC_DISK_FILE_NAME" \
  "lightshow:LIGHTSHOW:$LIGHTSHOW_DISK_SIZE:$LIGHTSHOW_DISK_FILE_NAME" \
  "boombox:BOOMBOX:$BOOMBOX_DISK_SIZE:$BOOMBOX_DISK_FILE_NAME" \
  "wraps:WRAPS:$WRAPS_DISK_SIZE:$WRAPS_DISK_FILE_NAME"
do
  IFS=: read -r _name _label _size _file <<< "$pair"
  if image_matches_params "$_file" "$_size" &> /dev/null; then
    continue
  fi
  log_progress "Recreating $_name drive (${_size}K)..."
  create_drive "$_name" "$_label" "$_size" "$_file" "$USE_EXFAT"
done

# Clean up cam-related data when the cam drive was changed or removed.
if [ "$CAM_DISK_SIZE" -eq 0 ] || [ "$CAM_CHANGED" = true ]
then
  rm -rf "$BACKINGFILES_MOUNTPOINT/snapshots" &> /dev/null
  # Clean stale TeslaCam symlinks that pointed into the old snapshots
  if [ -d /mutable/TeslaCam ]
  then
    rm -rf /mutable/TeslaCam/RecentClips /mutable/TeslaCam/SavedClips /mutable/TeslaCam/SentryClips /mutable/TeslaCam/TeslaTrackMode
    rm -f /mutable/sentry_files_archived
  fi
fi

log_progress "done"
