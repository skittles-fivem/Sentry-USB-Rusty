#!/usr/bin/env bash
# The runtime patch that downloads the Bluetooth files, and its place in the
# run list: a connection that stalls must not keep the patches that matter
# from being applied. Stubbed tools; never touches the real system.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() { echo "FAIL: $1"; exit 1; }

python3 - "$root/setup/pi/apply-runtime-patches.sh" "$scratch" "$root/crates/api/src/runtime_patches.rs" <<'PY'
import re, sys
source = open(sys.argv[1]).read()
out = []
for name in ['with_root_rw', 'apply_ble_adv_helper', '_ble_adv_helper_write']:
    match = re.search(r'^' + name + r'\(\) \{.*?^\}', source, re.M | re.S)
    assert match, name + ' is missing'
    body = match[0]
    for folder in ['/usr/local/', '/etc/', '/root/bin/']:
        body = body.replace('|' + folder, '|' + sys.argv[2] + '/pi' + folder)
    out.append(body)
open(sys.argv[2] + '/patch.sh', 'w').write('\n'.join(out) + '\n')

# The run list: programs already installed stop the script after 30 s, so the
# patches a Pi must not miss come before the only one that downloads.
runs = re.findall(r'^run_patch (\w+)$', source, re.M)
assert len(runs) == len(set(runs)), 'a patch runs twice'
for name in ['apply_inode_reserve_cap', 'apply_hardware_watchdog', 'apply_stuck_guard', 'apply_time_sync']:
    assert runs.index(name) < runs.index('apply_ble_adv_helper'), name + ' comes after the download'
# It may install sentryusb-ble-adv.service, which this one gives a drop-in.
assert runs.index('apply_ble_adv_helper') < runs.index('apply_boot_priority_dropins')
# The comment above the list names the program's limit.
limit = re.search(r'^const TIMEOUT: Duration = Duration::from_secs\((\d+)\);', open(sys.argv[3]).read(), re.M)[1]
assert f'stops it after {limit} s (TIMEOUT in' in source, 'the comment names another limit'
PY

# curl: CURL_PARALLEL / CURL_SINGLE are its exit codes. Each file it was asked
# for is written on success; some are left behind after a failure, too.
bin=$scratch/bin; mkdir -p "$bin"; calls=$scratch/calls
cat > "$bin/curl" <<STUB
#!/bin/bash
rc=\${CURL_SINGLE:-0}; kind=single
case " \$* " in *" --parallel "*) rc=\${CURL_PARALLEL:-0}; kind=parallel ;; esac
echo "curl \$kind" >> "$calls"
url=""
while [ \$# -gt 0 ]; do
    case "\$1" in
        http*) url=\$1 ;;
        -o) echo "new \${url##*/}" > "\$2"; [ "\$rc" = 0 ] || [ "\$kind" = single ] || exit "\$rc"; shift ;;
    esac
    shift
done
exit "\$rc"
STUB
printf '#!/bin/sh\necho ro,noatime\n' > "$bin/findmnt"
for tool in mount sync systemctl udevadm; do
    printf '#!/bin/sh\necho "%s $*" >> "%s"\n' "$tool" "$calls" > "$bin/$tool"
done
chmod +x "$bin"/*
export PATH="$bin:$PATH" TMPDIR=$scratch/tmp
mkdir "$TMPDIR"
log() { echo "$1"; }; warn() { echo "WARN $1"; }; err() { echo "ERROR $1"; }
set +e; source "$scratch/patch.sh"
pi=$scratch/pi
run() { : > "$calls"; out=$(apply_ble_adv_helper 2>&1); rc=$?; }
clean() { [ -z "$(ls -A "$TMPDIR")" ] || fail "$1: temporary files left"; }

# 1. The download stalls: one call, nothing installed, and not a failed patch.
CURL_PARALLEL=28 run
[ "$rc" = 0 ] || fail 'a stalled download failed the patch'
[ "$(cat "$calls")" = 'curl parallel' ] || fail "after a timeout: $(cat "$calls")"
grep -q 'WARN .*timed out' <<< "$out" || fail "said: $out"
[ ! -e "$pi" ] || fail 'a part of the files was installed'
clean timeout

# 2. A curl without --parallel: one call for each file, then installed.
CURL_PARALLEL=2 run
[ "$rc" = 0 ] && [ "$(grep -c '^curl single$' "$calls")" = 8 ] || fail "no fallback: $(cat "$calls")"
[ "$(find "$pi" -type f | wc -l)" = 8 ] || fail 'not all installed'
[ "$(cat "$pi/root/bin/sentryusb-ble.py")" = 'new sentryusb-ble.py' ] || fail 'wrong file'
[ "$(grep -E '^(mount|sync)' "$calls")" = 'mount -o remount,rw /
sync -f /
mount -o remount,ro /' ] || fail 'root relock'
clean fallback

# 3. Nothing new: nothing written.
run
[ "$rc" = 0 ] && [ "$(cat "$calls")" = 'curl parallel' ] || fail "second run: $(cat "$calls")"
clean current

# 4. The single download fails as well: the first one ends it, files kept.
echo old > "$pi/root/bin/sentryusb-ble.py"
CURL_PARALLEL=6 CURL_SINGLE=6 run
[ "$rc" = 0 ] && [ "$(cat "$calls")" = 'curl parallel
curl single' ] || fail "no network: $(cat "$calls")"
[ "$(cat "$pi/root/bin/sentryusb-ble.py")" = old ] || fail 'replaced by a failed download'
clean 'no network'

echo "ble adv helper: ok"
