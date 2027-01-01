#!/bin/bash
# sentryusb-apply-runtime-patches.sh
#
# Idempotent re-application of all install-time patches that must survive
# a binary OTA update. Called by:
#   - install-pi.sh        — initial install / re-install via curl
#   - crates/api/src/update.rs — after every in-app binary swap
#
# Why this exists: the in-app updater (Settings → System → Check for
# Updates) only swaps the Rust binary. It does NOT re-run install-pi.sh.
# So install-time fixes (BLE non-fatal-adv on BCM4345C0, etc.) that are
# applied to shipped scripts on disk silently rot the moment a release
# replaces those scripts — leaving every existing 4C+ user with a
# crash-looped Bluetooth stack after their first update.
#
# This script is the bridge: it re-applies the patches every time the
# updater runs, so existing installs heal automatically on update without
# needing a re-install.
#
# Detection-gated: each patch's apply-block self-checks for the board /
# precondition it cares about, so running on a Pi 4 or Pi 5 (or amd64
# dev box) is a no-op.
#
# Safe to re-run anytime: every patch first checks if the marker is
# already present in the target file.

set -u

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[0;33m'
NC='\033[0m'

log()  { echo -e "${GREEN}[patches]${NC} $1"; }
warn() { echo -e "${YELLOW}[patches]${NC} $1" >&2; }
err()  { echo -e "${RED}[patches]${NC} $1" >&2; }

# ── Detection helpers ────────────────────────────────────────────────────

is_rock_4cplus() {
    grep -qai 'rock-4c-plus\|rockpi4c-plus\|ROCK 4C+' \
        /proc/device-tree/model /proc/device-tree/compatible 2>/dev/null
}

# Known-affected Broadcom chips where BlueZ's extended advertising fails OR
# defaults to non-connectable parameters — i.e., where SC's BLE pair fails
# without our raw-HCI ADV_IND helper. Detected by parsing the chip family ID
# kernel logs on first BT probe (e.g. "Bluetooth: hci0: BCM43430B0 (002.001.012)").
#
# Currently:
#   BCM4345C0 — Rock 4C+ (confirmed broken via field evidence) AND
#     Raspberry Pi 4 Model B (confirmed broken via btmon trace 2026-07-25:
#     "Add Extended Advertising Data (0x0055) → Invalid Parameters (0x0d)";
#     without the helper only LE Set Advertising Parameters + Enable are
#     issued — no Set Advertising Data (0x0008) — so the Pi advertises an
#     EMPTY packet and is undiscoverable by name/UUID). Pi 4B's BT loads
#     firmware brcm/BCM4345C0.raspberrypi,4-model-b.hcd — same silicon.
#   BCM43430B0 — Pi Zero 2 W (confirmed broken via btmon trace 2026-06-20)
#   BCM43438 — Pi 3B/3B+, Pi Zero W (same chip family / same firmware tree)
#
# DELIBERATELY EXCLUDED until tested:
#   BCM43455 / CYW43455 — Pi 5; its modern bluetoothd path is reported to
#   work fine, and running our raw-HCI helper there would override its
#   working ext-adv with legacy adv (regression). (Note: Raspberry Pi 4
#   Model B was previously excluded here on the assumption it uses
#   BCM43455 — in the field its BT identifies as BCM4345C0 and rejects
#   ext-adv, so it is now in the broken list above.) If an excluded board
#   does hit "GATT 147 bond=BOND_NONE" the operator can opt in with:
#       sudo touch /mutable/force-ble-adv-helper
#   That sentinel forces install regardless of chip detection. The next OTA
#   (or `sudo /usr/local/bin/sentryusb-apply-runtime-patches`) lands it.
# NOTE: the old is_known_broken_ble_chip() gate was removed here. It keyed on
# the BT chip (BCM4345C0 et al.), which cannot classify these boards — the
# working Pi 5, the broken 4C+, and the broken Pi 4B are all BCM4345C0. Whether
# the helper runs is now decided per-boot by the RF-verified native manifest
# (select-ble-adv-mode.sh + ble-native-manifest); apply_ble_adv_helper below
# stages the files on every board and the mode marker gates the advertiser.
# /mutable/force-ble-adv-helper still works — the selector honors it first.

# ── Writing to the read-only system drive ───────────────────────────────
#
# Runs a command with the system drive writable and puts it back afterwards:
# read-only again if it was read-only, left alone if it was writable already
# (the updater and the startup migration hold it open for the whole run and
# lock it themselves; so does an outer with_root_rw). Returns the command's
# own result.
#
# Every patch that writes goes through this. /root/bin/remountfs_rw is not
# for patches: it also unlocks the boot partition, nothing locks either again
# before the next restart, and a power cut then can damage the boot partition
# (FAT, no journal) so the Pi no longer starts. No patch edits the boot
# partition; one that has to must unlock and lock it itself.
#
# `sync -f /` flushes the system drive only. A bare `sync` also waits for
# every other file system, a network archive that stopped answering included.
with_root_rw() {
    local with_root_rw_locked=no with_root_rw_rc=0 with_root_rw_try
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && with_root_rw_locked=yes
    if [ "$with_root_rw_locked" = yes ]; then
        # If this fails the command's own write fails, and it reports that.
        mount -o remount,rw / 2>/dev/null || true
    fi
    "$@" || with_root_rw_rc=$?
    if [ "$with_root_rw_locked" = yes ]; then
        sync -f / 2>/dev/null || true
        # Busy for a moment when a service just restarted has a file open.
        for with_root_rw_try in 1 2 3; do
            mount -o remount,ro / 2>/dev/null && break
            if [ "$with_root_rw_try" = 3 ]; then
                warn "the system drive could not be made read-only again; it will be after the next restart"
            else
                sleep 1
            fi
        done
    fi
    return "$with_root_rw_rc"
}

# Writes a small file whole (staged, then renamed) and reads it back. Never an
# empty one: no patch wants that, so the command that made the text failed.
write_text_file() { # path text
    [ -n "$2" ] || return 1
    if mkdir -p "$(dirname "$1")" 2>/dev/null \
        && printf '%s\n' "$2" 2>/dev/null > "$1.sentryusb-new" \
        && mv -f "$1.sentryusb-new" "$1" 2>/dev/null \
        && [ "$(cat "$1" 2>/dev/null)" = "$2" ]; then
        return 0
    fi
    rm -f "$1.sentryusb-new" 2>/dev/null || true
    return 1
}

# ── BLE non-fatal-adv patch (all Broadcom Pi-family chips) ──────────────
#
# Broadcom Pi-family chips (BCM4345C0 on Rock 4C+, BCM43430B0 on Pi Zero 2 W,
# the BCM43455 sibling on Pi 4/Compute Module, etc.) all reject BlueZ's
# extended advertising with "Invalid Parameters 0x0d". The shipped
# sentryusb-ble.py calls sys.exit(1) on that error, which tears down GATT
# and lets systemd re-spawn the daemon in a fast crash loop. The Pi's actual
# advertising is handled out-of-band by sentryusb-ble-adv.service via raw
# HCI (ADV_IND programmed directly), so the BlueZ failure is legitimately
# non-fatal — we just need the GATT server to stay up. Patch swallows the
# BlueZ adv error and logs it instead.
#
# Was 4C+-gated through v3.11.7; widened to all Pi families in v3.11.8.
apply_ble_nonfatal_adv() {
    local f=/root/bin/sentryusb-ble.py
    [ -f "$f" ] || { warn "BLE: $f missing — skipping non-fatal-adv patch"; return 0; }

    if grep -q 'legacy btmgmt advertising' "$f"; then
        log "BLE non-fatal-adv: already patched"
        return 0
    fi
    # Newer ble.py removed register_ad_error_cb entirely (native mode retries
    # registration itself) — nothing to patch.
    if ! grep -q 'def register_ad_error_cb' "$f"; then
        log "BLE non-fatal-adv: obsolete on this build (retry built in)"
        return 0
    fi

    with_root_rw _ble_nonfatal_adv_write
}

# The part of the patch above that writes; shares its variables.
_ble_nonfatal_adv_write() {
    # Edited in a copy, so a step that fails half-way leaves the working
    # daemon alone. cp keeps its mode.
    local result new="$f.sentryusb-new"
    if ! cp -p "$f" "$new" 2>/dev/null; then
        rm -f "$new" 2>/dev/null || true
        err "BLE non-fatal-adv: could not stage $f (read-only fs? disk full?) — left as-is"
        return 1
    fi
    # AST-aware Python patcher: surgically replaces register_ad_error_cb.
    result="$(python3 - "$new" 2>&1 <<'PYEOF'
import sys
p = sys.argv[1]; s = open(p).read()
a = s.find('def register_ad_error_cb(error):'); b = s.find('\ndef register_app_cb', a)
if a >= 0 and b >= 0:
    cb = ("def register_ad_error_cb(error):\n"
          "    # BCM4345C0 (Rock 4C+): BlueZ uses EXTENDED advertising which this chip\n"
          "    # rejects ('Invalid Parameters 0x0d'). Do NOT exit (that tears down GATT\n"
          "    # and loops forever); keep GATT up. Legacy btmgmt advertising is enabled\n"
          "    # out-of-band by sentryusb-ble-adv.service.\n"
          "    log.warning(f'BlueZ advertisement registration failed ({error}); '\n"
          "                'using legacy btmgmt advertising instead; GATT stays up.')\n")
    open(p, 'w').write(s[:a] + cb + s[b+1:]); print('patched')
else:
    print('anchor-not-found')
PYEOF
)" || result="python-error"

    if [ "$result" = "patched" ] && _ble_nonfatal_adv_whole && mv -f "$new" "$f"; then
        log "BLE non-fatal-adv: applied via Python patcher"
    else
        warn "BLE non-fatal-adv: Python path failed ($result), trying sed fallback"
        # sed fallback rewrites register_ad_error_cb body line by line
        if cp -p "$f" "$new" 2>/dev/null \
            && sed -i '/^def register_ad_error_cb(error):$/,/^def register_app_cb/{
            /^def register_ad_error_cb(error):$/!{
                /^def register_app_cb/!d
            }
        }' "$new" \
            && sed -i '/^def register_ad_error_cb(error):$/a\    log.warning(f"BlueZ advertisement registration failed ({error}); using legacy btmgmt advertising instead; GATT stays up.")\n' "$new" \
            && _ble_nonfatal_adv_whole && mv -f "$new" "$f"; then
            log "BLE non-fatal-adv: applied via sed fallback"
        else
            rm -f "$new" 2>/dev/null || true
            err  "BLE non-fatal-adv: BOTH patch paths failed — SC discovery may be broken on this install"
            return 1
        fi
    fi

    # Restart the daemon so the patched version takes effect immediately
    # rather than waiting for the next reboot. reset-failed clears any
    # crash-loop backoff from the broken pre-patch state.
    systemctl reset-failed sentryusb-ble.service 2>/dev/null || true
    systemctl restart sentryusb-ble.service 2>/dev/null || true
    return 0
}

# Is the staged daemon patched, with the old one's last line still last?
_ble_nonfatal_adv_whole() {
    grep -q 'legacy btmgmt advertising' "$new" \
        && [ "$(tail -n 1 "$new")" = "$(tail -n 1 "$f")" ]
}

# ── EATT disable (all Pi boards) ────────────────────────────────────────
#
# Our BLE GATT is app-PIN over plain (unencrypted) ATT. Android (esp. 14+)
# opens EATT (PSM 0x0027) on connect, which bluetoothd refuses without an
# encrypted link and answers with an SMP Security Request — popping an OS
# pair prompt on every connect (or, on some phones, a silent GATT 147 /
# "Connection lost" tear-down loop with bond=BOND_NONE).
#
# Channels=1 keeps plain ATT (same GATT, same PIN), no prompt, no tear-down.
# Safe on every Pi board — no security change vs. our existing model.
# Universal patch (no board gate): pre-v3.11.x installs (e.g. v3.9.0 Zero 2W)
# never ran the install-time version of this, so OTA must heal it for them.
apply_eatt_disable() {
    local conf=/etc/bluetooth/main.conf
    [ -f "$conf" ] || { warn "EATT: $conf missing — skipping"; return 0; }

    if grep -qE '^Channels[[:space:]]*=[[:space:]]*1' "$conf"; then
        log "EATT disable: already applied"
        return 0
    fi

    with_root_rw _eatt_disable_write
}

# The part of the patch above that writes; shares its variables.
_eatt_disable_write() {
    if grep -qE '^\[GATT\]' "$conf"; then
        if grep -qiE '^[# ]*Channels' "$conf"; then
            sed -i -E 's/^[# ]*Channels[ ]*=.*/Channels = 1/' "$conf"
        else
            sed -i '/^\[GATT\]/a Channels = 1' "$conf"
        fi
    else
        printf '\n[GATT]\nChannels = 1\n' >> "$conf"
    fi

    if grep -qE '^Channels[[:space:]]*=[[:space:]]*1' "$conf"; then
        log "EATT disable: applied to $conf"
        systemctl restart bluetooth 2>/dev/null || true
    else
        err "EATT disable: write to $conf failed (read-only fs? check remountfs_rw)"
        return 1
    fi
    return 0
}

# ── BLE legacy-advertising helper install (all Broadcom Pi-family chips) ──
#
# Fresh installs get these files from install-pi.sh; this function brings
# existing v3.11.7-and-earlier installs up to parity. Idempotent — each file
# is only written when missing OR when the on-disk contents differ from the
# current upstream version.
#
# Files installed (staged on every board; the mode marker gates the advertiser):
#   /usr/local/bin/sentryusb-ble-adv.sh
#   /usr/local/bin/select-ble-adv-mode.sh
#   /usr/local/share/sentryusb/ble-native-manifest
#   /etc/systemd/system/sentryusb-ble-adv.service
#   /etc/systemd/system/sentryusb-ble-mode.service
#   /etc/udev/rules.d/99-sentryusb-ble-hci.rules
#   /etc/systemd/system/sentryusb-ble.service.d/wants-bluetooth.conf
#   /root/bin/sentryusb-ble.py   (re-fetched whole so existing installs converge)
apply_ble_adv_helper() {
    # No chip gate: stage everything on every board; the boot-time mode marker
    # (select-ble-adv-mode.sh + ble-native-manifest) picks the advertiser.
    local repo="${REPO:-Sentry-Six/Sentry-USB-Rusty}"
    local base="https://raw.githubusercontent.com/${repo}/main/setup/pi"
    local ble_base="https://raw.githubusercontent.com/${repo}/main/server/ble"

    # (url, dst, mode) set. ble.py is re-fetched whole (the mode-gating adds
    # three edit sites the old in-place patcher can't reliably reach; the repo
    # copy is the source of truth and already carries the non-fatal-adv fix).
    local specs=(
        "$base/sentryusb-ble-adv.sh|/usr/local/bin/sentryusb-ble-adv.sh|755"
        "$base/select-ble-adv-mode.sh|/usr/local/bin/select-ble-adv-mode.sh|755"
        "$base/ble-native-manifest|/usr/local/share/sentryusb/ble-native-manifest|644"
        "$base/sentryusb-ble-adv.service|/etc/systemd/system/sentryusb-ble-adv.service|644"
        "$base/sentryusb-ble-mode.service|/etc/systemd/system/sentryusb-ble-mode.service|644"
        "$base/99-sentryusb-ble-hci.rules|/etc/udev/rules.d/99-sentryusb-ble-hci.rules|644"
        "$base/sentryusb-ble-wants-bluetooth.conf|/etc/systemd/system/sentryusb-ble.service.d/wants-bluetooth.conf|644"
        "$ble_base/sentryusb-ble.py|/root/bin/sentryusb-ble.py|755"
    )

    # All-or-nothing: fetch everything to temp first; any fetch failure aborts
    # untouched (a half-applied set can dark or dual-own the board).
    local tmpdir; tmpdir="$(mktemp -d)" || { warn "BLE adv: mktemp -d failed"; return 0; }
    local -a tmps dsts modes
    local i=0 spec rest dst mode url
    # One curl for all the files, over one connection: eight separate calls
    # took two to five seconds of every update, mostly in TLS handshakes.
    # A curl without --parallel (before 7.66) falls back to one call each. Not
    # after a timeout (28): a connection that stalled for 20 s would only hold
    # up the rest of this script longer.
    local -a fetch_args
    for spec in "${specs[@]}"; do
        url="${spec%%|*}"; rest="${spec#*|}"; dst="${rest%%|*}"; mode="${rest##*|}"
        fetch_args+=("$url" -o "$tmpdir/$i")
        tmps[i]="$tmpdir/$i"; dsts[i]="$dst"; modes[i]="$mode"; i=$((i+1))
    done
    local fetch_rc=0
    curl -fsSL --max-time 20 --parallel --parallel-max 8 "${fetch_args[@]}" 2>/dev/null || fetch_rc=$?
    if [ "$fetch_rc" = 28 ]; then
        warn "BLE adv: the download timed out — aborting BLE update (no partial apply)"
        rm -rf "$tmpdir"; return 0
    fi
    if [ "$fetch_rc" != 0 ]; then
        for (( i = 0; i < ${#tmps[@]}; i++ )); do
            url="${specs[i]%%|*}"
            if ! curl -fsSL --max-time 15 "$url" -o "${tmps[i]}" 2>/dev/null; then
                warn "BLE adv: fetch failed for ${url##*/} — aborting BLE update (no partial apply)"
                rm -rf "$tmpdir"; return 0
            fi
        done
    fi
    # Every file must have arrived whole before anything is installed.
    for (( i = 0; i < ${#tmps[@]}; i++ )); do
        if [ ! -s "${tmps[i]}" ]; then
            warn "BLE adv: fetch returned nothing for ${specs[i]%%|*} — aborting BLE update (no partial apply)"
            rm -rf "$tmpdir"; return 0
        fi
    done
    i=${#tmps[@]}

    # Atomic install: back up changed files / track new ones, and on ANY install
    # failure roll the whole set back (a mixed set would dark/dual-own on reboot).
    local changed=0 install_failed=0 n=$i
    for (( i = 0; i < n; i++ )); do
        cmp -s "${tmps[i]}" "${dsts[i]}" || changed=1
    done
    if [ "$changed" = "0" ]; then
        rm -rf "$tmpdir"
        log "BLE adv: all files current, nothing to do"
        return 0
    fi
    changed=0
    with_root_rw _ble_adv_helper_write
}

# The part of the patch above that writes; shares its variables.
_ble_adv_helper_write() {
    local -a bak_files new_files
    for (( i = 0; i < n; i++ )); do
        [ -f "${dsts[i]}" ] && cmp -s "${tmps[i]}" "${dsts[i]}" && continue
        if [ -f "${dsts[i]}" ]; then
            # Back up before changing; if the backup fails, abort before the
            # install (can't roll back an untracked change).
            if cp -p "${dsts[i]}" "${dsts[i]}.subak" 2>/dev/null; then
                bak_files+=("${dsts[i]}")
            else
                rm -f "${dsts[i]}.subak" 2>/dev/null
                install_failed=1
                warn "BLE adv: could not back up ${dsts[i]} — aborting before install"
                break
            fi
        else
            new_files+=("${dsts[i]}")
        fi
        if install -D -m "${modes[i]}" "${tmps[i]}" "${dsts[i]}"; then
            changed=1
            log "BLE adv: installed/refreshed ${dsts[i]}"
        else
            install_failed=1
            warn "BLE adv: install failed for ${dsts[i]}"
            break
        fi
    done
    rm -rf "$tmpdir"

    if [ "$install_failed" = "1" ]; then
        warn "BLE adv: install failed — rolling back to the previous consistent set"
        for f in "${bak_files[@]}"; do mv -f "$f.subak" "$f" 2>/dev/null || true; done
        for f in "${new_files[@]}"; do rm -f "$f" 2>/dev/null || true; done
        return 0
    fi
    # Success — discard the backups.
    for f in "${bak_files[@]}"; do rm -f "$f.subak" 2>/dev/null || true; done

    if [ "$changed" = "1" ]; then
        systemctl daemon-reload 2>/dev/null || true
        udevadm control --reload-rules 2>/dev/null || true
        systemctl enable sentryusb-ble-mode.service >/dev/null 2>&1 || true
        systemctl enable sentryusb-ble-adv.service  >/dev/null 2>&1 || true
        # ble.py reads the marker once at startup, so restart it on ANY BLE file
        # change (a manifest/selector-only change can flip the mode).
        systemctl restart sentryusb-ble-mode.service 2>/dev/null || \
            /usr/local/bin/select-ble-adv-mode.sh 2>/dev/null || true
        systemctl reset-failed sentryusb-ble.service 2>/dev/null || true
        systemctl restart sentryusb-ble.service 2>/dev/null || true
        systemctl restart sentryusb-ble-adv.service 2>/dev/null || true
        log "BLE adv: gate + advertiser refreshed; mode re-selected; daemons restarted"
    fi
    return 0
}

# ── bfq scheduler on the backingfiles disk (all boards) ─────────────────
#
# The archive pipeline (rsync reads, snapshot cp) now runs under
# `ionice -c2 -n7` so the car's dashcam writes through the USB gadget
# always win disk access — but ionice only has effect under the bfq I/O
# scheduler (mq-deadline, the Pi OS default, ignores I/O priorities).
# Ship a udev rule so the backing disk gets bfq at hotplug/boot, and apply
# it to the live backingfiles disk immediately when that is safe.
#
# The pattern covers SD cards (mmcblk*) as well as USB/SATA disks (sd*).
# Matching only sd* left every install whose /backingfiles sits on the SD
# card — common on a Zero 2 W — silently back on mq-deadline after each
# reboot, which makes the archive's ionice a no-op and lets rsync starve
# the API's disk reads. NVMe is deliberately excluded: bfq's fairness
# machinery costs more than it returns on a device that fast.
apply_backingfiles_bfq() {
    local rule=/etc/udev/rules.d/60-sentryusb-bfq.rules
    local want='ACTION=="add|change", KERNEL=="sd[a-z]|mmcblk[0-9]", SUBSYSTEM=="block", ATTR{queue/scheduler}="bfq"'

    modprobe bfq 2>/dev/null || true

    if [ ! -f "$rule" ] || [ "$(cat "$rule" 2>/dev/null)" != "$want" ]; then
        if with_root_rw write_text_file "$rule" "$want"; then
            udevadm control --reload-rules 2>/dev/null || true
            log "bfq: installed $rule"
        else
            err "bfq: failed to write $rule (read-only fs? check remountfs_rw)"
        fi
    else
        log "bfq: udev rule already current"
    fi

    # Apply to the running system now — but only while the USB gadget is
    # NOT bound. Switching the elevator drains the disk's request queue,
    # which can briefly stall the car's in-flight dashcam writes — the very
    # SCSI-timeout drive-drop this patch exists to prevent. This script runs
    # mid-OTA while the car may be recording; when the gadget is bound, the
    # udev rule simply takes effect at the next boot instead.
    if [ -n "$(cat /sys/kernel/config/usb_gadget/sentryusb/UDC 2>/dev/null)" ]; then
        log "bfq: gadget is presented to the car — deferring live scheduler switch to next boot (udev rule covers it)"
        return 0
    fi
    # Resolve the disk backing /backingfiles (e.g. /dev/sda2 -> sda)
    # rather than assuming sda.
    local src disk sched
    src="$(findmnt -n -o SOURCE /backingfiles 2>/dev/null)" || true
    [ -n "${src:-}" ] || { log "bfq: /backingfiles not mounted — udev rule will cover next boot"; return 0; }
    disk="$(lsblk -n -o PKNAME "$src" 2>/dev/null | head -1)"
    # Fallback when lsblk can't resolve the parent. mmcblk/nvme name their
    # partitions <disk>p<N>, so stripping only trailing digits leaves
    # "mmcblk0p" — a device that does not exist, which then fails the
    # class gate below and silently skips the live switch. Strip the
    # partition suffix per naming scheme instead.
    if [ -z "$disk" ]; then
        disk="$(basename "$src")"
        case "$disk" in
            mmcblk*|nvme*) disk="$(echo "$disk" | sed 's/p[0-9]*$//')" ;;
            *)             disk="$(echo "$disk" | sed 's/[0-9]*$//')" ;;
        esac
    fi
    # Same device-class gate the udev rule above uses (sd*/mmcblk*).
    # Without it the LIVE switch would happily set bfq on an NVMe that
    # the rule deliberately excludes — bfq's fairness machinery costs
    # more than it returns on a device that fast — leaving the scheduler
    # inconsistent with the documented policy until the next reboot.
    case "$disk" in
        sd[a-z]|mmcblk[0-9]) ;;
        *)
            log "bfq: $disk is not sd*/mmcblk* (NVMe?) — excluded by design, leaving its scheduler alone"
            return 0
            ;;
    esac
    sched="/sys/block/$disk/queue/scheduler"
    if [ -w "$sched" ]; then
        if grep -q '\[bfq\]' "$sched"; then
            log "bfq: already active on $disk"
        elif echo bfq > "$sched" 2>/dev/null; then
            log "bfq: activated on $disk"
        else
            warn "bfq: could not activate on $disk (kernel without bfq?) — ionice will be a no-op"
        fi
    fi
    return 0
}

# ── Hardware watchdog and bounded restart (all boards) ──────────────────
#
# journald on these installs is volatile, so a Pi that hangs leaves the car
# without a drive until someone pulls the power, and destroys the evidence.
# Three limits turn that into a restart:
#   RuntimeWatchdogSec  the kernel or systemd hangs while running: the
#                       hardware resets the Pi after 15 s. That is within the
#                       Raspberry Pi watchdog's own maximum (just under 16 s).
#   JobTimeoutSec       a restart (or power-off) hangs while services stop.
#                       systemd is alive then and keeps the watchdog quiet;
#                       its own limit is 30 minutes. 5 minutes leaves room
#                       for every service and mount to run out its timeout.
#   RebootWatchdogSec   a restart hangs after the services are gone, in the
#                       last unmount, the last sync or a driver. systemd's
#                       default is 10 minutes; it normally takes seconds.
#
# Earlier releases wrote 10-sentryusb-watchdog.conf. systemd reads these
# files in file name order over all its folders and the last one wins, so
# Raspberry Pi OS's 40-rpi-enable-watchdog.conf (1 minute) overrode it; 99-
# comes after that. Same texts as WATCHDOG_DROPIN, REBOOT_TARGET_DROPIN and
# POWEROFF_TARGET_DROPIN in crates/setup/src/system.rs.
apply_hardware_watchdog() {
    local conf_dir=${SENTRYUSB_SYSTEM_CONF_DIR:-/etc/systemd/system.conf.d}
    local systemd_dir=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}
    local old=$conf_dir/10-sentryusb-watchdog.conf
    local dropin=$conf_dir/99-sentryusb-watchdog.conf
    local reboot_dropin=$systemd_dir/reboot.target.d/99-sentryusb.conf
    local poweroff_dropin=$systemd_dir/poweroff.target.d/99-sentryusb.conf
    local want='# Managed by Sentry USB: a hung Pi restarts by itself.
[Manager]
RuntimeWatchdogSec=15s
RebootWatchdogSec=2min'
    local want_reboot='# Managed by Sentry USB: a restart that hangs is forced after 5 minutes.
[Unit]
JobTimeoutSec=5min
JobTimeoutAction=reboot-force'
    local want_poweroff='# Managed by Sentry USB: a power-off that hangs is forced after 5 minutes.
[Unit]
JobTimeoutSec=5min
JobTimeoutAction=poweroff-force'

    if [ ! -e "$old" ] \
        && [ "$(cat "$dropin" 2>/dev/null)" = "$want" ] \
        && [ "$(cat "$reboot_dropin" 2>/dev/null)" = "$want_reboot" ] \
        && [ "$(cat "$poweroff_dropin" 2>/dev/null)" = "$want_poweroff" ]; then
        log "watchdog: settings already current"
        return 0
    fi

    local failed=""
    with_root_rw _hardware_watchdog_write

    # The reload makes the limits on a restart count for the one an update is
    # about to do. It also re-reads system.conf, which would switch the
    # running watchdog to 15 s right now, in the middle of an update with
    # systemd and the SD card at their busiest. Pin the running value first;
    # the pin is gone after the restart. There is no `systemctl daemon-reexec`
    # here for the same reason. Best effort: without D-Bus nothing is lost
    # but the pin.
    local manager="org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager"
    local running
    # shellcheck disable=SC2086 # three words on purpose
    running=$(timeout 3 busctl get-property $manager RuntimeWatchdogUSec 2>/dev/null | awk '$1 == "t" && $2 ~ /^[0-9]+$/ { print $2 }')
    if [ -n "$running" ]; then
        # shellcheck disable=SC2086
        timeout 3 busctl set-property $manager RuntimeWatchdogUSec t "$running" >/dev/null 2>&1 || true
    fi
    systemctl daemon-reload 2>/dev/null || true
    # Already so after the reload; set it directly too, in case the reload
    # or the write failed.
    # shellcheck disable=SC2086
    timeout 3 busctl set-property $manager RebootWatchdogUSec t 120000000 >/dev/null 2>&1 || true

    if [ -n "$failed" ]; then
        err "watchdog: could not write$failed (read-only fs?)"
        return 1
    fi
    log "watchdog: a restart that hangs is now forced; a hung Pi is reset after 15 s from the next start"
    return 0
}

# The part of the patch above that writes; shares its variables. The old file
# stays until the new one is in place.
_hardware_watchdog_write() {
    if write_text_file "$dropin" "$want"; then
        rm -f "$old" 2>/dev/null
        [ ! -e "$old" ] || failed="$failed $old"
    else
        failed="$failed $dropin"
    fi
    write_text_file "$reboot_dropin" "$want_reboot" || failed="$failed $reboot_dropin"
    write_text_file "$poweroff_dropin" "$want_poweroff" || failed="$failed $poweroff_dropin"
}

# ── Bounded service stops and the shutdown trace ────────────────────────
#
# Each Sentry USB unit's stop is bounded, so a reboot never waits on one
# (the web server's own 20 s: apply_server_stop_timeout):
#   sentryusb-ble(-adv).service    10 s
#   mnt-archive / mnt-musicarchive unmounted forcibly and lazily within 20 s:
#                                  a CIFS/NFS share whose server is gone
#                                  (Wi-Fi already down) blocked the unmount
# Drop-ins for units that do not exist are ignored by systemd, so they are
# written on every Pi. The trace unit (sentryusb-shutdown-log.service,
# crates/api/src/power.rs) is started by reboot/poweroff/halt.target and
# writes how far a shutdown gets to /mutable/shutdown.log; installed only
# when the binary has the subcommand.
# The final guard (/usr/lib/systemd/system-shutdown/sentryusb-final-guard)
# runs as systemd-shutdown's last step, right before the reboot() call, and
# leaves a detached timer that restarts through sysrq when the kernel's
# device shutdown hangs (the hardware watchdog is already stopped then).
# Same text as crates/setup/src/system.rs.
apply_bounded_stops() {
    local systemd_dir=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}
    local binary=${SENTRYUSB_BINARY:-/opt/sentryusb/sentryusb}
    local hook_dir=${SENTRYUSB_SHUTDOWN_HOOK_DIR:-/usr/lib/systemd/system-shutdown}
    local mount_dropin ble_dropin trace_unit final_guard
    mount_dropin=$(cat <<'MOUNT_EOF'
# Managed by Sentry USB: an unreachable share must not hold up a shutdown.
[Mount]
TimeoutSec=20s
ForceUnmount=yes
LazyUnmount=yes
MOUNT_EOF
)
    ble_dropin=$(cat <<'BLE_EOF'
# Managed by Sentry USB: bounded stop, so a restart never waits on it.
[Service]
TimeoutStopSec=10
BLE_EOF
)
    trace_unit=$(cat <<'TRACE_EOF'
[Unit]
Description=Sentry USB: record how far a shutdown gets (/mutable/shutdown.log)
DefaultDependencies=no
ConditionPathIsMountPoint=/mutable

[Service]
Type=simple
ExecStart=/opt/sentryusb/sentryusb shutdown-trace watch
TimeoutStopSec=3

[Install]
WantedBy=reboot.target poweroff.target halt.target
TRACE_EOF
)
    final_guard=$(cat <<'GUARD_EOF'
#!/bin/sh
# Managed by Sentry USB. systemd-shutdown runs this after the final unmount,
# just before it asks the kernel to reboot or power off. The kernel then
# shuts every device down, and a driver stuck there (a USB Wi-Fi driver in
# its disconnect path) hangs the Pi for good: the hardware watchdog is
# already stopped at that point. So this starts a detached timer and exits
# at once: if the Pi is still up 90 s later, sysrq restarts (or powers off)
# the kernel directly, skipping the device shutdown. Everything is unmounted
# or read-only by now, so nothing is lost.
case "$1" in
    reboot) key=b ;;
    poweroff) key=o ;;
    *) exit 0 ;;
esac
trigger=${SENTRYUSB_SYSRQ_TRIGGER:-/proc/sysrq-trigger}
delay=${SENTRYUSB_FINAL_GUARD_SECONDS:-90}
[ -w "$trigger" ] || exit 0
timer='sleep "$1"; echo "$2" > "$3"'
if command -v setsid > /dev/null 2>&1; then
    setsid sh -c "$timer" sentryusb-final-guard "$delay" "$key" "$trigger" < /dev/null > /dev/null 2>&1 &
else
    sh -c "$timer" sentryusb-final-guard "$delay" "$key" "$trigger" < /dev/null > /dev/null 2>&1 &
fi
exit 0
GUARD_EOF
)
    local -a paths=(
        "$systemd_dir/mnt-archive.mount.d/99-sentryusb-stop.conf"
        "$systemd_dir/mnt-musicarchive.mount.d/99-sentryusb-stop.conf"
        "$systemd_dir/sentryusb-ble.service.d/99-sentryusb-stop.conf"
        "$systemd_dir/sentryusb-ble-adv.service.d/99-sentryusb-stop.conf"
        "$hook_dir/sentryusb-final-guard")
    local -a texts=("$mount_dropin" "$mount_dropin" "$ble_dropin" "$ble_dropin" "$final_guard")
    local trace=no
    if [ -x "$binary" ] && "$binary" --help 2>/dev/null | grep -q 'shutdown-trace'; then
        trace=yes
        paths+=("$systemd_dir/sentryusb-shutdown-log.service")
        texts+=("$trace_unit")
    fi
    local i t todo=no
    for i in "${!paths[@]}"; do
        [ "$(cat "${paths[$i]}" 2>/dev/null)" = "${texts[$i]}" ] || todo=yes
    done
    if [ "$trace" = yes ]; then
        for t in reboot poweroff halt; do
            [ -L "$systemd_dir/$t.target.wants/sentryusb-shutdown-log.service" ] || todo=yes
        done
    fi
    [ -x "$hook_dir/sentryusb-final-guard" ] || todo=yes
    if [ "$todo" = no ]; then
        log "bounded-stops: already current"
        return 0
    fi

    # Root is read-only on a deployed unit: unlock, write, then lock back.
    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ]; then
        mount -o remount,rw / 2>/dev/null || true
    fi
    local failed=""
    for i in "${!paths[@]}"; do
        if mkdir -p "$(dirname "${paths[$i]}")" 2>/dev/null \
            && printf '%s\n' "${texts[$i]}" > "${paths[$i]}.sentryusb-new" 2>/dev/null \
            && chmod "$([ "${paths[$i]}" = "$hook_dir/sentryusb-final-guard" ] && echo 755 || echo 644)" "${paths[$i]}.sentryusb-new" 2>/dev/null \
            && mv -f "${paths[$i]}.sentryusb-new" "${paths[$i]}" 2>/dev/null; then
            :
        else
            rm -f "${paths[$i]}.sentryusb-new" 2>/dev/null || true
            failed="$failed ${paths[$i]}"
        fi
    done
    if [ "$trace" = yes ]; then
        for t in reboot poweroff halt; do
            mkdir -p "$systemd_dir/$t.target.wants" 2>/dev/null \
                && ln -sfn "$systemd_dir/sentryusb-shutdown-log.service" "$systemd_dir/$t.target.wants/sentryusb-shutdown-log.service" 2>/dev/null \
                || failed="$failed $t.target.wants"
        done
    fi
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        mount -o remount,ro / 2>/dev/null || true
    fi
    systemctl daemon-reload 2>/dev/null || true
    if [ -n "$failed" ]; then
        err "bounded-stops: could not write$failed (read-only fs?)"
        return 1
    fi
    if [ "$trace" = yes ]; then
        log "bounded-stops: service and share stops bounded, final guard installed; shutdowns traced to /mutable/shutdown.log"
    else
        log "bounded-stops: service and share stops bounded, final guard installed (binary has no shutdown trace yet)"
    fi
    return 0
}

# ── The web server stops within 20 seconds ──────────────────────────────
#
# Without a limit of its own the unit got systemd's 90 seconds. The server
# gives open requests 5 seconds after the stop signal and then exits; only
# background work that does not end (a stalled drive or archive share) keeps
# it longer, and then 20 seconds lose no more than 90 did: databases use
# SQLite transactions, settings files are renamed into place. Fresh installs
# carry the line in the unit (install-pi.sh, setup/pi/setup-sentryusb). A
# unit that already sets TimeoutStopSec keeps its value.
apply_server_stop_timeout() {
    local unit=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}/sentryusb.service
    [ -f "$unit" ] || { log "server-stop: no server unit — skipping"; return 0; }
    # Earlier versions of this patch could leave a single newline here when sed
    # failed: without this the web server never starts again. Exactly that
    # size, so a file that can't be read is not taken for it, and an empty one
    # (systemd's way to mask a unit) stays.
    if [ "$(stat -c %s "$unit" 2>/dev/null)" = 1 ]; then
        _server_unit_restore
        return
    fi
    if grep -q '^TimeoutStopSec=' "$unit"; then
        log "server-stop: already set"
        return 0
    fi
    if ! grep -qx '\[Service\]' "$unit"; then
        err "server-stop: $unit has no [Service] section — left alone"
        return 1
    fi
    local want
    if ! want=$(sed '/^\[Service\]$/a TimeoutStopSec=20' "$unit") \
        || [[ "$want" != *$'\nExecStart='* ]]; then
        err "server-stop: could not prepare $unit — left alone"
        return 1
    fi
    if ! with_root_rw write_text_file "$unit" "$want"; then
        err "server-stop: failed to edit $unit (read-only fs?)"
        return 1
    fi
    systemctl daemon-reload 2>/dev/null || true
    log "server-stop: the web server stops within 20 s"
    return 0
}

# Puts the standard unit back: setup-sentryusb's, whose program path exists on
# every install, after the picker of a CPU's best program where that is there.
# The link that enables the service still points at the file.
_server_unit_restore() {
    local program=${SENTRYUSB_PROGRAM:-/opt/sentryusb/sentryusb}
    local picker=${SENTRYUSB_PICKER:-/usr/local/bin/sentryusb-pick-binary}
    if [ ! -x "$program" ]; then
        err "server-stop: $unit is blank and $program is missing — left alone"
        return 1
    fi
    local pick=""
    [ ! -x "$picker" ] || pick='ExecStartPre=/usr/local/bin/sentryusb-pick-binary
'
    local want='[Unit]
Description=SentryUSB Web Server
After=mutable.mount backingfiles.mount
Wants=mutable.mount backingfiles.mount
Conflicts=nginx.service

[Service]
Type=simple
Environment=MALLOC_ARENA_MAX=2
'"$pick"'ExecStart=/opt/sentryusb/sentryusb --port 80
ExecStopPost=-/opt/sentryusb/sentryusb status-led-restore
TimeoutStopSec=20
Restart=always
RestartSec=5
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target'
    if ! with_root_rw write_text_file "$unit" "$want"; then
        err "server-stop: $unit is blank and could not be restored (read-only fs?)"
        return 1
    fi
    systemctl daemon-reload 2>/dev/null || true
    log "server-stop: $unit was blank; the standard one is back"
    return 0
}

# ── Archive mount lock (CIFS/NFS connect/disconnect scripts) ────────────
#
# The API's backup path and archiveloop now coordinate /mnt/archive
# ownership via a shared flock (/tmp/sentryusb_archive_mount.lock — see
# crates/drives/src/archive_mount_lock.rs). The lock-aware connect/
# disconnect-archive.sh only land on disk at setup-wizard time
# (crates/setup/src/archive.rs bakes them into the binary), so existing
# CIFS/NFS installs need this refresh or archiveloop keeps running the
# lock-free scripts and the coordination is one-sided.
#
# The heredocs below MUST stay byte-identical to
# run/cifs_archive/{connect,disconnect}-archive.sh (the nfs copies are
# the same files).
apply_archive_mount_lock_scripts() {
    # Only CIFS/NFS archives mount /mnt/archive from fstab; rsync/rclone
    # (and archiveless) installs have nothing to lock.
    if ! grep -qE '[[:space:]]/mnt/archive[[:space:]]+(cifs|nfs4?)[[:space:]]' /etc/fstab 2>/dev/null; then
        log "archive-mount-lock: no CIFS/NFS /mnt/archive fstab entry — not applicable"
        return 0
    fi
    if grep -q 'ARCHIVE_MOUNT_LOCK' /root/bin/connect-archive.sh 2>/dev/null \
       && grep -q 'ARCHIVE_MOUNT_LOCK' /root/bin/disconnect-archive.sh 2>/dev/null; then
        log "archive-mount-lock: already patched"
        return 0
    fi
    with_root_rw _archive_mount_lock_write
}

# The part of the patch above that writes; shares its variables.
_archive_mount_lock_write() {
    # Staged + atomic rename: a power loss or disk-full mid-write must
    # never leave a truncated live script (archiveloop may invoke these
    # at any moment, and a half-written file containing the marker would
    # make the next patch run report "already patched").
    # "staged": every byte was written. An empty script, or one cut off between
    # two commands, passes bash -n.
    local staged=yes
    cat > /root/bin/connect-archive.sh.new <<'CONNECT_EOF'
#!/bin/bash -eu

# Must match ARCHIVE_MOUNT_LOCK_PATH in crates/drives/src/archive_mount_lock.rs
# and disconnect-archive.sh.
ARCHIVE_MOUNT_LOCK=/tmp/sentryusb_archive_mount.lock

function mount_if_set() {
  local mount_point=$1
  [ -z "$mount_point" ] || ensure_mountpoint_is_mounted_with_retry "$mount_point"
}

# The archive mount is shared with the API's backup path, which may
# mount /mnt/archive itself for a Backup Now and unmount it when done.
# Take the shared flock around the transition so we can't adopt a
# backup-owned mount that's about to be unmounted from under us. The
# API holds the lock for its whole mount+write+unmount (bounded well
# under the wait here). Fail-closed on lock timeout: mounting without
# the lock reopens the adoption race, and archiveloop already handles a
# failed connect by skipping the cycle and retrying next time.
function mount_archive_locked() {
  local mount_point=$1
  [ -z "$mount_point" ] && return 0
  (
    if ! flock -w 300 210
    then
      log "Archive mount lock busy for 300s — failing archive connect (retried next cycle)."
      exit 1
    fi
    ensure_mountpoint_is_mounted_with_retry "$mount_point"
  ) 210>"$ARCHIVE_MOUNT_LOCK"
}

mount_archive_locked "${ARCHIVE_MOUNT:-}"
mount_if_set "${MUSIC_ARCHIVE_MOUNT:-}"
CONNECT_EOF
    [ "$?" = 0 ] || staged=no

    cat > /root/bin/disconnect-archive.sh.new <<'DISCONNECT_EOF'
#!/bin/bash -eu

# Unmount the archive. Without this, the archive mounts can get into a
# state where the archive is reachable via the network, appears to be
# mounted, but the mount is inoperable and any attempt to access it
# results in a "host is down" message.

# Must match ARCHIVE_MOUNT_LOCK_PATH in crates/drives/src/archive_mount_lock.rs
# and connect-archive.sh.
ARCHIVE_MOUNT_LOCK=/tmp/sentryusb_archive_mount.lock

unmount_if_set() {
  local mount_point=$1
  if [ -n "$mount_point" ]
  then
    if findmnt --mountpoint "$mount_point" > /dev/null
    then
      if timeout 10 umount -f -l "$mount_point" >> "$LOG_FILE" 2>&1
      then
        log "Unmounted $mount_point."
      else
        log "Failed to unmount $mount_point."
      fi
    else
      log "$mount_point already unmounted."
    fi
  fi
}

# Archive unmount runs in the FOREGROUND under the shared flock, so an
# in-flight API backup (which holds the lock across its mount+write)
# can't have the mount force-lazy-unmounted mid-write. Bounded: the
# umount itself is capped at 10s and the lock wait at 300s, so this
# can't wedge the return to archiveloop the way an uncapped unmount
# once could. Fail-closed on lock timeout: unmounting without the lock
# is exactly the mid-write teardown the lock exists to prevent — skip,
# and the next cycle's disconnect gets another chance. Music has no
# API writer, so it keeps the old backgrounded, lock-free path.
(
  if ! flock -w 300 210
  then
    log "Archive mount lock busy for 300s — skipping archive unmount this cycle."
    exit 0
  fi
  unmount_if_set "${ARCHIVE_MOUNT:-}"
) 210>"$ARCHIVE_MOUNT_LOCK"
unmount_if_set "${MUSIC_ARCHIVE_MOUNT:-}" &
DISCONNECT_EOF
    [ "$?" = 0 ] || staged=no

    chmod 755 /root/bin/connect-archive.sh.new /root/bin/disconnect-archive.sh.new
    if [ "$staged" != yes ] || ! bash -n /root/bin/connect-archive.sh.new || ! bash -n /root/bin/disconnect-archive.sh.new; then
        err "archive-mount-lock: staged scripts failed verification (disk full?) — keeping existing scripts"
        rm -f /root/bin/connect-archive.sh.new /root/bin/disconnect-archive.sh.new
        return 1
    fi
    # The && marker check above heals a power loss between the renames.
    mv /root/bin/connect-archive.sh.new /root/bin/connect-archive.sh
    mv /root/bin/disconnect-archive.sh.new /root/bin/disconnect-archive.sh
    log "archive-mount-lock: lock-aware connect/disconnect-archive.sh installed"
}

# ── WiFi rfkill unblock — ROCK 4C+ only ─────────────────────────────────
#
# On the 4C+ the WLAN radio boots soft-blocked. systemd-rfkill would normally
# restore last boot's unblocked state, but make-root-fs-readonly puts
# /var/lib/systemd/rfkill on tmpfs (so a stale block can't be restored) — which
# also means the UNBLOCKED state has nothing to restore from. WiFi therefore
# stays dead on every boot after setup, locking out WiFi-only users. Bluetooth
# already has an equivalent boot service (BLE / Tesla key); this is the WiFi
# twin. Existing installs can't get it from the setup scripts (those only run
# at install time), so heal them here.
#
# Opt out on a board that should stay radio-silent:
#   echo off > /etc/sentryusb/wifi-radio
apply_rfkill_unblock_wifi() {
    is_rock_4cplus || return 0

    local unit=/etc/systemd/system/rfkill-unblock-wifi.service
    local helper=/usr/local/sbin/sentryusb-unblock-wifi

    # Marker: unit installed and pointing at an executable helper.
    if grep -q "$helper" "$unit" 2>/dev/null && [ -x "$helper" ]; then
        return 0
    fi

    with_root_rw _rfkill_unblock_wifi_write
}

# The part of the patch above that writes; shares its variables.
_rfkill_unblock_wifi_write() {
    mkdir -p /usr/local/sbin /etc/systemd/system 2>/dev/null || true

    # "staged": every byte was written. The check below sees the first
    # lines only.
    local staged=yes
    cat > "$helper.new" << 'WIFIHELPER'
#!/bin/sh
# Managed by SentryUSB (ROCK 4C+). Unblocks the WiFi radio at boot.
# To keep this board radio-silent:  echo off > /etc/sentryusb/wifi-radio
set -u

OVERRIDE=/etc/sentryusb/wifi-radio
if [ -r "$OVERRIDE" ]; then
  case "$(tr -d '[:space:]' < "$OVERRIDE" | tr '[:upper:]' '[:lower:]')" in
    off|0|false|disabled)
      exit 0 ;;
  esac
fi

i=0
while [ "$i" -lt 25 ]; do
  for d in /sys/class/rfkill/rfkill*; do
    [ -r "$d/type" ] || continue
    if [ "$(cat "$d/type" 2>/dev/null)" = "wlan" ]; then
      exec /usr/sbin/rfkill unblock wifi
    fi
  done
  i=$((i + 1))
  sleep 0.2
done
exec /usr/sbin/rfkill unblock wifi
WIFIHELPER
    [ "$?" = 0 ] || staged=no
    chmod 755 "$helper.new" 2>/dev/null || true

    cat > "$unit.new" << 'WIFIUNIT'
[Unit]
Description=Unblock WiFi RF-kill (ROCK 4C+)
DefaultDependencies=no
Wants=network-pre.target
Before=network-pre.target NetworkManager.service
After=sysinit.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/sentryusb-unblock-wifi

[Install]
WantedBy=multi-user.target
WIFIUNIT
    [ "$?" = 0 ] || staged=no

    # A silent write failure would leave the bug unfixed while reporting success.
    if [ "$staged" != yes ] || ! mv -f "$helper.new" "$helper" || ! mv -f "$unit.new" "$unit" \
        || ! grep -q "$helper" "$unit" 2>/dev/null || [ ! -x "$helper" ]; then
        rm -f "$helper.new" "$unit.new" 2>/dev/null || true
        err "rfkill-wifi: install failed (read-only fs? check remountfs_rw)"
        return 1
    fi

    systemctl enable rfkill-unblock-wifi.service 2>/dev/null || true
    systemctl daemon-reload 2>/dev/null || true
    "$helper" 2>/dev/null || true   # take effect now, not just next boot
    log "rfkill-wifi: WiFi unblock boot service installed (ROCK 4C+)"
}

# ── rclone config → /mutable migration ──────────────────────────────────
#
# rclone persists refreshed OAuth tokens (Google Drive et al.) by rewriting
# rclone.conf in place. On fielded devices /root/.config/rclone is a real
# directory on the read-only root, so every refresh fails ("Failed to save
# config after 10 tries: ... read-only file system") and archiving dies
# once the token expires. The legacy bash installer migrated the dir to
# /mutable/configs/rclone behind a symlink; the Rust setup flow never ran
# that migration, so heal it here. Mirrors
# crates/setup/src/archive.rs::ensure_rclone_config_on_mutable.
apply_rclone_config_mutable_migration() {
    # Only relevant when rclone is the archive backend (its archive-clips.sh
    # variant is the only one invoking "rclone --config") or a config already
    # exists at the legacy location.
    if ! grep -q 'rclone --config' /root/bin/archive-clips.sh 2>/dev/null \
       && [ ! -e /root/.config/rclone ] && [ ! -L /root/.config/rclone ]; then
        log "rclone-config: not applicable"
        return 0
    fi

    if [ -L /root/.config/rclone ] \
       && [ "$(readlink /root/.config/rclone)" = /mutable/configs/rclone ] \
       && [ -d /mutable/configs/rclone ]; then
        log "rclone-config: already on /mutable"
        return 0
    fi

    # The whole point is persisting onto the mutable partition — if it can't
    # be mounted, migrating now would strand the config. Retry next OTA.
    if ! findmnt --mountpoint /mutable >/dev/null 2>&1; then
        mount /mutable 2>/dev/null || true
    fi
    if ! findmnt --mountpoint /mutable >/dev/null 2>&1; then
        warn "rclone-config: /mutable not mounted — skipping migration"
        return 0
    fi

    with_root_rw _rclone_config_migration_write
}

# The part of the patch above that writes; shares its variables.
_rclone_config_migration_write() {
    mkdir -p /mutable/configs /root/.config 2>/dev/null || true

    if [ -L /root/.config/rclone ]; then
        # Wrong or dangling symlink → recreate it.
        mkdir -p /mutable/configs/rclone
        rm -f /root/.config/rclone
        ln -s /mutable/configs/rclone /root/.config/rclone
    elif [ -d /root/.config/rclone ]; then
        if [ -d /mutable/configs/rclone ]; then
            # Half-migrated (e.g. power loss mid-move): the mutable copy wins
            # conflicts — it holds the freshest OAuth tokens. cp -n never
            # overwrites; copy anything only present on the root side.
            cp -an /root/.config/rclone/. /mutable/configs/rclone/ 2>/dev/null || true
            sync -f /mutable/configs 2>/dev/null || true
            rm -rf /root/.config/rclone
        else
            mv /root/.config/rclone /mutable/configs/
        fi
        ln -s /mutable/configs/rclone /root/.config/rclone
    else
        # Nothing configured yet: pre-provision so a later `rclone config`
        # over SSH writes through to /mutable without needing an rw root.
        mkdir -p /mutable/configs/rclone
        ln -s /mutable/configs/rclone /root/.config/rclone
    fi
    chmod 700 /mutable/configs/rclone 2>/dev/null || true
    # with_root_rw flushes the system drive only; the tokens now live here.
    sync -f /mutable/configs 2>/dev/null || true


    if [ -L /root/.config/rclone ] && [ -d /mutable/configs/rclone ]; then
        log "rclone-config: migrated to /mutable/configs/rclone"
    else
        err "rclone-config: migration failed (read-only fs? check remountfs_rw)"
        return 1
    fi
}

# ── rclone watchdog fix ──────────────────────────────────────────────────
#
# The shipped rclone archive-clips.sh probed "$RCLONE_DRIVE" — the rclone
# remote *name* (e.g. "gdrive"), not a hostname — so the connection monitor
# could never see a live connection and killed rclone ~7s into every
# archive run ("connection dead, killing rclone archive", exit 143,
# "Archived 0 files"). The fixed script probes ARCHIVE_SERVER (a pingable
# IP, 8.8.8.8 default), honors Travel Mode, and scopes the kill to its own
# rclone invocation. /root/bin scripts are only rewritten at wizard time,
# so existing installs need this refresh.
#
# The heredocs below MUST stay byte-identical to
# run/rclone_archive/archive-clips.sh and
# run/rclone_archive/archive-is-reachable.sh.
apply_rclone_watchdog_fix() {
    # Only the rclone variant invokes "rclone --config"; cifs/nfs/rsync
    # installs have their own archive-clips.sh which must stay untouched.
    if ! grep -q 'rclone --config' /root/bin/archive-clips.sh 2>/dev/null; then
        log "rclone-watchdog: not applicable"
        return 0
    fi
    if grep -q 'RCLONE_MONITOR_V2' /root/bin/archive-clips.sh 2>/dev/null \
       && grep -q 'ARCHIVE_PING_TIMEOUT' /root/bin/archive-is-reachable.sh 2>/dev/null; then
        log "rclone-watchdog: already patched"
        return 0
    fi

    with_root_rw _rclone_watchdog_write
}

# The part of the patch above that writes; shares its variables.
_rclone_watchdog_write() {
    # Staged + atomic rename: a power loss or disk-full mid-write must never
    # leave a truncated live script (archiveloop invokes these every cycle,
    # and a half-written file containing the marker would make the next
    # patch run report "already patched").
    # "staged": every byte was written. An empty script, or one cut off between
    # two commands, passes bash -n.
    local staged=yes
    cat > /root/bin/archive-clips.sh.new <<'RCLONECLIPS_EOF'
#!/bin/bash -eu

# read the setup variables again because arrays, like RCLONE_FLAGS, don't export to subshells/child scripts
source /root/bin/envsetup.sh

# RCLONE_MONITOR_V2: probes ARCHIVE_SERVER, travel-mode aware, scoped kill.
#
# Connection monitor: poll the liveness IP every ~10s. Consecutive misses
# kill rclone (and this script) so archiveloop can reach
# `connect_usb_drives_to_host` and put the gadget back online instead of
# hanging on a dropped TCP/cloud connection while the user drives away.
# The `--timeout`/`--contimeout` flags below give rclone its own internal
# floor; the monitor is a hard outer bound for cases where rclone's retry
# loop takes too long to surrender.
#
# The probe target is ARCHIVE_SERVER (a pingable IP, 8.8.8.8 by default for
# cloud remotes — see run/archiveloop), NOT $RCLONE_DRIVE: that is rclone's
# remote *name* (e.g. "gdrive"), which is not a hostname and can never
# answer a ping, so probing it killed every archive run within seconds.
#
# Travel Mode (passed fresh by archiveloop as TRAVEL_MODE_ACTIVE) relaxes the
# thresholds for slow, high-latency mobile links, mirroring
# run/rsync_archive/archive-clips.sh. Normal mode keeps the original snappy
# values so "drive away from home" recovery is unchanged.
if [ "${TRAVEL_MODE_ACTIVE:-0}" = "1" ]; then
  MONITOR_MISSES=20            # ~minutes of sustained loss before giving up
  MONITOR_TIMEOUT=20           # must exceed the patient probe below
  export ARCHIVE_PING_TIMEOUT=4
else
  MONITOR_MISSES=5
  MONITOR_TIMEOUT=6
fi

function connectionmonitor {
  while true
  do
    for (( i = 1; i <= MONITOR_MISSES; i++ ))
    do
      if timeout "$MONITOR_TIMEOUT" /root/bin/archive-is-reachable.sh "${ARCHIVE_SERVER:-8.8.8.8}"
      then
        sleep 5
        continue 2
      fi
      sleep 1
    done
    log "connection dead, killing rclone archive"
    # Scoped to this script's own move invocation: a plain `killall rclone`
    # would also take out unrelated rclone processes (the drive-data sync in
    # post-archive-process.sh, an in-flight cloud config backup).
    pkill -f 'rclone --config /root/\.config/rclone/rclone\.conf move' || true
    sleep 2
    pkill -9 -f 'rclone --config /root/\.config/rclone/rclone\.conf move' || true
    kill -9 "$1" || true
    return
  done
}

connectionmonitor $$ &

# Layer-1 (rclone-level) safety nets. The bash monitor is layer-2.
flags=("-L" "--transfers=1" "--timeout=30s" "--contimeout=10s" "--retries=1")
if [[ -v RCLONE_FLAGS ]]
then
  flags+=("${RCLONE_FLAGS[@]}")
fi

while [ -n "${1+x}" ]
do
  # Low I/O + CPU priority so the archive reads never starve the car's
  # dashcam writes on the same disk (see run/rsync_archive/archive-clips.sh
  # for the full rationale; -c2 -n7 not -c3 so progress is guaranteed).
  ionice -c2 -n7 nice -n19 rclone --config /root/.config/rclone/rclone.conf move "${flags[@]}" --files-from "$2" "$1" "$RCLONE_DRIVE:$RCLONE_PATH" >> "$LOG_FILE" 2>&1
  shift 2
done

# Stop the monitor so it doesn't leak past archive completion.
kill %1 || true
RCLONECLIPS_EOF
    [ "$?" = 0 ] || staged=no

    cat > /root/bin/archive-is-reachable.sh.new <<'RCLONEREACH_EOF'
#!/bin/bash -eu

# $1 is a pingable liveness IP (ARCHIVE_SERVER, default 8.8.8.8 for cloud
# remotes). ARCHIVE_PING_TIMEOUT is exported by archive-clips.sh in Travel
# Mode for slow mobile links; default matches the original 1s probe.
ping -q -w "${ARCHIVE_PING_TIMEOUT:-1}" -c 1 "$1" > /dev/null 2>&1
RCLONEREACH_EOF
    [ "$?" = 0 ] || staged=no

    chmod 755 /root/bin/archive-clips.sh.new /root/bin/archive-is-reachable.sh.new 2>/dev/null || true

    if [ "$staged" != yes ] || ! bash -n /root/bin/archive-clips.sh.new 2>/dev/null \
       || ! bash -n /root/bin/archive-is-reachable.sh.new 2>/dev/null; then
        err "rclone-watchdog: staged script failed bash -n (disk full? truncated write?)"
        rm -f /root/bin/archive-clips.sh.new /root/bin/archive-is-reachable.sh.new
        return 1
    fi

    mv /root/bin/archive-clips.sh.new /root/bin/archive-clips.sh
    mv /root/bin/archive-is-reachable.sh.new /root/bin/archive-is-reachable.sh
    log "rclone-watchdog: archive scripts refreshed (probe ARCHIVE_SERVER, scoped kill)"
}

# ── CIFS/NFS archive watchdog: dual-signal, scoped kill ─────────────────
#
# The shipped cifs/nfs archive-clips.sh killed rsync after five
# consecutive failed port probes (~35s). A probe only tests whether a NEW
# TCP connection can be opened; at the edge of WiFi range a loss burst
# blocks fresh SYNs while the established SMB/NFS session keeps
# retransmitting and delivering, so healthy transfers were aborted
# mid-run. The replacement monitor treats "probe up OR file completed" as
# alive, kills after ARCHIVE_STALL_GRACE_SECONDS of neither (60s default,
# 300s absolute ceiling), and scopes the kill to this run's rsync.
# Both variants rsync with --no-o --no-g --no-perms, so shares that reject
# chown (common on SMB NAS accounts) do not fail the archive with exit 23.
# /root/bin scripts are only rewritten at wizard time, so existing
# installs need this refresh; any archive-clips.sh without the
# MOUNTED_ARCHIVE_CLIPS_V2 marker is replaced.
#
# The heredocs below MUST stay byte-identical to
# run/mounted-archive-monitor.sh, run/cifs_archive/archive-clips.sh and
# run/nfs_archive/archive-clips.sh.
apply_mounted_archive_watchdog() {
    local clips=/root/bin/archive-clips.sh
    # Only cifs/nfs installs rsync onto $ARCHIVE_MOUNT; the rsync-ssh
    # (pushes to $RSYNC_SERVER), rclone and none variants keep their own
    # archive-clips.sh untouched.
    if ! grep -q 'ARCHIVE_MOUNT' "$clips" 2>/dev/null \
       || grep -q 'rclone --config' "$clips" 2>/dev/null \
       || grep -q 'RSYNC_SERVER' "$clips" 2>/dev/null; then
        log "mounted-watchdog: not applicable"
        return 0
    fi
    if grep -q 'MOUNTED_ARCHIVE_CLIPS_V2' "$clips" 2>/dev/null \
       && grep -q 'MOUNTED_ARCHIVE_MONITOR_V1' /root/bin/mounted-archive-monitor.sh 2>/dev/null; then
        log "mounted-watchdog: already patched"
        return 0
    fi

    # Current scripts name their variant on a MOUNTED_ARCHIVE_VARIANT line.
    # Scripts without it carry --no-o --no-g only in the NFS variant.
    local variant
    variant=$(sed -nE 's/^# MOUNTED_ARCHIVE_VARIANT=(cifs|nfs)$/\1/p' "$clips" 2>/dev/null | head -n 1)
    if [ -z "$variant" ]; then
        variant=cifs
        grep -q -- '--no-o --no-g' "$clips" 2>/dev/null && variant=nfs
    fi

    with_root_rw _mounted_archive_watchdog_write
}

# The part of the patch above that writes; shares its variables.
_mounted_archive_watchdog_write() {
    # Staged + atomic rename, monitor first: archive-clips.sh sources it
    # by absolute path, so the helper must be live before the script that
    # needs it.
    # "staged": every byte was written. An empty script, or one cut off between
    # two commands, passes bash -n.
    local staged=yes
    cat > /root/bin/mounted-archive-monitor.sh.new <<'MOUNTEDMON_EOF'
#!/bin/bash -eu

# MOUNTED_ARCHIVE_MONITOR_V1: dual-signal connection monitor for mounted
# (CIFS/NFS) clip archiving. Sourced by archive-clips.sh.
#
# The previous monitor killed rsync after five consecutive failed port
# probes (~35s). A probe only tests whether a NEW TCP connection can be
# opened; at the edge of WiFi range a loss burst blocks fresh SYNs while
# the established SMB/NFS session keeps retransmitting and delivering, so
# transfers that would have completed were aborted mid-run.
#
# Liveness is now either signal:
#   - a successful reachability probe, or
#   - a new completed-file record in rsync's --log-file. The rsync
#     invocation must pass a --log-file-format containing %b: a
#     transfer-statistic escape makes rsync log at the END of each file's
#     transfer, where the default format logs before it. Received regular
#     files itemize as ">f"; pre-transfer names, vanished-file warnings
#     and directory records never match.
#
# Kill when both signals have been absent for ARCHIVE_STALL_GRACE_SECONDS
# (default 60, 180 under Travel Mode, clamped 30-240), or unconditionally
# after 300s of continuous probe failure: writes into a dead CIFS mount
# can complete into page cache for a while, so completed-file records can
# lag reality — the ceiling bounds a real drive-away so archiveloop gets
# the gadget back to normal housekeeping.
#
# The kill is scoped to this run's rsync via its unique --log-file path;
# `killall rsync` would also take out an unrelated music or media sync.
#
# MOUNTED_ARCHIVE_LINK_SWITCH: with the live Wi-Fi backup ("Both"), a move
# of the traffic to the other Wi-Fi adapter is noted in
# /run/sentryusb_wifi_live.switched (`<epoch> <from> <to> <down|up>`). A
# move away from a link that failed (`down`, also an old line without the
# field) leaves the share's connection on its old source address, dead
# until CIFS notices, so once such a move happened during this run (from
# $2, the copy's start, when given) and no file has completed for
# ARCHIVE_SWITCH_STALL_SECONDS (20) since, only rsync is stopped (not the
# script): archive-clips.sh then reconnects the share and copies again. A
# move back from a link that still works (`up`) is ignored: a connection on
# it keeps working through its per-address route. A run cut this way is
# marked in /tmp/archive-link-switch-cut for archiveloop (retry soon, no
# failure notice); the CIFS archive-clips.sh decides that itself.

MONITOR_RSYNC_LOG=/tmp/archive-rsync-cmd.log

# The epoch of the last Wi-Fi link move away from a failed link; fails when
# there was none.
function mounted_link_switch_time {
  local at='' state=''
  read -r at _ _ state 2>/dev/null < "${WIFI_LIVE_SWITCHED_FILE:-/run/sentryusb_wifi_live.switched}" || return 1
  [[ $at =~ ^[0-9]+$ ]] || return 1
  [ "$state" != up ] || return 1
  printf '%s\n' "$at"
}

# A Wi-Fi link move at or after $1 (epoch seconds).
function mounted_link_switched_since {
  local at
  at=$(mounted_link_switch_time) || return 1
  [ "$at" -ge "$1" ]
}

function connectionmonitor {
  local grace
  local -r hard_cap=300
  if [ "${TRAVEL_MODE_ACTIVE:-0}" = "1" ]
  then
    grace="${ARCHIVE_STALL_GRACE_SECONDS:-180}"
  else
    grace="${ARCHIVE_STALL_GRACE_SECONDS:-60}"
  fi
  case "$grace" in
    ''|*[!0-9]*) grace=60 ;;
  esac
  if [ "$grace" -lt 30 ]; then grace=30; fi
  if [ "$grace" -gt 240 ]; then grace=240; fi

  local now probe_down stalled
  local probe_failed_since=0
  local completed prev_completed=0
  local last_progress started switch_at switch_seen='' switch_grace
  last_progress=$(date +%s)
  started=$last_progress
  if [[ ${2:-} =~ ^[0-9]+$ ]] && [ "$2" -le "$started" ]; then started=$2; fi
  switch_grace="${ARCHIVE_SWITCH_STALL_SECONDS:-20}"
  case "$switch_grace" in
    ''|*[!0-9]*) switch_grace=20 ;;
  esac

  while true
  do
    if timeout 6 /root/bin/archive-is-reachable.sh "$ARCHIVE_SERVER"
    then
      probe_failed_since=0
    elif [ "$probe_failed_since" = 0 ]
    then
      probe_failed_since=$(date +%s)
    fi

    completed=$(grep -c ' >f' "$MONITOR_RSYNC_LOG" 2>/dev/null || true)
    completed="${completed:-0}"
    if [ "$completed" != "$prev_completed" ]
    then
      # != rather than -gt: archive-clips.sh truncates the log per run, so
      # a shrinking count is a fresh run, not a stall.
      prev_completed=$completed
      last_progress=$(date +%s)
    fi

    if switch_at=$(mounted_link_switch_time) && [ "$switch_at" -ge "$started" ] && [ "$switch_at" != "$switch_seen" ]
    then
      now=$(date +%s)
      if [ $(( now - switch_at )) -ge "$switch_grace" ] && [ $(( now - last_progress )) -ge "$switch_grace" ]
      then
        switch_seen=$switch_at
        log "Wi-Fi link switched and no file completed for $(( now - last_progress ))s; stopping rsync so the share reconnects"
        touch /tmp/archive-link-switch-cut 2>/dev/null || true
        pkill -f 'rsync .*--log-file=/tmp/archive-rsync-cmd\.log' || true
        sleep 2
        pkill -9 -f 'rsync .*--log-file=/tmp/archive-rsync-cmd\.log' || true
        last_progress=$(date +%s)
      fi
    fi

    if [ "$probe_failed_since" != 0 ]
    then
      now=$(date +%s)
      probe_down=$(( now - probe_failed_since ))
      stalled=$(( now - last_progress ))
      if [ "$probe_down" -ge "$hard_cap" ] || { [ "$probe_down" -ge "$grace" ] && [ "$stalled" -ge "$grace" ]; }
      then
        log "connection dead (probes failing ${probe_down}s, no completed file for ${stalled}s), killing archive-clips"
        if mounted_link_switched_since "$started"; then touch /tmp/archive-link-switch-cut 2>/dev/null || true; fi
        # TERM first: rsync may still delete already-archived source files.
        pkill -f 'rsync .*--log-file=/tmp/archive-rsync-cmd\.log' || true
        sleep 2
        pkill -9 -f 'rsync .*--log-file=/tmp/archive-rsync-cmd\.log' || true
        kill -9 "$1" || true
        return
      fi
    fi
    sleep 5
  done
}
MOUNTEDMON_EOF
    [ "$?" = 0 ] || staged=no

    if [ "$variant" = nfs ]; then
        cat > "$clips.new" <<'NFSCLIPS_EOF'
#!/bin/bash -eu

# MOUNTED_ARCHIVE_VARIANT=nfs
# MOUNTED_ARCHIVE_CLIPS_V2: rsync leaves owner, group and permissions to
# the share (--no-o --no-g --no-perms), so the share account only needs
# to create, write, rename and delete files.

# MOUNTED_ARCHIVE_MONITOR_V1: the connection watchdog lives in
# mounted-archive-monitor.sh (shared with the CIFS variant) and only kills
# rsync when probes fail AND no file has completed for a grace window —
# probe-only monitoring aborted healthy transfers on lossy WiFi links.
source /root/bin/mounted-archive-monitor.sh

# Truncate before the monitor starts: a stale log from the previous run
# would seed the monitor's completed-file counter with the old total.
rm -f /tmp/archive-rsync-cmd.log /tmp/archive-error.log

connectionmonitor $$ &

# rsync's temp files may be left behind if the connection is lost,
# but rsync doesn't clean these up on subsequent runs. Putting
# them in a temp dir allows them to be easily cleaned up.
rsynctmp=".sentryusbtmp"
rm -rf "$ARCHIVE_MOUNT/${rsynctmp:?}" || true
mkdir -p "$ARCHIVE_MOUNT/$rsynctmp"

while [ -n "${1+x}" ]
do
  # Clips on both drives (removable USB drive): a first pass copies from both
  # at once; the pass below copies whatever it left, as always.
  if [ -r /root/bin/archive-two-drives.sh ]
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
  if ! (ionice -c2 -n7 nice -n19 rsync -avhRL --no-o --no-g --remove-source-files --temp-dir="$rsynctmp" --no-perms --omit-dir-times --stats \
        --log-file=/tmp/archive-rsync-cmd.log --log-file-format='%i %b %n%L' --ignore-missing-args \
        --files-from="$2" "$1/" "$ARCHIVE_MOUNT" &> /tmp/rsynclog || [[ "$?" = "24" ]] )
  then
    cat /tmp/archive-rsync-cmd.log /tmp/rsynclog > /tmp/archive-error.log
    exit 1
  fi

  shift 2
done

rm -rf "$ARCHIVE_MOUNT/${rsynctmp:?}" || true

kill %1 || true
NFSCLIPS_EOF
        [ "$?" = 0 ] || staged=no
    else
        cat > "$clips.new" <<'CIFSCLIPS_EOF'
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
CIFSCLIPS_EOF
        [ "$?" = 0 ] || staged=no
    fi

    chmod 755 /root/bin/mounted-archive-monitor.sh.new "$clips.new" 2>/dev/null || true

    if [ "$staged" != yes ] || ! bash -n /root/bin/mounted-archive-monitor.sh.new 2>/dev/null \
       || ! bash -n "$clips.new" 2>/dev/null \
       || ! grep -q 'MOUNTED_ARCHIVE_MONITOR_V1' /root/bin/mounted-archive-monitor.sh.new \
       || ! grep -qx "# MOUNTED_ARCHIVE_VARIANT=$variant" "$clips.new" \
       || ! grep -q 'MOUNTED_ARCHIVE_CLIPS_V2' "$clips.new"; then
        err "mounted-watchdog: staged script failed verification (disk full? truncated write?)"
        rm -f /root/bin/mounted-archive-monitor.sh.new "$clips.new"
        return 1
    fi

    mv /root/bin/mounted-archive-monitor.sh.new /root/bin/mounted-archive-monitor.sh
    mv "$clips.new" "$clips"
    log "mounted-watchdog: $variant archive-clips.sh refreshed (dual-signal monitor, scoped kill, share-assigned ownership)"
}

# ── Rock 4C+ WiFi NVRAM: remove the TX-collapsing AP6256 relink ──────────
# The old 4C+ installer symlinked the board WiFi NVRAM to nvram_ap6256.txt,
# which collapses TX to ~6 Mbit/s (sole TX-power source, no txcap_blob).
# Remove it → driver falls back to the generic brcmfmac43455-sdio.txt. Heals
# existing boxes on OTA (reboots on completion). BT coexistence is the .hcd
# patch, not this.
apply_4cplus_wifi_nvram_fix() {
    is_rock_4cplus || return 0
    local brcm=/lib/firmware/brcm
    local link="$brcm/brcmfmac43455-sdio.radxa,rock-4c-plus.txt"
    # Only our exact relink (symlink -> nvram_ap6256.txt); leave anything else alone.
    [ -L "$link" ] || { log "4c+ wifi nvram: no board relink — generic in use"; return 0; }
    if [ "$(basename "$(readlink "$link")")" != "nvram_ap6256.txt" ]; then
        log "4c+ wifi nvram: board .txt not the AP6256 relink — leaving as-is"
        return 0
    fi
    if with_root_rw rm -f "$link" 2>/dev/null; then
        log "4c+ wifi nvram: removed AP6256 relink → generic fallback (REBOOT to apply)"
    else
        err "4c+ wifi nvram: could not remove $link (read-only fs? check remountfs_rw)"
    fi
}


# ── Snapshot eviction/slot-order fixes (all boards) ─────────────────────
#
# Snapshot slot names are NOT time-monotonic in the field: a reflash can
# leave a stale high-numbered snapshot above a freshly restarted sequence
# (real device: snap-000414 from Jul 9 sitting over snap-000413 from
# Aug 8, numbering restarted at snap-000000 beneath it). Two legacy-bash
# consequences fixed here for installs that still run the FULL scripts:
#   - manage_free_space.sh picked the "oldest" snapshot by NAME
#     (`sort | head -1`) and could evict newer footage while sparing the
#     genuinely oldest snapshot;
#   - make_snapshot.sh derived its next slot from snap.bin paths, so a
#     tree with dirs but no snap.bin restarts numbering at 0.
# Modern installs have thin wrappers calling `sentryusb space manage` /
# `sentryusb snapshot make`; the Rust binary carries these fixes there,
# and the wrappers are deliberately left untouched.

# Replace the mtime-ordered candidate block of a manage_free_space.sh that
# already has the clock-rollback guard with the clip-time-ordered block.
# The old block (from its "# Candidates =" comment through the closing
# paren of `candidates=$(`) is byte-identical in every such body; the new
# one must stay identical to run/manage_free_space.sh and the MFS_EOF body
# above (test/manage-free-space-age.test.sh checks all three).
apply_clip_time_age_block() {
    local f=$1 block="$1.cta_block"
    local start='    # Candidates = snapshot dirs that actually hold a snap.bin, ordered by'
    if [ "$(grep -cxF -- "$start" "$f")" != 1 ] ||
       [ "$(grep -cxF -- "      LC_ALL=C sort -t \$'\\t' -k1,1n -k2,2" "$f")" != 1 ]; then
        warn "eviction-by-age: unrecognised candidate block in $f — leaving untouched"
        return 0
    fi
    with_root_rw _clip_time_age_write
}

# The part of the patch above that writes; shares its variables.
_clip_time_age_write() {
    # "staged": every byte was written. An empty script, or one cut off between
    # two commands, passes bash -n.
    local staged=yes
    cat > "$block" <<'CTA_EOF'
    # Candidates = snapshot dirs that actually hold a snap.bin, oldest
    # first. CLIP_TIME_AGE: age is the newest clip timestamp in the
    # snapshot's TOC (Tesla names clips YYYY-MM-DD_HH-MM-SS-<cam>.mp4 from
    # the car's GPS-synced clock); the snap.bin mtime is only a fallback
    # for a snapshot with no TOC or no dated clip. The mtime is the PI's
    # clock: no battery-backed RTC, and timesyncloop only corrects it when
    # an NTP server is reachable. On a drive away from Wi-Fi the clock
    # restarts from a stale value, so that day's snapshots were stamped
    # OLDER than ones taken at home days before, and eviction deleted the
    # current day's footage first. Slot numbers are not used for age
    # either (a reflash can leave a stale high slot above a restarted
    # sequence). Name is the tie-break. The same list feeds the "fewer
    # than two" guard so the count and the pick can't disagree.
    # Mirrors list_snapshots_by_age() in crates/usb_gadget/src/snapshot.rs.
    local candidates
    # `-regex` (not just snap-*) so a scratch dir like snap-backup/ is
    # never a deletion candidate — matches the numeric-only rule the
    # Rust scanners use.
    candidates=$(
      LC_ALL=C find /backingfiles/snapshots \
        -mindepth 2 -maxdepth 2 -type f \
        -regextype posix-extended -regex '/backingfiles/snapshots/snap-[0-9]+/snap\.bin' \
        -printf '%T@\t%h\n' 2>/dev/null |
      while IFS=$'\t' read -r mtime dir
      do
        stamp=$(LC_ALL=C grep -oE \
                  '20(1[5-9]|[2-9][0-9])-[01][0-9]-[0-3][0-9]_[0-2][0-9]-[0-5][0-9]-[0-6][0-9]' \
                  "$dir/snap.bin.toc" 2>/dev/null | LC_ALL=C sort | tail -1)
        age=""
        if [ -n "$stamp" ]
        then
          age=$(date -u -d "${stamp:0:10} ${stamp:11:2}:${stamp:14:2}:${stamp:17:2}" +%s 2>/dev/null) || age=""
        fi
        printf '%s\t%s\n' "${age:-${mtime%.*}}" "$dir"
      done |
      LC_ALL=C sort -t $'\t' -k1,1n -k2,2
    )
CTA_EOF
    [ "$?" = 0 ] || staged=no
    awk -v start="$start" -v blockfile="$block" '
      skipping == 0 && $0 == start {
        while ((getline l < blockfile) > 0) print l
        skipping = 1
        next
      }
      skipping == 1 {
        if ($0 == "    )") skipping = 2
        next
      }
      { print }
      END { if (skipping != 2) exit 3 }
    ' "$f" > "$f.new"
    local rc=$?
    rm -f "$block"
    sed -i 's/(oldest by snap\.bin mtime)"/(oldest by footage time)"/' "$f.new" 2>/dev/null || true
    if [ "$staged" != yes ] || [ "$rc" != 0 ] || ! grep -q 'CLIP_TIME_AGE' "$f.new" || ! bash -n "$f.new" 2>/dev/null; then
        err "eviction-by-age: clip-time block swap failed verification — $f left as-is"
        rm -f "$f.new"
        return 1
    fi
    chmod --reference="$f" "$f.new" 2>/dev/null || chmod 755 "$f.new"
    if ! mv "$f.new" "$f"; then
        err "eviction-by-age: rename failed (read-only fs? disk full?) — $f left as-is"
        rm -f "$f.new"
        return 1
    fi
    log "eviction-by-age: switched $f to clip-time (car clock) eviction order"
}

apply_snapshot_eviction_by_age() {
    local f=/root/bin/manage_free_space.sh
    [ -f "$f" ] || { warn "eviction-by-age: $f missing — skipping"; return 0; }
    if grep -q 'sentryusb space manage' "$f"; then
        log "eviction-by-age: thin Rust wrapper — binary carries the fix"
        return 0
    fi
    # Marker must name the CURRENT body, not just "some mtime patch".
    # Each earlier shipped version lacked a later data-loss fix (first the
    # clock-rollback guard, then clip-time ordering), so key on text
    # unique to the newest body.
    if grep -q 'CLIP_TIME_AGE' "$f"; then
        log "eviction-by-age: already patched (current version)"
        return 0
    fi
    # Bodies with the clock-rollback guard (this patch's previous output,
    # and the v3.20.x full script that also carries the inode policy)
    # order candidates by snap.bin mtime — the Pi clock, which is stale on
    # any drive without NTP, so today's snapshots looked oldest and were
    # deleted first. Swap ONLY that byte-stable candidate block in place:
    # a whole-file replace would drop the inode policy from v3.20.x.
    if grep -q 'HIGHEST-numbered snapshot' "$f"; then
        apply_clip_time_age_block "$f"
        return
    fi
    # Two accepted inputs: the ORIGINAL legacy body, or the earlier
    # mtime-only patched body (needs upgrading to add the clock guard).
    # Both are byte-stable shipped artifacts, so a whole-file replace is
    # safe; anything else is a local fork and is left alone.
    if grep -qF "oldest=\$(find /backingfiles/snapshots -maxdepth 1 -name 'snap-*' | sort | head -1)" "$f"; then
        log "eviction-by-age: upgrading original legacy body"
    elif grep -q 'oldest by snap.bin mtime' "$f"; then
        log "eviction-by-age: upgrading earlier mtime-only patch to add the clock-rollback guard"
    else
        warn "eviction-by-age: unknown local variant of $f — leaving untouched"
        return 0
    fi
    with_root_rw _snapshot_eviction_write
}

# The part of the patch above that writes; shares its variables.
_snapshot_eviction_write() {
    # Whole-file staged replace (this script was byte-stable since the
    # port, so the fingerprint above proves we know exactly what we are
    # replacing). Atomic rename so archiveloop can never see a torn file.
    # "staged": every byte was written. An empty script, or one cut off between
    # two commands, passes bash -n.
    local staged=yes
    cat > "$f.new" <<'MFS_EOF'
#!/bin/bash -eu

if [ "${BASH_SOURCE[0]}" != "$0" ]
then
  echo "${BASH_SOURCE[0]} must be executed, not sourced"
  return 1 # shouldn't use exit when sourced
fi

if [ "${FLOCKED:-}" != "$0" ]
then
  mkdir -p /backingfiles/snapshots
  if FLOCKED="$0" flock -E 99 /backingfiles/snapshots "$0" "$@" || case "$?" in
  99) echo "failed to lock snapshots dir"
      exit 99
      ;;
  *)  exit $?
      ;;
  esac
  then
    # success
    exit 0
  fi
fi

# archiveloop exports its own `log` to children (export -f log), so the
# normal path inherits it. A HAND invocation does not, and every log
# call would then abort the script under `set -e` — right before the
# delete, so a troubleshooting operator got `log: command not found` and
# no cleanup. Define a stdout fallback only when nothing was inherited.
if ! declare -F log > /dev/null 2>&1
then
  function log () {
    echo "$( date ):" "$@"
  }
fi

function manage_free_space {
  # Try to make free space equal to 10 GB plus three percent of the total
  # available space. This should be enough to hold the next hour of
  # recordings without completely filling up the filesystem.
  # todo: this could be put in a background task and with a lower free
  # space requirement, to delete old snapshots just before running out
  # of space and thus make better use of space
  local reserve="$1"
  while true
  do
    local freespace
    freespace=$(eval "$(stat --file-system --format="echo \$((%f*%S))" /backingfiles/cam_disk.bin)")
    if [ "$freespace" -gt "$reserve" ]
    then
      exit 0
    fi
    # Candidates = snapshot dirs that actually hold a snap.bin, oldest
    # first. CLIP_TIME_AGE: age is the newest clip timestamp in the
    # snapshot's TOC (Tesla names clips YYYY-MM-DD_HH-MM-SS-<cam>.mp4 from
    # the car's GPS-synced clock); the snap.bin mtime is only a fallback
    # for a snapshot with no TOC or no dated clip. The mtime is the PI's
    # clock: no battery-backed RTC, and timesyncloop only corrects it when
    # an NTP server is reachable. On a drive away from Wi-Fi the clock
    # restarts from a stale value, so that day's snapshots were stamped
    # OLDER than ones taken at home days before, and eviction deleted the
    # current day's footage first. Slot numbers are not used for age
    # either (a reflash can leave a stale high slot above a restarted
    # sequence). Name is the tie-break. The same list feeds the "fewer
    # than two" guard so the count and the pick can't disagree.
    # Mirrors list_snapshots_by_age() in crates/usb_gadget/src/snapshot.rs.
    local candidates
    # `-regex` (not just snap-*) so a scratch dir like snap-backup/ is
    # never a deletion candidate — matches the numeric-only rule the
    # Rust scanners use.
    candidates=$(
      LC_ALL=C find /backingfiles/snapshots \
        -mindepth 2 -maxdepth 2 -type f \
        -regextype posix-extended -regex '/backingfiles/snapshots/snap-[0-9]+/snap\.bin' \
        -printf '%T@\t%h\n' 2>/dev/null |
      while IFS=$'\t' read -r mtime dir
      do
        stamp=$(LC_ALL=C grep -oE \
                  '20(1[5-9]|[2-9][0-9])-[01][0-9]-[0-3][0-9]_[0-2][0-9]-[0-5][0-9]-[0-6][0-9]' \
                  "$dir/snap.bin.toc" 2>/dev/null | LC_ALL=C sort | tail -1)
        age=""
        if [ -n "$stamp" ]
        then
          age=$(date -u -d "${stamp:0:10} ${stamp:11:2}:${stamp:14:2}:${stamp:17:2}" +%s 2>/dev/null) || age=""
        fi
        printf '%s\t%s\n' "${age:-${mtime%.*}}" "$dir"
      done |
      LC_ALL=C sort -t $'\t' -k1,1n -k2,2
    )
    if [ -z "$candidates" ]
    then
      log "Warning: low space for new snapshots, but no snapshots exist."
      log "Please use a larger storage medium or reduce CAM_SIZE"
      exit 1
    fi
    # if there's only one snapshot then we likely just took it, so don't immediately delete it
    if [ "$(printf '%s\n' "$candidates" | wc -l)" -lt 2 ]
    then
      # there's only one snapshot and yet we're low on space
      log "Warning: low space for new snapshots, but only one snapshot exists."
      log "Please use a larger storage medium or reduce CAM_SIZE"
      exit 1
    fi

    # Never delete the HIGHEST-numbered snapshot, even if its mtime says
    # it is the oldest. This board usually has no battery-backed RTC and
    # archiveloop starts freespacemanager BEFORE timesyncloop, so a boot
    # can run eviction while the clock still holds a fake-hwclock time in
    # the past — the snapshot just taken then sorts as oldest and would
    # be the first deleted. Slot numbers are allocated monotonically, so
    # the highest number is the most recent creation whatever the clock
    # said. Mirrors `releasable()` in crates/usb_gadget/src/space.rs.
    # Withhold BOTH the highest-numbered slot and the newest-by-mtime,
    # matching releasable() in space.rs. (Protecting only the highest
    # would still let a long low-space run delete the mtime-newest.)
    local highest newest
    highest=$(printf '%s\n' "$candidates" | cut -f2- | sed 's#.*/##' \
              | grep -E '^snap-[0-9]+$' | LC_ALL=C sort | tail -1)
    newest=$(printf '%s\n' "$candidates" | tail -1 | cut -f2- | sed 's#.*/##')
    oldest=$(printf '%s\n' "$candidates" | cut -f2- \
             | grep -v "/${highest}\$" | grep -v "/${newest}\$" | head -1)
    if [ -z "$oldest" ]
    then
      log "unable to select oldest snapshot (only protected snapshots remain)"
      exit 1
    fi
    log "low space, deleting $oldest (oldest by footage time)"
    /root/bin/release_snapshot.sh "$oldest"
    rm -rf "$oldest"
  done
}

# Normally called by archiveloop's freespacemanager with "10G + 3% of
# total space". When invoked by hand with no argument, compute the SAME
# policy rather than falling back to a flat 20G: a size-blind default is
# harsher than the real policy on small drives and far weaker on
# multi-TB ones, which is exactly the vintage-dependent divergence this
# shares with crates/usb_gadget/src/space.rs (default_reserve_bytes).
reserve="${1:-}"
if [ -z "$reserve" ]
then
  reserve=$(eval "$(stat --file-system --format="echo \$((10737418240 + %b*%S/33))" /backingfiles/cam_disk.bin)")
fi
manage_free_space "$reserve"
MFS_EOF
    [ "$?" = 0 ] || staged=no
    if [ "$staged" != yes ] || ! bash -n "$f.new" 2>/dev/null; then
        err "eviction-by-age: staged replacement failed verification (disk full?) — aborting"
        rm -f "$f.new"
        return 1
    fi
    chmod --reference="$f" "$f.new" 2>/dev/null || chmod 755 "$f.new"
    if ! mv "$f.new" "$f"; then
        err "eviction-by-age: rename failed (read-only fs? disk full?) — $f left as-is"
        rm -f "$f.new"
        return 1
    fi
    log "eviction-by-age: replaced legacy manage_free_space.sh (mtime-ordered eviction)"
}

apply_snapshot_slot_pick_hardening() {
    local f=/root/bin/make_snapshot.sh
    [ -f "$f" ] || { warn "slot-pick: $f missing — skipping"; return 0; }
    if grep -q 'sentryusb snapshot make' "$f"; then
        log "slot-pick: thin Rust wrapper — binary carries the fix"
        return 0
    fi
    if grep -q 'slot pick: picker=bash' "$f"; then
        log "slot-pick: already patched"
        return 0
    fi
    # The picker block is byte-stable since the original port even though
    # the rest of make_snapshot.sh has drifted across releases; anchor on
    # its first and last lines and replace just that block.
    if ! grep -qF 'oldnum=$(find /backingfiles/snapshots/snap-* -maxdepth 1 -name snap.bin | sort | tail -1' "$f"; then
        warn "slot-pick: unknown local variant of $f — leaving untouched"
        return 0
    fi
    with_root_rw _snapshot_slot_pick_write
}

# The part of the patch above that writes; shares its variables.
_snapshot_slot_pick_write() {
    local result
    result="$(python3 - "$f" 2>&1 <<'SLOT_PYEOF'
import sys
p = sys.argv[1]; s = open(p).read()
a = s.find("  local oldnum=-1")
b = s.find("  newsnapdir=/backingfiles/snapshots/snap-", a)
if a < 0 or b <= a:
    print("anchor-not-found"); raise SystemExit
new = """  # Highest slot from snapshot DIRECTORY names, not snap.bin presence
  # (slot pick hardening — see run/make_snapshot.sh in the repo).
  local oldnum=-1
  local newnum=0
  local maxdir
  maxdir=$(LC_ALL=C find /backingfiles/snapshots -mindepth 1 -maxdepth 1 \
             -type d -name 'snap-*' 2>/dev/null |
           grep -E '/snap-[0-9]+$' | LC_ALL=C sort | tail -1)
  if [ -n "$maxdir" ]
  then
    oldnum=$(basename "$maxdir" | tr -c -d '[:digit:]' | sed 's/^0*//')
    oldnum=${oldnum:-0}
    newnum=$((oldnum + 1))
  fi
  local oldname
  local newsnapdir
  oldname=/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/snap.bin

  # check that the previous snapshot is complete (TOC AND bin present)
  if [ "$oldnum" != "-1" ] && { [ ! -e "${oldname}.toc" ] || [ ! -e "$oldname" ]; }
  then
    if grep -q "/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/" /proc/mounts 2>/dev/null || \
       grep -q "/tmp/snapshots/snap-$(printf "%06d" "$oldnum")" /proc/mounts 2>/dev/null
    then
      log "previous snapshot snap-$(printf "%06d" "$oldnum") incomplete but mounted — appending instead of reusing"
      oldnum=$((oldnum - 1))
      oldname=/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/snap.bin
    else
      log "previous snapshot was incomplete, deleting"
      rm -rf "$(dirname "$oldname")"
      newnum=$((oldnum))
      oldnum=$((oldnum - 1))
      oldname=/backingfiles/snapshots/snap-$(printf "%06d" "$oldnum")/snap.bin
    fi
  fi
  log "slot pick: picker=bash max_seen=${maxdir:-none} prev=$oldnum next=$newnum"

"""
staged = p + ".new"
open(staged, "w").write(s[:a] + new + s[b:])
print("staged")
SLOT_PYEOF
)" || result="python-error"

    if [ "$result" != "staged" ] || [ ! -f "$f.new" ]; then
        err "slot-pick: staging failed ($result) — leaving $f untouched"
        rm -f "$f.new"
        return 1
    fi
    if ! bash -n "$f.new" 2>/dev/null || ! grep -q 'slot pick: picker=bash' "$f.new"; then
        err "slot-pick: staged file failed verification — aborting"
        rm -f "$f.new"
        return 1
    fi
    chmod --reference="$f" "$f.new" 2>/dev/null || chmod 755 "$f.new"
    if ! mv "$f.new" "$f"; then
        err "slot-pick: rename failed (read-only fs? disk full?) — $f left as-is"
        rm -f "$f.new"
        return 1
    fi
    log "slot-pick: patched legacy make_snapshot.sh picker (dir-name max + mounted guard)"
}

# Counts patches that FAILED to apply (as opposed to correctly skipping).
# The runner deliberately has no `set -e` — one broken patch must not stop
# the rest from applying — so without an explicit tally a failed write or
# rename is invisible and the OTA caller records "patches re-applied
# successfully". Every patch function returns 0 for "applied" AND for
# "legitimately not applicable" (wrong board, thin wrapper, already
# patched, file absent); a non-zero return means a REAL failure.
PATCH_FAILURES=0

# Run one patch function, tallying a hard failure without aborting the
# rest of the run.
run_patch() {
    local fn="$1"
    if ! "$fn"; then
        PATCH_FAILURES=$((PATCH_FAILURES + 1))
        err "$fn: FAILED"
    fi
}

# ── MALLOC_ARENA_MAX on the server unit (all boards) ────────────────────
#
# main.rs' periodic malloc_trim assumes the unit caps glibc at two malloc
# arenas; fresh installs get the Environment line from setup-sentryusb,
# but units written by older setups never had it — glibc then defaults to
# 8 * cores arenas, whose free lists hold RSS after clip-ingest bursts on
# exactly the low-RAM boards that can least afford it.
# ── Inode-reserve cap (v3.20.9 hotfix) ────────────────────────────────
#
# v3.20.0-v3.20.8 asked eviction to keep max(20000, table/20) inodes free
# on /mutable. Single-disk installs size that table from the data area
# (backingfiles_sectors/20000), so a 128GB card has ~11.8k inodes TOTAL
# and the target is unreachable: cleanup deleted every releasable
# snapshot and then failed on a 60-second loop forever. Two users lost
# 23 and 45 snapshots of footage.
#
# The binary carries the fix for thin Rust wrappers, and the post-boot
# migration eventually refreshes /root/bin from the repo tarball, but
# migration is asynchronous and network-dependent: the device would boot
# once more running the OLD full-bash scripts and could destroy whatever
# snapshots remain within seconds. This patch runs BEFORE that reboot.
#
# Surgical, not a whole-file replace: insert the cap right after the
# floor in each installed script. Idempotent via the cap marker, and the
# result is syntax-checked before it is allowed to replace the original.
apply_inode_reserve_cap() {
    local patched=0 failed=0 f awk_rc
    for f in /root/bin/manage_free_space.sh /root/bin/archiveloop; do
        [ -f "$f" ] || continue
        if grep -q 'sentryusb space manage' "$f"; then
            log "inode-reserve-cap: $f is a thin Rust wrapper — binary carries the fix"
            continue
        fi
        if grep -q 'INODE_RESERVE_CAP_APPLIED' "$f"; then
            log "inode-reserve-cap: $f already patched"
            continue
        fi
        # Only the shipped v3.20.x shape is recognised; anything else is
        # a local fork and is left strictly alone.
        if ! grep -qE '^[[:space:]]*ireserve=20000$' "$f"; then
            log "inode-reserve-cap: $f has no v3.20.x inode floor — nothing to do"
            continue
        fi
        if with_root_rw _inode_reserve_cap_write; then
            patched=1
        else
            failed=1
        fi
    done
    if [ "$patched" = "1" ]; then
        # The running archiveloop still holds the old floor in memory; the
        # patched manage_free_space.sh it shells out to now exits cleanly,
        # so no snapshot can be deleted for inode pressure either way.
        log "inode-reserve-cap: installed scripts now cap the inode reserve"
    fi
    [ "$failed" = "0" ]
}

# Writes the cap into one script ($f); shares the variables above.
_inode_reserve_cap_write() {
    # After the line that closes the floor's `fi`, add the cap. awk
    # keeps indentation consistent with the surrounding block.
    awk '
      BEGIN { done = 0 }
      {
        print
        if (!done && $0 ~ /^[[:space:]]*ireserve=20000$/) {
          floor_indent = $0; sub(/[^ ].*$/, "", floor_indent)
          base = substr(floor_indent, 1, length(floor_indent) - 2)
          getline nextline
          print nextline                       # the closing fi
          print base "# INODE_RESERVE_CAP_APPLIED: the floor above can exceed the"
          print base "# whole inode table on single-disk installs (~11.8k), making"
          print base "# the target unreachable and draining the snapshot store."
          print base "if [ \"$" TOTVAR "\" -gt 0 ] && [ \"$ireserve\" -gt $((" TOTVAR " / 4)) ]"
          print base "then"
          print base "  ireserve=$((" TOTVAR " / 4))"
          print base "fi"
          print base "if [ \"$ireserve\" -ge \"$" TOTVAR "\" ]"
          print base "then"
          print base "  ireserve=0"
          print base "fi"
          done = 1
        }
      }
    ' TOTVAR="$(basename "$f" | grep -q archiveloop && echo imutable || echo itotal)" "$f" > "$f.new"
    awk_rc=$?
    # Every step is checked: this patch exists to stop active data
    # loss, so reporting success while the destructive legacy manager
    # is still installed is the one outcome we must never produce.
    # A failure here returns nonzero so run_patch counts it and the
    # updater surfaces it, rather than rebooting on a false success.
    if [ "$awk_rc" -ne 0 ]; then
        rm -f "$f.new"
        warn "inode-reserve-cap: awk failed (rc=$awk_rc) on $f — left untouched"
        return 1
    fi
    if ! bash -n "$f.new" 2>/dev/null || ! grep -q 'INODE_RESERVE_CAP_APPLIED' "$f.new"; then
        rm -f "$f.new"
        warn "inode-reserve-cap: generated $f failed verification — left untouched"
        return 1
    fi
    chmod --reference="$f" "$f.new" 2>/dev/null || chmod +x "$f.new"
    if ! mv "$f.new" "$f"; then
        rm -f "$f.new"
        warn "inode-reserve-cap: could not replace $f — left untouched"
        return 1
    fi
    log "inode-reserve-cap: patched $f"
}

apply_malloc_arena_cap() {
    local unit=/etc/systemd/system/sentryusb.service
    [ -f "$unit" ] || { log "malloc-arena: no server unit — skipping"; return 0; }
    if grep -q '^Environment=MALLOC_ARENA_MAX=' "$unit"; then
        log "malloc-arena: already set"
        return 0
    fi
    if with_root_rw sed -i '/^\[Service\]/a Environment=MALLOC_ARENA_MAX=2' "$unit"; then
        systemctl daemon-reload 2>/dev/null || true
        # Takes effect on the service's next restart — the OTA flow
        # restarts it right after this script anyway.
        log "malloc-arena: MALLOC_ARENA_MAX=2 added to $unit"
    else
        err "malloc-arena: failed to edit $unit"
        return 1
    fi
}

# The updater has already swapped the binary. Refresh its bundled scripts
# before reboot so the early-starting archive service cannot load the old loop.
apply_archive_runtime() {
    local binary=/opt/sentryusb/sentryusb
    [ -f /root/bin/archiveloop ] || { log "archive-runtime: new install — setup will install its scripts"; return 0; }
    [ -x "$binary" ] || { log "archive-runtime: no installed binary — skipping"; return 0; }
    # Older release binaries do not provide the offline refresh command.
    if ! "$binary" --help 2>/dev/null | grep -q 'refresh-archive-scripts'; then
        log "archive-runtime: older binary — using startup migration"
        return 0
    fi
    "$binary" refresh-archive-scripts || {
        err "archive-runtime: bundled scripts could not be refreshed"
        return 1
    }
    log "archive-runtime: installed matching archive scripts for the next boot"
}

# ── auto.www holds off while archiveloop checks or presents the images ───
#
# archiveloop unmounts the web UI's media mounts (Music, LightShow, Boombox
# under /var/www/html/fs) before it checks the drive images and hands them
# to the car. Without this, a web UI listing in between made autofs mount an
# image again: checked while mounted (two writers) or presented to the car
# while the Pi had it mounted read-write. archiveloop now creates
# /run/sentryusb-media-held while it holds the images, and auto.www refuses
# the mount while it exists. Fresh installs get run/auto.www, which has the
# same block; this inserts it after the first line of an installed copy.
AUTO_WWW_HOLD_BLOCK='# archiveloop is checking the drive images, or about to hand them to the
# car: no media mount until it is done (the lookup fails, as for a missing
# image). Must match WWW_MEDIA_HOLD in run/archiveloop.
if [ -e /run/sentryusb-media-held ]
then
  exit 1
fi
'
apply_auto_www_media_hold() {
    local map=${SENTRYUSB_AUTO_WWW:-/root/bin/auto.www}
    if [ ! -f "$map" ]; then
        log "auto-www-hold: no $map — not applicable"
        return 0
    fi
    if grep -q '/run/sentryusb-media-held' "$map" 2>/dev/null; then
        log "auto-www-hold: already patched"
        return 0
    fi
    if ! head -1 "$map" | grep -q '^#!'; then
        err "auto-www-hold: $map does not start with #! — left alone"
        return 1
    fi
    # Root is read-only on a deployed unit: unlock, write, then lock back.
    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ]; then
        mount -o remount,rw / 2>/dev/null || true
    fi
    local written=no
    # Staged + atomic rename, so autofs never runs a half-written map.
    if { head -1 "$map" && printf '\n%s' "$AUTO_WWW_HOLD_BLOCK" && tail -n +2 "$map"; } > "$map.sentryusb-new" 2>/dev/null \
        && chmod 755 "$map.sentryusb-new" 2>/dev/null \
        && sh -n "$map.sentryusb-new" 2>/dev/null \
        && mv -f "$map.sentryusb-new" "$map" 2>/dev/null; then
        written=yes
    fi
    rm -f "$map.sentryusb-new" 2>/dev/null || true
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        mount -o remount,ro / 2>/dev/null || true
    fi
    if [ "$written" != yes ]; then
        err "auto-www-hold: could not update $map (read-only fs? check remountfs_rw)"
        return 1
    fi
    log "auto-www-hold: $map refuses media mounts while archiveloop holds the images"
    return 0
}

# ── auto.www mounts the media drives read-only ───────────────────────────
#
# The car has the same images as USB drives: a Pi that also writes to one
# corrupts it. The web app changes them on a mount of its own, while the car
# does not have them (crates/api/src/media_drive.rs). Fresh installs get
# run/auto.www, which ends the same way; this replaces the last command of an
# installed copy.
AUTO_WWW_READ_ONLY_BLOCK='# Read-only: the web app only lists and reads here. The car has these images
# too; crates/api/src/media_drive.rs changes them on a mount of its own.
sed '"'s/,rw,/,ro,/'"' "$optfile"'
_auto_www_set_read_only() { # map
    if awk -v block="$AUTO_WWW_READ_ONLY_BLOCK" '
            $0 == "cat \"$optfile\"" { print block; found = 1; next }
            { print }
            END { exit !found }' "$1" > "$1.sentryusb-new" 2>/dev/null \
        && chmod 755 "$1.sentryusb-new" 2>/dev/null \
        && sh -n "$1.sentryusb-new" 2>/dev/null \
        && mv -f "$1.sentryusb-new" "$1" 2>/dev/null; then
        return 0
    fi
    rm -f "$1.sentryusb-new" 2>/dev/null || true
    return 1
}
apply_auto_www_read_only() {
    local map=${SENTRYUSB_AUTO_WWW:-/root/bin/auto.www}
    if [ ! -f "$map" ]; then
        log "auto-www-ro: no $map — not applicable"
        return 0
    fi
    if grep -q '/,ro,/' "$map" 2>/dev/null; then
        log "auto-www-ro: already patched"
        return 0
    fi
    if ! grep -qxF 'cat "$optfile"' "$map" 2>/dev/null; then
        err "auto-www-ro: $map is not the expected script — left alone"
        return 1
    fi
    if ! with_root_rw _auto_www_set_read_only "$map"; then
        err "auto-www-ro: could not update $map (read-only fs? check remountfs_rw)"
        return 1
    fi
    log "auto-www-ro: $map mounts the media drives read-only"
    return 0
}

# ── Run all patches ─────────────────────────────────────────────────────

apply_status_led_cleanup() {
    local binary=/opt/sentryusb/sentryusb
    [ -x /opt/sentryusb/sentryusb-current ] && binary=/opt/sentryusb/sentryusb-current
    [ -x "$binary" ] || return 0
    "$binary" --help 2>/dev/null | grep -q 'status-led-restore' || return 0
    local conf=/etc/systemd/system/sentryusb.service.d/status-led.conf
    local want="[Service]
ExecStopPost=-$binary status-led-restore"
    if [ "$(cat "$conf" 2>/dev/null)" = "$want" ]; then
        log "status-led: abnormal-exit cleanup already installed"
        return 0
    fi
    if ! with_root_rw write_text_file "$conf" "$want"; then
        err "status-led: failed to write $conf (read-only fs?)"
        return 1
    fi
    systemctl daemon-reload 2>/dev/null || true
    log "status-led: abnormal-exit cleanup installed"
}

# ── Wi-Fi power saving off ───────────────────────────────────────────────
#
# Linux turns Wi-Fi power saving on by default: the radio naps between
# packets to save battery. A Pi in a car gains nothing from that (a few
# hundredths of a watt), and on the Broadcom/Cypress chips it is a commonly
# reported cause of lag, stalls and dropped connections. The Away Mode
# hotspot already switches it off; this keeps it off all the time.
#
# NetworkManager applies `wifi.powersave = 2` (disable) each time a Wi-Fi
# connection comes up, for the built-in radio and USB adapters alike. Boards
# that don't use NetworkManager only get the live switch below.
#
# The same file also sets `connection.auth-retries = 0` (retry forever).
# When joining a password-protected network times out, NetworkManager guesses
# the password is wrong; after three tries with nobody to ask it fails with
# "no-secrets" and stops auto-connecting until it restarts. A car arriving
# home on a weak signal hits that, and the Pi then sits beside its network
# until someone reboots it. A file with only the power-saving line (written
# by earlier releases) differs from `want`, so it is rewritten here.
apply_wifi_powersave_off() {
    local nm_dir=${SENTRYUSB_NM_DIR:-/etc/NetworkManager}
    local dropin=$nm_dir/conf.d/sentryusb-wifi-powersave.conf
    local want='# Managed by Sentry USB: keep Wi-Fi power saving off (2 = disable) and
# never give up joining a known network (0 = retry forever).
[connection]
wifi.powersave = 2
connection.auth-retries = 0'

    if [ ! -d "$nm_dir" ]; then
        log "wifi-powersave: NetworkManager not in use; switching it off until the next reboot only"
    elif [ "$(cat "$dropin" 2>/dev/null)" = "$want" ]; then
        log "wifi-powersave: setting already current"
    else
        # Root is read-only on a deployed unit: unlock, write, then lock back.
        # Remount root directly: remountfs_rw would also unlock the boot
        # partition, which nothing here locks again.
        local ro_before=no
        findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
        if [ "$ro_before" = yes ]; then
            mount -o remount,rw / 2>/dev/null || true
        fi
        mkdir -p "$nm_dir/conf.d" 2>/dev/null || true
        printf '%s\n' "$want" > "$dropin" 2>/dev/null || true
        local written=no
        [ "$(cat "$dropin" 2>/dev/null)" = "$want" ] && written=yes
        if [ "$ro_before" = yes ]; then
            sync -f / 2>/dev/null || true
            mount -o remount,ro / 2>/dev/null || true
        fi
        if [ "$written" != yes ]; then
            err "wifi-powersave: failed to write $dropin (read-only fs? check remountfs_rw)"
            return 1
        fi
        nmcli general reload conf >/dev/null 2>&1 || true
        log "wifi-powersave: Wi-Fi power saving is kept off and joining is retried forever from now on"
    fi

    # Take effect now, without dropping the connection.
    if command -v iw >/dev/null 2>&1; then
        local iface
        for iface in $(iw dev 2>/dev/null | awk '$1 == "Interface" { print $2 }'); do
            iw dev "$iface" set power_save off 2>/dev/null || true
        done
    fi
    return 0
}

# ── Saved Wi-Fi networks never look never-joined after a restart ────────
#
# /var/lib/NetworkManager is a tmpfs on Sentry USB (fix-readonly-networking.sh,
# make-root-fs-readonly.sh), so NetworkManager's "timestamps" file, its record
# of when each saved network was last joined, is gone after every restart and
# every saved network looks never joined. When joining a never-joined network
# times out (a car arriving home on a weak signal), NetworkManager asks for a
# new password instead of retrying the saved one; with nobody to ask it fails
# "no-secrets" and stops joining that network by itself until something
# re-arms it. connection.auth-retries = 0 (above) does not change that.
#
# A small script, run by NetworkManager.service before it starts, gives every
# saved Wi-Fi client network that has no time yet the time 1 (long ago). Times
# NetworkManager wrote itself stay. The file is GLib key-file text: a
# [timestamps] group with one "<connection uuid>=<seconds since 1970>" line per
# connection. Takes effect from the next start of NetworkManager (a restart);
# until then archiveloop's backstop joins the saved network when it is in range.
apply_nm_timestamps() {
    local nm_dir=${SENTRYUSB_NM_DIR:-/etc/NetworkManager}
    local systemd_dir=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}
    local helper=${SENTRYUSB_SBIN_DIR:-/usr/local/sbin}/sentryusb-nm-timestamps
    local dropin=$systemd_dir/NetworkManager.service.d/sentryusb-timestamps.conf
    local want_helper want_dropin
    if [ ! -d "$nm_dir" ]; then
        log "nm-timestamps: NetworkManager not in use"
        return 0
    fi
    want_helper=$(cat <<'NMTIMESTAMPS'
#!/bin/sh
# Managed by Sentry USB. NetworkManager.service runs this before it starts.
# /var/lib/NetworkManager is a tmpfs, so NetworkManager's record of when each
# saved network was last joined is gone after a restart and every saved
# network looks never joined. Joining a never-joined network that times out
# makes NetworkManager ask for a new password, and with nobody to ask it stops
# joining that network. This gives each saved Wi-Fi client network without a
# time the time 1 (long ago); times NetworkManager wrote stay.
umask 077
file=${SENTRYUSB_NM_TIMESTAMPS:-/var/lib/NetworkManager/timestamps}
dirs=${SENTRYUSB_NM_PROFILE_DIRS:-/etc/NetworkManager/system-connections /run/NetworkManager/system-connections /usr/lib/NetworkManager/system-connections}
uuids=$(
  for dir in $dirs; do
    for profile in "$dir"/*.nmconnection; do
      [ -f "$profile" ] || continue
      awk '
        { sub(/\r$/, "") }
        /^[ \t]*[#;]/ { next }
        /^[ \t]*\[/ { section = $0; gsub(/^[ \t]*\[|\][ \t]*$/, "", section); next }
        {
          i = index($0, "="); if (!i) next
          key = substr($0, 1, i - 1); value = substr($0, i + 1)
          gsub(/^[ \t]+|[ \t]+$/, "", key); gsub(/^[ \t]+|[ \t]+$/, "", value)
          if (section == "connection" && key == "uuid") uuid = value
          if (section == "connection" && key == "type") type = value
          if ((section == "wifi" || section == "802-11-wireless") && key == "mode") mode = value
        }
        END {
          if ((type == "wifi" || type == "802-11-wireless") && mode != "ap" && uuid ~ /^[0-9A-Fa-f-]+$/) print uuid
        }' "$profile" 2>/dev/null
    done
  done | sort -u
)
[ -n "$uuids" ] || exit 0
mkdir -p "${file%/*}" 2>/dev/null || exit 0
old=$file
[ -f "$old" ] || old=/dev/null
awk -v want="$uuids" '
  function add(k) { for (k in need) if (need[k]) { print k "=1"; need[k] = 0 } }
  BEGIN { n = split(want, w, "\n"); for (i = 1; i <= n; i++) if (w[i] != "") need[w[i]] = 1 }
  { sub(/\r$/, "") }
  /^[ \t]*\[/ {
    if (group) add()
    group = ($0 ~ /^[ \t]*\[timestamps\][ \t]*$/)
    if (group) seen = 1
    print; next
  }
  group {
    i = index($0, "=")
    if (i) {
      key = substr($0, 1, i - 1); value = substr($0, i + 1)
      if (key in need) { if (value + 0 > 0) need[key] = 0; else next }
    }
  }
  { print }
  END { if (!seen) print "[timestamps]"; add() }
' "$old" > "$file.sentryusb-new" 2>/dev/null || { rm -f "$file.sentryusb-new"; exit 0; }
if cmp -s "$file.sentryusb-new" "$file"; then
  rm -f "$file.sentryusb-new"
else
  mv -f "$file.sentryusb-new" "$file" || rm -f "$file.sentryusb-new"
fi
exit 0
NMTIMESTAMPS
)
    want_dropin='# Managed by Sentry USB: saved Wi-Fi networks never look never-joined
# after a restart (/var/lib/NetworkManager is a tmpfs).
[Service]
ExecStartPre=-/usr/local/sbin/sentryusb-nm-timestamps'
    if [ "$(cat "$helper" 2>/dev/null)" = "$want_helper" ] && [ -x "$helper" ] \
        && [ "$(cat "$dropin" 2>/dev/null)" = "$want_dropin" ]; then
        log "nm-timestamps: already current"
        return 0
    fi
    if ! with_root_rw _nm_timestamps_write; then
        err "nm-timestamps: failed to write $helper or $dropin (read-only fs? check remountfs_rw)"
        return 1
    fi
    systemctl daemon-reload 2>/dev/null || true
    log "nm-timestamps: saved Wi-Fi networks count as joined before after every restart (from the next one)"
}

# The part of the patch above that writes; shares its variables.
_nm_timestamps_write() {
    write_text_file "$helper" "$want_helper" && chmod 755 "$helper" \
        && write_text_file "$dropin" "$want_dropin"
}

# ── Wi-Fi keeper (run/wifi-keeper) ───────────────────────────────────────
#
# Asks NetworkManager to join a saved network that is in range while Wi-Fi is
# not connected, whatever the archive loop is doing; restarts the network
# services, and as a last resort the Pi, when only that can help. The script
# itself comes with the other archive scripts (apply_archive_runtime). Same
# text as WIFI_KEEPER_SERVICE in crates/setup/src/system.rs. Enabled when first
# installed; switched off later it stays off. Runs from the next boot (an
# update ends in one).
apply_wifi_keeper() {
    local nm_dir=${SENTRYUSB_NM_DIR:-/etc/NetworkManager}
    local unit=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}/sentryusb-wifi-keeper.service
    local want='[Unit]
Description=Sentry USB Wi-Fi keeper (rejoins saved networks by itself)
ConditionPathExists=/root/bin/wifi-keeper
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart=/bin/bash /root/bin/wifi-keeper
Restart=on-failure
RestartSec=10
OOMScoreAdjust=-500

[Install]
WantedBy=multi-user.target'
    if [ ! -d "$nm_dir" ]; then
        log "wifi-keeper: NetworkManager not in use"
        return 0
    fi
    if [ -L "$unit" ]; then
        log "wifi-keeper: the service is masked — leaving it alone"
        return 0
    fi
    if [ "$(cat "$unit" 2>/dev/null)" = "$want" ]; then
        log "wifi-keeper: service already current"
        return 0
    fi
    local is_new=no
    [ -f "$unit" ] || is_new=yes
    if ! with_root_rw _wifi_keeper_write; then
        err "wifi-keeper: could not install $unit (read-only fs? check remountfs_rw)"
        return 1
    fi
    systemctl daemon-reload 2>/dev/null || true
    log "wifi-keeper: installed; runs from the next boot"
}

# The part of the patch above that writes; shares its variables.
_wifi_keeper_write() {
    write_text_file "$unit" "$want" || return 1
    if [ "$is_new" = yes ] && ! systemctl enable sentryusb-wifi-keeper.service 2>/dev/null; then
        # Without its link it would never start: install it again next time.
        rm -f "$unit" 2>/dev/null || true
        return 1
    fi
}

# ── Optional /mutable bind mounts in fstab (all boards) ─────────────────
#
# Setups from v3.13.0 to v3.14.3 wrote the /var/lib/bluetooth and
# /root/.sentryusb bind mounts without `nofail`. Both binds require
# /mutable, which lives on the external SSD. When that SSD dies, goes
# missing, or is reformatted, local-fs.target fails and the Pi stops in
# Emergency Mode on every boot, with or without the drive attached
# (field incident 2026-11-28). setup repairs these lines, but only when it
# re-runs, and make_readonly skips its fstab pass on a read-only Pi, so
# installs that only take in-app updates kept the boot-breaking line.
# Mirrors crates/setup/src/readonly.rs::add_nofail_to_bind.
#
# The new fstab is written to a temporary file in the same directory,
# flushed, then renamed over the original, so a power cut leaves either
# the old file or the new one, never a truncated fstab. systemd reads
# fstab at the next boot, so no daemon-reload is needed.
apply_fstab_bind_nofail() {
    local fstab=${SENTRYUSB_FSTAB:-/etc/fstab}
    if [ ! -f "$fstab" ]; then
        log "fstab-nofail: $fstab not found — not applicable"
        return 0
    fi

    local current want
    current=$(cat "$fstab") || { err "fstab-nofail: could not read $fstab"; return 1; }
    want=$(printf '%s\n' "$current" | awk '
        /^[[:space:]]*#/ { print; next }
        NF >= 4 && ($2 == "/var/lib/bluetooth" || $2 == "/root/.sentryusb") {
            n = split($4, opt, ","); bind = 0; nofail = 0
            for (i = 1; i <= n; i++) {
                if (opt[i] == "bind") bind = 1
                if (opt[i] == "nofail") nofail = 1
            }
            if (bind && !nofail) { $4 = $4 ",nofail"; print; next }
        }
        { print }
    ') || { err "fstab-nofail: could not process $fstab"; return 1; }

    if [ "$want" = "$current" ]; then
        log "fstab-nofail: bind mounts already optional"
        return 0
    fi

    # Only options change, so a result with fewer lines is a failed one.
    if [ -z "$want" ] || [ "${want//[!$'\n']/}" != "${current//[!$'\n']/}" ]; then
        err "fstab-nofail: the new $fstab is not complete; it was left unchanged"
        return 1
    fi

    # Root is read-only on a deployed unit: unlock root only (not boot),
    # write, then lock back. When the caller (updater, migration) already
    # opened root, leave it to the caller to lock it again.
    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ] && ! mount -o remount,rw / 2>/dev/null; then
        err "fstab-nofail: could not make / writable; $fstab was left unchanged"
        return 1
    fi

    # renamed: the new file replaced fstab. verified: it is flushed to disk
    # and reads back as intended.
    local dir tmp renamed=no verified=no
    dir=$(dirname "$fstab")
    if tmp=$(mktemp "$dir/.fstab.sentryusb.XXXXXX" 2>/dev/null); then
        if printf '%s\n' "$want" > "$tmp" \
            && chmod --reference="$fstab" "$tmp" \
            && sync "$tmp" \
            && mv -f "$tmp" "$fstab"; then
            renamed=yes
            # Bare `sync` can't report errors, so the directory flush itself
            # has to succeed.
            if sync "$dir" 2>/dev/null \
                && [ "$(cat "$fstab" 2>/dev/null)" = "$want" ]; then
                verified=yes
            fi
        fi
        rm -f "$tmp" 2>/dev/null || true
    fi

    # Lock root again only if this patch unlocked it, and confirm it took:
    # a writable root when the car cuts power is what read-only prevents.
    local relocked=yes
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        if ! mount -o remount,ro / 2>/dev/null \
            || ! findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)'; then
            relocked=no
        fi
    fi

    local rc=0
    if [ "$relocked" != yes ]; then
        err "fstab-nofail: / could not be made read-only again"
        rc=1
    fi
    if [ "$renamed" != yes ]; then
        err "fstab-nofail: failed to update $fstab (read-only fs?); it was left unchanged"
        return 1
    fi
    if [ "$verified" != yes ]; then
        err "fstab-nofail: $fstab was replaced, but flushing or reading it back failed"
        return 1
    fi
    [ "$rc" = 0 ] || return 1
    log "fstab-nofail: bind mounts for /var/lib/bluetooth and /root/.sentryusb no longer block boot when the SSD is missing"
    return 0
}

# ── No swap from the operating system (Raspberry Pi OS with rpi-swap) ──
#
# Sentry USB runs without swap: its root is read-only, and setup removes the
# swap file. Raspberry Pi OS based on Debian trixie ships rpi-swap, whose
# default is compressed-RAM swap backed by a file at /var/swap. With root
# read-only that cannot start, so the Pi has no swap, but systemd tries again
# every time root is made writable for a settings save. Once /var/swap is in
# use through a loop device, root cannot be made read-only again, and it
# stays writable until the next restart: exposed to corruption if the car
# cuts power.
#
# `Mechanism=none` tells rpi-swap to set up no swap at all. Its generator
# reads the file at boot, so this takes effect from the next restart. Boards
# without rpi-swap (older Raspberry Pi OS, Armbian) are left alone.
apply_swap_off() {
    local conf_dir=${SENTRYUSB_RPI_SWAP_DIR:-/etc/rpi}
    local generators=${SENTRYUSB_GENERATOR_DIRS:-/usr/lib/systemd/system-generators /lib/systemd/system-generators}
    local dropin=$conf_dir/swap.conf.d/90-sentryusb-no-swap.conf
    local want='# Managed by Sentry USB: no swap. A swap file on the system drive would
# keep it from being made read-only again after a settings save.
[Main]
Mechanism=none'
    # Boards with 1 GB or less keep swap, in compressed memory only: nothing
    # on the system drive, and a burst of work has room before the kernel
    # starts killing programs.
    local memory_kb
    memory_kb=$(awk '/^MemTotal:/ {print $2; exit}' "${SENTRYUSB_MEMINFO:-/proc/meminfo}" 2>/dev/null)
    if [ -n "$memory_kb" ] && [ "$memory_kb" -le 1200000 ] 2>/dev/null; then
        want='# Managed by Sentry USB: swap in compressed memory only. A swap file on the
# system drive would keep it from being made read-only again after a
# settings save.
[Main]
Mechanism=zram'
    fi

    local present=no dir
    [ -e "$conf_dir/swap.conf" ] && present=yes
    for dir in $generators; do
        [ -e "$dir/rpi-swap-generator" ] && present=yes
    done
    if [ "$present" != yes ]; then
        log "swap-off: rpi-swap is not installed — nothing to do"
        return 0
    fi
    if [ "$(cat "$dropin" 2>/dev/null)" = "$want" ]; then
        log "swap-off: setting already current"
        return 0
    fi

    # Root is read-only on a deployed unit: unlock, write, then lock back.
    # Remount root directly: remountfs_rw would also unlock the boot
    # partition, which nothing here locks again.
    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ]; then
        mount -o remount,rw / 2>/dev/null || true
    fi
    mkdir -p "$conf_dir/swap.conf.d" 2>/dev/null || true
    printf '%s\n' "$want" > "$dropin" 2>/dev/null || true
    local written=no
    [ "$(cat "$dropin" 2>/dev/null)" = "$want" ] && written=yes
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        # This may not succeed if swap started while root was writable just
        # now; the restart that follows an update puts it right.
        mount -o remount,ro / 2>/dev/null || true
    fi
    if [ "$written" != yes ]; then
        err "swap-off: failed to write $dropin (read-only fs? check remountfs_rw)"
        return 1
    fi
    log "swap-off: the operating system uses no swap file on the system drive from the next restart"
    return 0
}

# ── The data partition is fully checked every tenth start ────────────────────
#
# Setup used to ask for a full check of the data partition at every start
# (maximum mount count 1). The web server and the archive loop both wait for
# that partition, so the check cost about five seconds before the car got
# its drives. ext4 replays its journal at every mount anyway, which is what
# repairs a partition after a power cut; the full check now runs every tenth
# start. Only the old value of 1 is changed, so a count someone chose stays.
apply_mutable_check_interval() {
    local dev=${SENTRYUSB_MUTABLE_DEV:-/dev/disk/by-label/mutable}
    local want=10 now
    if [ ! -e "$dev" ]; then
        log "mutable-check: no data partition here"
        return 0
    fi
    now=$(tune2fs -l "$dev" 2>/dev/null | awk -F: '/^Maximum mount count/ { gsub(/ /, "", $2); print $2 }')
    if [ "$now" != 1 ]; then
        log "mutable-check: full check interval is ${now:-unknown}, left alone"
        return 0
    fi
    if tune2fs -c "$want" "$dev" > /dev/null 2>&1; then
        log "mutable-check: the data partition now gets a full check every $want starts"
    else
        err "mutable-check: tune2fs could not change the interval"
    fi
    return 0
}

# ── The system drive is no longer fully checked after every unlock ───────
#
# Setup asked for a full check of the system drive whenever it had been
# mounted once since the last check (maximum mount count 1). The drive is
# unlocked (remounted writable) for every update and settings save, so the
# next start always ran a full check, about five seconds, and every other
# partition, the archive loop and so the car's drive waited for it. The
# system drive is read-only nearly all the time and ext4 replays its journal
# at every mount, read-only included; the boot check still runs in full when
# the drive was not cleanly unmounted or has its error flag set. Only the
# mount-count trigger goes (and the time trigger, which means nothing without
# a real-time clock). Only the old value of 1 is changed, so a count someone
# chose stays. tune2fs changes this on a mounted drive; nothing is remounted
# (that would itself count as a mount) and nothing is written to root.
# "max mount count N, check interval I" as tune2fs -l reports them.
root_check_triggers() {
    tune2fs -l "$1" 2>/dev/null | awk -F: '
        /^Maximum mount count/ { gsub(/ /, "", $2); c = $2 }
        /^Check interval/ { sub(/^ +/, "", $2); i = $2 }
        END { printf "max mount count %s, check interval %s", (c == "" ? "?" : c), (i == "" ? "?" : i) }'
}

apply_root_check_interval() {
    local dev=${SENTRYUSB_ROOT_DEV:-$(findmnt -no SOURCE / 2>/dev/null)}
    local fstype=${SENTRYUSB_ROOT_FSTYPE:-$(findmnt -no FSTYPE / 2>/dev/null)}
    local now
    # The real device must be a block device; a test override may be a file.
    if [ -z "$dev" ] || { [ ! -b "$dev" ] && { [ -z "${SENTRYUSB_ROOT_DEV:-}" ] || [ ! -e "$dev" ]; }; }; then
        log "root-check: no system drive device found (${dev:-none}), left alone"
        return 0
    fi
    if [ "$fstype" != ext4 ]; then
        log "root-check: system drive is ${fstype:-unknown}, not ext4, left alone"
        return 0
    fi
    now=$(tune2fs -l "$dev" 2>/dev/null | awk -F: '/^Maximum mount count/ { gsub(/ /, "", $2); print $2 }')
    if [ "$now" != 1 ]; then
        log "root-check: interval is ${now:-unknown}, left alone"
        return 0
    fi
    local before
    before=$(root_check_triggers "$dev")
    if tune2fs -c -1 -i 0 "$dev" > /dev/null 2>&1; then
        log "root-check: the system drive is no longer fully checked after every unlock (from the next start): $before -> $(root_check_triggers "$dev")"
    else
        err "root-check: tune2fs could not change the interval"
    fi
    return 0
}

# ── The old swap file is removed ────────────────────────────────────────
#
# rpi-swap's earlier default left a swap file on the system drive (about as
# large as the board's memory). With no swap file in use any more, rpi-swap
# tries to delete it at every boot, and fails because root is read-only by
# then: a failed unit on each boot and the space never comes back. Delete it
# here, while root can be unlocked. A file still in use, as swap or behind
# a loop device, is left for the next run.
apply_swap_file_removed() {
    local conf_dir=${SENTRYUSB_RPI_SWAP_DIR:-/etc/rpi}
    local swap_file=${SENTRYUSB_SWAP_FILE:-/var/swap}
    local proc_swaps=${SENTRYUSB_PROC_SWAPS:-/proc/swaps}
    local sys_block=${SENTRYUSB_SYS_BLOCK:-/sys/block}

    if [ ! -e "$conf_dir/swap.conf.d/90-sentryusb-no-swap.conf" ] || [ ! -f "$swap_file" ]; then
        log "swap-file: nothing to remove"
        return 0
    fi
    local backing
    if grep -q "^$swap_file[[:space:]]" "$proc_swaps" 2>/dev/null; then
        log "swap-file: $swap_file is still in use — left for the next run"
        return 0
    fi
    for backing in "$sys_block"/loop*/loop/backing_file; do
        [ -e "$backing" ] || continue
        if [ "$(cat "$backing" 2>/dev/null)" = "$swap_file" ]; then
            log "swap-file: $swap_file is still in use — left for the next run"
            return 0
        fi
    done

    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ]; then
        mount -o remount,rw / 2>/dev/null || true
    fi
    rm -f "$swap_file" 2>/dev/null || true
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        mount -o remount,ro / 2>/dev/null || true
    fi
    if [ -e "$swap_file" ]; then
        err "swap-file: could not remove $swap_file (read-only fs? check remountfs_rw)"
        return 1
    fi
    log "swap-file: removed the unused $swap_file"
    return 0
}

# ── The archive loop stops at shutdown ──────────────────────────────────
#
# The archive service has no default dependencies (it starts early, so the
# car gets its drives without waiting for the network), and systemd leaves
# such a unit running at shutdown. A transfer in progress then keeps the
# NFS or SMB share busy, the share cannot be unmounted before the network
# goes down, and the final sync waits on the unreachable server until the
# hardware watchdog resets the Pi two minutes later: every restart during an
# archive, an update's included, took over two minutes.
#
# The unit now asks to be stopped at shutdown, before the shares are
# unmounted, with a bounded stop. Once the loop has stopped it also takes the
# drives back from the car (ExecStopPost): the USB gadget keeps the disk
# images open, which kept /backingfiles from being unmounted, so the footage
# partition was left for the next boot to recover. However often the loop ends,
# it is started again (StartLimitIntervalSec=0): systemd used to give up after
# five quick ends, and the car had no drive. Same text as ARCHIVE_SERVICE in
# crates/setup/src/system.rs. A unit someone has edited (another ExecStart)
# is left alone.
apply_archive_service_shutdown() {
    local unit=${SENTRYUSB_ARCHIVE_UNIT:-/lib/systemd/system/sentryusb-archive.service}
    local want='[Unit]
Description=SentryUSB archiveloop service
DefaultDependencies=no
After=mutable.mount backingfiles.mount mnt-archive.mount mnt-musicarchive.mount
Conflicts=shutdown.target
Before=shutdown.target
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart=/bin/bash /root/bin/archiveloop
ExecStopPost=-/usr/bin/timeout -k 2 15 /bin/bash /root/bin/disable_gadget.sh
ExecStopPost=-/usr/bin/timeout -k 1 2 /opt/sentryusb/sentryusb shutdown-trace note archive service stopped; drive release step finished or timed out
Restart=always
RestartSec=5
TimeoutStopSec=25

[Install]
WantedBy=backingfiles.mount'

    [ -f "$unit" ] || { log "archive-shutdown: no archive service — skipping"; return 0; }
    if [ "$(cat "$unit" 2>/dev/null)" = "$want" ]; then
        log "archive-shutdown: unit already current"
        return 0
    fi
    if ! grep -qx 'ExecStart=/bin/bash /root/bin/archiveloop' "$unit"; then
        log "archive-shutdown: the archive service is not the standard one — leaving it alone"
        return 0
    fi

    # Root is read-only on a deployed unit: unlock, write, then lock back.
    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ]; then
        mount -o remount,rw / 2>/dev/null || true
    fi
    printf '%s\n' "$want" > "$unit.sentryusb-new" 2>/dev/null && mv -f "$unit.sentryusb-new" "$unit" 2>/dev/null || true
    local written=no
    [ "$(cat "$unit" 2>/dev/null)" = "$want" ] && written=yes
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        mount -o remount,ro / 2>/dev/null || true
    fi
    if [ "$written" != yes ]; then
        rm -f "$unit.sentryusb-new" 2>/dev/null || true
        err "archive-shutdown: failed to write $unit (read-only fs? check remountfs_rw)"
        return 1
    fi
    # The running loop keeps running; the new ordering applies to its stop.
    systemctl daemon-reload 2>/dev/null || true
    log "archive-shutdown: the archive loop now stops at shutdown, before its shares are unmounted"
    return 0
}

# ── Stock boot services with no use here ────────────────────────────────
#
# The old shell setup turned these off; the Rust setup did not, so units set
# up since then run them at every boot:
#   systemd-binfmt     registers extra program formats; nothing here uses them
#   rpi-eeprom-update  checks the bootloader firmware and installs whatever
#                      is waiting, at every boot
#   keyboard-setup,    set the local keyboard layout and console font; the
#   console-setup      car Pi is headless and the HDMI console still works
#                      with the kernel defaults
#   e2scrub_reap       removes leftover LVM scrub snapshots; there is no LVM
#   cloud-init         applies the Wi-Fi and user that Raspberry Pi Imager
#                      set, on the first boot; after that it runs at every
#                      boot and fails, because its records are on the
#                      read-only system drive
# and, only when no display manager (desktop login screen) is enabled:
#   udisks2            desktop disk automounting over D-Bus; nothing here
#                      uses it, and it probes every loop device the archive
#                      loop attaches
#   accounts-daemon    user account details for desktop login screens
#   packagekit         desktop software-update service
#   rp1-test,          desktop display probes (X configuration for the
#   glamor-test        desktop)
# All but cloud-init are masked when installed. cloud-init is turned off
# with its own off switch, and only once its first boot has finished. Same
# list as
# UNUSED_BOOT_SERVICES in crates/setup/src/readonly.rs. Takes effect from the
# next restart.
apply_boot_services_off() {
    local systemd_dir=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}
    local unit_dirs=${SENTRYUSB_UNIT_DIRS:-/usr/lib/systemd/system /lib/systemd/system}
    local cloud_conf=${SENTRYUSB_CLOUD_CONF_DIR:-/etc/cloud}
    local cloud_state=${SENTRYUSB_CLOUD_STATE_DIR:-/var/lib/cloud}

    local todo="" unit dir installed
    for unit in systemd-binfmt.service rpi-eeprom-update.service keyboard-setup.service console-setup.service e2scrub_reap.service; do
        # Anything already at that path (a mask, or someone's own unit) stays.
        if [ -e "$systemd_dir/$unit" ] || [ -L "$systemd_dir/$unit" ]; then
            continue
        fi
        installed=no
        for dir in $unit_dirs; do
            [ -e "$dir/$unit" ] && installed=yes
        done
        [ "$installed" = yes ] && todo="$todo $unit"
    done
    # The desktop services only matter to a desktop. A display manager is
    # enabled through the display-manager.service alias in $systemd_dir
    # (systemctl answers "alias" for it, "enabled" on older systemd).
    local display=no
    if [ -e "$systemd_dir/display-manager.service" ] || [ -L "$systemd_dir/display-manager.service" ]; then
        display=yes
    else
        case "$(systemctl is-enabled display-manager.service 2>/dev/null)" in
            enabled|alias) display=yes ;;
        esac
    fi
    if [ "$display" = yes ]; then
        log "boot-services: a display manager is enabled; desktop services left on"
    else
        local display_unit
        for display_unit in udisks2.service accounts-daemon.service packagekit.service rp1-test.service glamor-test.service; do
            if [ -e "$systemd_dir/$display_unit" ] || [ -L "$systemd_dir/$display_unit" ]; then
                continue
            fi
            installed=no
            for dir in $unit_dirs; do
                [ -e "$dir/$display_unit" ] && installed=yes
            done
            [ "$installed" = yes ] && todo="$todo $display_unit"
        done
    fi
    local cloud_off=no
    if [ -d "$cloud_conf" ] && [ ! -e "$cloud_conf/cloud-init.disabled" ] \
        && [ -e "$cloud_state/instance/boot-finished" ]; then
        cloud_off=yes
    fi
    if [ -z "$todo" ] && [ "$cloud_off" = no ]; then
        log "boot-services: nothing to turn off"
        return 0
    fi

    # Root is read-only on a deployed unit: unlock, write, then lock back.
    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ]; then
        mount -o remount,rw / 2>/dev/null || true
    fi
    local failed=""
    for unit in $todo; do
        ln -s /dev/null "$systemd_dir/$unit" 2>/dev/null || failed="$failed $unit"
    done
    if [ "$cloud_off" = yes ]; then
        echo "Turned off by Sentry USB once the first boot had finished." \
            > "$cloud_conf/cloud-init.disabled" 2>/dev/null || failed="$failed cloud-init"
        todo="$todo cloud-init"
    fi
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        mount -o remount,ro / 2>/dev/null || true
    fi
    if [ -n "$failed" ]; then
        err "boot-services: could not turn off$failed (read-only fs? check remountfs_rw)"
        return 1
    fi
    log "boot-services: turned off from the next restart:$todo"
    case "$todo" in
        *rp1-test*|*glamor-test*)
            log "boot-services: before enabling a desktop later, undo the display probes: rm $systemd_dir/rp1-test.service $systemd_dir/glamor-test.service" ;;
    esac
    return 0
}

# ── Lower CPU/I/O priority for the Bluetooth daemons at boot ────────────
#
# The BLE GATT daemon, the raw-HCI advertiser and the telemetry sampler all
# start in the same seconds as archiveloop, which is checking the drive
# images and handing the car its USB drive. On a single SD card they compete
# for the same queue. Nice=10 lowers their CPU priority and, because the bfq
# scheduler is used for mmcblk*/sd* (apply_backingfiles_bfq) and no ionice
# class is set, their I/O priority too (best-effort level 6), so the car gets
# its drive first. Nothing about start order changes, so Wi-Fi onboarding and
# pairing on a new Pi work as before; GATT and keep-awake latency on a
# multi-core Pi barely change. Fresh installs carry the same line in the unit
# files (server/ble/*.service, setup/pi/sentryusb-ble-adv.service); the
# drop-in covers units written by older releases (apply_ble_adv_helper
# fetches the advertiser unit from upstream). Units that are not installed
# get no drop-in. Takes effect on each service's next start.
apply_boot_priority_dropins() {
    local systemd_dir=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}
    local unit_dirs=${SENTRYUSB_UNIT_DIRS:-/usr/lib/systemd/system /lib/systemd/system}
    local want='# Managed by Sentry USB: let archiveloop hand the car its drive first.
[Service]
Nice=10'
    local todo="" unit dir installed conf
    for unit in sentryusb-ble.service sentryusb-ble-adv.service sentryusb-telemetry.service; do
        conf="$systemd_dir/$unit.d/boot-priority.conf"
        if [ "$(cat "$conf" 2>/dev/null)" = "$want" ]; then
            continue
        fi
        installed=no
        for dir in "$systemd_dir" $unit_dirs; do
            [ -e "$dir/$unit" ] && installed=yes
        done
        [ "$installed" = yes ] && todo="$todo $unit"
    done
    if [ -z "$todo" ]; then
        log "boot-priority: drop-ins already current"
        return 0
    fi

    # Root is read-only on a deployed unit: unlock, write, then lock back.
    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ]; then
        mount -o remount,rw / 2>/dev/null || true
    fi
    local failed=""
    for unit in $todo; do
        conf="$systemd_dir/$unit.d/boot-priority.conf"
        if mkdir -p "$systemd_dir/$unit.d" 2>/dev/null \
            && printf '%s\n' "$want" > "$conf.sentryusb-new" 2>/dev/null \
            && mv -f "$conf.sentryusb-new" "$conf" 2>/dev/null; then
            :
        else
            rm -f "$conf.sentryusb-new" 2>/dev/null || true
            failed="$failed $unit"
        fi
    done
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        mount -o remount,ro / 2>/dev/null || true
    fi
    systemctl daemon-reload 2>/dev/null || true
    if [ -n "$failed" ]; then
        err "boot-priority: could not write drop-ins for$failed (read-only fs? check remountfs_rw)"
        return 1
    fi
    log "boot-priority: Nice=10 from the next start of:$todo"
    return 0
}

# ── Web server unit: drop the nginx ExecStartPre lines ──────────────────
#
# Units written by older install-pi.sh / setup-sentryusb ran
# `systemctl stop nginx` and `systemctl disable nginx` before every start of
# the web server: two systemctl round trips on the way to the web UI
# answering at boot. Conflicts=nginx.service (kept) already stops nginx when
# the server starts, and setup disables it. Only removed when no nginx unit
# is installed at all; a box that still has nginx keeps the lines. Takes
# effect on the server's next start.
apply_server_unit_trim() {
    local systemd_dir=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}
    local unit_dirs=${SENTRYUSB_UNIT_DIRS:-/usr/lib/systemd/system /lib/systemd/system}
    local unit=$systemd_dir/sentryusb.service
    [ -f "$unit" ] || { log "server-unit-trim: no server unit — skipping"; return 0; }
    if ! grep -qE '^ExecStartPre=-/bin/systemctl (stop|disable) nginx$' "$unit"; then
        log "server-unit-trim: already trimmed"
        return 0
    fi
    local dir
    for dir in "$systemd_dir" $unit_dirs; do
        if [ -e "$dir/nginx.service" ]; then
            log "server-unit-trim: nginx is installed — keeping its ExecStartPre lines"
            return 0
        fi
    done

    # Root is read-only on a deployed unit: unlock, write, then lock back.
    local ro_before=no
    findmnt -no OPTIONS / 2>/dev/null | grep -qE '(^|,)ro(,|$)' && ro_before=yes
    if [ "$ro_before" = yes ]; then
        mount -o remount,rw / 2>/dev/null || true
    fi
    local written=no
    if grep -vE '^ExecStartPre=-/bin/systemctl (stop|disable) nginx$' "$unit" > "$unit.sentryusb-new" 2>/dev/null \
        && grep -q '^ExecStart=' "$unit.sentryusb-new" \
        && mv -f "$unit.sentryusb-new" "$unit" 2>/dev/null; then
        written=yes
    fi
    rm -f "$unit.sentryusb-new" 2>/dev/null || true
    if [ "$ro_before" = yes ]; then
        sync -f / 2>/dev/null || true
        mount -o remount,ro / 2>/dev/null || true
    fi
    if [ "$written" != yes ]; then
        err "server-unit-trim: failed to edit $unit (read-only fs? check remountfs_rw)"
        return 1
    fi
    systemctl daemon-reload 2>/dev/null || true
    log "server-unit-trim: nginx ExecStartPre lines removed from $unit"
    return 0
}

# ── Stuck-Pi recovery (sentryusb stuck-guard) ───────────────────────────
#
# The hardware watchdog only restarts a Pi whose kernel or systemd hangs. A
# Pi whose card stopped answering, or whose services all hang, stayed dead
# until someone pulled the plug. The stuck-guard service restarts it after
# about 5 minutes. Same text as STUCK_GUARD_SERVICE in
# crates/setup/src/system.rs. Only with a program that has the command.
# Enabled when first installed; switched off later it stays off. Not started
# here: this runs in the middle of an update, which ends in a reboot.
apply_stuck_guard() {
    local systemd_dir=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}
    local program=${SENTRYUSB_PROGRAM:-/opt/sentryusb/sentryusb}
    local unit=$systemd_dir/sentryusb-stuck-guard.service
    local want='[Unit]
Description=Sentry USB recovery (restarts a Pi that stopped working)

[Service]
Type=simple
Environment=MALLOC_ARENA_MAX=1 TOKIO_WORKER_THREADS=1
ExecStart=/opt/sentryusb/sentryusb stuck-guard
Restart=always
RestartSec=10
RestartPreventExitStatus=0 2
TimeoutStopSec=5
Nice=-5
OOMScoreAdjust=-900

[Install]
WantedBy=multi-user.target'

    if [ -L "$unit" ]; then
        log "stuck-guard: the service is masked — leaving it alone"
        return 0
    fi
    if [ "$(cat "$unit" 2>/dev/null)" = "$want" ]; then
        log "stuck-guard: service already current"
        return 0
    fi
    if ! timeout 10 "$program" --help 2>/dev/null | grep -q 'stuck-guard'; then
        log "stuck-guard: the installed program doesn't have it yet — skipping"
        return 0
    fi
    local is_new=no written=yes
    [ -f "$unit" ] || is_new=yes

    with_root_rw _stuck_guard_write || written=no
    systemctl daemon-reload 2>/dev/null || true
    if [ "$written" != yes ]; then
        err "stuck-guard: could not install $unit (read-only fs? check remountfs_rw)"
        return 1
    fi
    log "stuck-guard: installed; runs from the next boot"
    return 0
}

# The part of the patch above that writes; shares its variables.
_stuck_guard_write() {
    write_text_file "$unit" "$want" || return 1
    if [ "$is_new" = yes ] && ! systemctl enable sentryusb-stuck-guard.service 2>/dev/null; then
        # Without its link it would never start: install it again next time.
        rm -f "$unit" 2>/dev/null || true
        return 1
    fi
    return 0
}

# ── Clock: the router's time server, name lookups, an early retry ───────
#
# Some routers block outbound UDP 123: the clock never synced and car control
# refused every command. And /etc/resolv.conf points into /tmp on the
# read-only system, while the time services run with a private, empty /tmp,
# so they could not look up a server given by name. This installs
#   - a NetworkManager script that gives systemd-timesyncd one list of time
#     servers (those set on the Pi, the gateway, the router's offer, internet
#     servers), those that answer first, and restarts an unsynced time service
#     when a connection comes up (same text as setup/pi/nm-timesync.sh);
#   - PrivateTmp=no for each installed time service, only where resolv.conf
#     points into /tmp.
# Time servers set on the Pi (the Time server setting, or someone's own file
# such as 50-local.conf) are never touched and are first in the list. Fresh
# installs get the same from crates/setup/src/readonly.rs.
apply_time_sync() {
    local nm_dir=${SENTRYUSB_NM_DIR:-/etc/NetworkManager}
    local systemd_dir=${SENTRYUSB_SYSTEMD_DIR:-/etc/systemd/system}
    local unit_dirs=${SENTRYUSB_UNIT_DIRS:-/usr/lib/systemd/system /lib/systemd/system}
    local resolv=${SENTRYUSB_RESOLV_CONF:-/etc/resolv.conf}
    local script=$nm_dir/dispatcher.d/60-sentryusb-timesync
    local want_script want_dns
    want_script=$(cat <<'TIMESYNC'
#!/bin/bash
# Managed by Sentry USB. NetworkManager runs this when a connection changes.
# 1. Gives systemd-timesyncd one list of time servers, in this order: those
#    set on the Pi (a file someone wrote, the Time server setting), the main
#    gateway, what the router offers (DHCP), then internet servers of several
#    operators, the last ones by address for when names cannot be looked up.
#    It goes into a file under /run, gone after a restart; files on the disk
#    are only read.
# 2. timesyncd asks one server at a time and waits 10 s for a silent one. So
#    while the clock is not synced all are asked at once first (Sentry USB's
#    program, 2.5 s at most), and those that answer go to the front; one whose
#    time is not that of the others goes to the end. Without the program or an
#    answer the order stays as it is, or is the plain one for a new list.
#    One that answers alone is used: better than no clock. But not when its
#    time is behind what the Pi knows has passed, or years ahead: that one is
#    left out until a later round finds its time right.
# 3. Restarts the time service when a connection comes up and the clock is
#    not synced yet, so it tries at once.
# 4. A synced clock may have its time from a single server that is wrong. So
#    after each new connection the clock is compared once with what several
#    servers agree on, as soon as they answer. Only a clock that is clearly
#    off (5 s) makes a synced time service start over. Only for timesyncd.
# Runs after 50-write-resolv-conf, so names can be looked up.
# Sentry USB's own calls: "sentryusb-rebuild" makes the list for what is
# connected now and restarts nothing; "sentryusb-retry" does 2 and 3 again
# while timesyncd has not synced the clock, and is quiet when that is no use;
# with "long" it takes a lone server only the Pi's saved time speaks against;
# "sentryusb-compare" does 4 when it is still to be done;
# "sentryusb-check" makes the list again, and says "changed", only when the
# servers set on the Pi are not the ones it was made with.
umask 022
iface="${1:-}"
action="${2:-}"
patient="${3:-}"
state=${SENTRYUSB_TIMESYNC_STATE:-/run/sentryusb-timesync}
conf=${SENTRYUSB_TIMESYNCD_CONF:-/etc/systemd/timesyncd.conf}
runtime=${SENTRYUSB_TIMESYNCD_RUNTIME:-/run/systemd/timesyncd.conf.d}
program=${SENTRYUSB_PROGRAM:-/opt/sentryusb/sentryusb}
# Read after the other files, so its empty NTP= line clears what they named
# and the list below holds. They are all in it, and the server looks whether
# they changed (sentryusb-check).
dropin=$runtime/90-sentryusb-dhcp.conf
# There while the clock is still to be compared for this connection; holds how
# often that was tried.
pending=$state/compare
answered=""
wrong=""
doubtful=""
refused=""
clock=""

# Several events, the server and archiveloop may call this at once.
one_at_a_time() {
  mkdir -p "$state" && exec 9> "$state/lock" && flock -w 20 9
} 2>/dev/null

unsynced() {
  [ "$(timeout 5 timedatectl show -p NTPSynchronized --value 2>/dev/null)" = no ]
}

# Those of the words given that are addresses a time server can have.
addresses() {
  local word
  set -f
  for word in $1; do
    [[ "$word" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || continue
    case "$word" in 0.*|127.*|22[4-9].*|2[3-5][0-9].*) continue ;; esac
    echo "$word"
  done
  set +f
}

# Remember the time servers ($2) the router offers on interface $1.
record() {
  local name=${1//[^A-Za-z0-9_.-]/_} list
  list=$(addresses "$2" | paste -sd ' ' -)
  if [ -n "$list" ]; then
    mkdir -p "$state" && echo "$list" > "$state/dhcp-$name"
  else
    rm -f "$state/dhcp-$name"
  fi
}

# The gateway of the default route that is used first.
gateway() {
  local found
  found=$(ip -4 route show default 2>/dev/null | awk '
    / (linkdown|dead)( |$)/ { next }
    { via = ""; metric = 0
      for (i = 1; i < NF; i++) {
        if ($i == "via") via = $(i + 1)
        if ($i == "metric") metric = $(i + 1) + 0
      }
      if (via != "" && (best == "" || metric < low)) { best = via; low = metric } }
    END { print best }')
  [ -n "$found" ] || case "$action" in up|dhcp4-change) found=${IP4_GATEWAY:-} ;; esac
  addresses "$found"
}

# The servers set on the Pi, read the way systemd does: the main file, then
# the others by name, one in /etc instead of the same name in /run; an empty
# NTP= clears those before it. After the Time server setting its file repeats
# the usual ones, which belong at the end.
own_servers() {
  local file name files=()
  [ ! -r "$conf" ] || files+=("$conf")
  while IFS= read -r name; do
    file=$conf.d/$name
    [ -e "$file" ] || file=$runtime/$name
    [ ! -r "$file" ] || [ "$file" = "$dropin" ] || files+=("$file")
  done < <(for file in "$conf.d"/*.conf "$runtime"/*.conf; do [ ! -e "$file" ] || echo "${file##*/}"; done | LC_ALL=C sort -u)
  awk '
    FNR == 1 { section = ""; lines = 0 }
    { gsub(/^[ \t]+|[ \t\r]+$/, "") }
    /^\[/ { section = $0; next }
    section == "[Time]" && /^NTP[ \t]*=/ {
      sub(/^NTP[ \t]*=[ \t]*/, "")
      if ($0 == "") { count = 0; next }
      if (FILENAME ~ /\/60-sentryusb-time-server\.conf$/ && lines++) next
      for (i = 1; i <= NF; i++) if ($i ~ /^[A-Za-z0-9:][A-Za-z0-9_.:%-]*$/) list[count++] = $i
    }
    END { for (i = 0; i < count; i++) print list[i] }' "${files[@]}" /dev/null
}

# Asks all servers given at once; sets "answered" to those with the time,
# "wrong" to those whose time is not that of the others, and when no two agree
# "doubtful" to those behind the time the Pi saved and "refused" to those older
# than the program or years ahead. "clock" is right or off when several agree, else empty.
ask() {
  local said
  systemctl -q is-active systemd-timesyncd.service 2>/dev/null || return 0
  [ -x "$program" ] || return 0
  said=$(timeout -k 1 4 "$program" ask-time-servers -- "$@" 2>/dev/null)
  answered=$(sed -n 's/^answered //p' <<< "$said")
  wrong=$(sed -n 's/^wrong //p' <<< "$said")
  doubtful=$(sed -n 's/^doubtful //p' <<< "$said")
  refused=$(sed -n 's/^refused //p' <<< "$said")
  clock=$(sed -n 's/^clock //p' <<< "$said")
  # The saved time may be the wrong one. It must not keep the only server there
  # is away for ever.
  if [ -n "$patient" ] && [ -z "$answered" ]; then answered=$doubtful doubtful=""; fi
}

words() { tr -s ' ' '\n' <<< "$1" | awk NF | sort; }

# The servers set on the Pi that the runtime file was made with.
own_before() { sed -n 's/^# own=//p' "$dropin" 2>/dev/null; }

# Write the runtime file when it is not right. Succeeds only when its list
# changed. Asks the servers with "ask", or when the clock is not synced.
rebuild() {
  local own router offered fallback have out want servers rest
  own=$(own_servers | paste -sd ' ' -)
  router=$(gateway)
  offered=$(cat "$state"/dhcp-* 2>/dev/null | tr -s ' ' '\n')
  fallback=$(timeout 5 timedatectl show-timesync -p FallbackNTPServers --value 2>/dev/null)
  [ -n "$fallback" ] || fallback="0.debian.pool.ntp.org 1.debian.pool.ntp.org 2.debian.pool.ntp.org 3.debian.pool.ntp.org"
  # The addresses are Cloudflare's and NIST's, for when no name works yet.
  mapfile -t servers < <({
    tr -s ' ' '\n' <<< "$own"
    echo "$router"
    echo "$offered"
    tr -s ' ' '\n' <<< "$fallback"
    printf '%s\n' time.cloudflare.com time.google.com time.nist.gov 162.159.200.1 129.6.15.28
  } | awk 'NF && !seen[$0]++')
  if [ "${1:-}" = ask ] || unsynced; then ask "${servers[@]}"; fi
  have=$(sed -n 's/^NTP=\(.\)/\1/p' "$dropin" 2>/dev/null)
  out=$(words "$(sed -n 's/^# left-out=//p' "$dropin" 2>/dev/null)" | grep -Fx -f <(printf '%s\n' "${servers[@]}") | paste -sd ' ' -)
  if [ -n "$answered" ]; then
    mapfile -t servers < <(
      { grep -Fx -f <(printf '%s\n' "${servers[@]}") <<< "$answered"
        printf '%s\n' "${servers[@]}" | grep -vFx -f <(echo "${wrong:- }")
        printf '%s\n' "${servers[@]}"; } | awk 'NF && !seen[$0]++')
  elif [ "$own" = "$(own_before)" ] && [ "$(words "$have $out")" = "$(words "${servers[*]}")" ]; then
    # Nobody was asked or answered: the order from when they did is better.
    read -ra servers <<< "$have $out"
  fi
  # Left out until the next answers say something else: at the end of the list
  # timesyncd would still come to it while the others are silent.
  if [ -n "$answered$doubtful$refused" ]; then
    out=$(printf '%s\n' "$doubtful" "$refused" | awk NF | paste -sd ' ' -)
  fi
  mapfile -t rest < <(printf '%s\n' "${servers[@]}" | grep -vFx -f <(words "${out:--}"))
  if [ "${#rest[@]}" -gt 0 ]; then servers=("${rest[@]}"); else out=""; fi
  want="# Managed by Sentry USB: all time servers in the order they are tried, those that answered first.
# own=$own
# left-out=$out
# gateway=$router
# router=$(paste -sd ' ' - <<< "$offered")
[Time]
NTP=
NTP=${servers[*]}"
  [ "$(cat "$dropin" 2>/dev/null)" != "$want" ] || return 1
  mkdir -p "$runtime" && printf '%s\n' "$want" > "$dropin.new" && mv -f "$dropin.new" "$dropin" || return 1
  [ "$have" != "${servers[*]}" ]
}

# Restart the time service in use.
restart() {
  local unit
  for unit in systemd-timesyncd ntpsec ntp chrony; do
    systemctl -q is-active "$unit.service" 2>/dev/null || continue
    # Several events in a row must not run into systemd's start limit.
    systemctl reset-failed "$unit.service" 2>/dev/null
    systemctl --no-block try-restart "$unit.service" 2>/dev/null
    echo "restarted $unit"
    return 0
  done
}

# Only when the clock is surely not synced.
nudge() { if unsynced; then restart; fi; }

# From now on the clock is to be compared, see 4 above.
compare_later() {
  systemctl -q is-active systemd-timesyncd.service || return 0
  mkdir -p "$state" && echo 0 > "$pending"
} 2>/dev/null

# Compare a synced clock with what several servers agree on. Five rounds at
# most, as elsewhere no two may ever answer; a clock that was off is looked at
# once more.
compare() {
  local tries
  [ -e "$pending" ] || return 0
  systemctl -q is-active systemd-timesyncd.service 2>/dev/null || return 0
  tries=$(cat "$pending" 2>/dev/null)
  [[ "$tries" =~ ^[0-4]$ ]] || tries=4
  rebuild ask
  if [ "$clock" = right ] || [ "$tries" = 4 ]; then rm -f "$pending"; else echo $((tries + 1)) > "$pending"; fi
  if [ "$clock" = off ]; then restart; fi
}

case "$action" in
  up|dhcp4-change)
    one_at_a_time
    # A renewed address is no new connection.
    [ "$action" != up ] || compare_later
    record "$iface" "${DHCP4_NTP_SERVERS:-}"
    rebuild
    nudge
    ;;
  connectivity-change)
    if [ "${CONNECTIVITY_STATE:-}" = FULL ]; then
      one_at_a_time
      if unsynced; then
        rebuild
        nudge
      else
        compare
      fi
    fi
    ;;
  down)
    one_at_a_time
    record "$iface" ""
    if rebuild; then nudge; fi
    ;;
  sentryusb-rebuild)
    one_at_a_time
    if offered=$(timeout 5 nmcli -t -f GENERAL.DEVICE,DHCP4 device show 2>/dev/null); then
      rm -f "$state"/dhcp-*
      device=""
      while IFS= read -r line; do
        case "$line" in
          GENERAL.DEVICE:*) device=${line#*:} ;;
          DHCP4.OPTION*:ntp_servers\ =\ *) record "$device" "${line#*:ntp_servers = }" ;;
        esac
      done <<< "$offered"
    fi
    compare_later
    rebuild ask
    ;;
  sentryusb-retry)
    systemctl -q is-active systemd-timesyncd.service 2>/dev/null || exit 0
    one_at_a_time
    unsynced || exit 0
    if rebuild ask || [ -n "$answered" ]; then nudge; fi
    ;;
  sentryusb-compare)
    one_at_a_time
    unsynced || compare
    ;;
  sentryusb-check)
    [ -e "$dropin" ] || exit 0
    one_at_a_time
    if [ "$(own_servers | paste -sd ' ' -)" != "$(own_before)" ]; then
      compare_later
      if rebuild ask; then echo changed; fi
    fi
    ;;
esac
exit 0
TIMESYNC
) || want_script=""
    want_dns=$(cat <<'TIMEDNS'
# Managed by Sentry USB: /etc/resolv.conf points into /tmp, which the time
# service must see to look up its servers.
[Service]
PrivateTmp=no
TIMEDNS
) || want_dns=""
    if [ -z "$want_script" ] || [ -z "$want_dns" ]; then
        err "time-sync: could not prepare the files — nothing was changed"
        return 1
    fi

    local need_script=no
    if [ -d "$nm_dir" ] && { [ "$(cat "$script" 2>/dev/null)" != "$want_script" ] || [ ! -x "$script" ]; }; then
        need_script=yes
    fi
    local units="" unit dir
    case "$(readlink "$resolv" 2>/dev/null)" in
        /tmp/*)
            for unit in systemd-timesyncd ntpsec ntp chrony; do
                [ "$(cat "$systemd_dir/$unit.service.d/sentryusb-dns.conf" 2>/dev/null)" != "$want_dns" ] || continue
                for dir in "$systemd_dir" $unit_dirs; do
                    # An alias (ntp for ntpsec) is a symlink; only real units count.
                    if [ -f "$dir/$unit.service" ] && [ ! -L "$dir/$unit.service" ]; then
                        units="$units $unit"
                        break
                    fi
                done
            done ;;
    esac
    if [ "$need_script" = no ] && [ -z "$units" ]; then
        log "time-sync: already current"
        return 0
    fi

    local failed=""
    with_root_rw _time_sync_write
    if [ -n "$failed" ]; then
        err "time-sync: could not write$failed (read-only fs? check remountfs_rw)"
        return 1
    fi

    # Take effect now where the clock is not synced; a synced time service
    # keeps running and reads this at its next start.
    systemctl daemon-reload 2>/dev/null || true
    if [ -x "$script" ]; then
        timeout 40 "$script" none sentryusb-rebuild >/dev/null 2>&1 || true
    fi
    if [ "$(timeout 5 timedatectl show -p NTPSynchronized --value 2>/dev/null)" = no ]; then
        for unit in systemd-timesyncd ntpsec ntp chrony; do
            systemctl -q is-active "$unit.service" 2>/dev/null || continue
            systemctl --no-block try-restart "$unit.service" 2>/dev/null || true
            break
        done
    fi
    log "time-sync: several time servers are used, the gateway among them, and they can be looked up by name"
    return 0
}

# The part of the patch above that writes; shares its variables. What could
# not be written is listed in "failed".
_time_sync_write() {
    local conf
    if [ "$need_script" = yes ]; then
        if ! { mkdir -p "$nm_dir/dispatcher.d" && printf '%s\n' "$want_script" > "$script.sentryusb-new" \
            && chmod 755 "$script.sentryusb-new" && mv -f "$script.sentryusb-new" "$script"; } 2>/dev/null; then
            rm -f "$script.sentryusb-new" 2>/dev/null || true
            failed="$failed $script"
        fi
    fi
    for unit in $units; do
        conf="$systemd_dir/$unit.service.d/sentryusb-dns.conf"
        write_text_file "$conf" "$want_dns" || failed="$failed $conf"
    done
    return 0
}

# The offline refresh comes first; then cap inode reserves to prevent data loss
# on single-disk installs running v3.20.0-v3.20.8. It is two small awk
# passes, so it costs nothing here.
#
# The program that runs this script stops it after 120 s (TIMEOUT in
# crates/api/src/runtime_patches.rs). Older programs allow only 30 s, and the
# first run after an update is started by the older program. What comes last is
# what gets cut off, so a patch that matters goes before apply_ble_adv_helper,
# the only one that downloads (up to 20 s on a stalled connection).
run_patch apply_archive_runtime
run_patch apply_auto_www_media_hold
run_patch apply_auto_www_read_only
run_patch apply_status_led_cleanup
run_patch apply_inode_reserve_cap
run_patch apply_fstab_bind_nofail
run_patch apply_hardware_watchdog
run_patch apply_server_stop_timeout
run_patch apply_ble_nonfatal_adv
run_patch apply_stuck_guard
run_patch apply_time_sync
run_patch apply_nm_timestamps
run_patch apply_wifi_keeper
run_patch apply_ble_adv_helper
run_patch apply_eatt_disable
run_patch apply_backingfiles_bfq
run_patch apply_archive_mount_lock_scripts
run_patch apply_rfkill_unblock_wifi
run_patch apply_4cplus_wifi_nvram_fix
run_patch apply_rclone_config_mutable_migration
run_patch apply_rclone_watchdog_fix
run_patch apply_mounted_archive_watchdog
run_patch apply_snapshot_eviction_by_age
run_patch apply_snapshot_slot_pick_hardening
run_patch apply_malloc_arena_cap
run_patch apply_wifi_powersave_off
run_patch apply_swap_off
run_patch apply_swap_file_removed
run_patch apply_mutable_check_interval
run_patch apply_root_check_interval
run_patch apply_archive_service_shutdown
run_patch apply_boot_services_off
run_patch apply_boot_priority_dropins
run_patch apply_server_unit_trim
run_patch apply_bounded_stops

# Future patches that must survive an OTA update get appended here, or before
# apply_ble_adv_helper if they must not be cut off (see above). Each
# one self-checks board / precondition / marker so the whole script stays
# a safe no-op on non-applicable systems.

if [ "${PATCH_FAILURES:-0}" -gt 0 ]; then
    err "$PATCH_FAILURES patch(es) failed to apply — see messages above"
    exit 1
fi
exit 0
