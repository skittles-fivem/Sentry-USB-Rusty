#!/bin/bash
# Regression test for the cam-disk worker supervisor (camdiskworkers).
#
# archiveloop runs under `bash -eu`, and `wait -n` returns the dead
# worker's nonzero exit status. Without the `|| true` guard, a worker
# crash (e.g. OOM-killed freespacemanager, the process that watches for
# /mutable inode exhaustion) killed the supervisor itself before it
# could log, reap, or restart anything — leaving the service "active"
# with no space management for the rest of the boot. This test stubs
# the workers, crashes one with exit 7 on its first spawn, and asserts
# the supervisor restarts them.
#
# It also asserts that the restarted workers are then left alone: bash 5.2
# still returns the killed workers of the first round from `wait -n`, and
# the supervisor took each for a new crash, restarting everything every 10 s.
set -euo pipefail

script=${1:-run/archiveloop}
tmp=$(mktemp -d)
sup=
function cleanup {
  # The supervisor first, so it starts nothing new.
  [ -z "$sup" ] || kill "$sup" 2>/dev/null || true
  [ -z "$sup" ] || wait "$sup" 2>/dev/null || true
  # Each worker's pid is in a file named after it.
  ( cd "$tmp/pids" 2>/dev/null && kill -- * 2>/dev/null ) || true
  rm -rf "$tmp"
}
trap cleanup EXIT
mkdir "$tmp/pids"
: > "$tmp/fsm_spawns"
: > "$tmp/log"

eval "$(awk '/^function camdiskworkers /{keep=1} keep{print} keep && /^}/{exit}' "$script" | sed "s@/proc/self/comm@$tmp/comm@g")"

function log { echo "$@" >> "$tmp/log"; }
function has_cam_disk { return 0; }
function usb_storage_ready { return 0; }
# The supervisor's 10 s between restarts, shortened.
function sleep { command sleep 0.1; }
function worker { : > "$tmp/pids/$BASHPID"; exec sleep 600; }
function snapshotloop { worker; }
function car_file_inventory_loop { worker; }
function gadget_stall_watchdog { worker; }
function freespacemanager {
  echo x >> "$tmp/fsm_spawns"
  # Crashes on the first spawn, and when told to.
  if [ "$(wc -l < "$tmp/fsm_spawns")" -eq 1 ]
  then
    exit 7
  fi
  until [ -e "$tmp/crash" ]
  do
    command sleep 0.1
  done
  rm -f "$tmp/crash"
  exit 7
}

function spawns { wc -l < "$tmp/fsm_spawns"; }
function restarts { grep -c "restarting snapshot/space/watchdog workers" "$tmp/log" || true; }
# Wait for the $1th spawn and the $2th logged restart, however slow the
# machine is, up to 2 minutes.
function wait_for {
  local end=$((SECONDS + 120))
  until [ "$(spawns)" -ge "$1" ] && [ "$(restarts)" -ge "$2" ]
  do
    if (( SECONDS >= end ))
    then
      echo "FAIL: supervisor did not restart the workers after a crash (spawns: $(spawns), logged restarts: $(restarts))"
      exit 1
    fi
    command sleep 0.1
  done
}

camdiskworkers > /dev/null 2>&1 &
sup=$!

wait_for 2 1

# Nothing has crashed since: no further restart.
command sleep 2
if [ "$(spawns)" -ne 2 ] || [ "$(restarts)" -ne 1 ]
then
  echo "FAIL: supervisor restarted healthy workers (spawns: $(spawns), logged restarts: $(restarts))"
  exit 1
fi

# A later crash is still noticed.
: > "$tmp/crash"
wait_for 3 2

echo "camdisk supervisor restart test passed"
