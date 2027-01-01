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
rm -f /tmp/archive-rsync-cmd.log /tmp/archive-error.log /tmp/archive-link-switch-cut /tmp/archive-parallel.ran
# The skip list fences off files a stuck first-pass copy may still write;
# it goes only once no such copy is alive.
if ! pgrep -f 'rsync .*--log-file=.*/archive-rsync-[ab]\.log' > /dev/null 2>&1
then
  rm -f /tmp/archive-dual/skip
fi

# MOUNTED_ARCHIVE_DUAL_LINK: with the live Wi-Fi backup ("Both"), a first
# pass may copy part of the clips over both Wi-Fi links at once
# (archive-dual-link.sh, in a subshell). The pass below then copies
# whatever is left exactly as always: files the first pass moved are gone
# from the source and skipped (--ignore-missing-args). A missing or failing
# helper changes nothing. Files a stuck first-pass copy may still hold are
# listed in /tmp/archive-dual/skip and left alone until that copy is gone.
copy_started=$(date +%s)
if [ -r /root/bin/archive-dual-link.sh ] && [ -n "${2+x}" ]
then
  ( . /root/bin/archive-dual-link.sh && dual_link_prepass "$1" "$2" ) || true
fi

# From the copy's start: a link switch during the first pass counts too.
connectionmonitor $$ "$copy_started" &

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
# ones were never renamed into place. Only a failure that looks like a lost
# connection (or the monitor stopping rsync) counts. A share that does not
# come back ends the run: rsync must never copy onto the bare mountpoint
# (the SD card, whenever the root is writable) and remove the sources.
function remount_archive {
  (
    flock -w 60 210 || exit 1
    timeout 10 umount -f -l "$ARCHIVE_MOUNT" > /dev/null 2>&1 || true
    ensure_mountpoint_is_mounted "$ARCHIVE_MOUNT"
  ) 210>/tmp/sentryusb_archive_mount.lock || return 1
  timeout -k 1 5 findmnt -n -t cifs --mountpoint "$ARCHIVE_MOUNT" > /dev/null 2>&1 || return 1
  timeout -k 1 10 mkdir -p "$ARCHIVE_MOUNT/$rsynctmp"
}
# rsync's connection-type exits (10 socket, 11 file I/O, 12 protocol
# stream, 20 signal, 23 partial, 30 timeout, 35 daemon timeout) and a
# kill: what a dead connection after a link switch looks like.
function link_switch_failure {
  case $1 in
    10|11|12|20|23|30|35|137|143) mounted_link_switched_since "$2" ;;
    *) return 1 ;;
  esac
}
switch_retries=0
first_list=yes
attempt_started=$copy_started

while [ -n "${1+x}" ]
do
  list=$2
  if [ "$first_list" = yes ] && [ -s /tmp/archive-dual/skip ]
  then
    grep -vxF -f /tmp/archive-dual/skip "$2" > /tmp/archive-dual/main-list || true
    list=/tmp/archive-dual/main-list
  fi
  # MOUNTED_ARCHIVE_PARALLEL: several clips at once over the one connection
  # (archive-parallel.sh), again only a first pass; the pass below copies
  # whatever it left, as always. It runs on what the dual-link pass left, but
  # not after a copy of that pass failed or got stuck.
  if [ -r /root/bin/archive-parallel.sh ] && [ "$first_list" = yes ] && [ "$switch_retries" = 0 ]
  then
    if [ -s /tmp/archive-dual/skip ] || [ -e /tmp/archive-dual/a.failed ]
    then
      log "Archive: not copying several clips at a time: a copy of the dual-link pass failed or is stuck"
    else
      ( . /root/bin/archive-parallel.sh && parallel_prepass "$1" "$2" "$copy_started" ) || true
    fi
  fi
  # Clips on both drives (removable USB drive), when the pass above was not
  # used (it takes care of both): one copy from each at the same time, unless
  # one clip at a time is set.
  two_drives=yes
  case "${ARCHIVE_PARALLEL_CLIPS:-auto}" in no|false|off|0|1) two_drives=no ;; esac
  if [ -r /root/bin/archive-two-drives.sh ] && [ "$first_list" = yes ] && [ "$switch_retries" = 0 ] &&
     [ "$two_drives" = yes ] &&
     [ ! -s /tmp/archive-dual/skip ] && [ ! -e /tmp/archive-parallel.ran ]
  then
    ( . /root/bin/archive-two-drives.sh && two_drives_prepass "$1" "$ARCHIVE_MOUNT" "$2" \
        ionice -c2 -n7 nice -n19 rsync -avhRL --no-o --no-g --remove-source-files --temp-dir="$rsynctmp" --no-perms --omit-dir-times --stats \
        --log-file=/tmp/archive-rsync-cmd.log --log-file-format='%i %b %n%L' --ignore-missing-args ) || true
  fi
  # Low I/O + CPU priority so the archive reads never starve the car's
  # dashcam writes on the same disk (see run/rsync_archive/archive-clips.sh
  # for the full rationale; -c2 -n7 not -c3 so progress is guaranteed).
  # --log-file-format contains %b so records are written at the END of each
  # file's transfer — the watchdog counts them as its progress signal.
  rc=0
  (ionice -c2 -n7 nice -n19 rsync -avhRL --no-o --no-g --remove-source-files --temp-dir="$rsynctmp" --no-perms --omit-dir-times --stats \
        --log-file=/tmp/archive-rsync-cmd.log --log-file-format='%i %b %n%L' --ignore-missing-args \
        --files-from="$list" "$1/" "$ARCHIVE_MOUNT" &> /tmp/rsynclog) || rc=$?
  if [ "$rc" != 0 ] && [ "$rc" != 24 ]
  then
    if [ "$switch_retries" -lt 2 ] && link_switch_failure "$rc" "$attempt_started"
    then
      switch_retries=$((switch_retries + 1))
      attempt_started=$(date +%s)
      log "Wi-Fi link switched during the archive copy (rsync $rc); reconnecting the share and copying again ($switch_retries)"
      if remount_archive
      then
        continue
      fi
      log "The archive share did not come back after the Wi-Fi link switch; stopping this run"
    fi
    cat /tmp/archive-rsync-cmd.log /tmp/rsynclog > /tmp/archive-error.log
    # Tells archiveloop the run was cut by a link switch (retry soon, no
    # failure notice), not a failure of its own.
    if link_switch_failure "$rc" "$copy_started"
    then
      touch /tmp/archive-link-switch-cut
    else
      rm -f /tmp/archive-link-switch-cut
    fi
    exit 1
  fi

  first_list=no
  shift 2
done

rm -rf "$ARCHIVE_MOUNT/${rsynctmp:?}" || true

kill %1 || true
