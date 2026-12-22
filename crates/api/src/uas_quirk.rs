//! Turns UAS off for the data drive when it needs it, on Pis that are
//! already installed.
//!
//! Setup adds `usb-storage.quirks=` entries for every drive on
//! [`sentryusb_setup::uas_quirks::KNOWN_UAS_QUIRKS`], but only while setup
//! runs, so an installed Pi never got entries added to the list later. This
//! task runs at every server start (every boot and after every update, with
//! the new binary's list) and looks at one drive only: the USB data drive
//! that holds `/backingfiles`. It adds that drive's `vvvv:pppp:u` entry to
//! cmdline.txt when
//!
//! - the drive is on the known list (at once), or
//! - the drive keeps failing under UAS this boot: [`EPISODES_TO_ACT`] bad
//!   episodes within [`EPISODE_WINDOW_US`] (15 minutes) of each other. An
//!   episode is a burst of kernel lines about the drive, each less than
//!   [`EPISODE_GAP_US`] after the one before (a UAS reset logs a USB reset of
//!   the port, aborts and I/O errors within a second or two); it is bad when
//!   it has a UAS reset-handler run, or a USB reset of the port together with
//!   a failed command. One episode, episodes far apart in a boot that lasts
//!   weeks, and episodes within [`UNDERVOLTAGE_MARGIN_US`] of an
//!   "Undervoltage detected" line (power, not UAS) do not count.
//!
//! The entry takes effect at the next restart; nothing here reboots,
//! rebinds drivers or writes `/sys/module/usb_storage/parameters/quirks`
//! (the drive would change drivers mid-recording). Only cmdline.txt is
//! written, inside [`sentryusb_config::rootfs::WritableRoot`], which
//! unlocks the read-only root and boot partitions and relocks them, and
//! under [`sentryusb_setup::env::cmdline_lock`], which setup's own cmdline
//! edits hold too. It waits while setup runs. Other quirk entries are never
//! changed. Non-USB data drives (NVMe, SD) and drives already on
//! usb-storage are left alone.

use sentryusb_config::stores;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use sentryusb_setup::uas_quirks::{entry_flags, has_entry, is_known, plan_uas_quirks, UasQuirkPlan};

/// Bad episodes, within [`EPISODE_WINDOW_US`] of each other, that count as
/// the drive failing under UAS.
pub const EPISODES_TO_ACT: usize = 2;
/// Kernel lines about the drive less than this apart are one episode.
pub const EPISODE_GAP_US: u64 = 10_000_000;
/// The bad episodes must start within this span of each other.
pub const EPISODE_WINDOW_US: u64 = 15 * 60 * 1_000_000;
/// An episode this close to an "Undervoltage detected" line is put down to
/// power, not UAS.
pub const UNDERVOLTAGE_MARGIN_US: u64 = 60 * 1_000_000;

const SYS: &str = "/sys";
const LOG_PATH: &str = "/mutable/archiveloop.log";
/// Kernel lines kept while the drive is not resolved yet, to replay then;
/// the oldest go first.
const PENDING_MAX: usize = 512;
const EPISODES_KEPT: usize = 64;
const UNDERVOLTAGE_KEPT: usize = 64;
/// Waits before each try at writing cmdline.txt (a locked boot partition or
/// a failed write is tried again).
const TRY_DELAYS_S: [u64; 3] = [0, 60, 300];
/// For this long after server start, a left "apply at next restart" marker
/// means setup is about to start (it is removed when setup starts).
const APPLY_ON_RESTART_GRACE: Duration = Duration::from_secs(120);

// ── the drive ───────────────────────────────────────────────────────────────

/// The USB data drive as sysfs shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct UsbDrive {
    /// Block device name, e.g. `sda`.
    pub disk: String,
    /// USB port path, e.g. `2-1` or `1-1.3`.
    pub port: String,
    /// The mass-storage interface, e.g. `2-1:1.0`.
    pub interface: String,
    /// SCSI host number (`hostN`).
    pub host: Option<u32>,
    /// `vendor:product`, lowercase hex.
    pub id: String,
    /// Driver bound to the interface: `uas` or `usb-storage`.
    pub driver: String,
}

/// Why there is nothing to do for this boot.
#[derive(Debug, PartialEq)]
pub enum NotApplicable {
    NoDataDrive,
    NotFootageDrive { data: String, backing: String },
    NoBackingDrive,
    NotUsb(String),
    Unreadable(String),
}

impl std::fmt::Display for NotApplicable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotApplicable::NoDataDrive => write!(f, "no DATA_DRIVE set"),
            NotApplicable::NotFootageDrive { data, backing } => write!(
                f,
                "DATA_DRIVE {data} is not the disk holding /backingfiles ({backing})"
            ),
            NotApplicable::NoBackingDrive => write!(f, "the /backingfiles disk was not found"),
            NotApplicable::NotUsb(disk) => write!(f, "data drive {disk} is not a USB drive"),
            NotApplicable::Unreadable(why) => write!(f, "{why}"),
        }
    }
}

/// The data drive's disk name (`sda`), only when it is the disk that holds
/// `/backingfiles`. `canonical` resolves `/dev/disk/by-id/...` links.
pub fn data_disk(
    data_drive: &str,
    backing_disk: Option<&str>,
    canonical: impl Fn(&str) -> String,
) -> Result<String, NotApplicable> {
    let data_drive = data_drive.trim();
    if data_drive.is_empty() {
        return Err(NotApplicable::NoDataDrive);
    }
    let dev = canonical(data_drive);
    let name = dev.rsplit('/').next().unwrap_or(&dev);
    let disk = crate::storage_repair::disk_of(name);
    let Some(backing) = backing_disk.filter(|b| !b.is_empty()) else {
        return Err(NotApplicable::NoBackingDrive);
    };
    if backing != disk {
        return Err(NotApplicable::NotFootageDrive {
            data: disk,
            backing: backing.to_string(),
        });
    }
    Ok(disk)
}

fn is_usb_port(component: &str) -> bool {
    let Some((bus, path)) = component.split_once('-') else {
        return false;
    };
    !bus.is_empty()
        && bus.chars().all(|c| c.is_ascii_digit())
        && !path.is_empty()
        && path.chars().all(|c| c.is_ascii_digit() || c == '.')
        && !path.starts_with('.')
        && !path.ends_with('.')
}

/// Read the USB side of `disk` from a sysfs tree rooted at `sys` (`/sys`).
pub fn resolve_usb_drive(sys: &Path, disk: &str) -> Result<UsbDrive, NotApplicable> {
    let link = std::fs::read_link(sys.join("block").join(disk))
        .map_err(|e| NotApplicable::Unreadable(format!("/sys/block/{disk}: {e}")))?;
    let components: Vec<String> = link
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let port = components
        .iter()
        .rev()
        .find(|c| is_usb_port(c))
        .cloned()
        .ok_or_else(|| NotApplicable::NotUsb(disk.to_string()))?;
    let interface = components
        .iter()
        .find(|c| {
            c.strip_prefix(port.as_str())
                .and_then(|r| r.strip_prefix(':'))
                .is_some_and(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_digit() || c == '.'))
        })
        .cloned()
        .ok_or_else(|| NotApplicable::NotUsb(disk.to_string()))?;
    let host = components
        .iter()
        .find_map(|c| c.strip_prefix("host").and_then(|n| n.parse::<u32>().ok()));
    let dev = sys.join("bus/usb/devices").join(&port);
    let read = |name: &str| {
        std::fs::read_to_string(dev.join(name))
            .map(|s| s.trim().to_ascii_lowercase())
            .map_err(|e| NotApplicable::Unreadable(format!("{port}/{name}: {e}")))
    };
    let id = format!("{}:{}", read("idVendor")?, read("idProduct")?);
    let driver = std::fs::read_link(sys.join("bus/usb/devices").join(&interface).join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    Ok(UsbDrive {
        disk: disk.to_string(),
        port,
        interface,
        host,
        id,
        driver,
    })
}

// ── kernel log ──────────────────────────────────────────────────────────────

/// A kernel line about the data drive that hints at UAS trouble.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UasEvent {
    /// A UAS reset handler started (`uas_eh_device_reset_handler start`,
    /// `uas_eh_host_reset_handler start` on newer kernels).
    UasReset,
    /// A UAS abort or command-state error (`uas_eh_abort_handler`,
    /// `uas-tag ... inflight`).
    UasError,
    /// `usb 2-1: reset SuperSpeed ... device`.
    UsbReset,
    /// A failed command (host side, not a medium error) or a block-layer
    /// I/O error on the disk.
    IoError,
}

/// Classify one kernel message (the text after the `/dev/kmsg` header) for
/// the drive `disk` on SCSI host `host` and USB port `port`.
pub fn classify_uas_line(msg: &str, disk: &str, host: Option<u32>, port: &str) -> Option<UasEvent> {
    let msg = msg.trim_start();
    let tagged = format!("[{disk}]");
    let on_disk = msg.contains(&tagged);
    let on_host = host.is_some_and(|h| msg.contains(&format!("scsi host{h}:")));
    if msg.contains("uas_eh_") && (on_disk || on_host) {
        if msg.contains("_reset_handler start") {
            return Some(UasEvent::UasReset);
        }
        if msg.contains("uas_eh_abort_handler") {
            return Some(UasEvent::UasError);
        }
        // "... success" / "FAILED to get lock": the result of a run counted above.
        return None;
    }
    if msg.starts_with(&format!("usb {port}: reset ")) && msg.contains("SuperSpeed") {
        return Some(UasEvent::UsbReset);
    }
    if on_disk && msg.contains("uas-tag") {
        return Some(UasEvent::UasError);
    }
    if msg.contains(&format!("I/O error, dev {disk},")) {
        return Some(UasEvent::IoError);
    }
    // hostbyte=DID_OK is a command the drive itself failed (a medium or
    // sense error), not the transport.
    if on_disk
        && ((msg.contains("FAILED Result: hostbyte=DID_") && !msg.contains("hostbyte=DID_OK"))
            || (msg.contains("Synchronize Cache") && msg.contains("failed")))
    {
        return Some(UasEvent::IoError);
    }
    None
}

/// The Pi firmware's under-voltage warning (`hwmon hwmon1: Undervoltage detected!`).
pub fn is_undervoltage(msg: &str) -> bool {
    msg.contains("Undervoltage detected")
}

/// The timestamp (microseconds since boot) of a `/dev/kmsg` record
/// (`prio,seq,ts_usec,flags;msg`), 0 when it can't be read.
pub fn kmsg_ts_us(record: &str) -> u64 {
    record
        .split(';')
        .next()
        .and_then(|h| h.split(',').nth(2))
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0)
}

/// Events of each kind.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Counts {
    pub uas_resets: u32,
    pub uas_errors: u32,
    pub usb_resets: u32,
    pub io_errors: u32,
}

impl Counts {
    pub fn add(&mut self, e: UasEvent) {
        match e {
            UasEvent::UasReset => self.uas_resets += 1,
            UasEvent::UasError => self.uas_errors += 1,
            UasEvent::UsbReset => self.usb_resets += 1,
            UasEvent::IoError => self.io_errors += 1,
        }
    }
}

/// A burst of events, each less than [`EPISODE_GAP_US`] after the last.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Episode {
    pub start_us: u64,
    pub last_us: u64,
    pub counts: Counts,
}

impl Episode {
    /// The drive's UAS error handling ran, or its port was reset with a
    /// command failing. Aborts alone, a lone USB reset (plug-in, a weak
    /// port) or a lone I/O error are not enough.
    pub fn bad(&self) -> bool {
        self.counts.uas_resets >= 1 || (self.counts.usb_resets >= 1 && self.counts.io_errors >= 1)
    }
}

/// What this boot's kernel log said about the drive.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Tally {
    pub total: Counts,
    episodes: VecDeque<Episode>,
    undervoltage: VecDeque<u64>,
}

impl Tally {
    pub fn add(&mut self, ts_us: u64, e: UasEvent) {
        self.total.add(e);
        if let Some(ep) = self.episodes.back_mut() {
            if ts_us >= ep.start_us && ts_us.saturating_sub(ep.last_us) < EPISODE_GAP_US {
                ep.last_us = ep.last_us.max(ts_us);
                ep.counts.add(e);
                return;
            }
        }
        if self.episodes.len() >= EPISODES_KEPT {
            self.episodes.pop_front();
        }
        let mut counts = Counts::default();
        counts.add(e);
        self.episodes.push_back(Episode { start_us: ts_us, last_us: ts_us, counts });
    }

    pub fn add_undervoltage(&mut self, ts_us: u64) {
        if self.undervoltage.len() >= UNDERVOLTAGE_KEPT {
            self.undervoltage.pop_front();
        }
        self.undervoltage.push_back(ts_us);
    }

    fn near_undervoltage(&self, ep: &Episode) -> bool {
        self.undervoltage.iter().any(|&u| {
            u.saturating_add(UNDERVOLTAGE_MARGIN_US) >= ep.start_us
                && u <= ep.last_us.saturating_add(UNDERVOLTAGE_MARGIN_US)
        })
    }

    /// The bad episodes not put down to power.
    pub fn bad_episodes(&self) -> Vec<Episode> {
        self.episodes
            .iter()
            .filter(|ep| ep.bad() && !self.near_undervoltage(ep))
            .copied()
            .collect()
    }

    /// Enough bad episodes close together to say the drive fails under UAS.
    pub fn failing(&self) -> bool {
        self.bad_episodes()
            .windows(EPISODES_TO_ACT)
            .any(|w| w[w.len() - 1].start_us.saturating_sub(w[0].start_us) <= EPISODE_WINDOW_US)
    }

    fn describe(&self) -> String {
        let t = self.total;
        format!(
            "{} bad UAS episodes within {} minutes; this boot {} UAS resets, {} UAS aborts/errors, \
             {} USB resets, {} I/O errors",
            self.bad_episodes().len(),
            EPISODE_WINDOW_US / 60_000_000,
            t.uas_resets,
            t.uas_errors,
            t.usb_resets,
            t.io_errors
        )
    }
}

/// Following the drive after it drops off and comes back under a new SCSI
/// host and disk name (`New USB device found` on its port with its id, then
/// `scsi hostN: uas`, then `sd N:...: [sdX] Attached SCSI disk`).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Follow {
    Idle,
    NewDevice,
    Host(u32),
}

struct Watch {
    target: Option<UsbDrive>,
    follow: Follow,
    tally: Tally,
    /// Lines (with their timestamps) seen before the drive was resolved.
    pending: VecDeque<(u64, String)>,
    /// Highest kmsg sequence number seen, so a reopened /dev/kmsg that
    /// replays the boot does not count a line twice.
    last_seq: Option<u64>,
    /// False once the drive is resolved as not applicable: stop buffering.
    wanted: bool,
}

impl Watch {
    fn new() -> Watch {
        Watch {
            target: None,
            follow: Follow::Idle,
            tally: Tally::default(),
            pending: VecDeque::new(),
            last_seq: None,
            wanted: true,
        }
    }
}

fn watch() -> &'static Mutex<Watch> {
    static W: OnceLock<Mutex<Watch>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(Watch::new()))
}

fn trigger() -> &'static tokio::sync::Notify {
    static N: OnceLock<tokio::sync::Notify> = OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

/// Worth keeping until the drive is known: could classify as an event, is
/// an under-voltage warning, or tells where the drive came back.
fn maybe_relevant(msg: &str) -> bool {
    msg.contains("uas_eh_")
        || msg.contains("uas-tag")
        || msg.contains(": reset ")
        || msg.contains("I/O error, dev ")
        || msg.contains("FAILED Result")
        || msg.contains("Synchronize Cache")
        || is_undervoltage(msg)
        || msg.contains(": New USB device found, ")
        || msg.contains(": uas")
        || msg.contains("Attached SCSI")
}

/// `sd 1:0:0:0: [sdb] Attached SCSI disk` on SCSI host `host`: `sdb`.
fn attached_disk(msg: &str, host: u32) -> Option<String> {
    let rest = msg.strip_prefix(&format!("sd {host}:"))?;
    if !rest.contains("Attached SCSI") {
        return None;
    }
    let open = rest.find('[')?;
    let close = rest[open..].find(']')?;
    let disk = &rest[open + 1..open + close];
    (!disk.is_empty()).then(|| disk.to_string())
}

fn follow_reenumeration(w: &mut Watch, msg: &str) {
    let Watch { target, follow, .. } = w;
    let Some(t) = target.as_mut() else { return };
    let msg = msg.trim_start();
    if let Some(rest) = msg.strip_prefix(&format!("usb {}: New USB device found, ", t.port)) {
        let field = |k: &str| {
            rest.split(',')
                .find_map(|f| f.trim().strip_prefix(k))
                .map(|v| v.trim().to_ascii_lowercase())
        };
        let id = match (field("idVendor="), field("idProduct=")) {
            (Some(v), Some(p)) => format!("{v}:{p}"),
            _ => String::new(),
        };
        // Another device on the port is not the drive.
        *follow = if id == t.id { Follow::NewDevice } else { Follow::Idle };
        return;
    }
    match *follow {
        Follow::Idle => {}
        Follow::NewDevice => {
            if let Some(n) = msg
                .strip_prefix("scsi host")
                .and_then(|r| r.strip_suffix(": uas"))
                .and_then(|n| n.parse::<u32>().ok())
            {
                t.host = Some(n);
                *follow = Follow::Host(n);
            }
        }
        Follow::Host(n) => {
            if let Some(disk) = attached_disk(msg, n) {
                t.disk = disk;
                *follow = Follow::Idle;
            }
        }
    }
}

/// Count one line. True when it made the drive count as failing.
fn feed(w: &mut Watch, ts_us: u64, msg: &str) -> bool {
    if is_undervoltage(msg) {
        w.tally.add_undervoltage(ts_us);
        return false;
    }
    follow_reenumeration(w, msg);
    let Some(t) = &w.target else { return false };
    let Some(e) = classify_uas_line(msg, &t.disk, t.host, &t.port) else {
        return false;
    };
    let was = w.tally.failing();
    w.tally.add(ts_us, e);
    !was && w.tally.failing()
}

/// Keep a line for when the drive is resolved, dropping the oldest when full.
fn keep_pending(w: &mut Watch, ts_us: u64, msg: &str) {
    if !maybe_relevant(msg) {
        return;
    }
    if w.pending.len() >= PENDING_MAX {
        w.pending.pop_front();
    }
    w.pending.push_back((ts_us, msg.to_string()));
}

/// Feed one kernel message with its `/dev/kmsg` sequence number and
/// timestamp. Called by the storage-health kmsg reader for every record of
/// this boot (replayed from the start on a server restart).
pub fn observe(seq: u64, ts_us: u64, msg: &str) {
    let Ok(mut w) = watch().lock() else { return };
    if !w.wanted || w.last_seq.is_some_and(|last| seq <= last) {
        return;
    }
    w.last_seq = Some(seq);
    if w.target.is_none() {
        keep_pending(&mut w, ts_us, msg);
        return;
    }
    if feed(&mut w, ts_us, msg) {
        trigger().notify_one();
    }
}

fn set_target(target: Option<UsbDrive>) {
    let Ok(mut w) = watch().lock() else { return };
    let pending = std::mem::take(&mut w.pending);
    w.wanted = target.is_some();
    w.target = target;
    let mut fired = false;
    for (ts, msg) in pending {
        fired |= feed(&mut w, ts, &msg);
    }
    if fired {
        trigger().notify_one();
    }
}

fn tally() -> Tally {
    watch().lock().map(|w| w.tally.clone()).unwrap_or_default()
}

// ── cmdline.txt ─────────────────────────────────────────────────────────────

/// What [`apply_to_cmdline`] did.
#[derive(Debug, PartialEq)]
pub enum ApplyOutcome {
    /// An entry for the id is there already (any flags, set by hand too).
    AlreadyPresent,
    /// Not written; the reason and the parameter to add by hand.
    Skipped(String),
    /// The boot partition could not be made writable.
    NotUnlocked,
    Written { added: String },
    Failed(String),
}

/// The new content for `old`, or why there is none.
fn plan_for(path: &Path, old: &str, id: &str) -> Result<(String, String), ApplyOutcome> {
    if has_entry(old, id) {
        return Err(ApplyOutcome::AlreadyPresent);
    }
    // Empty, or without root=: not a kernel command line this can safely
    // add to (or one caught mid-rewrite by a plain write elsewhere).
    if !old.split_whitespace().any(|t| t.starts_with("root=")) {
        return Err(ApplyOutcome::Skipped(format!(
            "{} has no root= parameter; not touching it. Add {id}:u to usb-storage.quirks= by hand",
            path.display()
        )));
    }
    match plan_uas_quirks(old, &[id]) {
        UasQuirkPlan::UpToDate => Err(ApplyOutcome::AlreadyPresent),
        UasQuirkPlan::Skip(reason) => Err(ApplyOutcome::Skipped(format!(
            "{reason}; add {id}:u to usb-storage.quirks= in {} by hand",
            path.display()
        ))),
        UasQuirkPlan::Write { content, added } => Ok((content, added)),
    }
}

/// Add `id:u` to the `usb-storage.quirks=` parameter of the cmdline file at
/// `path`. A first look (nothing unlocked) settles the cases with nothing to
/// write. Then `unlock` makes the boot partition writable and returns a
/// guard that locks it again when dropped (None when it could not), and the
/// file is read again, planned, replaced atomically and read back, all under
/// [`sentryusb_setup::env::cmdline_lock`]; on a bad read-back the old content
/// goes back.
pub fn apply_to_cmdline<G>(path: &Path, id: &str, unlock: impl FnOnce() -> Option<G>) -> ApplyOutcome {
    let read = || {
        std::fs::read_to_string(path)
            .map_err(|e| ApplyOutcome::Failed(format!("can't read {}: {e}", path.display())))
    };
    let first = {
        let _cmdline = sentryusb_setup::env::cmdline_lock();
        read()
    };
    if let Err(outcome) = first.and_then(|old| plan_for(path, &old, id)) {
        return outcome;
    }
    let Some(guard) = unlock() else {
        return ApplyOutcome::NotUnlocked;
    };
    let cmdline = sentryusb_setup::env::cmdline_lock();
    let outcome = match read().and_then(|old| plan_for(path, &old, id).map(|p| (old, p))) {
        Err(outcome) => outcome,
        Ok((old, (content, added))) => match write_atomic(path, &content) {
            Err(e) => ApplyOutcome::Failed(format!("writing {}: {e}", path.display())),
            Ok(()) => {
                let back = std::fs::read_to_string(path).unwrap_or_default();
                let param = format!("{id}:u");
                if back.trim_end().lines().count() == 1 && back.contains(&param) && back == content {
                    ApplyOutcome::Written { added }
                } else {
                    let _ = write_atomic(path, &old);
                    ApplyOutcome::Failed(format!(
                        "{} did not read back as written; restored",
                        path.display()
                    ))
                }
            }
        },
    };
    drop(cmdline);
    drop(guard);
    outcome
}

fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp: PathBuf = dir.join(format!("{name}.sentryusb-new"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

// ── the task ────────────────────────────────────────────────────────────────

fn uas_log(msg: &str) {
    use std::io::Write;
    tracing::info!("[uas-quirk] {msg}");
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(LOG_PATH) {
        let ts = chrono::Local::now().format("%a %e %b %H:%M:%S %Z %Y");
        let _ = writeln!(f, "{ts}: [uas-quirk] {msg}");
    }
}

fn configured_data_drive() -> String {
    let path = sentryusb_config::find_config_path();
    let Ok((active, _)) = sentryusb_config::parse_file(path) else {
        return String::new();
    };
    // Legacy names as in sentryusb_setup::env (the new name wins).
    ["DATA_DRIVE", "usb_drive", "USB_DRIVE"]
        .iter()
        .filter_map(|k| active.get(*k))
        .find(|v| !v.trim().is_empty())
        .cloned()
        .unwrap_or_default()
}

/// Removable USB drive mode: the disk that holds `/backingfiles-usb`, or the
/// one with its filesystem UUID while it is not mounted.
fn removable_disk(mounted: Option<String>, by_uuid: Option<String>) -> Result<String, NotApplicable> {
    mounted
        .or(by_uuid)
        .map(|d| crate::storage_repair::disk_of(d.rsplit('/').next().unwrap_or(&d)))
        .filter(|d| !d.is_empty())
        .ok_or_else(|| NotApplicable::Unreadable("the removable USB drive is away".into()))
}

async fn resolve() -> Result<UsbDrive, NotApplicable> {
    if stores::removable_mode_configured() {
        let uuid = sentryusb_config::parse_file(sentryusb_config::find_config_path())
            .ok()
            .and_then(|(c, _)| c.get(stores::KEY_USB_FS_UUID).cloned())
            .filter(|u| !u.trim().is_empty());
        let by_uuid = uuid
            .and_then(|u| std::fs::canonicalize(format!("/dev/disk/by-uuid/{}", u.trim())).ok())
            .map(|p| p.to_string_lossy().into_owned());
        let disk = removable_disk(crate::storage_health::disk_wear::disk_for_mount(stores::USB_ROOT), by_uuid)?;
        return resolve_usb_drive(Path::new(SYS), &disk);
    }
    let data_drive = configured_data_drive();
    let backing = crate::storage_repair::backing_device().await;
    let backing_disk = backing.as_deref().map(|d| {
        crate::storage_repair::disk_of(d.strip_prefix("/dev/").unwrap_or(d))
    });
    let disk = data_disk(&data_drive, backing_disk.as_deref(), |p| {
        std::fs::canonicalize(p)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
    })?;
    resolve_usb_drive(Path::new(SYS), &disk)
}

/// Why setup may be writing cmdline.txt now, if it may: running (from the
/// web UI, the CLI, first boot, or resuming), or about to apply the
/// settings saved for this restart.
pub fn setup_busy(
    view: std::io::Result<(bool, bool)>,
    apply_on_restart_pending: bool,
    since_start: Duration,
) -> Option<String> {
    match view {
        Err(e) => Some(format!("setup state unreadable: {e}")),
        Ok((_, true)) => Some("setup is running".to_string()),
        Ok(_) if apply_on_restart_pending && since_start < APPLY_ON_RESTART_GRACE => {
            Some("setup is about to apply the settings saved for this restart".to_string())
        }
        Ok(_) => None,
    }
}

async fn wait_for_setup(started: Instant) {
    let mut said = false;
    loop {
        let busy = setup_busy(
            crate::setup::background_view(),
            crate::setup::apply_on_restart_pending(),
            started.elapsed(),
        );
        let Some(why) = busy else { return };
        if !said {
            tracing::info!("[uas-quirk] waiting: {why}");
            said = true;
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

static APPLIED: AtomicBool = AtomicBool::new(false);

/// Once per process (one server start is one boot or one update).
fn claim_once() -> bool {
    !APPLIED.swap(true, Ordering::SeqCst)
}

/// Whether a later try could succeed.
fn retryable(outcome: &ApplyOutcome) -> bool {
    matches!(outcome, ApplyOutcome::NotUnlocked | ApplyOutcome::Failed(_))
}

async fn apply(drive: UsbDrive, why: String, started: Instant) {
    if !claim_once() {
        return;
    }
    let who = format!(
        "Data drive {} (USB {}, {}, driver {})",
        drive.disk, drive.port, drive.id, drive.driver
    );
    for (n, delay) in TRY_DELAYS_S.iter().enumerate() {
        tokio::time::sleep(Duration::from_secs(*delay)).await;
        wait_for_setup(started).await;
        let Some(path) = sentryusb_setup::env::find_cmdline_path() else {
            uas_log("cmdline.txt not found; can't add the UAS quirk");
            return;
        };
        let id = drive.id.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            apply_to_cmdline(Path::new(&path), &id, || {
                let rw = sentryusb_config::rootfs::WritableRoot::acquire();
                rw.is_held().then_some(rw)
            })
        })
        .await
        .unwrap_or_else(|e| ApplyOutcome::Failed(e.to_string()));
        let again = match TRY_DELAYS_S.get(n + 1) {
            Some(next) if retryable(&outcome) => format!("; trying again in {next} s"),
            _ => String::new(),
        };
        match &outcome {
            ApplyOutcome::AlreadyPresent => {}
            ApplyOutcome::Written { added } => uas_log(&format!(
                "{who}: added usb-storage.quirks entry {added} ({why}). It takes effect after the next \
                 restart; the drive will then use usb-storage instead of UAS. Not restarting now."
            )),
            ApplyOutcome::Skipped(reason) => uas_log(&format!("WARNING: {who} ({why}): {reason}")),
            ApplyOutcome::NotUnlocked => uas_log(&format!(
                "WARNING: {who} ({why}): could not unlock the boot partition; UAS quirk not added{again}"
            )),
            ApplyOutcome::Failed(e) => uas_log(&format!("WARNING: {who} ({why}): {e}{again}")),
        }
        if again.is_empty() {
            return;
        }
    }
}

/// Counts the checks that are running.
struct Running(&'static AtomicUsize);

static RUNNING: AtomicUsize = AtomicUsize::new(0);

impl Running {
    fn start(count: &'static AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Running(count)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Start the check again if it has ended: the removable USB drive was turned
/// on, and a check that found no data drive ended long ago.
pub fn spawn_if_ended() {
    if RUNNING.load(Ordering::SeqCst) == 0 {
        spawn();
    }
}

/// Start the check. Called once at server start (not in dev mode), and for a
/// newly prepared removable USB drive.
pub fn spawn() {
    let running = Running::start(&RUNNING);
    let started = Instant::now();
    tokio::spawn(async move {
        let _running = running;
        let drive = loop {
            match resolve().await {
                Ok(d) => break d,
                // Away now: look again until it is plugged in.
                Err(_) if stores::removable_mode_configured() => {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                Err(why) => {
                    tracing::info!("[uas-quirk] nothing to do: {why}");
                    set_target(None);
                    return;
                }
            }
        };
        if drive.driver != "uas" {
            tracing::info!(
                "[uas-quirk] data drive {} ({}) uses {}; nothing to do",
                drive.disk,
                drive.id,
                if drive.driver.is_empty() { "an unknown driver" } else { drive.driver.as_str() }
            );
            set_target(None);
            return;
        }
        let cmdline = sentryusb_setup::env::find_cmdline_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        if let Some(flags) = entry_flags(&cmdline, &drive.id) {
            if flags.contains('u') {
                uas_log(&format!(
                    "Data drive {} ({}) is still on UAS although cmdline.txt has a usb-storage.quirks \
                     entry {}:{flags} for it; it takes effect at the next restart.",
                    drive.disk, drive.id, drive.id
                ));
            } else {
                tracing::info!(
                    "[uas-quirk] data drive {} ({}) has a hand-set entry {}:{flags}; leaving it",
                    drive.disk,
                    drive.id,
                    drive.id
                );
            }
            set_target(None);
            return;
        }
        set_target(Some(drive.clone()));
        if is_known(&drive.id) {
            apply(drive, "known drive".to_string(), started).await;
            return;
        }
        loop {
            if tally().failing() {
                // An under-voltage warning can follow the resets it caused.
                tokio::time::sleep(Duration::from_micros(UNDERVOLTAGE_MARGIN_US)).await;
                let t = tally();
                if t.failing() {
                    apply(drive, t.describe(), started).await;
                    return;
                }
                continue;
            }
            trigger().notified().await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::symlink;
    use std::rc::Rc;

    // ── data drive and sysfs ────────────────────────────────────────────────

    #[test]
    fn removable_mode_watches_the_usb_drives_own_disk() {
        assert_eq!(removable_disk(Some("sdb".into()), Some("/dev/sda1".into())), Ok("sdb".into()));
        assert_eq!(removable_disk(None, Some("/dev/sdb1".into())), Ok("sdb".into()));
        assert!(removable_disk(None, None).is_err());
    }

    #[test]
    fn a_check_counts_as_running_until_it_ends() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let first = Running::start(&COUNT);
        let second = Running::start(&COUNT);
        drop(first);
        assert_eq!(COUNT.load(Ordering::SeqCst), 1);
        drop(second);
        assert_eq!(COUNT.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn data_disk_must_be_the_backingfiles_disk() {
        let id = |p: &str| p.to_string();
        assert_eq!(data_disk("/dev/sda", Some("sda"), id), Ok("sda".into()));
        assert_eq!(data_disk("", Some("sda"), id), Err(NotApplicable::NoDataDrive));
        assert_eq!(
            data_disk("/dev/sdb", Some("sda"), id),
            Err(NotApplicable::NotFootageDrive { data: "sdb".into(), backing: "sda".into() })
        );
        assert_eq!(data_disk("/dev/sda", None, id), Err(NotApplicable::NoBackingDrive));
        // A by-id link resolves to the disk.
        let by_id = |_: &str| "/dev/sda".to_string();
        assert_eq!(
            data_disk("/dev/disk/by-id/usb-SanDisk_Portable_SSD-0:0", Some("sda"), by_id),
            Ok("sda".into())
        );
    }

    struct FakeSys(tempfile::TempDir);

    impl FakeSys {
        fn new() -> FakeSys {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("block")).unwrap();
            std::fs::create_dir_all(d.path().join("bus/usb/devices")).unwrap();
            std::fs::create_dir_all(d.path().join("bus/usb/drivers/uas")).unwrap();
            std::fs::create_dir_all(d.path().join("bus/usb/drivers/usb-storage")).unwrap();
            FakeSys(d)
        }
        fn root(&self) -> &Path {
            self.0.path()
        }
        fn block(&self, disk: &str, target: &str) {
            symlink(target, self.root().join("block").join(disk)).unwrap();
        }
        fn usb(&self, port: &str, vid: &str, pid: &str, driver: &str) {
            let dev = self.root().join("bus/usb/devices").join(port);
            std::fs::create_dir_all(&dev).unwrap();
            std::fs::write(dev.join("idVendor"), format!("{vid}\n")).unwrap();
            std::fs::write(dev.join("idProduct"), format!("{pid}\n")).unwrap();
            let intf = self.root().join("bus/usb/devices").join(format!("{port}:1.0"));
            std::fs::create_dir_all(&intf).unwrap();
            symlink(self.root().join("bus/usb/drivers").join(driver), intf.join("driver")).unwrap();
        }
    }

    const SDA_LINK: &str = "../devices/platform/scb/fd500000.pcie/pci0000:00/0000:00:00.0/\
        0000:01:00.0/usb2/2-1/2-1:1.0/host0/target0:0:0/0:0:0:0/block/sda";

    #[test]
    fn resolves_a_usb_drive_on_uas() {
        let sys = FakeSys::new();
        sys.block("sda", SDA_LINK);
        sys.usb("2-1", "0781", "55B0", "uas");
        let d = resolve_usb_drive(sys.root(), "sda").unwrap();
        assert_eq!(
            d,
            UsbDrive {
                disk: "sda".into(),
                port: "2-1".into(),
                interface: "2-1:1.0".into(),
                host: Some(0),
                id: "0781:55b0".into(),
                driver: "uas".into(),
            }
        );
    }

    #[test]
    fn a_drive_behind_a_hub_uses_the_deepest_port() {
        let sys = FakeSys::new();
        sys.block(
            "sdb",
            "../devices/platform/usb1/1-1/1-1.3/1-1.3:1.0/host2/target2:0:0/2:0:0:0/block/sdb",
        );
        sys.usb("1-1.3", "04e8", "4001", "usb-storage");
        let d = resolve_usb_drive(sys.root(), "sdb").unwrap();
        assert_eq!(d.port, "1-1.3");
        assert_eq!(d.host, Some(2));
        assert_eq!(d.driver, "usb-storage");
    }

    #[test]
    fn nvme_and_sd_are_not_usb() {
        let sys = FakeSys::new();
        sys.block("nvme0n1", "../devices/platform/axi/1000110000.pcie/pci0001:00/0001:00:00.0/0001:01:00.0/nvme/nvme0/nvme0n1");
        sys.block("mmcblk0", "../devices/platform/emmc2bus/fe340000.mmc/mmc_host/mmc0/mmc0:aaaa/block/mmcblk0");
        assert_eq!(
            resolve_usb_drive(sys.root(), "nvme0n1"),
            Err(NotApplicable::NotUsb("nvme0n1".into()))
        );
        assert_eq!(
            resolve_usb_drive(sys.root(), "mmcblk0"),
            Err(NotApplicable::NotUsb("mmcblk0".into()))
        );
    }

    #[test]
    fn usb_port_components() {
        assert!(is_usb_port("2-1"));
        assert!(is_usb_port("1-1.3.2"));
        assert!(!is_usb_port("usb2"));
        assert!(!is_usb_port("2-1:1.0"));
        assert!(!is_usb_port("0000:01:00.0"));
        assert!(!is_usb_port("target0:0:0"));
        assert!(!is_usb_port("2-"));
    }

    // ── kernel log ──────────────────────────────────────────────────────────

    fn c(msg: &str) -> Option<UasEvent> {
        classify_uas_line(msg, "sda", Some(0), "2-1")
    }

    #[test]
    fn classifies_real_uas_lines_for_the_drive() {
        assert_eq!(c("scsi host0: uas_eh_device_reset_handler start"), Some(UasEvent::UasReset));
        assert_eq!(c("scsi host0: uas_eh_host_reset_handler start"), Some(UasEvent::UasReset));
        assert_eq!(c("scsi host0: uas_eh_device_reset_handler success"), None);
        assert_eq!(
            c("sd 0:0:0:0: [sda] tag#5 uas_eh_abort_handler 0 uas-tag 1 inflight: CMD OUT"),
            Some(UasEvent::UasError)
        );
        assert_eq!(
            c("sd 0:0:0:0: [sda] tag#0 data cmplt err -75 uas-tag 2 inflight: CMD"),
            Some(UasEvent::UasError)
        );
        assert_eq!(
            c("usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd"),
            Some(UasEvent::UsbReset)
        );
        assert_eq!(
            c("usb 2-1: reset SuperSpeed Plus Gen 2x1 USB device number 4 using xhci-hcd"),
            Some(UasEvent::UsbReset)
        );
        assert_eq!(
            c("I/O error, dev sda, sector 3183417296 op 0x0:(READ) flags 0x80700 phys_seg 128 prio class 2"),
            Some(UasEvent::IoError)
        );
        assert_eq!(
            c("sd 0:0:0:0: [sda] tag#14 FAILED Result: hostbyte=DID_ERROR driverbyte=DRIVER_OK cmd_age=40s"),
            Some(UasEvent::IoError)
        );
        assert_eq!(
            c("sd 0:0:0:0: [sda] Synchronize Cache(10) failed: Result: hostbyte=DID_ERROR driverbyte=DRIVER_OK"),
            Some(UasEvent::IoError)
        );
        // The drive failing a command itself (medium error) is not the transport.
        assert_eq!(
            c("sd 0:0:0:0: [sda] tag#3 FAILED Result: hostbyte=DID_OK driverbyte=DRIVER_OK cmd_age=0s"),
            None
        );
    }

    #[test]
    fn other_disks_hosts_and_ports_do_not_count() {
        assert_eq!(c("scsi host1: uas_eh_device_reset_handler start"), None);
        assert_eq!(c("scsi host10: uas_eh_device_reset_handler start"), None);
        assert_eq!(c("sd 1:0:0:0: [sdb] tag#5 uas_eh_abort_handler 0 uas-tag 1 inflight: CMD"), None);
        assert_eq!(c("usb 2-10: reset SuperSpeed USB device number 3 using xhci_hcd"), None);
        assert_eq!(c("usb 2-1.1: reset SuperSpeed USB device number 3 using xhci_hcd"), None);
        assert_eq!(c("usb 2-1: reset high-speed USB device number 3 using xhci_hcd"), None);
        assert_eq!(c("I/O error, dev sdab, sector 1 op 0x0:(READ)"), None);
        assert_eq!(c("I/O error, dev sdb, sector 1 op 0x0:(READ)"), None);
        assert_eq!(c("usb-storage 2-1:1.0: Quirks match for vid 0781 pid 55b0: 800000"), None);
        assert_eq!(c("usb 2-1: UAS is ignored for this device, using usb-storage instead"), None);
        assert_eq!(c("usb 2-1: new SuperSpeed USB device number 2 using xhci_hcd"), None);
    }

    const S: u64 = 1_000_000;

    /// Feed `(seconds since boot, line)` into a tally for sda/host0/2-1.
    fn tally_of(lines: &[(u64, &str)]) -> Tally {
        let mut w = Watch::new();
        w.target = Some(drive());
        for (t, l) in lines {
            feed(&mut w, t * S, l);
        }
        w.tally
    }

    fn drive() -> UsbDrive {
        UsbDrive {
            disk: "sda".into(),
            port: "2-1".into(),
            interface: "2-1:1.0".into(),
            host: Some(0),
            id: "1234:5678".into(),
            driver: "uas".into(),
        }
    }

    /// One real UAS failure: aborts, a device reset (which resets the USB
    /// port), a retried reset, and the failed commands' I/O errors.
    fn episode(t: u64) -> Vec<(u64, &'static str)> {
        vec![
            (t, "sd 0:0:0:0: [sda] tag#14 FAILED Result: hostbyte=DID_ERROR driverbyte=DRIVER_OK cmd_age=40s"),
            (t, "sd 0:0:0:0: [sda] tag#5 uas_eh_abort_handler 0 uas-tag 1 inflight: CMD OUT"),
            (t, "sd 0:0:0:0: [sda] tag#7 uas_eh_abort_handler 0 uas-tag 3 inflight: CMD IN"),
            (t, "scsi host0: uas_eh_device_reset_handler start"),
            (t + 1, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd"),
            (t + 1, "scsi host0: uas_eh_device_reset_handler success"),
            (t + 4, "scsi host0: uas_eh_device_reset_handler start"),
            (t + 5, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd"),
            (t + 5, "I/O error, dev sda, sector 3183417296 op 0x0:(READ) flags 0x80700 phys_seg 128 prio class 2"),
        ]
    }

    #[test]
    fn one_episode_is_not_failing_however_many_lines() {
        let t = tally_of(&episode(100));
        assert_eq!(t.total, Counts { uas_resets: 2, uas_errors: 2, usb_resets: 2, io_errors: 2 });
        assert_eq!(t.bad_episodes().len(), 1);
        assert!(!t.failing());
    }

    #[test]
    fn two_episodes_within_the_window_are_failing() {
        let mut lines = episode(100);
        lines.extend(episode(100 + 14 * 60));
        assert!(tally_of(&lines).failing());
        // A USB reset of the port with a failed command, twice, without UAS
        // handler lines, counts too.
        let usb = |t| {
            [
                (t, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd"),
                (t + 2, "I/O error, dev sda, sector 1 op 0x0:(READ) flags 0x0"),
            ]
        };
        let mut lines = usb(10).to_vec();
        lines.extend(usb(200));
        assert!(tally_of(&lines).failing());
    }

    #[test]
    fn episodes_far_apart_are_not_failing() {
        // Two glitches hours apart in a boot that lasts weeks.
        let mut lines = episode(100);
        lines.extend(episode(100 + 3 * 3600));
        let t = tally_of(&lines);
        assert_eq!(t.bad_episodes().len(), 2);
        assert!(!t.failing());
        // A third close to the second is.
        lines.extend(episode(100 + 3 * 3600 + 120));
        assert!(tally_of(&lines).failing());
    }

    #[test]
    fn lone_resets_aborts_and_io_errors_are_not_bad() {
        let t = tally_of(&[
            (10, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd"),
            (100, "I/O error, dev sda, sector 1 op 0x0:(READ) flags 0x0"),
            (200, "sd 0:0:0:0: [sda] tag#5 uas_eh_abort_handler 0 uas-tag 1 inflight: CMD OUT"),
            (300, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd"),
        ]);
        assert!(t.bad_episodes().is_empty());
        assert!(!t.failing());
    }

    #[test]
    fn episodes_near_an_undervoltage_warning_are_put_down_to_power() {
        let mut lines = vec![(95, "hwmon hwmon1: Undervoltage detected!")];
        lines.extend(episode(100));
        lines.extend(episode(400));
        // The warning after the resets counts as well.
        lines.push((430, "hwmon hwmon1: Undervoltage detected!"));
        let t = tally_of(&lines);
        assert!(t.bad_episodes().is_empty());
        assert!(!t.failing());
        // Without the warnings the same lines are failing.
        let mut lines = episode(100);
        lines.extend(episode(400));
        assert!(tally_of(&lines).failing());
    }

    #[test]
    fn follows_the_drive_after_it_comes_back_under_a_new_name() {
        let mut w = Watch::new();
        w.target = Some(drive());
        for l in [
            "usb 2-1: USB disconnect, device number 2",
            "usb 2-1: new SuperSpeed USB device number 3 using xhci_hcd",
            "usb 2-1: New USB device found, idVendor=1234, idProduct=5678, bcdDevice=10.12",
            "scsi host1: uas",
            "sd 1:0:0:0: [sdb] 3907029168 512-byte logical blocks: (2.00 TB/1.82 TiB)",
            "sd 1:0:0:0: [sdb] Attached SCSI disk",
        ] {
            feed(&mut w, 0, l);
        }
        let t = w.target.clone().unwrap();
        assert_eq!((t.disk.as_str(), t.host), ("sdb", Some(1)));
        let mut lines = vec![];
        lines.extend(episode(100).into_iter().map(|(t, l)| (t, l.replace("sda", "sdb").replace("host0", "host1"))));
        lines.extend(episode(300).into_iter().map(|(t, l)| (t, l.replace("sda", "sdb").replace("host0", "host1"))));
        for (ts, l) in &lines {
            feed(&mut w, ts * S, l);
        }
        assert!(w.tally.failing());

        // Another device on the drive's port is not followed.
        let mut w = Watch::new();
        w.target = Some(drive());
        for l in [
            "usb 2-1: New USB device found, idVendor=0bda, idProduct=8153, bcdDevice=30.00",
            "scsi host1: uas",
            "sd 1:0:0:0: [sdb] Attached SCSI disk",
        ] {
            feed(&mut w, 0, l);
        }
        assert_eq!(w.target.unwrap().disk, "sda");
    }

    #[test]
    fn kmsg_timestamps() {
        assert_eq!(kmsg_ts_us("6,1234,5678901,-;usb 2-1: reset"), 5_678_901);
        assert_eq!(kmsg_ts_us("garbage"), 0);
    }

    #[test]
    fn waits_for_setup() {
        let ok = || Ok((true, false));
        assert_eq!(setup_busy(ok(), false, Duration::ZERO), None);
        assert!(setup_busy(Ok((false, true)), false, Duration::ZERO).is_some());
        assert!(setup_busy(Err(std::io::Error::other("x")), false, Duration::ZERO).is_some());
        assert!(setup_busy(ok(), true, Duration::from_secs(5)).is_some());
        // A marker left past the grace time (setup could not remove it) no
        // longer holds the check back.
        assert_eq!(setup_busy(ok(), true, Duration::from_secs(600)), None);
    }

    #[test]
    fn lines_seen_before_the_drive_is_known_are_replayed() {
        // The only test touching the process-wide watcher.
        observe(1, S, "scsi host0: uas_eh_device_reset_handler start");
        observe(2, S, "random unrelated line");
        observe(3, 600 * S, "scsi host0: uas_eh_device_reset_handler start");
        // A reopened /dev/kmsg replays earlier records: not counted twice.
        observe(1, S, "scsi host0: uas_eh_device_reset_handler start");
        assert_eq!(tally().total, Counts::default());
        set_target(Some(drive()));
        assert_eq!(tally().total.uas_resets, 2);
        assert!(tally().failing());
        observe(4, 700 * S, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd");
        observe(4, 700 * S, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd");
        assert_eq!(tally().total.usb_resets, 1);
    }

    #[test]
    fn the_pending_buffer_keeps_the_newest_lines() {
        let mut w = Watch::new();
        for i in 0..(PENDING_MAX as u64 + 10) {
            keep_pending(&mut w, i, &format!("scsi host0: uas_eh_abort_handler {i}"));
            keep_pending(&mut w, i, "usb 2-1: Product: Portable SSD");
        }
        assert_eq!(w.pending.len(), PENDING_MAX);
        assert_eq!(w.pending.front().unwrap().0, 10);
        assert_eq!(w.pending.back().unwrap().0, PENDING_MAX as u64 + 9);
        assert!(maybe_relevant("hwmon hwmon1: Undervoltage detected!"));
        assert!(maybe_relevant("usb 2-1: New USB device found, idVendor=0781, idProduct=55b0"));
    }

    #[test]
    fn applies_at_most_once_per_start() {
        assert!(claim_once());
        assert!(!claim_once());
    }

    // ── cmdline.txt ─────────────────────────────────────────────────────────

    /// Records unlock, the file at relock time, and relock.
    struct Guard {
        path: PathBuf,
        log: Rc<RefCell<Vec<String>>>,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let content = std::fs::read_to_string(&self.path).unwrap();
            self.log.borrow_mut().push(format!("relock with {}", content.trim()));
        }
    }

    fn run(initial: &str, id: &str, can_unlock: bool) -> (ApplyOutcome, String, Vec<String>) {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("cmdline.txt");
        std::fs::write(&path, initial).unwrap();
        let log = Rc::new(RefCell::new(Vec::new()));
        let (p, l) = (path.clone(), log.clone());
        let outcome = apply_to_cmdline(&path, id, move || {
            l.borrow_mut().push("unlock".to_string());
            can_unlock.then(|| Guard { path: p, log: l })
        });
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!d.path().join("cmdline.txt.sentryusb-new").exists());
        let log = log.borrow().clone();
        (outcome, after, log)
    }

    #[test]
    fn adds_the_known_id_inside_an_unlock_and_relocks() {
        let (outcome, after, log) = run("console=tty1 root=PARTUUID=1 rootwait ro\n", "0781:55b0", true);
        assert_eq!(outcome, ApplyOutcome::Written { added: "0781:55b0:u".into() });
        assert_eq!(after, "console=tty1 root=PARTUUID=1 rootwait ro usb-storage.quirks=0781:55b0:u\n");
        assert_eq!(
            log,
            vec![
                "unlock".to_string(),
                "relock with console=tty1 root=PARTUUID=1 rootwait ro usb-storage.quirks=0781:55b0:u"
                    .to_string()
            ]
        );
    }

    #[test]
    fn an_id_already_present_changes_nothing_and_unlocks_nothing() {
        for initial in [
            "rootwait usb-storage.quirks=0781:55b0:u\n",
            "rootwait usb-storage.quirks=0781:55B0:u\n",
            "rootwait usb_storage.quirks=1234:5678:u,0781:55b0:s\n",
        ] {
            let (outcome, after, log) = run(initial, "0781:55b0", true);
            assert_eq!(outcome, ApplyOutcome::AlreadyPresent);
            assert_eq!(after, initial);
            assert!(log.is_empty());
        }
    }

    #[test]
    fn foreign_entries_and_flags_are_kept() {
        let (outcome, after, _) = run(
            "root=PARTUUID=1 usb-storage.quirks=04e8:4001:u,1234:5678:mu usbcore.quirks=0781:55b0:k\n",
            "0781:55b0",
            true,
        );
        assert_eq!(outcome, ApplyOutcome::Written { added: "0781:55b0:u".into() });
        assert_eq!(
            after,
            "root=PARTUUID=1 usb-storage.quirks=04e8:4001:u,1234:5678:mu,0781:55b0:u usbcore.quirks=0781:55b0:k\n"
        );
    }

    #[test]
    fn over_the_kernel_limit_is_skipped_with_a_hand_fix() {
        let long = ["1234:5678:u"; 10].join(",");
        let initial = format!("root=PARTUUID=1 usb-storage.quirks={long}\n");
        let (outcome, after, log) = run(&initial, "0781:55b0", true);
        match outcome {
            ApplyOutcome::Skipped(r) => assert!(r.contains("127") && r.contains("0781:55b0:u"), "{r}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(after, initial);
        assert!(log.is_empty());
    }

    #[test]
    fn duplicated_parameters_are_skipped() {
        let initial = "root=PARTUUID=1 usb-storage.quirks=04e8:4001:u usb_storage.quirks=152d:0578:u\n";
        let (outcome, after, _) = run(initial, "0781:55b0", true);
        assert!(matches!(outcome, ApplyOutcome::Skipped(_)));
        assert_eq!(after, initial);
    }

    #[test]
    fn nothing_is_written_when_the_boot_partition_stays_locked() {
        let initial = "root=PARTUUID=1 rootwait ro\n";
        let (outcome, after, log) = run(initial, "0781:55b0", false);
        assert_eq!(outcome, ApplyOutcome::NotUnlocked);
        assert_eq!(after, initial);
        assert_eq!(log, vec!["unlock".to_string()]);
    }

    #[test]
    fn an_empty_or_rootless_cmdline_is_never_written() {
        for initial in ["", "\n", "console=tty1 rootwait\n"] {
            let (outcome, after, log) = run(initial, "0781:55b0", true);
            assert!(matches!(outcome, ApplyOutcome::Skipped(ref r) if r.contains("root=")), "{outcome:?}");
            assert_eq!(after, initial);
            assert!(log.is_empty());
        }
    }

    #[test]
    fn a_cmdline_of_more_than_one_line_is_skipped_before_unlocking() {
        let initial = "root=PARTUUID=1 usb-storage.quirks=1234:5678:u\nroot=/dev/sda1\n";
        let (outcome, after, log) = run(initial, "0781:55b0", true);
        assert!(matches!(outcome, ApplyOutcome::Skipped(_)), "{outcome:?}");
        assert_eq!(after, initial);
        assert!(log.is_empty());
    }

    /// The file is read again once unlocked: a change made meanwhile (setup
    /// adding `ro`) is kept, and a file emptied meanwhile is not written.
    #[test]
    fn the_file_is_read_again_after_unlocking() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("cmdline.txt");
        std::fs::write(&path, "root=PARTUUID=1 rootwait\n").unwrap();
        let p = path.clone();
        let outcome = apply_to_cmdline(&path, "0781:55b0", move || {
            std::fs::write(&p, "root=PARTUUID=2 rootwait ro\n").unwrap();
            Some(())
        });
        assert_eq!(outcome, ApplyOutcome::Written { added: "0781:55b0:u".into() });
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "root=PARTUUID=2 rootwait ro usb-storage.quirks=0781:55b0:u\n"
        );

        let p = path.clone();
        std::fs::write(&path, "root=PARTUUID=1 rootwait\n").unwrap();
        let outcome = apply_to_cmdline(&path, "0781:55b0", move || {
            std::fs::write(&p, "").unwrap();
            Some(())
        });
        assert!(matches!(outcome, ApplyOutcome::Skipped(_)), "{outcome:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn only_a_locked_partition_or_a_failure_is_tried_again() {
        assert!(retryable(&ApplyOutcome::NotUnlocked));
        assert!(retryable(&ApplyOutcome::Failed("x".into())));
        assert!(!retryable(&ApplyOutcome::Skipped("x".into())));
        assert!(!retryable(&ApplyOutcome::AlreadyPresent));
        assert!(!retryable(&ApplyOutcome::Written { added: "x".into() }));
    }
}
