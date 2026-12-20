#!/bin/bash -eu

# MOUNTED_ARCHIVE_VARIANT=cifs
# MOUNTED_ARCHIVE_CLIPS_V2: rsync leaves owner, group and permissions to
# the share (--no-o --no-g --no-perms), so the share account only needs
# to create, write, rename and delete files.

# MOUNTED_ARCHIVE_MONITOR_V1: the connection watchdog lives in
# mounted-archive-monitor.sh (shared with the NFS variant) and only kills
# rsync when probes fail AND no file has completed for a grace window —
# probe-only monitoring aborted healthy transfers on lossy WiFi links.
source /root/bin/mounted-archive-monitor.sh

# Truncate before the monitor starts: a stale log from the previous run
# would seed the monitor's completed-file counter with the old total.
rm -f /tmp/archive-rsync-cmd.log /tmp/archive-error.log /tmp/archive-dual/skip

# MOUNTED_ARCHIVE_DUAL_LINK: with the live Wi-Fi backup ("Both"), a first
# pass may copy part of the clips over both Wi-Fi links at once
# (archive-dual-link.sh, in a subshell). The pass below then copies
# whatever is left exactly as always: files the first pass moved are gone
# from the source and skipped (--ignore-missing-args). A missing or failing
# helper changes nothing. Files a stuck first-pass copy may still hold are
# listed in /tmp/archive-dual/skip and left for the next cycle.
copy_started=$(date +%s)
if [ -r /root/bin/archive-dual-link.sh ] && [ -n "${2+x}" ]
then
  ( . /root/bin/archive-dual-link.sh && dual_link_prepass "$1" "$2" ) || true
fi

connectionmonitor $$ &

# rsync's temp files may be left behind if the connection is lost,
# but rsync doesn't clean these up on subsequent runs. Putting
# them in a temp dir allows them to be easily cleaned up.
rsynctmp=".sentryusbtmp"
rm -rf "$ARCHIVE_MOUNT/${rsynctmp:?}" || true
mkdir -p "$ARCHIVE_MOUNT/$rsynctmp"

# MOUNTED_ARCHIVE_LINK_SWITCH: after a move of the traffic to the other
# Wi-Fi adapter the share's old connection is dead; reconnect it (a fresh
# mount takes the new path) and copy the same list again, at most twice.
# rsync is idempotent: finished files are gone from the source, unfinished
# ones were never renamed into place.
function remount_archive {
  (
    flock -w 60 210 || exit 1
    timeout 10 umount -f -l "$ARCHIVE_MOUNT" > /dev/null 2>&1 || true
    ensure_mountpoint_is_mounted "$ARCHIVE_MOUNT"
  ) 210>/tmp/sentryusb_archive_mount.lock
  mkdir -p "$ARCHIVE_MOUNT/$rsynctmp"
}
switch_retries=0
first_list=yes

while [ -n "${1+x}" ]
do
  list=$2
  if [ "$first_list" = yes ] && [ -s /tmp/archive-dual/skip ]
  then
    grep -vxF -f /tmp/archive-dual/skip "$2" > /tmp/archive-dual/main-list || true
    list=/tmp/archive-dual/main-list
  fi
  # Low I/O + CPU priority so the archive reads never starve the car's
  # dashcam writes on the same disk (see run/rsync_archive/archive-clips.sh
  # for the full rationale; -c2 -n7 not -c3 so progress is guaranteed).
  # --log-file-format contains %b so records are written at the END of each
  # file's transfer — the watchdog counts them as its progress signal.
  if ! (ionice -c2 -n7 nice -n19 rsync -avhRL --no-o --no-g --remove-source-files --temp-dir="$rsynctmp" --no-perms --omit-dir-times --stats \
        --log-file=/tmp/archive-rsync-cmd.log --log-file-format='%i %b %n%L' --ignore-missing-args \
        --files-from="$list" "$1/" "$ARCHIVE_MOUNT" &> /tmp/rsynclog || [[ "$?" = "24" ]] )
  then
    if [ "$switch_retries" -lt 2 ] && mounted_link_switched_since "$copy_started"
    then
      switch_retries=$((switch_retries + 1))
      log "Wi-Fi link switched during the archive copy; reconnecting the share and copying again ($switch_retries)"
      remount_archive || true
      continue
    fi
    cat /tmp/archive-rsync-cmd.log /tmp/rsynclog > /tmp/archive-error.log
    exit 1
  fi

  first_list=no
  shift 2
done

rm -rf "$ARCHIVE_MOUNT/${rsynctmp:?}" || true

kill %1 || true
