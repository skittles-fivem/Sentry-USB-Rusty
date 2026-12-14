#!/usr/bin/env bash
# How the runtime patches write to the read-only system drive: only through
# with_root_rw (or their own unlock of root), never the boot partition, always
# locked again, and never a sync that waits for a network archive.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() { echo "FAIL: $1"; exit 1; }

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
# The script's own code: no heredoc bodies, no comments.
code = re.sub(r"(<<-? ?'(\w+)'[^\n]*\n).*?\n\2\n", r'\1', source, flags=re.S)
code = '\n'.join(l for l in code.splitlines() if not l.lstrip().startswith('#'))
bad = re.findall(r'^.*(?:^|[\s;&|])sync[ \t]*(?:$|[;&|]|2>).*$', code, re.M)
assert not bad, f'a bare sync waits for every file system: {bad}'
bad = [l for l in code.splitlines() if '/remountfs_rw' in l]
assert not bad, f'remountfs_rw also unlocks the boot partition: {bad}'
bad = [l for l in code.splitlines() if re.search(r'remount,r[wo]', l) and not re.search(r'mount -o remount,r[wo] /(?: |$)', l)]
assert not bad, f'only the system drive may be remounted: {bad}'

def function(name):
    match = re.search(r'^' + name + r'\(\) \{.*?^\}', source, re.M | re.S)
    assert match, name + ' is missing'
    # Only the patch's own paths move; these bodies hold no shipped text.
    return match[0].replace('/root/bin/', sys.argv[2] + '/bin-root/').replace('/etc/', sys.argv[2] + '/etc/')
# Every write half is run through the helper.
for name in re.findall(r'^(_\w+_write)\(\) \{', source, re.M):
    assert len(re.findall(r'with_root_rw ' + name + r'\b', source)) == 1, f'{name} does not run through with_root_rw'
names = ['with_root_rw', 'write_text_file', 'apply_eatt_disable', '_eatt_disable_write',
         'apply_malloc_arena_cap', 'apply_inode_reserve_cap', '_inode_reserve_cap_write']
open(sys.argv[2] + '/patch.sh', 'w').write('\n'.join(map(function, names)) + '\n')
PY

# Root's state is kept in a file. FAIL_RW / BUSY make a remount fail; the
# fake files are only "writable" while root is.
bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls; state=$scratch/root-state
cat > "$bin/findmnt" <<STUB
#!/bin/sh
echo "\$(cat "$state"),noatime"
STUB
cat > "$bin/mount" <<STUB
#!/bin/sh
echo "mount \$*" >> "$calls"
case "\$*" in
  *remount,rw*) [ -z "\${FAIL_RW:-}" ] || exit 1; echo rw > "$state" ;;
  *remount,ro*) if [ -e "$scratch/busy" ]; then rm "$scratch/busy"; exit 32; fi; [ -z "\${BUSY:-}" ] || exit 32; echo ro > "$state" ;;
esac
STUB
for tool in sync systemctl sleep; do
    printf '#!/bin/sh\necho "%s $*" >> "%s"\n' "$tool" "$calls" > "$bin/$tool"
done
chmod +x "$bin"/*
export PATH="$bin:$PATH"
log() { echo "$1"; }; warn() { echo "WARN $1" >&2; }; err() { echo "ERROR $1" >&2; }
source "$scratch/patch.sh"
reset() { : > "$calls"; echo "$1" > "$state"; }
probe() { echo "probe $(cat "$state") $*" >> "$calls"; return "${PROBE_RC:-0}"; }

# 1. Read-only root: unlocked for the command, flushed, locked again.
reset ro
with_root_rw probe a 'b c'
[ "$(cat "$calls")" = 'mount -o remount,rw /
probe rw a b c
sync -f /
mount -o remount,ro /' ] || fail "order: $(cat "$calls")"

# 2. Writable root: left as it is, nothing remounted or flushed.
reset rw
with_root_rw probe
[ "$(cat "$calls")" = 'probe rw ' ] || fail 'touched a writable root'

# 3. The command's failure comes back, and root is locked all the same.
reset ro
rc=0; PROBE_RC=7 with_root_rw probe || rc=$?
[ "$rc" = 7 ] && [ "$(cat "$state")" = ro ] || fail 'result or lock lost'

# 4. One inside another: only the outer one locks.
reset ro
with_root_rw with_root_rw probe
[ "$(grep -c '^mount' "$calls")" = 2 ] || fail 'nested'

# 5. Busy for a moment: tried again. Busy for good: says so, keeps the result.
reset ro; touch "$scratch/busy"
with_root_rw probe
[ "$(cat "$state")" = ro ] || fail 'did not try again'
reset ro
BUSY=1 with_root_rw probe 2> "$scratch/err" || fail 'a busy drive failed the patch'
grep -q 'could not be made read-only again' "$scratch/err"
[ "$(grep -c 'remount,ro' "$calls")" = 3 ]

# 6. write_text_file: whole file, parent folder made, nothing left on failure.
write_text_file "$scratch/new/dir/file" 'two
lines'
[ "$(wc -l < "$scratch/new/dir/file")" = 2 ]
: > "$scratch/plain"
if write_text_file "$scratch/plain/file" x 2> "$scratch/err"; then fail 'impossible write reported as done'; fi
[ ! -s "$scratch/err" ]

# 7. Real patches on a read-only root: each writes, then leaves root locked.
#    A second run leaves root alone.
mkdir -p "$scratch/etc/bluetooth" "$scratch/etc/systemd/system" "$scratch/bin-root"
printf '[General]\nName = x\n\n[GATT]\n#Channels = 3\n' > "$scratch/etc/bluetooth/main.conf"
printf '[Unit]\n\n[Service]\nType=simple\n' > "$scratch/etc/systemd/system/sentryusb.service"
printf '#!/bin/bash\nf() {\n    if [ "$ireserve" -lt 20000 ]\n    then\n      ireserve=20000\n    fi\n}\n' > "$scratch/bin-root/manage_free_space.sh"
for patch in apply_eatt_disable apply_malloc_arena_cap apply_inode_reserve_cap; do
    reset ro
    "$patch" > /dev/null || fail "$patch"
    [ "$(grep '^mount' "$calls")" = 'mount -o remount,rw /
mount -o remount,ro /' ] || fail "$patch: $(cat "$calls")"
    reset ro
    "$patch" > /dev/null || fail "$patch, second run"
    ! grep -q '^mount' "$calls" || fail "$patch unlocked root with nothing to do"
done
grep -qx 'Channels = 1' "$scratch/etc/bluetooth/main.conf"
grep -qx 'Environment=MALLOC_ARENA_MAX=2' "$scratch/etc/systemd/system/sentryusb.service"
grep -q 'INODE_RESERVE_CAP_APPLIED' "$scratch/bin-root/manage_free_space.sh"

echo "patches write to root: ok"
