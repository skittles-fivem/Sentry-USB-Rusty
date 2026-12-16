#!/bin/bash
# Boot CPU boost (run/archiveloop): "performance" until the car has its
# drive, then the configured CPU_GOVERNOR. CPU_GOVERNOR=default writes
# nothing; boards without "performance" get the configured value at once;
# the 90 s cap never overwrites a governor somebody changed in between.
# Runs against a fake cpufreq policy directory.
# shellcheck disable=SC2016,SC2317,SC2034
set -euo pipefail

script=${1:-run/archiveloop}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

extract() {
  awk -v f="$1" '$0 ~ "^function " f "[ (]" {keep=1} keep {print} keep && /^}/ {exit}' "$script"
}
for fn in set_sys_param boost_cpu_governor_for_boot apply_cpu_governor; do
  src=$(extract "$fn")
  [ -n "$src" ] || { echo "$fn not found in $script" >&2; exit 1; }
  eval "$src"
done
grep -q '^boost_cpu_governor_for_boot$' "$script" || { echo "boost not called at startup" >&2; exit 1; }
[ "$(grep -c '^  apply_cpu_governor$' "$script")" -ge 2 ] || { echo "apply_cpu_governor must run after both startup branches" >&2; exit 1; }

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
log() { :; }

policy="$work/policy0"
CPU_GOVERNOR_POLICY=$policy
BOOT_GOVERNOR_BOOST="$work/boost"
# The cap job's sleep waits until the test releases it.
sleep() { while [ ! -e "$work/go" ]; do command sleep 0.02; done; }

setup() {
  rm -rf "$policy" "$work/go" "$BOOT_GOVERNOR_BOOST"
  mkdir -p "$policy"
  printf '%s\n' "$1" > "$policy/scaling_available_governors"
  printf 'ondemand\n' > "$policy/scaling_governor"
  : > "$work/writes"
}
gov() { cat "$policy/scaling_governor"; }
release_cap() { : > "$work/go"; wait; }

# default: nothing written, not even the boost.
setup 'conservative ondemand userspace powersave performance schedutil'
CPU_GOVERNOR=default
boost_cpu_governor_for_boot
[ "$(gov)" = ondemand ] || fail "default: governor changed to $(gov)"
apply_cpu_governor
[ "$(gov)" = ondemand ] || fail "default: apply changed the governor"
release_cap

# Boost, then the configured value once the car has its drive.
setup 'conservative ondemand userspace powersave performance schedutil'
CPU_GOVERNOR=powersave
boost_cpu_governor_for_boot
[ "$(gov)" = performance ] || fail "boost: expected performance, got $(gov)"
apply_cpu_governor
[ "$(gov)" = powersave ] || fail "boost: expected the configured powersave afterwards, got $(gov)"
release_cap
[ "$(gov)" = powersave ] || fail "cap job changed the governor after the apply"

# Unset CPU_GOVERNOR means conservative, as before.
setup 'conservative ondemand performance'
unset CPU_GOVERNOR
boost_cpu_governor_for_boot
[ "$(gov)" = performance ] || fail "unset: expected the boost"
apply_cpu_governor
[ "$(gov)" = conservative ] || fail "unset: expected conservative, got $(gov)"
release_cap

# No "performance" (or no policy at all): the configured value at once.
setup 'conservative ondemand powersave'
CPU_GOVERNOR=conservative
boost_cpu_governor_for_boot
[ "$(gov)" = conservative ] || fail "no performance: expected conservative at once, got $(gov)"
[ ! -e "$BOOT_GOVERNOR_BOOST" ] || fail "no performance: boost marker left behind"
release_cap
rm -rf "$policy"
boost_cpu_governor_for_boot 2>/dev/null || fail "missing policy0 must not fail startup"
release_cap

# The governor was changed during the boost: apply leaves it alone.
setup 'conservative ondemand performance'
CPU_GOVERNOR=conservative
boost_cpu_governor_for_boot
printf 'ondemand\n' > "$policy/scaling_governor"
apply_cpu_governor
[ "$(gov)" = ondemand ] || fail "apply overwrote a governor changed mid-boot"
release_cap

# Storage never came up: the cap job ends the boost by itself...
setup 'conservative ondemand performance'
CPU_GOVERNOR=conservative
boost_cpu_governor_for_boot
release_cap
[ "$(gov)" = conservative ] || fail "cap: boost not ended, governor $(gov)"
# ...and a later apply (after the user changed it) is a no-op.
printf 'schedutil\n' > "$policy/scaling_governor"
apply_cpu_governor
[ "$(gov)" = schedutil ] || fail "apply after the cap overwrote the user's governor"

# The user changes it after the apply, before the cap fires: kept.
setup 'conservative ondemand performance'
CPU_GOVERNOR=conservative
boost_cpu_governor_for_boot
apply_cpu_governor
printf 'performance\n' > "$policy/scaling_governor"
release_cap
[ "$(gov)" = performance ] || fail "cap job overwrote a governor set after the boot apply"

# The setting is re-read at the undo: "default" saved in the web UI during
# the boost (the UI writes nothing live for it) restores the governor that
# was in place before the boost, not archiveloop's stale value.
refresh_saved_settings() { CPU_GOVERNOR=$SAVED_GOVERNOR; }
setup 'conservative ondemand performance schedutil'
printf 'schedutil\n' > "$policy/scaling_governor"
CPU_GOVERNOR=conservative
boost_cpu_governor_for_boot
[ "$(cat "$BOOT_GOVERNOR_BOOST")" = schedutil ] || fail "marker must hold the governor from before the boost"
SAVED_GOVERNOR=default
apply_cpu_governor
[ "$(gov)" = schedutil ] || fail "default saved mid-boot: expected schedutil back, got $(gov)"
release_cap

# A non-default value saved mid-boot (and still "performance" in place)
# is the one written.
setup 'conservative ondemand performance powersave'
CPU_GOVERNOR=conservative
boost_cpu_governor_for_boot
SAVED_GOVERNOR=powersave
apply_cpu_governor
[ "$(gov)" = powersave ] || fail "value saved mid-boot: expected powersave, got $(gov)"
release_cap
unset -f refresh_saved_settings

# The EXIT trap ends the boost when the service stops inside the window.
trap_line=$(grep -E "^trap '.*' EXIT$" "$script" | grep status_led_archive) ||
  fail "archiveloop EXIT trap not found"
[[ "$trap_line" == *apply_cpu_governor* ]] || fail "EXIT trap must end the boot boost"
setup 'conservative ondemand performance'
CPU_GOVERNOR=conservative
boost_cpu_governor_for_boot
(
  status_led_archive() { :; }; archive_cycle_end() { :; }; clear_archive_status() { :; }; shutdown_note() { :; }; shutdown_why() { echo test; }
  trap_body=${trap_line#trap \'}; trap_body=${trap_body%\' EXIT}
  trap_body=${trap_body//\/root\/bin\/awake_stop/true}
  eval "trap '$trap_body' EXIT"
  exit 0
)
[ "$(gov)" = conservative ] || fail "EXIT trap: expected conservative, got $(gov)"
[ ! -e "$BOOT_GOVERNOR_BOOST" ] || fail "EXIT trap: marker left behind"
release_cap

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "archiveloop CPU governor tests passed"
