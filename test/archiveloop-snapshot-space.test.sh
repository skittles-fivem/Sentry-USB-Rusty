#!/bin/bash
# Tests for snapshot space management in run/archiveloop: the reserve, the
# guard that runs before every snapshot, freespacemanager's pass, and what
# they write to archiveloop.log. With 24-hour recording the car rewrites
# about 1 TB a day, so snapshots must never fill /backingfiles.
set -euo pipefail

script=${1:-run/archiveloop}
workdir=$(mktemp -d)
trap 'rm -rf "$workdir"' EXIT
# The car-drive stores with only the SD one, as without a removable USB drive.
# shellcheck source=run/stores.sh
STORES_RUN_DIR="$workdir/no-stores" SD_STORE_ROOT="/backingfiles" SD_AUTOFS_ROOT="/tmp/snapshots" USB_STORE_ROOT="$workdir/no-usb"
source "$(dirname "$0")/../run/stores.sh"

extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script"
}
for fn in backingfiles_space snapshot_reserve_bytes snapshot_emergency_bytes space_gb \
          run_space_manager snapshot_space_guard freespace_pass
do
  src=$(extract "$fn")
  [ -n "$src" ] || { echo "function $fn not found in $script" >&2; exit 1; }
  src=${src//\/root\/bin\//$workdir/bin/}
  src=${src//\/run\//$workdir/run/}
  eval "$src"
done
mkdir -p "$workdir/bin" "$workdir/run"

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
logs=""
log() { logs+="$*"$'\n'; }

GIB=1073741824
TOTAL_BLOCKS=0 FREE_BLOCKS=0   # 4 KiB blocks
stat() {
  case "$*" in
    *"--format=%b %S %f"*) [ "$TOTAL_BLOCKS" -gt 0 ] || return 1; echo "$TOTAL_BLOCKS 4096 $FREE_BLOCKS" ;;
    *"--format=%c"*) echo "$INODES_TOTAL" ;;
    *"--format=%d"*) echo "$INODES_FREE" ;;
    *) command stat "$@" ;;
  esac
}
MUTABLE_RW=false INODES_TOTAL=120960 INODES_FREE=100000
findmnt() { [ "$MUTABLE_RW" = true ] && echo "rw,noatime"; }   # /mutable rw only when asked
set_space() {  # total GiB, free GiB
  TOTAL_BLOCKS=$(( $1 * 262144 )); FREE_BLOCKS=$(( $2 * 262144 ))
}
cleanup_states=""
write_storage_cleanup_status() { cleanup_states+="$1 "; }

# The cleanup stub records its reserve and environment, prints what the
# Rust tool prints, and frees space as told.
MFS_RC=0 MFS_OUT="" MFS_FREES_TO=""
cat > "$workdir/bin/manage_free_space.sh" <<EOF
#!/bin/bash
echo "\${1:-none} \${SENTRYUSB_SPACE_ALLOW_BUSY:-unset} \${RUST_LOG:-unset}" >> "$workdir/mfs-calls"
[ -z "\$MFS_OUT" ] || printf '%s\n' "\$MFS_OUT"
[ -z "\$MFS_FREES_TO" ] || echo "\$MFS_FREES_TO" > "$workdir/freed"
exit "\$MFS_RC"
EOF
chmod +x "$workdir/bin/manage_free_space.sh"
export MFS_RC MFS_OUT MFS_FREES_TO
cat > "$workdir/bin/send-push-message" <<EOF
#!/bin/bash
echo "\$2" >> "$workdir/pushes"
EOF
chmod +x "$workdir/bin/send-push-message"
calls() { [ -e "$workdir/mfs-calls" ] && wc -l < "$workdir/mfs-calls" || echo 0; }
pushes() { [ -e "$workdir/pushes" ] && wc -l < "$workdir/pushes" || echo 0; }
reset() {
  logs="" cleanup_states=""
  rm -f "$workdir/mfs-calls" "$workdir/pushes" "$workdir/freed" "$workdir/run/"*
  MFS_RC=0 MFS_OUT="" MFS_FREES_TO=""
  export MFS_RC MFS_OUT MFS_FREES_TO
  SPACE_MANAGER_LAST_OUT="" SPACE_MANAGER_LAST_AT=0
  MUTABLE_RW=false INODES_FREE=100000
}
# After the stub "frees" space, the next stat sees it.
eval "$(declare -f run_space_manager | sed 's|^\( *\)now=\$(date +%s);*$|\1[ ! -e "'"$workdir"'/freed" ] \|\| FREE_BLOCKS=$(( $(cat "'"$workdir"'/freed") * 262144 )); now=$(date +%s);|')"
declare -f run_space_manager | grep -q "$workdir/freed" || { echo "could not hook run_space_manager" >&2; exit 1; }

# 1. The reserve and the emergency floor: same arithmetic as space.rs.
[ "$(snapshot_reserve_bytes $((226 * GIB)))" = $(( 10 * GIB + 226 * GIB / 33 )) ] || fail "reserve formula (226 GiB)"
[ "$(snapshot_reserve_bytes $((1861 * GIB)))" = $(( 10 * GIB + 1861 * GIB / 33 )) ] || fail "reserve formula (2 TB)"
[ "$(snapshot_reserve_bytes 0)" = $(( 10 * GIB )) ] || fail "reserve with unknown capacity"
[ "$(( $(snapshot_reserve_bytes $((1861 * GIB))) / GIB ))" = 66 ] || fail "2 TB reserve should be about 66 GiB"
[ "$(( $(snapshot_emergency_bytes $((1861 * GIB))) / GIB ))" = 11 ] || fail "2 TB emergency floor should be about 11 GiB"
[ "$(space_gb $((66 * GIB + GIB / 2)))" = "66.5 GB" ] || fail "space_gb: $(space_gb $((66 * GIB + GIB / 2)))"

# 2. Guard above the reserve: nothing runs, nothing is logged.
reset; set_space 1861 500
snapshot_space_guard
[ "$(calls)" = 0 ] || fail "guard above the reserve ran the cleanup"
[ -z "$logs" ] || fail "guard above the reserve logged: $logs"

# 3. Guard below the reserve: cleanup runs with the reserve, not in
# emergency mode, and its lines land in the log.
reset; set_space 1861 40
MFS_OUT=$'Released snap-000001: 80.0 GB free now, 40.0 GB gained (target 66.3 GB)'
MFS_FREES_TO=80
export MFS_OUT MFS_FREES_TO
snapshot_space_guard
[ "$(calls)" = 1 ] || fail "guard below the reserve did not run the cleanup"
[ "$(cat "$workdir/mfs-calls")" = "$(snapshot_reserve_bytes $((1861 * GIB))) 0 off" ] || fail "cleanup args (reserve, emergency, RUST_LOG=off): $(cat "$workdir/mfs-calls")"
[[ "$logs" == *"Snapshot space: 40.0 GB free, below the 66."*" reserve (before a snapshot); running the cleanup (oldest snapshots first)"* ]] || fail "guard header: $logs"
[[ "$logs" == *"space manager: Released snap-000001: 80.0 GB free now"* ]] || fail "cleanup output not logged: $logs"
[[ "$logs" == *"Snapshot space: now 80.0 GB free"* ]] || fail "free space after cleanup not logged: $logs"
[[ "$logs" != *critically* ]] || fail "40 GB free is not an emergency: $logs"

# 4. Critically low: emergency mode (SENTRYUSB_SPACE_ALLOW_BUSY=1) and said so.
reset; set_space 1861 5
snapshot_space_guard
[ "$(cut -d' ' -f2 "$workdir/mfs-calls")" = 1 ] || fail "5 GB free should allow releasing a snapshot in use"
[[ "$logs" == *"critically low"* ]] || fail "emergency not logged: $logs"

# 5. The guard never fails, even when the cleanup does.
reset; set_space 1861 40; MFS_RC=1; MFS_OUT="space manage: no snapshots exist"; export MFS_RC MFS_OUT
snapshot_space_guard || fail "guard returned failure"
[[ "$logs" == *"space manager: space manage: no snapshots exist"* ]] || fail "cleanup error not logged: $logs"
[[ "$logs" == *"ERROR: cleanup did not restore the reserve (exit 1)"* ]] || fail "cleanup failure not logged: $logs"

# 6. Unknown space (not mounted): the guard does nothing.
reset; TOTAL_BLOCKS=0
snapshot_space_guard
[ "$(calls)" = 0 ] || fail "guard ran without a readable filesystem"

# 7. freespacemanager pass, healthy.
reset; set_space 1861 500
freespace_pass
[ "$cleanup_states" = "healthy " ] || fail "healthy pass states: $cleanup_states"
[ "$(calls)" = 0 ] || fail "healthy pass ran the cleanup"

# 8. Pass under pressure, cleanup succeeds: recovered, logged, no push.
reset; set_space 1861 40; MFS_FREES_TO=90; export MFS_FREES_TO
freespace_pass
[ "$cleanup_states" = "recovering recovered " ] || fail "relieved pass states: $cleanup_states"
[[ "$logs" == *"reserve (free space low); running the cleanup"* ]] || fail "pass header: $logs"
[ "$(pushes)" = 0 ] || fail "relieved pass pushed"
[ "$FREESPACE_BACKOFF" = false ] || fail "relieved pass backs off"

# 9. Lock busy (exit 75: a snapshot in progress): a retry, not a failure:
# no push, no "failed" state, no backoff.
reset; set_space 1861 40; MFS_RC=75; MFS_OUT="space manage: a snapshot is in progress"; export MFS_RC MFS_OUT
freespace_pass
[ "$cleanup_states" = "recovering " ] || fail "lock-busy pass states: $cleanup_states"
[ "$(pushes)" = 0 ] || fail "lock busy sent a storage-pressure push"
[ "$FREESPACE_BACKOFF" = false ] || fail "lock busy backs off like a failure"
[[ "$logs" == *"Snapshot space: cleanup will retry in 30 s"* ]] || fail "lock busy not logged: $logs"
# The legacy bash script's lock failure (99) is treated the same way.
reset; set_space 1861 40; MFS_RC=99; export MFS_RC
freespace_pass
[ "$(pushes)" = 0 ] && [ "$cleanup_states" = "recovering " ] || fail "legacy lock failure treated as a failure"

# 10. A real failure: failed state, one push, backoff.
reset; set_space 1861 40; MFS_RC=1; MFS_OUT="space manage: low space for new snapshots, but no snapshots exist"; export MFS_RC MFS_OUT
freespace_pass
[ "$cleanup_states" = "recovering failed " ] || fail "failed pass states: $cleanup_states"
[ "$(pushes)" = 1 ] || fail "failed pass should push once, got $(pushes)"
[ "$FREESPACE_BACKOFF" = true ] || fail "failed pass should back off"

# 11. The same failure 30 s later is not logged again (at most every 10 min).
logs=""
freespace_pass
[ -z "$logs" ] || fail "repeated identical failure logged again: $logs"
[ "$(calls)" = 2 ] || fail "the cleanup should still run every pass"

# 12. Clip-index (inode) pressure only, with free space unreadable: no
# emergency mode, no reserve argument (the cleanup uses its default), and
# no claim that free space is below the reserve.
reset; TOTAL_BLOCKS=0; MUTABLE_RW=true; INODES_FREE=100
freespace_pass
[ "$(cat "$workdir/mfs-calls")" = "none 0 off" ] || fail "inode-only cleanup args: $(cat "$workdir/mfs-calls")"
[[ "$logs" == *"Snapshot space: running the cleanup (clip index nearly full)"* ]] || fail "inode-only header: $logs"
[[ "$logs" != *"below the"* ]] || fail "inode-only pressure logged as low free space: $logs"
[[ "$logs" != *critically* ]] || fail "inode-only pressure turned on emergency mode: $logs"
# Inode pressure with plenty of free space: the reserve is passed, still no
# emergency, and the header names the cause.
reset; set_space 1861 500; MUTABLE_RW=true; INODES_FREE=100
freespace_pass
[ "$(cut -d' ' -f2 "$workdir/mfs-calls")" = 0 ] || fail "inode-only pressure with free space ran in emergency mode"
[[ "$logs" == *"running the cleanup (clip index nearly full)"* && "$logs" != *"below the"* ]] || fail "inode-only header: $logs"

# 13. Every snapshot archiveloop takes runs the guard right before it.
# Not the ones for the removable USB drive (--store=): the gadget lock is held
# and the car may be waiting for its drive, so a cleanup can't run there. The
# SD fallback's regular one runs the guard before it takes the lock.
snapshot_code=$(grep -v '^ *#' "$script" | grep -v 'make_snapshot.sh.*\(--store=\|store_arg\)')
sites=$(grep -c '/root/bin/make_snapshot.sh' <<< "$snapshot_code")
awk '/^function tidy_sd_fallback \(/ {on=1} on {print} on && /^}/ {exit}' "$script" | grep -A1 'snapshot_space_guard sd || true' | grep -q 'with_gadget_lock tidy_sd_fallback_locked' ||
  fail "the SD fallback's snapshot runs without the space guard"
guarded=$(echo "$snapshot_code" | grep -B1 '/root/bin/make_snapshot.sh' | grep -c '^ *snapshot_space_guard\( sd\)\? || true$')
[ "$sites" -ge 4 ] || fail "expected at least 4 snapshot call sites, found $sites"
[ "$sites" = "$guarded" ] || fail "$guarded of $sites snapshot call sites run snapshot_space_guard first"
grep -q '^    freespace_pass$' "$script" || fail "freespacemanager does not run freespace_pass"

if [ "$failures" -gt 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop snapshot space: all tests passed"
