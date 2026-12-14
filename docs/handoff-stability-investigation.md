STABILITY TRACK: investigation only. I edited nothing, ran nothing on a device, and committed nothing. Repo: /home/user/Sentry-USB-Rusty-testing at 19cd670.

Scope note: the relayed user request (pi-message-f03e7a1.md) only covers Sentry Mate's car-control review items 1-11. This stability track comes from the workflow script, not from that file. It does not conflict with the request because it is read-only, but whoever schedules the A-D implementation should confirm the user wants it in the same round.

## Most likely cause of the 23:10 outage

The evidence fits a reboot that hung during shutdown better than a runtime freeze.

- **Why no logs.** The update requested a reboot (auto_update.rs:372, update.rs:185). The first unit stopped at shutdown is sentryusb-archive, because it has `Conflicts=/Before=shutdown.target` (crates/setup/src/system.rs:479-480). That stop takes down archiveloop and its child processes, including `kmsgmirror` (run/archiveloop:6272, started at :7924). So /mutable/kernel.log and archiveloop.log go quiet at the start of every shutdown. journald is volatile, so nothing else survives.
- **Why no drive and no Wi-Fi.** The unit's `ExecStopPost=disable_gadget.sh` takes the drive from the car, and NetworkManager stops later in shutdown.
- **Why the watchdog did not help.** Nothing in the repo sets `RebootWatchdogSec` or the reboot.target `JobTimeoutSec`, so systemd's defaults apply:
  - Phase 1 (units stopping): PID 1 keeps petting the watchdog. reboot.target only forces the reboot after its default `JobTimeoutSec=30min`.
  - Phase 2 (systemd-shutdown, final unmount and sync, then the kernel's reboot path, which runs device shutdown for the out-of-tree rtw89 USB driver, dwc2 and mmc): the hardware watchdog switches to `RebootWatchdogSec`, which defaults to 10 min.
  - The user power-cycled after about 5 minutes, before either limit ran out.
- **Evidence the user could look at** (no action from us): /mutable/sentryusb-updates/attempt.json and `<id>.shutdown.json`. The receipt is written by the transient handoff unit's ExecStop (auto_update_install.rs:24-57). If it exists, the outage was a hung shutdown. If it is missing, the hang came before or during the start of shutdown.
- **Other possibility.** A boot that hung before archiveloop started would look the same. B's boot deadline (below) covers that.

## A. Watchdog

**Root cause**
- The only writer is setup/pi/apply-runtime-patches.sh:424-446 (`apply_hardware_watchdog`). It writes /etc/systemd/system.conf.d/10-sentryusb-watchdog.conf.
- systemd sorts system.conf drop-ins by file name across all directories and applies them in that order. /usr/lib/systemd/system.conf.d/40-rpi-enable-watchdog.conf comes later, so `RuntimeWatchdogSec=1m` wins. Our 15 s never took effect.
- No setup path writes the file. Neither crates/setup nor setup/pi/setup-sentryusb does; new installs only get it because install-pi.sh:479-501 runs the patch script once.
- The patch also calls `remountfs_rw` (line 434) and never puts root or boot back to read-only.

**Design**
1. /etc/systemd/system.conf.d/99-sentryusb-watchdog.conf:
   ```
   [Manager]
   RuntimeWatchdogSec=15s
   RebootWatchdogSec=2min
   ```
   15 s stays within the bcm2835 hardware maximum of about 15.9 s. 2 min bounds a hung phase 2; it normally takes under 10 s.
2. /etc/systemd/system/reboot.target.d/99-sentryusb.conf:
   ```
   [Unit]
   JobTimeoutSec=5min
   JobTimeoutAction=reboot-force
   ```
   This bounds phase 1. The worst normal chain is archive 25 s, then the server 90 s, then the mount units, so 5 min leaves room. Optionally do the same for poweroff.target with `poweroff-force`.
3. Remove the 10- file.
4. Use the unlock-write-relock pattern from `apply_boot_priority_dropins` (apply-runtime-patches.sh:2420-2480): `findmnt` to see if root is ro, `mount -o remount,rw /`, write each file as `.new` then `mv`, `sync -f /`, remount ro. Then `systemctl daemon-reload`, which is needed for the target drop-in.
5. Apply `RebootWatchdogUSec` live, best effort:
   `timeout 5 busctl set-property org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager RebootWatchdogUSec t 120000000 || true`
   This protects the reboot the update is about to do. From memory these properties have been writable over D-Bus since systemd 245, and trixie ships 257; confirm with `systemctl show -p RebootWatchdogUSec`.
6. Keep RuntimeWatchdog at "takes effect next boot", with no `daemon-reexec` mid-OTA, as the existing comment argues.
7. Optional: in kmsgmirror's boot header, record `/sys/class/watchdog/watchdog0/bootstatus` and `vcgencmd get_rsts` (best effort, not verified) so a watchdog reset can be told apart from a power cycle.

**Files to change**
- Installed Pis: rewrite `apply_hardware_watchdog` in setup/pi/apply-runtime-patches.sh; it is already in the run list.
- New installs: add `WATCHDOG_DROPIN` and `REBOOT_TARGET_DROPIN` constants plus an install function to crates/setup/src/system.rs, called next to `install_archive_service` (crates/setup/src/archive.rs:355). Add the same heredocs to setup/pi/setup-sentryusb.

**Risks**
- At 15 s, a PID 1 stall over 15 s (a hung SD faulting PID 1's pages) resets the Pi. That is mostly what we want, but it is a false-reset risk under extreme SD stalls, and is probably why Raspberry Pi chose 1 min.
- `reboot-force` still goes through systemd-shutdown; `RebootWatchdogSec` backs it up.

**Tests**
- New test/hardware-watchdog.test.sh, modelled on test/boot-priority-dropins.test.sh: extract the function, override the target directories with env vars, stub mount, findmnt, systemctl and busctl. Assert:
  - 99- is written and 10- removed;
  - the file name sorts after `40-rpi-enable-watchdog.conf` (`LC_ALL=C sort`);
  - a second run is a no-op;
  - root is relocked when it started ro;
  - a failing busctl does not fail the patch;
  - no `daemon-reexec`.
- Rust test in system.rs that the constants match the patch heredocs byte for byte (the archive-service pattern).

## B. Stuck-Pi health check

**What exists today**
- storage_health.rs:485-515 runs a 5-minute metadata probe, but it lives inside the web server process and hangs with it.
- `/api/health` (router.rs:44, status.rs:1073) answers from memory.
- Nothing reboots a Pi whose PID 1 is alive.

**Design: a `sentryusb stuck-guard` subcommand** (the binary is already multi-call; main.rs:668 `run_subcommand`)

Unit sentryusb-stuck-guard.service:
- `Type=simple`, `Restart=always`, `RestartSec=10`, `OOMScoreAdjust=-900`, `Nice=-5`.
- Normal default dependencies, so it stops early in shutdown and never acts during one. Shutdown hangs are A's job.
- No `FailureAction`: a dead guard never causes a reboot.

Hung-SD safety:
- At start: `mlockall(MCL_CURRENT|MCL_FUTURE|MCL_ONFAULT)`, which locks only pages actually used and keeps memory small on 512 MB boards.
- Pre-open /proc/sysrq-trigger (writes are always allowed for root, whatever the `kernel.sysrq` mask says), /dev/kmsg and /proc/diskstats.
- Run every code path once at startup, including a dry run of the reboot path, so its pages are faulted in and locked.
- Resolve the device numbers backing / and /mutable once, from /proc/self/mountinfo.
- Read config once at startup.
- The decision loop never reads files or execs. It does pread on the pre-opened diskstats fd, connects on loopback sockets, and checks atomics updated by probe threads that are allowed to hang.
- All windows use the monotonic clock (`Instant`), so clock steps don't affect them.

Health signals, sampled every 10 s:
- **S1, storage stuck.**
  - (a) The /mutable probe has been outstanding for at least T without returning. Each probe is open + append a timestamp + fdatasync of /mutable/.sentryusb-alive, once a minute, in its own thread. A probe that errors (ENOENT, EROFS, not mounted) counts as alive-but-failing, never as stuck.
  - (b) On the block device behind /mutable or /, diskstats shows in-flight > 0 at every sample and reads-completed plus writes-completed unchanged across T. This separates "slow but progressing" (completions keep rising) from "hung".
  - S1 = (a) AND (b).
- **S2, web server dead.** No complete HTTP response from `GET http://127.0.0.1:80/api/health` within T (probe every 30 s with a 10 s timeout). The port is from setup-sentryusb:521; take `SENTRYUSB_PORT` if set. Connection refused and timeout both count.
- **S3, archiveloop silent.** A heartbeat in tmpfs is older than T or missing. Add to archiveloop a subshell loop that runs `touch /run/sentryusb-archiveloop.alive` every 30 s, an external command, so it proves exec still works.

Reboot only if the guard is armed AND S1 AND S2 AND S3 have all held continuously for T.
- Armed means: enabled, uptime at least 10 min (keeps boot-time fsck and setup out, and caps loops even when records can't be written), no valid hold, and under the rate limit.
- T defaults to 5 min. Config: `STUCK_RECOVERY_ENABLED=true`, `STUCK_RECOVERY_MINUTES=5` (clamped 3-60), `STUCK_RECOVERY_MAX_PER_HOUR=2` (0 = log only).
- Document these in pi-gen-sources/00-sentryusb-tweaks/files/sentryusb.conf.sample.

Holds:
- /run/sentryusb-health-hold contains an expiry in unix seconds, capped at 2 h so a crashed holder can't disable the guard forever.
- Set by: the update lock (`acquire_update`, update.rs:25), startup migration, setup, storage repair, xfs repair and fsck paths.
- The guard reads the file only from a probe thread.

Before rebooting:
1. Write a reason line to /dev/kmsg (in memory).
2. A thread appends the same line to /mutable/sentryusb-recovery.log (capped at 64 KB, trimmed at startup) and fsyncs. Wait at most 5 s.
3. Write `s` to sysrq-trigger (emergency sync, asynchronous), sleep 5 s, then write `b`.

Never use `systemctl reboot` or `reboot-force` here: both walk unit stops and unmounts, which hang on a dead SD.

Rate limit:
- At startup, count recovery-log entries in the last hour. Entries timestamped in the future also count, to allow for a clock behind before NTP.
- At the limit, log once to kmsg and the file, then stay up.
- If records can't be written, the 10-min arming delay still caps reboots at about 4 per hour.

Cases that must NOT reboot, and why each is safe:
- Long archives: SD completions rise and the server answers.
- CIFS/NFS stalls when the network drops: the probe uses fdatasync on its own file, never sync or syncfs, so a dead share doesn't block it. archiveloop stuck on /mnt/archive alone fails only S3.
- Heavy SD writes (snapshot copy, fsck, clip ingest): completions rise, so (b) fails.
- Updates and setup: holds, plus the probes stay healthy.
- Travel Mode or Away hotspot, no Wi-Fi: only loopback is probed.
- Car asleep or gadget idle: none of the signals depend on the car.
- Gadget stall: gadgetwatchdog handles it, and the SD is fine.
- User stopped services: the SD is fine.
- /mutable not mounted: the probe errors rather than hangs.
- Shutdown in progress: the guard is stopped first.
- OOM thrash: page-ins count as completions.
- Boot hang: the 10-min arming delay means B does not act. Optional extension: a 20-min boot deadline (multi-user.target not reached), off by default.

**Files**
- New crates/sentryusb/src/stuck_guard.rs plus the subcommand.
- archiveloop heartbeat.
- Hold writers in update.rs, migrate.rs and storage_repair.
- Installed Pis: an `apply_stuck_guard` runtime patch. Install the unit only when `/opt/sentryusb/sentryusb --help` lists stuck-guard (same test as `refresh-archive-scripts`, update.rs:676); enable it, daemon-reload, and don't start it mid-OTA (next boot).
- New installs: a unit constant in crates/setup/src/system.rs and setup-sentryusb.

**Tests**
- Rust units for the pure decision function, with a fake clock and fake samples:
  - each signal alone never reboots;
  - all three below T don't reboot;
  - a probe error is not "stuck";
  - rising completions veto;
  - hold, expired hold, arming delay and rate limit (including future timestamps);
  - config parsing and clamping.
- An integration test with a probe thread blocked on a pipe, proving the decision loop still ticks.
- Shell tests: the archiveloop heartbeat exists; the patch is idempotent and gated on the subcommand; the unit has no FailureAction.

## C. Clock

**Root cause (high confidence)**
- /etc/resolv.conf is a symlink to /tmp/resolv.conf: readonly.rs:306-334, setup/pi/fix-readonly-networking.sh:78-90.
- It is filled by the NM dispatcher (readonly.rs:997-1014) and seeded by tmpfiles.
- The stock systemd-timesyncd.service has `PrivateTmp=yes` (from memory of the upstream unit; the user can confirm with `systemctl show systemd-timesyncd -p PrivateTmp`). Inside the service, /tmp is empty, so the symlink dangles. glibc then falls back to 127.0.0.1:53 and every lookup fails. timesyncd logs resolve failures only at debug level and keeps cycling through 0-3.debian.pool.ntp.org.
- That matches every observation exactly: "Network configuration changed, trying to establish connection" (so it thought it was online), Server "n/a (3.debian.pool.ntp.org)" (a name but no address), Poll interval 0 (`manager_begin` never ran), Packet count 0, Status "Idle.".
- Debian 12's ntpsec (`PrivateTmp=true`, from memory) and chrony would likely fail the same way.

**Ranked candidates**
1. **PrivateTmp hides resolv.conf.** Near certain.
2. **DNS not ready before the network.** Would heal on timesyncd's retries; does not explain hours without a sync.
3. **Waiting for systemd-networkd's online state.** Ruled out. networkd only runs on Armbian (setup/pi/networkd-ap.sh:30-37). Without networkd, `network_is_online()` returns true, and the "trying to establish" lines prove timesyncd thought it was online.
4. **Read-only state dir.** Ruled out: the service is active, and StateDirectory with the correct owner needs no write. New installs get tmpfs (make-root-fs-readonly.sh:470-477, readonly.rs:877-882); installed Pis don't, which is harmless.
5. **Clock file / other sandboxing.** No.

**Fix (works whichever is true)**
1. `/etc/systemd/system/systemd-timesyncd.service.d/sentryusb-dns.conf` containing `[Service]` and `PrivateTmp=no`. Write the same for ntpsec.service, ntp.service and chrony.service only if installed. `ProtectSystem=strict` still keeps /tmp read-only for the service.
2. `/etc/NetworkManager/dispatcher.d/60-sentryusb-timesync`. It sorts after 50-write-resolv-conf, so resolv.conf is already written. On `up`, `dhcp4-change` or `connectivity-change` (full), if `timedatectl show -p NTPSynchronized` is not `yes`, run `systemctl try-restart` on whichever of systemd-timesyncd, ntpsec or chrony is active, under a timeout. A synced daemon is never restarted.
3. Leave archiveloop alone: `set_time` and `restore_clock_from_checkpoint` already skip a synced clock (run/archiveloop:5759, 5785).
4. Optional later: move resolv.conf to /run, which also fixes every PrivateTmp service.

**Files**
- Installed Pis: `apply_timesync_dns` patch (both files; daemon-reload; `try-restart` the active NTP daemon only if not synced).
- New installs: readonly.rs `install_nm_dns_config` plus a new constant; setup/pi/make-root-fs-readonly.sh and fix-readonly-networking.sh.

**Risks**
- Restarting an unsynced ntpd discards nothing useful.
- If the drop-in is skipped where the unit is absent, a later `apt install ntp` misses it; the dispatcher covers that case.

**Tests**
- Patch test: drop-ins written only for installed units, idempotent, relocks root.
- Dispatcher test with stubbed timedatectl and systemctl, covering synced/unsynced, each daemon, and an unrelated action.
- Rust test that the readonly.rs constants equal the patch heredocs.

## D. Updater log and update-path hazards

**Persistent update log**
- New module crates/api/src/update_log.rs. One writer thread fed by a bounded channel, so callers never block on the SD; drop on full.
- Format per line: RFC3339 local time, uptime, boot_id prefix, message. Append with O_APPEND, one write per line, then fdatasync (in the writer thread).
- Rotate to /mutable/sentryusb-update.log.1 when the file passes 1 MB.
- Feed it with:
  - a tracing Layer filtered to the update targets: update, auto_update, auto_update_install, update_attempt, update_file, release_download, and sentryusb::migrate;
  - a helper wrapping every `hub.broadcast("update_status", …)`;
  - explicit lines for the patch script's stdout and stderr, which are discarded on success today (update.rs:1058-1068, migrate.rs:195-203), the reboot request, the `await_reboot` result, the shutdown receipt, and startup verification (auto_update.rs:433-458).
- Show it:
  - add a section to the diagnostics script next to the persistent kernel history (healthcheck.rs:730-732): `timeout 2 tail -200 /mutable/sentryusb-update.log`;
  - add `"update"` to `log_path` (logs.rs:15-28), plus a front-end entry in web/.
- Also add a shutdown trace: a transient unit started just before reboot that writes `systemctl list-jobs` to /dev/kmsg and the update log every 5 s. It opens and closes the file per line so /mutable can still unmount.

**Hazards found**
1. **Unbounded shutdown.** No `RebootWatchdogSec` or reboot.target `JobTimeoutSec` (see A). `await_reboot` waits forever while the system reports "stopping" (update.rs:207-225). Fix in A.
2. **All logging dies when shutdown starts.** kmsgmirror is a child of archiveloop (archiveloop:6272), stopped first. Fix: the shutdown trace above.
3. **Root remount can block the web server indefinitely.** `WritableRoot` Drop runs blocking `sync -f` and `mount -o remount,ro` with no timeout, and takes a blocking flock (crates/config/src/rootfs.rs:65-78, 246-270). It runs on tokio worker threads: the end of `install()` (update.rs:~597), the `Staged` drop (auto_update_install.rs:6-22), migrate.rs:126. A stalled SD pins a worker, and repeats can wedge the server. Fix: a timeout plus spawn_blocking or a dedicated thread. Test: fake Mounts that blocks; Drop returns within the bound and keeps the record.
4. **Plain global `sync` in runtime patches.** apply-runtime-patches.sh:614, 725, 800, 966, 1215, 1825, and the relock blocks near 2295, 2465 and 2513. A global sync waits on a stalled CIFS/NFS mount, which is exactly what rootfs.rs:67-68 warns about. The 30 s timeout (update.rs:1058, migrate.rs:197) uses `kill_on_drop`, which kills only bash (crates/shell/src/lib.rs:38-44). `sync` and `mount` children survive, and root can be left half-relocked. Fix: `sync -f /`; run the helper in its own process group and kill the whole group. Test: grep test for a bare `sync`; a Rust test that the group kill reaps grandchildren.
5. **Patches leave root and the FAT boot partition writable until reboot.** `remountfs_rw` with no relock: lines 110, 272, 434, 474, 1208, 1251, 1358, 1541, 1747, 1844. A power cut during or after an update can corrupt /boot/firmware, which has no journal, so the Pi may not boot. Fix: shared `with_root_rw` helper (root only, relock). Test: a stubbed mount log shows boot is never remounted and root goes back to ro.
6. **Slow server stop at every update reboot.** sentryusb.service has no `TimeoutStopSec` (setup-sentryusb:507-527), so the default 90 s applies, and graceful drain waits on the archiveloop handoff connection (`curl --max-time 1800`, archiveloop:1450) while the server sits in `await_reboot`. Fix: `TimeoutStopSec=20` via a patch and setup.
7. **Failed `reboot` after files are installed.** If `reboot` fails after `commit` (auto_update.rs:372), the attempt is marked failed with new files in place. The next boot then skips migration ("Previous automatic update failed", migrate.rs:110-112), leaving a new binary with unmigrated scripts. Fix: retry with `systemctl reboot --no-block`, falling back to `reboot -f`. Test with a stubbed runner.
8. **Gadget teardown can't always be killed.** `disable_gadget.sh`'s `echo > UDC` (run/disable_gadget.sh:21) can block in D state behind a stuck file-storage thread. It is bounded only by `TimeoutStopSec=25` and then abandoned. Covered by the bounds in A.

Not a hazard: the drive stays presented during auto-update, because archive_clips reconnects before the handoff (archiveloop:5628-5650) and the handoff runs after it (:8022).

**Tests for D**
- update_log: rotation past 1 MB gives exactly one `.1`; each line is readable right after logging; timestamp format; the target filter takes update targets and drops others; a full channel doesn't block.
- Diagnostics script contains the update-log section; logs.rs maps `"update"`.

## Checks to run after implementation

- `cargo clippy` with toolchain 1.97, and `rustup run 1.99 cargo clippy --workspace --all-targets --locked -- -D warnings -A unknown-lints` with `CARGO_TARGET_DIR=/tmp/claude-0/s/447886412273/scratchpad/target99`; delete that directory afterwards.
- `bash -n` on run/archiveloop and setup/pi/apply-runtime-patches.sh, as CI does (.github/workflows/build.yml:381).
- The new test/*.test.sh files. test/auto-update-cycle.test.sh is a known pre-existing failure.