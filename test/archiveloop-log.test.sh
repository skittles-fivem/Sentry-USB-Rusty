#!/bin/bash
# archiveloop's log() without forking date: same line prefix as "$(date):",
# truncation past 1 MB still happens (checked every 50 lines), the stage
# failure marker still works, and boot_mark logs uptime only during boot.
# shellcheck disable=SC2016,SC2317,SC2034
set -euo pipefail

script=${1:-run/archiveloop}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }

# The top-level LOG_DATE_FMT lookup plus the functions, as the script has them.
python3 - "$script" "$work/log.sh" <<'PY'
import re, sys
src = open(sys.argv[1]).read()
parts = [re.search(r'^if \[ -z "\$\{LOG_DATE_FMT:-\}" \]\n.*?^fi\n', src, re.M | re.S)[0]]
for name in ['log_date', 'log', 'boot_mark']:
    parts.append(re.search(r'^function ' + name + r' \(\) \{.*?^\}', src, re.M | re.S)[0])
open(sys.argv[2], 'w').write('\n'.join(parts) + '\n')
PY
grep -q '^export -f log_date$' "$script" || fail "log_date must be exported with log"
grep -q '\$( date )\|\$(date):' <(awk '/^function log \(\)/,/^}/' "$script") && fail "log() still forks date"

run() {
  env -i PATH="$PATH" TZ="${1}" LC_ALL="${2}" LOG_FILE="$work/out.log" bash -c "
    set -eu
    source '$work/log.sh'
    $3"
}

# Same prefix as date's default output (allow one second of skew).
for tz in UTC America/Los_Angeles Europe/Berlin; do
  for loc in C C.UTF-8; do
    : > "$work/out.log"
    before=$(TZ=$tz LC_ALL=$loc date)
    run "$tz" "$loc" 'log hello world'
    after=$(TZ=$tz LC_ALL=$loc date)
    line=$(cat "$work/out.log")
    if [ "$line" != "$before: hello world" ] && [ "$line" != "$after: hello world" ]; then
      fail "TZ=$tz LC_ALL=$loc: got '$line', date says '$before'"
    fi
  done
done

# Truncation still happens once the file passes 1 MB (within 50 lines).
head -c 1100000 /dev/zero | tr '\0' 'x' | fold -w 100 > "$work/out.log"
run UTC C 'for i in $(seq 120); do log "line $i"; done'
size=$(stat -c %s "$work/out.log")
[ "$size" -lt 1000000 ] || fail "log not truncated (size $size)"
grep -q '(log truncated)' "$work/out.log" || fail "truncation not logged"
grep -q 'line 120$' "$work/out.log" || fail "lines after truncation lost"

# stat runs on the first line and then every 50 lines, not on every line.
: > "$work/out.log"
cat > "$work/stat" <<SH
#!/bin/sh
echo x >> "$work/stat-calls"
exec $(command -v stat) "\$@"
SH
chmod +x "$work/stat"
env -i PATH="$work:$PATH" TZ=UTC LC_ALL=C LOG_FILE="$work/out.log" bash -c "
  set -eu; source '$work/log.sh'; for i in \$(seq 100); do log x; done"
calls=$(wc -l < "$work/stat-calls")
[ "$calls" = 2 ] || fail "expected 2 stat calls for 100 lines, got $calls"

# A subshell checks on its own first line, whatever the parent's count.
: > "$work/stat-calls"
env -i PATH="$work:$PATH" TZ=UTC LC_ALL=C LOG_FILE="$work/out.log" bash -c "
  set -eu; source '$work/log.sh'; for i in \$(seq 7); do log x; done
  for j in 1 2 3; do ( log sub ); done"
calls=$(wc -l < "$work/stat-calls")
[ "$calls" = 4 ] || fail "expected 1 stat call for the parent and 1 per subshell (4), got $calls"

# The stage-failure marker still fires on error lines.
: > "$work/out.log"
run UTC C "ARCHIVE_STAGE_FAILURE_FILE='$work/failed'; log 'ERROR: something'"
[ -e "$work/failed" ] || fail "stage failure marker not touched"

# boot_mark: one uptime line while active, nothing afterwards.
: > "$work/out.log"
run UTC C 'BOOT_MARKS_ACTIVE=1; boot_mark storage_ready; BOOT_MARKS_ACTIVE=0; boot_mark later'
grep -Eq ': boot_phase=storage_ready uptime=[0-9]+\.[0-9]+$' "$work/out.log" || fail "boot_mark line wrong: $(cat "$work/out.log")"
grep -q later "$work/out.log" && fail "boot_mark logged after boot"
for phase in archiveloop_start storage_ready boot_clean_start boot_clean_done fsck1_start fsck1_done \
  fsck2_start fsck2_done cam_mount_start cam_mounted enable_gadget gadget_bound boot_connect_done; do
  grep -q "boot_mark $phase\$" "$script" || fail "missing boot_mark $phase"
done

# Pre-log uptime probes: written to a /run file before LOG_FILE exists,
# copied into the log at archiveloop_start (while boot marks are active),
# then removed.
probe_src=$(awk '/^function boot_uptime_probe / {k=1} k {print} k && /^}/ {exit}' "$script")
dump_src=$(awk '/^function log_boot_uptime_probes / {k=1} k {print} k && /^}/ {exit}' "$script")
[ -n "$probe_src" ] && [ -n "$dump_src" ] || fail "boot uptime probe functions missing"
: > "$work/out.log"
run UTC C "$probe_src
$dump_src
BOOT_UPTIME_PROBES='$work/probes'
boot_uptime_probe script_start; boot_uptime_probe flocked
BOOT_MARKS_ACTIVE=1; log_boot_uptime_probes"
grep -Eq ': boot_probe=script_start pid=[0-9]+ uptime=[0-9]+\.[0-9]+$' "$work/out.log" || fail "probe line wrong: $(cat "$work/out.log")"
grep -q 'boot_probe=flocked' "$work/out.log" || fail "second probe not logged"
[ ! -e "$work/probes" ] || fail "probe file not removed after the dump"
# An unwritable probe file never fails the script.
run UTC C "$probe_src
BOOT_UPTIME_PROBES='$work/no/such/dir/probes'; boot_uptime_probe x" || fail "unwritable probe file failed"
for probe in script_start g_ether_unloaded flock_reexec flocked envsetup_sourced \
  archive_control_sourced system_temperature_sourced clock_restored; do
  grep -q "boot_uptime_probe $probe\$" "$script" || fail "missing boot_uptime_probe $probe"
done
grep -q '^log_boot_uptime_probes$' "$script" || fail "probes are never copied into the log"
# Probes are never carried into a later start's log: the file is removed
# even when the boot marks are off, and a rejected second instance
# ("already running") removes its own lines (its pid) only.
: > "$work/out.log"
run UTC C "$probe_src
$dump_src
BOOT_UPTIME_PROBES='$work/probes'
boot_uptime_probe script_start
BOOT_MARKS_ACTIVE=0; log_boot_uptime_probes"
[ ! -e "$work/probes" ] || fail "probe file kept when the boot marks are off"
[ ! -s "$work/out.log" ] || fail "probes logged with the boot marks off"
reject=$(awk '/^  99\) echo already running$/ {k=1} k {print} k && /exit 99/ {exit}' "$script")
[[ "$reject" == *'sed -i "/^[^ ]* $$ /d" "$BOOT_UPTIME_PROBES"'* ]] || fail "a rejected instance leaves its probe lines"
printf 'script_start 100 1.0\nscript_start 200 1.1\nflocked 100 1.2\n' > "$work/probes"
pid=200 bash -c "sed -i \"/^[^ ]* \$pid /d\" '$work/probes'"
[ "$(cat "$work/probes")" = "$(printf 'script_start 100 1.0\nflocked 100 1.2')" ] || fail "pid filter removed the wrong lines: $(cat "$work/probes")"

# The boot-reason line (forks od, tr, vcgencmd, cut) is started in the
# background right at archiveloop_start, so it is logged even when the boot
# connect hangs or fails, without holding up the car's drive; nowhere else.
reason_lines=$(grep -n '^ *log_boot_reason' "$script" | cut -d: -f1 | tr '\n' ' ')
probes_line=$(grep -n '^log_boot_uptime_probes$' "$script" | cut -d: -f1)
[ "$(echo "$reason_lines" | wc -w)" = 1 ] || fail "expected one log_boot_reason call, got lines: $reason_lines"
grep -q '^log_boot_reason &$' "$script" || fail "boot reason not started in the background"
[ "$(grep -n '^log_boot_reason &$' "$script" | cut -d: -f1)" = $((probes_line + 1)) ] ||
  fail "boot reason not started right after archiveloop_start's probe dump"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop log tests passed"
