# Handoff: state of the fork on 2026-12-14

Read this first in a new session. It covers what is released, what is pending,
and the facts gathered from the owner's Pi.

## Branches and releases (repo skittles-fivem/Sentry-USB-Rusty)

| Ref | Commit | What it is |
|---|---|---|
| `claude/inspiring-thompson-g3pghe` (main dev branch) | `19cd670` | Everything below, plus the second boot-speed pass. Car control is merged in and stays in every build from now on (owner's request). |
| `main` | `80b1f41` | Car control + test.58 + licence-list and clippy-1.99 fixes (= test.59). |
| `claude/car-control-pi` | `80b1f41` | Same as `main`. Sentry Mate reviews car control here. |
| Release `v3.28.10-test.59` | `80b1f41` | Latest published. On the owner's Pi 4. |
| test.60 | not released | Was started from `19cd670` (boot-speed pass 2) and **cancelled** on purpose: it should ship together with the stability fixes and Sentry Mate's Part A/B below. |

Official upstream: `https://github.com/Sentry-Six/Sentry-USB-Rusty.git` main (read
only, `git fetch <url> main`). Nothing new upstream as of this date.

### How releases are built
- Online: `gh api -X POST repos/skittles-fivem/Sentry-USB-Rusty/actions/workflows/build.yml/dispatches -f ref=<branch> -f 'inputs[release_version]=v3.28.10-test.N' -F 'inputs[publish]=true' -f "inputs[release_notes]=$(cat notes.md)"`. About 20 minutes.
- CI uses Rust **1.99**. Run clippy on 1.99 locally before pushing (`rustup run 1.99 cargo clippy --workspace --all-targets --locked -- -D warnings -A unknown-lints`); 1.99 added `chunks_exact_to_as_chunks`, which broke test.59 once.
- Adding a dependency needs `python3 -I tools/third-party-notices.py` (web/public/THIRD-PARTY-NOTICES.txt); CI runs `--check`.
- Local Pi 4 zip: build web (`npm run -s build -- --configLoader native`), copy `web/dist` to `crates/sentryusb/static` (gzip files over 1 KB), cross-build `sentryusb`, `sentryusb-tesla-telemetry` and `sentryusb-ble-action` for `aarch64-unknown-linux-gnu` with `RUSTFLAGS="-C target-cpu=cortex-a72 -C target-feature=-aes,-sha2"`, then `python3 -I tools/make-update-zip.py --board linux-arm64-a72 ...`.
- Known pre-existing shell test failure: `test/auto-update-cycle.test.sh`.

## Pending work, in order

Nothing below is started in code (the last run was stopped before any edit).

### 1. Sentry Mate review, Part A (must be in before car commands are used on a car)
Full text: `docs/sentry-mate-review-f03e7a1.md` (11 fixes + Q122 page text
"Heating may start now"). Line numbers there are from `f03e7a1`. Add a test for
each item; wire format and `crates/carlink/vectors` must not change. If you
disagree with an item, explain instead of building it.

### 2. Sentry Mate, Part B: car state in every status
Add `vehicle.state` to the status message:
`"state": { "locked": { "v": true, "age_ms": 4000 }, ... }`.
- Keys (names/meaning as the state keys in `carlink/verbs.rs`; reuse
  `bcs_value`, `charge_value`, `climate_value`, `closures_value`,
  `media_value`, `sw_value`):
  - true/false: locked, frunk_open, trunk_open, tonneau_open (only for a car with
    a bed cover), charge_port_open, hvac_on, defrost_on, wheel_heat, bioweapon,
    windows_open, sentry_on, valet_on, limit_on, drive_enabled, cable_latched,
    charging, precond_on. **Not** guest_on, keep_acc, low_power, p2d_on (no
    Bluetooth read).
  - whole numbers >= 0: doors_open (bit mask), set_dc (**degrees C x 10**),
    limit_pct, amps, limit_mph, volume (**x 10**), sunroof_pct.
  - words: keeper (off, keep, dog, camp), cop (off, on, fan_only), cop_level
    (low, medium, high), update_state (none, available, scheduled, wifi_wait,
    downloading, installing).
- Each key on its own; leave out unknowns; never default. Keep the last value
  with its true monotonic age (no 10-minute cut). One unknown door must not drop
  `locked`. Leave bcs, gear, asleep, user_present as they are.
- **Reuse the telemetry daemon's existing climate, charge, closures and body
  controller readings.** Only media and software update need new reads, only
  while the car is already awake, about every 5 minutes. Never wake the car;
  never keep it awake; reads yield to commands and heating; a failed read is
  not retried in a loop. No extra round after a command (the daemon already
  re-reads).
- **Ignore `age_ms` when deciding whether the status changed** (otherwise a
  status every 2 s).
- A signed envelope over 6144 bytes is not sent today: if a status would be
  too large, send it without the `state` block. Report the largest size.
- Tests: each key from a made-up reading; unknowns left out; one unknown door
  keeps locked; ages grow with no new reading; no infotainment read and no wake
  while asleep; slow pace lets an idle car sleep; a waiting command goes first;
  every key fits the size limit; change detection ignores age_ms; oversize falls
  back to no state block.

### 3. Stability fixes (owner: "fix all of it")
Investigation of the code: `docs/handoff-stability-investigation.md` (its scope
note is wrong: the owner asked for this).
- **A. Watchdog.** `/usr/lib/systemd/system.conf.d/40-rpi-enable-watchdog.conf`
  (RuntimeWatchdogSec=1m) overrides Sentry USB's
  `/etc/systemd/system.conf.d/10-sentryusb-watchdog.conf` (15) because drop-ins
  sort by name. Rename ours to sort last (e.g. `99-...`), remove the old one,
  for installed Pis (runtime patch) and new installs. Consider
  ShutdownWatchdogSec/RebootWatchdogSec and bounded stop timeouts: the 23:10
  outage most likely was the update's reboot hanging in shutdown.
- **B. Stuck-Pi recovery.** Reboot a Pi alive at PID 1 but functionally dead
  ~5 min; safe against long archives, CIFS stalls, heavy SD writes, updates,
  setup, Travel/Away mode, a sleeping car, boot, clock jumps; must work with a
  hung SD card; rate-limited; configurable in sentryusb.conf.
- **C. Clock.** Root cause on the owner's network: the UniFi firewall blocks
  outbound UDP 123, so systemd-timesyncd never synced and car control refused
  all commands. The owner fixed it by hand with
  `/etc/systemd/timesyncd.conf.d/50-local.conf` (`NTP=192.168.1.1`); keep that
  working. Build: a "Time server" setting (Sentry USB's own drop-in), the
  DHCP-provided NTP server via a NetworkManager dispatcher, a nudge of
  timesyncd when a connection comes up, a timesync status API, and a UI warning
  "Time server not reachable (UDP port 123 may be blocked by your router)".
  Harmless where ntp/ntpsec is used.
- **D. Update log.** Every update step to `/mutable/sentryusb-update.log`
  (timestamped, ~1 MB with one rotation); fix update-path hazards from the
  investigation.

### 4. Then
Run every check (bash -n, all shell tests, cargo test, clippy 1.97 and 1.99,
`tools/check-carlink-vectors.sh`, notices `--check`, web tsc/eslint/tests),
commit on the main dev branch, point `claude/car-control-pi` and `main` at that
commit (the owner asked to push to main when done), release **test.60** (boot
pass 2 + stability + Part A/B, car control in), build a Pi 4 zip, and give the
owner the commit id for Sentry Mate. Sentry Mate asked that nothing with car
control be used on a car until it has reviewed the new commit.

## Facts from the owner's Pi 4 (Raspberry Pi OS trixie, kernel 6.18.60+rpt-rpi-v8)
- On test.59. Wi-Fi through a USB Realtek 8922AU (out-of-tree rtw89), network
  "MLO" (Wi-Fi 7 multi-link); drops at weak signal. Suggested moving the Pi to the
  non-MLO SSID.
- Boot timings on test.58/59: car got its drive at 15.8-17.1 s uptime;
  systemd-fsck-root 5.0 s (root had `tune2fs -c 1`), second image fsck came back,
  images checked serially. Boot pass 2 (`17098db`, in `19cd670`) addresses these;
  not yet measured on the Pi. Measure after the second reboot on the new build:
  `systemd-analyze blame | head -15` and `grep -a boot_phase= /mutable/archiveloop.log | tail -20`.
- 2026-12-12 evening: the Pi was down 21:24:55-21:27:13 and 22:51:13-22:56:45
  (heartbeat gaps in /mutable/sentryusb-ble.log). 2026-12-13 23:10: unreachable
  and no USB drive for the car until power-cycled, right as it auto-updated to
  test.59; nothing logged.
- The system drive sometimes cannot go back to read-only ("mount point is busy")
  after a manual rw remount; harmless until the next restart.
- Mobile Push fails with 403 "Invalid device secret": Sentry Connect needs
  re-pairing. Sentry Connect 2.0.3 (139) crashes on iOS 27.3 in
  BLEManager.swift:654 (`-[CBService properties]`): an app bug.

## Car control: other open items
- Spec questions to Sentry Mate in `docs/car-control-questions.md` (latest Q122,
  now accepted).
- Not built yet: key verbs, legacy scheduled charging/departure (lc/ld, Q114:
  fine to leave out of the first release).
