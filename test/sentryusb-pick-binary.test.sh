#!/bin/bash
# Regression coverage for auxiliary helper symlink repair on read-only roots.
set -euo pipefail

picker=${1:-pi-gen-sources/00-sentryusb-tweaks/files/sentryusb-pick-binary}
picker=$(cd "$(dirname "$picker")" && pwd)/$(basename "$picker")
tmp=$(mktemp -d)
trap 'chmod 755 "$tmp/install" "$tmp/root-bin" 2>/dev/null || true; rm -rf "$tmp"' EXIT

install="$tmp/install"
root_bin="$tmp/root-bin"
suffix=linux-arm64-a72
mkdir -p "$install" "$root_bin"

make_executable() {
  printf '#!/bin/sh\nexit 0\n' > "$1"
  chmod +x "$1"
}

make_executable "$install/sentryusb-$suffix"
make_executable "$install/sentryusb-tesla-telemetry-$suffix"
make_executable "$install/sentryusb-ble-action-$suffix"

run_picker() {
  SENTRYUSB_INSTALL_DIR="$install" \
  SENTRYUSB_ROOT_BIN="$root_bin" \
  SENTRYUSB_PICK_LOG_STDERR=1 \
    bash "$picker"
}

run_picker >"$tmp/first.out" 2>&1
[ "$(readlink "$install/sentryusb-current")" = "$install/sentryusb-$suffix" ]
[ "$(readlink "$root_bin/sentryusb-tesla-telemetry")" = "$install/sentryusb-tesla-telemetry-$suffix" ]
[ "$(readlink "$root_bin/sentryusb-ble-action")" = "$install/sentryusb-ble-action-$suffix" ]
[ -x "$root_bin/sentryusb-ble-action" ]

# Correct links must not be rewritten on the normal read-only boot path.
chmod 555 "$install" "$root_bin"
run_picker >"$tmp/readonly.out" 2>&1
if grep -qE 'FATAL|ERROR|dangling' "$tmp/readonly.out"; then
  echo "correct read-only links were treated as failures" >&2
  exit 1
fi
chmod 755 "$install" "$root_bin"

# A dangling link is not healthy and must be reported, not logged as repaired.
rm -f "$install/sentryusb-ble-action-$suffix"
run_picker >"$tmp/dangling.out" 2>&1
grep -q 'sentryusb-ble-action is a dangling symlink' "$tmp/dangling.out"
if grep -q "sentryusb-ble-action ->" "$tmp/dangling.out"; then
  echo "dangling helper was falsely logged as repaired" >&2
  exit 1
fi

# Once the expected binary appears, the picker repairs the dangling link.
make_executable "$install/sentryusb-ble-action-$suffix"
run_picker >"$tmp/repaired.out" 2>&1
[ -x "$root_bin/sentryusb-ble-action" ]
grep -q "sentryusb-ble-action -> $install/sentryusb-ble-action-$suffix" "$tmp/repaired.out"

# A helper for a newer CPU can still satisfy -x on the current host even though
# executing it would SIGILL. With no compatible fallback, remove that unsafe
# symlink instead of silently leaving it active.
rm -f "$install/sentryusb-ble-action-$suffix"
newer_suffix=linux-arm64-a76
make_executable "$install/sentryusb-ble-action-$newer_suffix"
ln -sfn "$install/sentryusb-ble-action-$newer_suffix" "$root_bin/sentryusb-ble-action"
run_picker >"$tmp/incompatible.out" 2>&1
[ ! -e "$root_bin/sentryusb-ble-action" ]
grep -q 'removed incompatible helper link' "$tmp/incompatible.out"

# CPU detection reads /proc/cpuinfo with builtins; it must pick exactly what
# the earlier grep rules picked. Fixtures cover Pi 5, Pi 4, Pi 3/Zero 2 W,
# RK3399 big.LITTLE, LSE without crypto, and an upper-case part number.
chmod 755 "$install" "$root_bin"
grep_rules() {
  if grep -qE '^Features.*\batomics\b' "$1" && grep -qE '^Features.*\baes\b' "$1"; then echo linux-arm64-a76
  elif grep -qE '^CPU part[[:space:]]*:[[:space:]]*0x[dD]08' "$1"; then echo linux-arm64-a72
  else echo linux-arm64-a53; fi
}
cpu() { printf 'processor\t: 0\nBogoMIPS\t: 108.00\nFeatures\t: %s\nCPU implementer\t: 0x41\nCPU part\t: %s\n\n' "$1" "$2"; }
fx="$tmp/cpuinfo"; mkdir -p "$fx"
cpu 'fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp cpuid asimdrdm lrcpc dcpop asimddp' 0xd0b > "$fx/pi5"
cpu 'fp asimd evtstrm crc32 cpuid' 0xd08 > "$fx/pi4"
cpu 'fp asimd evtstrm crc32 cpuid' 0xd03 > "$fx/pi3"
{ cpu 'fp asimd evtstrm aes pmull sha1 sha2 crc32 cpuid' 0xd03; cpu 'fp asimd evtstrm aes pmull sha1 sha2 crc32 cpuid' 0xd08; } > "$fx/rk3399"
cpu 'fp asimd evtstrm crc32 atomics cpuid' 0xd05 > "$fx/lse-no-aes"
cpu 'fp asimd evtstrm crc32 cpuid' 0xD08 > "$fx/upper"
{ cpu 'fp asimd atomics' 0xd03; cpu 'fp asimd aes' 0xd03; } > "$fx/split-lines"
printf 'Features\t: fp asimd aes atomics' > "$fx/no-newline"
for name in pi5 pi4 pi3 rk3399 lse-no-aes upper split-lines no-newline; do
  for v in linux-arm64-a76 linux-arm64-a72 linux-arm64-a53; do
    make_executable "$install/sentryusb-$v"
  done
  rm -f "$install/active-variant"
  SENTRYUSB_UNAME_M=aarch64 SENTRYUSB_CPUINFO="$fx/$name" run_picker >"$tmp/detect.out" 2>&1
  want=$(grep_rules "$fx/$name")
  got=$(cat "$install/active-variant")
  if [ "$got" != "$want" ]; then
    echo "cpu detection for $name: got $got, grep rules give $want" >&2
    exit 1
  fi
done
[ "$(grep_rules "$fx/pi5")" = linux-arm64-a76 ] && [ "$(grep_rules "$fx/pi4")" = linux-arm64-a72 ] \
  && [ "$(grep_rules "$fx/pi3")" = linux-arm64-a53 ] && [ "$(grep_rules "$fx/rk3399")" = linux-arm64-a72 ]

# Kernel arch other than aarch64: same answers as before.
rm -f "$install/active-variant"
SENTRYUSB_UNAME_M=armv7l run_picker >/dev/null 2>&1
if [ "${HOSTTYPE:-}" != aarch64 ] && command -v dpkg >/dev/null 2>&1 && [ "$(dpkg --print-architecture)" = armhf ]; then :; else
  [ "$(cat "$install/active-variant")" = linux-armv7 ]
fi

# Under systemd, log lines go to stderr (the journal) instead of logger.
printf '#!/bin/sh\ntouch "%s/logger-ran"\n' "$tmp" > "$tmp/logger"; chmod +x "$tmp/logger"
JOURNAL_STREAM=8:1234 PATH="$tmp:$PATH" SENTRYUSB_INSTALL_DIR="$install" SENTRYUSB_ROOT_BIN="$root_bin" \
  bash "$picker" >"$tmp/journal.out" 2>&1
[ ! -e "$tmp/logger-ran" ]
grep -q 'sentryusb-pick-binary: selected variant=' "$tmp/journal.out"

# A card moved from a Pi 4 to a Pi 5 with a read-only system drive. ln fails
# until the stub mount has made it writable.
real_ln=$(command -v ln)
stub="$tmp/stub"; mkdir -p "$stub"
cat > "$stub/ln" <<EOF
#!/bin/sh
[ -e "$tmp/rw" ] || { echo "ln: Read-only file system" >&2; exit 1; }
exec "$real_ln" "\$@"
EOF
cat > "$stub/mount" <<EOF
#!/bin/sh
echo "\$*" >> "$tmp/mounts"
[ ! -e "$tmp/stuck" ] || exit 1
case "\$*" in *remount,rw*) touch "$tmp/rw" ;; *remount,ro*) rm -f "$tmp/rw" ;; esac
EOF
chmod +x "$stub/ln" "$stub/mount"
moved() { # cpuinfo-fixture, variant linked now, old variants...
  rm -f "$tmp/rw" "$tmp/mounts"
  local n v
  for n in sentryusb sentryusb-tesla-telemetry sentryusb-ble-action; do
    for v in linux-arm64-a76 linux-arm64-a72 linux-arm64-a53; do make_executable "$install/$n-$v"; done
  done
  "$real_ln" -sfn "$install/sentryusb-$2" "$install/sentryusb-current"
  "$real_ln" -sfn "$install/sentryusb-tesla-telemetry-$2" "$root_bin/sentryusb-tesla-telemetry"
  "$real_ln" -sfn "$install/sentryusb-ble-action-$2" "$root_bin/sentryusb-ble-action"
  echo "$2" > "$install/active-variant"
  for v in "${@:3}"; do touch -d '30 days ago' "$install/sentryusb-$v"; done
  PATH="$stub:$PATH" SENTRYUSB_UNAME_M=aarch64 SENTRYUSB_CPUINFO="$fx/$1" run_picker >"$tmp/moved.out" 2>&1
}
current() { readlink "$install/sentryusb-current"; }

moved pi5 linux-arm64-a72
[ "$(current)" = "$install/sentryusb-linux-arm64-a76" ]
[ "$(readlink "$root_bin/sentryusb-tesla-telemetry")" = "$install/sentryusb-tesla-telemetry-linux-arm64-a76" ]
[ "$(cat "$tmp/mounts")" = "$(printf '%s\n' '-o remount,rw /' '-o remount,ro /')" ]   # opened once, closed again
[ ! -e "$tmp/rw" ]

# Nothing to change: the drive is never opened.
moved pi4 linux-arm64-a72
[ ! -e "$tmp/mounts" ]

# The Pi 5 program is from the first install, the a72 one from the last update.
moved pi5 linux-arm64-a72 linux-arm64-a76
[ "$(current)" = "$install/sentryusb-linux-arm64-a72" ]
[ "$(cat "$install/active-variant")" = linux-arm64-a76 ]   # the next update fetches the right one
grep -q 'using the newer linux-arm64-a72' "$tmp/moved.out"

# A Pi 4 never takes a newer Pi 5 program.
moved pi4 linux-arm64-a76 linux-arm64-a72 linux-arm64-a53
[ "$(current)" = "$install/sentryusb-linux-arm64-a72" ]

# The drive stays read-only: keep what this CPU can run, refuse what it cannot.
touch "$tmp/stuck"
moved pi5 linux-arm64-a72
[ "$(current)" = "$install/sentryusb-linux-arm64-a72" ]
grep -q 'staying on' "$tmp/moved.out"
if moved pi4 linux-arm64-a76; then echo "a Pi 4 was started on the Pi 5 program" >&2; exit 1; fi
grep -q FATAL "$tmp/moved.out"
rm -f "$tmp/stuck"

echo "sentryusb picker auxiliary-link tests passed"
