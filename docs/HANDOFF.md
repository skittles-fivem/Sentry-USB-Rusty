# Handoff: state of the fork on 2026-12-14

Read this first in a new session. It covers what is released, what is pending,
and the facts gathered from the owner's Pi.

## Branches and releases (repo skittles-fivem/Sentry-USB-Rusty)

| Ref | Commit | What it is |
|---|---|---|
| `claude/inspiring-thompson-g3pghe` (main dev branch) | this commit | Everything (= test.61 and a CI fix). Car control is merged in and stays in every build from now on (owner's request). |
| `main` | same | Same as the main dev branch. |
| `claude/car-control-pi` | same | Same as `main`. Sentry Mate reviews car control here. |
| Release `v3.28.10-test.59` | `80b1f41` | Before test.60. On the owner's Pi 4. |
| Release `v3.28.10-test.60` | `bcaef67` | Boot-speed pass 2, stability, car control review and car state. |
| Release `v3.28.10-test.61` | `7931aba` | All fixes of Sentry Mate's five review rounds, contract v1.3.4. Not run on a real Pi yet. |

Official upstream: `https://github.com/Sentry-Six/Sentry-USB-Rusty.git` main (read
only, `git fetch <url> main`). Nothing new upstream as of this date.

### How releases are built
- Online: `gh api -X POST repos/skittles-fivem/Sentry-USB-Rusty/actions/workflows/build.yml/dispatches -f ref=<branch> -f 'inputs[release_version]=v3.28.10-test.N' -F 'inputs[publish]=true' -f "inputs[release_notes]=$(cat notes.md)"`. About 20 minutes.
- CI uses Rust **1.99**. Run clippy on 1.99 locally before pushing (`rustup run 1.99 cargo clippy --workspace --all-targets --locked -- -D warnings -A unknown-lints`); 1.99 added `chunks_exact_to_as_chunks`, which broke test.59 once.
- Adding a dependency needs `python3 -I tools/third-party-notices.py` (web/public/THIRD-PARTY-NOTICES.txt); CI runs `--check`.
- Local Pi 4 zip: build web (`npm run -s build -- --configLoader native`), copy `web/dist` to `crates/sentryusb/static` (gzip files over 1 KB), cross-build `sentryusb`, `sentryusb-tesla-telemetry` and `sentryusb-ble-action` for `aarch64-unknown-linux-gnu` with `RUSTFLAGS="-C target-cpu=cortex-a72 -C target-feature=-aes,-sha2"`, then `python3 -I tools/make-update-zip.py --board linux-arm64-a72 ...`.
- Known pre-existing shell test failure: `test/auto-update-cycle.test.sh`.

## Done for test.60

Boot-speed pass 2, and everything that was pending here before:

- **Sentry Mate's review (11 points, Q122)** and its second list (ids 85, 135,
  138, 142, 146). How it works now: `docs/car-control-pi-design.md`; the
  questions and answers: `docs/car-control-questions.md` (up to Q125; Q125 is open).
- **Car state in every status** (`vehicle.state`). The telemetry daemon hands
  its readings to the server in `/run/sentryusb-carlink-readings.json`
  (`crates/tesla_ble/src/carlink/readings.rs`). Largest status: 6095 of 6144
  bytes; a larger one goes out without `state`.
- **Watchdog**: `99-sentryusb-watchdog.conf` (15 s, 2 min for a restart), and
  restarts and power-offs that hang are forced after 5 minutes.
- **Stuck-Pi recovery**: `sentryusb stuck-guard`
  (`crates/sentryusb/src/stuck_guard.rs`), about 5 minutes, at most 2 an hour.
- **Clock**: Time server setting, the router's own time server, a status and a
  warning (`crates/api/src/time_sync.rs`, `setup/pi/nm-timesync.sh`).
- **Update log**: `/mutable/sentryusb-update.log`
  (`crates/api/src/update_log.rs`), and safer update restarts.

### To check on a real Pi (nothing of this ran on one yet)
After the update and its restart:
- `systemctl show -p RuntimeWatchdogUSec -p RebootWatchdogUSec` gives 15s and 2min;
  `systemctl show reboot.target -p JobTimeoutUSec` gives 5min.
- `systemctl status sentryusb-stuck-guard` is active; note its memory use.
- `tail -50 /mutable/sentryusb-update.log` shows the update, with `[shutdown]` lines.
- Settings shows the clock as synced and from which server.
- A server given by name works (PrivateTmp), and NetworkManager passes the
  router's time server (`DHCP4_NTP_SERVERS`).
- A hand-written `/etc/systemd/timesyncd.conf.d/50-local.conf` is still used first
  (since test.61 only if it answers).
- Boot timings, see below.
- The 15 s watchdog during first-time setup (apt work), and whether the media and
  software version reads keep the car awake longer.

### Known and left as it is
- The update page gives up after 5 minutes although the patch script may now
  take up to 2; the update goes on.
- The Bluetooth bundle download is not cleaned of addresses; the diagnostics
  report is.

## Done for test.61

Fixes for Sentry Mate's review of `bcaef67`: 15 of its 16 points, mainly
battery heat never ending without an off (2 h + 30 min bound, full disk, clock
jump), the re-lock after an unlock or remote-start that may have happened, and
optional reads that no longer mark Bluetooth as broken.

Contract v1.3.4 (Sentry Mate `f4c760f`) is built, E.2 included: a Climate or Max
stop that can't read the gear is tried again every 60 s; after the 2 h cap (and
three tries in a row) the heating ends without an off, as an error that says to
check the car. See "v1.3.4" in `docs/car-control-pi-design.md`. Q125 (that error
is shown before `off`) is accepted. Sentry Mate has yet to copy the 13 new cases
of `crates/carlink/vectors/pi-extra/park.json`.

Review of `4cff6b2`: all four points are fixed (off tried for 30 min after a
restart, no car contact while the state cannot be saved, no re-lock with something
open after a remote start, a release is installed by itself at most 3 times). A
stop for a moving trunk or tonneau is cancel, final, then the stop; the telemetry
poll after such a motion waits 8 s (`crates/tesla_telemetry/src/motion_hold.rs`).

Review of `1d84071a`, findings 3 to 5: battery heat's "check the car" now outlives a restart and a deleted schedule until an accepted off, a sleeping car or a new run settles it, and the warm-up's own off records nothing once a person's Stop ended that heating.

Review of `de6e5bc0`, all points: running install-pi.sh again gives a given-up version its startup steps back, a manual install always runs them (the old "done" marker goes), the staging folders of failed automatic installs are removed, and the Schedules page says when the Pi is still trying to stop the heating of a deleted schedule (`stopping` in `GET /api/battery-heat`).

test.60 said to leave battery heating schedules off; test.61 lifts that.

## After test.61

**Clock synced soon after the network is up.** The owner's Pi stayed "Clock not
synced" for minutes after a start: its own file names only the router, the
router does not answer, and a server set in a file turns timesyncd's built-in
list off. Now:

- One list, always: servers set on the Pi (files by name, the Time server
  setting), the main gateway, the router's DHCP offer, then Debian's pool,
  Cloudflare, Google and NIST by name, and two fixed addresses for when names
  cannot be looked up. `setup/pi/nm-timesync.sh` writes it to
  `/run/systemd/timesyncd.conf.d/90-sentryusb-dhcp.conf`, which starts with an
  empty `NTP=` so its order holds. Files on the disk are only read. That line
  also hides a file edited later, so the server looks once a minute (and when the
  page opens) whether they changed, makes the list again (`sentryusb-check`) and
  restarts timesyncd, also while synced.
- While unsynced all are asked at once (`sentryusb ask-time-servers`, 2.5 s at
  most), those that answer go first, then timesyncd is restarted once. A server
  whose time is more than 5 s from what most others say goes last (one against
  one: the earlier time is the wrong one). Without the program or an answer the
  order stays as it was; a new list is in its plain order.
- A server that answers alone (the router, before the internet is up) is used:
  better than no clock. Not when it is more than 2 minutes behind
  `/mutable/clock_checkpoint`, older than the program (build date), or more than 5
  years ahead of all the Pi knows: then it is left out of the list (`# left-out=`
  in the file) until a later round finds its time right. timesyncd does not ask it
  meanwhile, so the server also asks again without internet, every 5 minutes
  while one is left out and the clock is unsynced. Names for the same address count
  as one server, and so do all local addresses together (private, link-local, the
  Pi's own networks): the router has several. Several servers that agree win over all of this. The checkpoint
  may be the wrong one, so after 3 minutes online without a sync a lone server that
  is only behind the checkpoint is used after all (of several the latest); one older than the program or
  years ahead never is.
- After every new connection a synced clock is compared once with what several
  servers agree on (`sentryusb-compare`), when NetworkManager says the internet
  is there or at the once-a-minute look while online. timesyncd is restarted only
  if the clock is more than 5 s off, and then it is looked at once more. Five
  rounds at most per connection. Only with timesyncd: chrony and ntp look after
  their clock themselves. The kernel's sync state is only read.
- While online and unsynced the server does that again after 15, 30 and 60 s,
  then every 3 minutes (`Retry` in `crates/api/src/time_sync.rs`).
- archiveloop's `set_time` lets timesyncd do it first (about 10 s) and steps the
  clock only when that fails, as a stepped clock counts as unsynced.
- Without NetworkManager nothing of this runs, as before.
- Open: a checkpoint saved while the clock was ahead stays ahead (it only goes
  forward). Without internet a good local time server then stays left out when it
  is the only one that answers. A lone server that is wrong but less than 5 years
  ahead cannot be told from a right one, and is used.

**An open page reloads itself after an update** (`web/src/lib/update/pageVersion.ts`):
once per version, or a notice with a button while something is unsaved. Pages from
test.61 or older need one reload by hand.

**Wi-Fi rejoins home after a drive.** Owner on test.61: after driving and coming
back home the Pi did not reconnect by itself. Read-only trace in
`/c/sentry-usb-pi-tools/wifi-trace.md`. Changed:

- `/var/lib/NetworkManager` is a tmpfs, so after every start each saved network
  looked never joined, and a weak first join then asks for a new password, fails
  "no-secrets" and NetworkManager stops trying. The runtime patch
  `apply_nm_timestamps` installs `/usr/local/sbin/sentryusb-nm-timestamps`, run by a
  NetworkManager.service drop-in (`ExecStartPre`) before NetworkManager starts: it
  gives every saved Wi-Fi client profile without a time the time 1 in
  `/var/lib/NetworkManager/timestamps` (`[timestamps]`, `<uuid>=<seconds>`). Times
  NetworkManager wrote stay. From the next restart on.
- (Moved to run/wifi-keeper after test.63, see below.) Backstop in archiveloop while
  waiting for the archive: about once a minute, when
  no hotspot is up and nothing blocks (Travel Mode, setup, update, first 2 minutes),
  the client interface (found as the link watchdog finds it) is "disconnected" and a
  saved network is in its scan list, `nmcli --wait 30 connection up` for that
  profile. No disconnect, no adapter reset, not in the watchdog's backoff; skipped
  while a recovery holds the lock.
- Link watchdog: an adapter that scans and sees networks, none saved, is out of
  range even right after a kernel fault, so nothing is reset while driving away.
  mac80211's "authentication/association ... timed out", "Connection to AP ... lost"
  and deauthenticated/disassociated lines no longer count as adapter faults.
- `wifi_cycle` no longer runs `nmcli device disconnect wlan0` / `device connect
  wlan0`: after removing ap0 it brings the saved profile up on the real client
  interface.
- The time only helps when joining takes too long. When the link drops during the
  password exchange NetworkManager asks for a new password whatever the time says
  (from its source): only asking it to join again helps then.
- Not verified on a Pi: the NetworkManager version trixie ships (the
  "never joined asks for new secrets" rule and the timestamps file format are from
  upstream NetworkManager), and whether the owner's profiles live in
  `/etc/NetworkManager/system-connections` or `/run/NetworkManager/system-connections`
  (netplan); the script reads both.

To check on the Pi (read-only): `cat /var/lib/NetworkManager/timestamps` lists each
saved Wi-Fi profile's uuid right after a restart; `systemctl cat NetworkManager`
shows `sentryusb-timestamps.conf`; `grep -a 'Wi-Fi: ' /mutable/archiveloop.log | tail`
shows the backstop's joins; `grep -a 'Wi-Fi link watchdog' /mutable/archiveloop.log |
tail -20` shows "no saved network is in range; not recovering" after leaving home,
not "step 2" or "step 3".

**No command limits unless the owner sets one** (contract v1.3.5, Sentry Mate
`fb89857`): see "Car control: other open items" below and Q126.

To check on the Pi: `journalctl -b -u NetworkManager-dispatcher -u systemd-timesyncd`
shows one "restarted systemd-timesyncd" and the first sync right after it;
`cat /run/systemd/timesyncd.conf.d/90-sentryusb-dhcp.conf` shows the list;
`/run/sentryusb-timesync/compare` is gone a few minutes after the internet is there.

Known and left (rare, a router that serves a wrong time as a good one, no internet):
a router silent in the first round is in the list unjudged, so one that starts to
answer wrongly later is believed until the comparison once online.

Also left: with the saved time ahead of the true one and no internet at all, several
local time servers that agree stay left out too, not only a single one (the 3 minutes
count only while online). Control refuses commands until the Pi has been online.

## After test.63

**Wi-Fi always comes back when the network is usable** (not run on a Pi yet). Joining
no longer depends on what archiveloop is doing.

- `run/wifi-keeper`, service `sentryusb-wifi-keeper` (own process; needs neither
  archiveloop nor the web server; makes no `iw`/`ip` call, those can hang with the
  driver). Once a minute, only while no Wi-Fi is connected:
  1. Join: every disconnected Wi-Fi interface is scanned and a saved network in range
     brought up, unless NetworkManager is connecting or connected by then, or a
     hotspot, setup or update started (looked up again right before); a failed one
     goes to the back of the queue; a hidden one is tried every 10 minutes. Also in Travel Mode, during an archive, after a setup that
     stopped with an error. A network tied to an interface missing for 5 minutes may
     use another one until the next restart (NetworkManager's memory only).
  2. Restart wpa_supplicant and NetworkManager: no answer, or all Wi-Fi "unavailable",
     for 5 minutes, or 15 failed joins in a row (not reset by NetworkManager trying by
     itself in between or by an empty scan; reset when a scan shows no saved network).
     Again after 30 min, 1 h, 2 h, 4 h.
  3. Restart the Pi, last resort, after 45 min offline and only with a fault shown:
     driver hung (`/run/sentryusb_wifi_link.wedged`), a recovery holding the lock for
     30 min, the USB adapter that used to work gone for 30 min, services restarted
     without help. Never for "out of range", nor for a network in range that can't be
     joined: a changed password or weak signal looks the same, and the link watchdog
     already resets the adapter for it. Not with the car writing in the last 10 min, a driving gear, a
     hotspot, Travel Mode, unfinished setup, update, health hold, snapshot, disk check
     or archive (that one for 2 h at most). At most two in a row until Wi-Fi worked for
     10 min; after one the next needs 6 h uptime. Counted in
     `/mutable/sentryusb_wifi_restarts` before the restart; no count, no restart.
  `WIFI_LINK_WATCHDOG=no` leaves only 1. Installed by the update
  (`apply_wifi_keeper`), setup and `configure.sh`; runs from the next boot.
- Link watchdog (archiveloop): a gateway that doesn't answer the address lookup either
  is dead even if it never answered since the start; while the backoff holds the resets
  back, a connected but dead link is connected again every 5 minutes; 30 minutes
  without any network in the scan counts as an adapter fault; the adapter is remembered
  in `/mutable/sentryusb_wifi_link.state`, so one missing since the start is recovered
  too, and one that came back under another name is found; a failed setup no longer
  blocks it. Both Wi-Fi workers are started again when they end.
- `sentryusb-archive.service`: `StartLimitIntervalSec=0`, `RestartSec=5`. systemd gave
  up for good after five quick ends.
- Automatic Away Mode: with the hotspot on, no clear GPS position for 5 minutes (a fix
  counts for 15) and nobody connected to the hotspot, the server turns it off for up to
  two minutes, looks for a saved network and joins it. Connected: the hotspot stays
  off. Not seen or not joined: back on, next look after 30 minutes; if that start
  fails it is repeated without a GPS fix too, unless Wi-Fi has connected by then. The timer mode is never touched.

Still open: an adapter that sees the network but never joins it, even after the
resets (no Pi restart, see above); broken adapter or no power, changed password, router off, signal too weak;
a hidden network saved without "hidden"; `autoconnect=no`; the Away Mode timer (up to
24 h) and automatic Away Mode while a device stays on the hotspot; connected to another
saved network at home (a working connection is never dropped); a hung driver while
Sentry Mode keeps the car writing, or after two restarts without success; an adapter
that scans without error but stays deaf after its resets (it can't be told from a place
without Wi-Fi, so no restart); connected but dead after all resets (looks like a router
fault, so no restart); a leftover hotspot interface takes 5 to 30 minutes to go.

To check on the Pi: `systemctl status sentryusb-wifi-keeper`;
`grep -a 'Wi-Fi: ' /mutable/archiveloop.log | tail`; whether a restart cuts power to the
USB adapter (if not, it may not cure a hung one).

## USB data drive: UAS turned off when it needs it (not run on a Pi yet)

The kernel's `usb-storage.quirks=vvvv:pppp:u` (cmdline.txt) makes a USB drive use plain
usb-storage instead of UAS. Some USB SSDs reset, stall or give I/O errors under UAS on a Pi.

- One list for setup and the server: `KNOWN_UAS_QUIRKS` in `crates/setup/src/uas_quirks.rs`,
  twin `KNOWN_UAS_QUIRK_DEVICES` in `setup/pi/setup-sentryusb` (a Rust test checks they match;
  `test/uas-quirks.test.sh` runs the shell function). 7 entries, 83 of the kernel's 127
  characters (12 per entry). Keep it to drives with real reports.
- The owner's SanDisk Portable SSD 2 TB (E30, SDSSDE30-2T00) is `0781:55b0` (smartmontools'
  drivedb lists that exact model with that ID; not read from the owner's drive yet). It is **not**
  on the list: no report of it failing under UAS, and it may not even offer UAS (check
  `lsusb -t`: `Driver=uas` or `Driver=usb-storage`). If it fails under UAS, the error trigger
  below adds it. Left off too: `0781:55e8` (the kernel ignores UAS for it since 6.12),
  55af/55ae/558c (no merged fix or no UAS evidence).
- Setup still adds the whole list. `crates/api/src/uas_quirk.rs` runs at every server start
  (every boot and after every update). It looks only at the data drive (`DATA_DRIVE`, and only
  if it is the disk holding `/backingfiles`), only when it is on USB (NVMe, SD: nothing) and
  still bound to `uas`, and adds only that drive's entry when
  - the drive is on the known list (at once), or
  - the kernel log shows it failing under UAS: 2 bad episodes within 15 minutes. An episode is
    a burst of lines about the drive less than 10 s apart; it is bad with a UAS reset-handler
    run (`uas_eh_*_reset_handler start`) or a USB reset of its port plus a failed command.
    One episode (however many lines), episodes hours apart, and episodes within 60 s of
    `Undervoltage detected` (power, not UAS) do not count; `hostbyte=DID_OK` failures (the
    drive's own medium errors) are not counted. Lines come from storage-health's `/dev/kmsg`
    reader and must name the drive (`[sda]`, `dev sda,`, `scsi hostN:`, `usb 2-1:`); after the
    drive drops off and comes back as sdb/host1 on the same port, the new names are followed.
  It waits while setup runs (or is about to apply saved settings), then, inside
  `WritableRoot` and under `sentryusb_setup::env::cmdline_lock` (which setup's own cmdline
  edits hold too), reads cmdline.txt again, writes it atomically and reads it back. It never
  writes a cmdline.txt that is empty, has no `root=`, or has more than one line, keeps every
  other entry and flag, and skips (with the line to add by hand in
  `/mutable/archiveloop.log`, tag `[uas-quirk]`) over 127 characters or with two quirks
  parameters. A locked boot partition or failed write is tried again after 1 and 5 minutes.
  It never reboots, rebinds drivers or writes `/sys/module/usb_storage/parameters`: the change
  takes effect at the next restart.
- To check after a restart: `lsusb -t` shows `Driver=usb-storage` for the drive;
  `dmesg | grep -i -e 'Quirks match' -e 'UAS is ignored'` shows
  `Quirks match for vid 0781 pid 55b0: 800000` and `UAS is ignored for this device`.
  `grep -a uas-quirk /mutable/archiveloop.log` shows what the server did.
- To undo by hand: `/root/bin/remountfs_rw`, change the entry in `usb-storage.quirks=` in
  `/boot/firmware/cmdline.txt` to `vvvv:pppp:` (empty flags; keep it one line), restart. Any
  entry for the id counts as set by hand, so neither setup nor the server adds it again.
  Removing the entry entirely lets setup (for a listed drive) or the error trigger add it back.
- If errors go on under usb-storage, suspect power (a Pi 4's USB ports share 1.2 A).

## Removable USB car drive with SD fallback (branch `removable-drive`, not run on a Pi yet)

The owner wants to unplug the 2 TB SSD for other things without the Pi breaking. Opt-in
(`REMOVABLE_USB_DRIVE=true`), only without `DATA_DRIVE`: settings, keys, logs, the database and the
media images stay on the SD card; the car records on the USB drive and, while that is away, on
the SD card's own `cam_disk.bin`. Without the mode nothing changes.

- **Stores.** `sd` = `/backingfiles` as always. `usb` = `/backingfiles-usb`: one XFS partition,
  label `backingusb` (never `backingfiles`: label lookups and fstab checks match that), holding
  `cam_disk.bin`, `snapshots/` and the marker `.sentryusb-store.json`. It is not in fstab (no boot
  wait, no systemd remount) and is mounted `nouuid` (a drive that dropped off leaves its old
  superblock alive). Paths: `crates/config/src/stores.rs` and its shell twin `run/stores.sh`.
- **Which drive the car is on** is one word in `/run/sentryusb/active-store`. No file means `sd`.
- **`sentryusb drive-watch`** (`crates/sentryusb/src/drive_watch.rs`, unit
  `sentryusb-drive-watch.service`, installed only in this mode) decides. It polls every second,
  follows `/dev/kmsg`, and reads the image with `O_DIRECT` every 5 s (EIO, or 20 s without an
  answer, counts as lost). archiveloop's `drive_switch_watcher` carries out a switch through its
  usual disconnect/connect code under the gadget lock. If it does not within 15 s and the car is
  still on the vanished drive, the watcher unplugs the gadget itself.
  - Request `/run/sentryusb/drive-switch-request` (`<store> <id>`), answer `drive-switch-done`,
    button presses `drive-manual-request` (`sd`/`usb`), state for the web `drive-state.json`,
    log `/mutable/drive-events.tsv` (last 2000 lines: reason, temperatures, throttling, how long
    the car had no drive).
  - **Boot:** the watcher waits for the drive until `USB_DRIVE_BOOT_WAIT` (10) seconds after
    power-on, only 2 s when it was away already (`/mutable/sentryusb_usb_drive_away`), and not at
    all when the owner parked it with Switch to SD now (`sentryusb_usb_drive_parked`, until it is
    seen unplugged) or when it is held after dropouts. archiveloop waits 10 s longer than the
    setting, 20 s at least, for the watcher's word.
- **One writer per image.** archiveloop holds the gadget lock from the disconnect to the unmount
  around its cam cleanup and music copy, in every mode, so "Connect to car" (`toggle_drives`) and a
  switch wait for them. "Connect to car" also refuses while a loop device has one of the images. In
  removable-drive mode a move to SD
  stops the running command (`DRIVE_MAINTENANCE`, `archive_stop_requested`). Before a check and
  before the bind, `car_image_free` refuses an image that a loop device still has (by inode).
- **Free-space cleanup is owed per drive** (`pending usb` in `sentryusb_cam_cleanup_pending`): it
  runs only while the car is on the drive whose clips were archived, and after a switch, at boot
  or on the SD fallback it first takes a snapshot; no snapshot, no deletion.
- **SD fallback footage** (`sentryusb_sd_fallback_unsaved`): once the car has the USB drive, a
  snapshot first, then the SD image's check, tried again until both worked. Not kept by the time
  the car needs the SD drive again: a snapshot right before it gets it. The marker goes only after
  `sync -f` put the snapshot on the card.
- **Return:** by-uuid link seen, label/fstype/uuid checked, mounted (log replay), marker, image
  size and boot sector checked, return snapshot, `fsck -p` of the image, then stable for 60 s
  (10 min after a 2nd dropout in an hour; held for a quiet hour after a 3rd; only by hand after 6
  in 24 h; not while hotter than `USB_DRIVE_HOT_C`), then the first 10 s without car writes or
  after 15 min. A drive that fails a check is unmounted and left as it is; that is kept in
  `/mutable/sentryusb_usb_drive_failed`, so a restart starts the car on the SD card too, until a full
  check passes.
- **Snapshots** are per store. USB ones are `usb/snap-NNNNNN` in lists and the snapshot log, and
  are automounted under `/tmp/snapshots-usb` (`auto.sentryusb-usb` is a link to the same map
  script, which looks at its own name). Link sweeps, space management and the verify ledger never
  touch the store that is away. SD snapshots made in this mode carry an empty `fallback` file:
  their RecentClips are archived even with `ARCHIVE_RECENTCLIPS=false`
  (`ARCHIVE_FALLBACK_RECENTCLIPS`, default on). Clips on an away drive are left out of the archive
  list and counted in `/run/sentryusb/waiting-for-usb`.
- **Erasing** happens only in `POST /api/storage/usb/prepare` (`crates/api/src/usb_store.rs`):
  typed `ERASE`, no setup or storage repair at the same time, USB only, nothing mounted, not the system disk, no `backingfiles`/`mutable`
  label, and by-id name, serial and size read again right before `wipefs`, and again before
  `mkfs`. It mounts at `/run/sentryusb/prepare-usb`, so archiveloop leaves it alone. Setup never
  touches the USB store, and keeps the existing SD car drive whatever `CAM_SIZE` says
  (it sets `CAM_SIZE` back to the real size, so turning the mode off recreates nothing).
  Only preparing a drive changes the store's keys: a settings save, an imported `.conf` or a restored
  backup leaves those of a prepared drive alone.
- **Setup re-runs** (`crates/setup/src/markers.rs`): a finished setup whose `DATA_DRIVE` is
  missing or not ours stops, on every attempt and after a restart in the middle: the boot
  partition's `SETUP_FINISHED_ONCE` stays when `SENTRYUSB_SETUP_FINISHED` goes. The refusal puts
  FINISHED back and is never resumed by itself. Changing or clearing `DATA_DRIVE` still erases the
  new drive after the web's warning; without a `last-data-drive` record nothing is erased.
- **Archive from both drives at once** (`run/archive-two-drives.sh`, nfs/rsync; cifs see below): a first pass
  with one rsync per drive, then the usual pass for whatever is left; only the usual pass decides
  success. `ARCHIVE_TWO_DRIVES=no` turns it off. rclone goes one after the other. The CIFS
  dual-link pass (both Wi-Fi links) runs first when it is on and still takes both drives' clips
  from one queue.
- **Several clips at once** (`run/cifs_archive/archive-parallel.sh`, CIFS only): a first pass over the
  share's one connection. rsync workers in steps of 1, 2, 4, 8, 12, 16, 24, for as long as a step makes
  the network's tx bytes faster (10% for twice as many, 5% at least), then a step up or down is tried
  now and then (30 s, up to 4 min apart). At most 2 for clips on the SD card; with clips on both drives
  these 2 have their own queue and count in the 24, the search starts at 2 + 2, and `archive-two-drives.sh` is only used when this
  pass is not. Fewer on a Pi with little free memory (8 MB each out of half of what is free). It runs
  after the dual-link pass on what that left, and not after a failed or stuck dual-link copy, in Travel
  Mode or under 500 MB. A failed copy: its clips go back in line, half as many at a time (or up to 2) for 5 minutes.
  Clips that fail again wait for the usual pass, and if rsync copied the others (23) it may be as many as
  before again. A share that answers slowly (no temp folder within 10 s) is asked again, not a failure. The
  third failure in that time, a share that is gone, 30 s without progress or a Wi-Fi link switch ends the
  pass and the usual pass copies the rest one at a time. `ARCHIVE_PARALLEL_CLIPS=auto|no|<1 to 24>`
  (Settings > Footage & Archive > Clips uploaded at once, read at the start of each archive): a number is
  used as it is, without the search and under 500 MB too, and the USB drive's clips get all of it once the SD card's are done; `no` and 1 also
  keep `archive-two-drives.sh` off. The
  dual-link pass (both Wi-Fi links) does not use it.
  Low voltage does not slow it down (owner's decision). `grep 'at a time' /mutable/archiveloop.log`
  shows the number used, the speed of each step, or why it was not used.
- **Clips archived while the car was writing them** (every install): `/mutable/sentry_files_sent_sizes`
  has the size each file was sent with; when a newer snapshot's file list has a larger one, the file is
  sent again, and what was known about the check of its first copy is forgotten.
- **Checks of archived clips on an away USB drive** wait in the queue until it is back.
- **A failed cycle or boot snapshot** (every install) is noted in `/mutable/sentryusb_cam_snapshot_owed`: the
  free-space cleanup then takes its own snapshot first; no snapshot, no deletion.
- **License plates** deleted in the web UI leave tombstones in `/mutable/.license_plates_deleted`, as wraps do.
- **Lock chime sync** (every install): the car gets its drive back only once the Pi has let go of the image;
  after 10 s of a reader keeping it busy, the Pi's mount is made read-only first.
- **Legacy bash** make/release/manage scripts and the bash setup know nothing of this mode: it
  needs the Rust install.

Not built: a RAM tier, a write-through RAM journal, a dirty-page cap for the SSD, turning a
`DATA_DRIVE` install into this one without a wipe, resizing the SD car drive, repairing the USB
store from the web, media images on the USB drive, preparing the drive from the setup wizard (it
points to Settings instead), a udev rule, switching by LUN media change.

### To check on the Pi and in the car

- `lsusb -t`, then Settings, Footage & Archive, Removable USB drive: prepare the E30 (1100G). How
  long it takes, and that the SD card's 40 GB drive and snapshots are untouched.
- Start with and without the SSD; how long the car waits for a drive.
- Pull the SSD while the car records: `drive-events.tsv` should show a `car_gap_ms` of a few
  seconds. Does the car record on the SD drive by itself, and what does it say on screen?
- Plug it back in: a new `sdb`, the `nouuid` mount, the check, the switch back.
- Unplug it 4 times in 10 minutes: it should be held on SD.
- Footage from the dropout reaches the share; both drives' clips copy at once
  (`grep 'both drives at once' /mutable/archiveloop.log`).
- Does the car go back to 24 hours of RecentClips after a switch?

## Speed round (branch `bug-speed-rounds`, not run on a Pi yet)

- Clips are hashed while the archive copy runs (`hash_clips_as_sent`): each one from the page cache
  right after it was sent (its whiteout in the overlay's upper directory), so the check doesn't read
  it from the SD card again. Not in the basic check, in Travel Mode or on small boards. What it
  misses, the check hashes as before.
- Quick-check fingerprints come from one python3 process per batch (`archive_quick_fingerprints`).
  Stored ones stay valid; the test keeps the old shell version to compare with.
- Music (SMB/NFS): no sync, and no unplugged drive, while the share's file list is as in
  `/mutable/sentryusb_music_synced`. A write to the music disk in the web UI removes that file
  (`forget_music_sync` in `files.rs`), and a full sync runs once a week. Anything new that writes to
  the music disk must remove it too, and its `.new`.
- After an archive the cleanup and the connect share one gadget-lock hold
  (`clean_and_connect_locked`), with one image check and one mount, unless a music sync follows.
- At home the server is asked every 5 s while it answers, so a departure is noticed up to 4 s later.
- The car-file inventory skips its copy and mount while the car's image is unchanged.
- Before the car gets its drive the Pi waits 3 s (`bind_settle_delay` in `crates/usb_gadget/src/lib.rs`),
  because of a fault seen on rockchip64 boards with kernel 6.18+. Nobody knows whether a Pi needs it. For
  trying it out, `export GADGET_BIND_DELAY=0.5` in `/root/sentryusb.conf` (0 to 3 seconds, Raspberry Pi only,
  read at every connect) shortens it; without it nothing changed.
- The Away Mode and login polls stop in a hidden browser tab and refresh when it is shown.
- Left as it is: the daily drive-data.json export through `/backingfiles/drive-data.json`. That mirror
  is what a start with a lost database imports. The share's copy does not replace it: the first start without a
  mirror sets `imported_from_json_at`, so a copy restored later is not imported by itself.
- Web UI: React has its own chunk, the setup wizards load when needed, and the build fails if the
  start page pulls in charts, maps or the terminal again. `/api/ws?live=0` opts out of live status.

To check on the Pi: the time from "Archiving completed" to the end of the check; how long the car is
without its drive after an archive; "music share is unchanged" in the log on the second arrival.
To measure there before changing the default: `GADGET_BIND_DELAY`. Too short a delay leaves the car without
a drive, and nothing on the Pi notices it. Parked at home, with 1, 0.5 and 0: several cold boots and archive
cycles, and each time the car shows its recording icon, `cat /sys/class/udc/*/state` says `configured`, and
`rchar` in `/proc/<pid>/io` of the `file-storage` thread grows. Only then change the default for Pis. To undo: remove
the line and restart.
To measure there before changing it: read-ahead. With the car not recording, drop the caches and read
about 2 GB of clips from one snapshot at 128, 1024 and 2048 KB in `queue/read_ahead_kb` of the card
and of the snapshot's loop device. Raise it during the copy only if that is clearly faster.

## Wi-Fi "Both": live backup and archiving over both links (branch `wifi-hot-standby-wip`, not run on a Pi yet)

Settings > Network > Preferred Wi-Fi adapter has a fourth choice, **Both**
(`PREFERRED_WIFI_ADAPTER=usb-live`; `both` and `usb-hot` are read the same). Automatic,
USB adapter and Internal Wi-Fi behave exactly as before.

- Both adapters stay connected (no standby). The USB adapter carries the traffic (the
  built-in one's routes keep metric 700, the same NetworkManager connection default).
- Same subnet: `/etc/sysctl.d/90-sentryusb-wifi-live-backup.conf` (arp_ignore=1,
  arp_announce=2, rp_filter=2 for `all` only: the kernel takes the larger of `all` and
  the interface's value, and `default` would leave copies on interfaces made meanwhile),
  written by the web server with the setting and at startup, removed when the setting
  changes (then the keys go back to 0 and `sysctl --system` runs, which also puts back
  values the system's own files set, such as systemd's rp_filter). archiveloop sets
  them at runtime too.
- `wifilivechecker` (archiveloop, own loop, every 5 s): per-address routing (table
  1000+slot, a slot per interface name kept in `/run/sentryusb_wifi_live.slots`, so
  growing interface indexes don't matter; `from <addr> lookup` it); the USB adapter
  checked with the link watchdog's health check (one 2 s ping); moved to the built-in
  adapter at once when the interface disappears (once the backup is connected), else
  after 3 bad checks over 10 s (about 20-30 s) if the backup works. The move is policy rules 1100 (`to <subnet> lookup 1199`), 1101 (`lookup
  main suppress_prefixlength 0`), 1102 (`lookup 1199`): the share is on-link, so a
  metric change alone would not move it. Back after the USB adapter worked for 5 min
  (doubling per move within an hour, as with standby), or sooner if the backup fails 2
  checks in a row. Logged as `Live Wi-Fi backup: ...`; `/run/sentryusb_wifi_live.switched`
  notes each move as `<epoch> <from> <to> <down|up>` (`up`: the link left still works,
  so the archive copy ignores it). Setup and updates hold moves off (also with the
  hotspot or Travel Mode on); the hotspot and Travel Mode alone don't. A stop of the
  checker (restart, update, shutdown) leaves a move in place. A backup connected
  without a working link for 5 min (while USB carries the traffic) is reconnected by
  NetworkManager, then every 10/20/up to 60 min. Leaving the mode removes the rules,
  the status file from Both and puts the kernel settings back.
- Archive (CIFS): in Both the share is mounted with `echo_interval=10,nosharesock`
  (a dead connection is noticed in 20-30 s); a share already mounted at connect without
  them, or with its connection on the other adapter's address, is mounted again. A move
  away from a failed link during a copy (also during the dual pass): the monitor stops
  rsync after 20 s without a completed file, archive-clips.sh remounts and copies again
  (twice at most, only for connection-type rsync exits); a remount that fails ends the
  run (rsync never writes to the bare mountpoint). The run then marks
  `/tmp/archive-link-switch-cut` and archiveloop retries in 10 s, without a failure
  notice, a second start push or a step up of the back-off; a failure of the retry
  itself is still told.
- Dual upload: `run/cifs_archive/archive-dual-link.sh` (installed with the CIFS
  scripts) runs a first pass before the usual one: a second mount
  `/run/sentryusb-archive-b` (tmpfs: the root is read-only) with `srcaddr=<built-in
  address>`, two rsync workers on one chunk queue, USB alone 60 s, then both 120 s;
  under 15% faster (the slow worker is stopped at once), USB alone under 0.2 MB/s (not
  measurable), a refused second mount, the share's connection on the backup's address,
  the traffic on the backup, Travel Mode, under 1 GB, or a stuck copy of an earlier run
  still alive (its files stay on `/tmp/archive-dual/skip` until it ends): one link (the
  usual pass, unchanged). Workers never copy to a destination that is not a mounted
  CIFS share. Result in
  `/run/sentryusb_archive_links.json`, shown under the setting. `ARCHIVE_DUAL_LINK=no`
  turns it off.

To check on the Pi: `ip rule; ip route show table 1199`; `sysctl
net.ipv4.conf.all.arp_ignore`; whether `mount -o echo_interval=10,nosharesock /mnt/archive`
merges with the fstab options on this kernel; that the share takes a second session
(`/run/sentryusb-archive-b`) and whether both links are faster at all (same AP and channel share
airtime); unplug the USB adapter during an archive and watch
`grep -a 'Live Wi-Fi backup\|Dual-link\|link switch' /mutable/archiveloop.log`.

## Facts from the owner's Pi 4 (Raspberry Pi OS trixie, kernel 6.18.60+rpt-rpi-v8)
- On test.59. Wi-Fi through a USB Realtek 8922AU (out-of-tree rtw89), on a network
  with Wi-Fi 7 multi-link; drops at weak signal. Suggested moving the Pi to the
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

## OS packages after an archive (not run on a Pi yet)

Settings > Updates > Operating system > "Install after archiving" (preference `auto_install_os_packages`, off by
default). `crates/api/src/auto_update_packages.rs` runs after Sentry USB's own automatic update in the same
`POST /api/system/after-archive`, and only when that had nothing to do. It uses the same archive and car
conditions, and the check and install of `system_packages.rs`. The archive loop waits for the answer, now for up
to 2 hours. Kernel, device firmware and boot firmware are never installed this way (`never_automatic`). The last
run is in `/mutable/system-packages/auto.json`; its lines are in the update log. An interrupted install is repaired
with `dpkg --configure -a` and then `apt --fix-broken install` (never removing a package). The button still does only
the first, so it can fail where an automatic run would finish. During an automatic install `update-initramfs` does
nothing (`keep_initramfs`), since it writes the boot partition in place: the initramfs stays as it is until a button
install or a new kernel makes a new one.

## Setup never erases a drive without a confirmation (not run on a Pi yet)

`crates/setup/src/erase_check.rs` lists what a run with a given config would
erase, from the real drive images and data drive (so also after a restore or an
edit of the file). `POST /api/setup/preflight` returns it as `erases`.
`POST /api/setup/run` takes `{"confirm_erase": [ids]}` and answers 409 with
`erases` when one is missing; `run-on-restart` refuses any erasure. The
confirmed ids are kept on the boot partition (`SENTRYUSB_SETUP_CONFIRMED`) so a
run that continues after a restart checks them again. A run started without
that file (an older release, or outside the web app) continues as before.

## Music, LightShow and Boombox are changed only while the car does not have them (not run on a Pi yet)

The car has the same images as USB drives, and two writers on one image corrupt it. `run/auto.www` now mounts
them read-only for listing (installed copies: `apply_auto_www_read_only`). Every change from Files (upload, new
folder, move, copy, delete) goes through `crates/api/src/media_drive.rs`: refused with 423 while the gadget is
bound, else done under the gadget cycle lock on a mount at `/mnt/<drive>` that is gone again before the lock is
let go. Files offers Disconnect from car (with a confirmation) and Connect to car. Not built: staging the files and
copying them in by itself during the next drive cycle.

## Car control: no limits unless the owner sets one
After test.61 (owner's decision, 2026-12-14): the Pi's fixed caps on commands are
gone. Settings > Sentry Mate control has a part "Limits" with three optional ones.
Going back to test.61 with a limit it does not know: control is off there, heating goes on.
Rules, flood check and downgrade: Q126 in `docs/car-control-questions.md`. It is in
I.4 since contract v1.3.5 (Sentry Mate `fb89857`), and Sentry Mate's own limits
(G.3) are gone too.

Open: a power loss in `rotate_sm_key` (`crates/carlink/src/state.rs`) between the
writes of `pairing.json` and `limits.json` leaves control off until the owner turns
it on again. To be closed when `rotate-key` is built (so far the Pi only answers the verb).

## Car control: other open items
- Spec questions to Sentry Mate in `docs/car-control-questions.md` (latest Q126;
  Q122 is accepted).
- Not built yet: key verbs, legacy scheduled charging/departure (lc/ld, Q114:
  fine to leave out of the first release).
