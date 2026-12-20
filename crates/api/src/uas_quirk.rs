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
//! - the drive keeps failing under UAS this boot: at least
//!   [`UAS_RESETS_TO_ACT`] UAS reset-handler runs, or at least
//!   [`USB_RESETS_TO_ACT`] USB resets of its port together with an I/O
//!   error. One reset or a lone I/O error is not enough: a weak port or
//!   power gives the same lines once.
//!
//! The entry takes effect at the next restart; nothing here reboots,
//! rebinds drivers or writes `/sys/module/usb_storage/parameters/quirks`
//! (the drive would change drivers mid-recording). Only cmdline.txt is
//! written, inside [`sentryusb_config::rootfs::WritableRoot`], which
//! unlocks the read-only root and boot partitions and relocks them. Other
//! quirk entries are never changed. Non-USB data drives (NVMe, SD) and
//! drives already on usb-storage are left alone.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use sentryusb_setup::uas_quirks::{has_entry, is_known, plan_uas_quirks, UasQuirkPlan};

/// UAS reset-handler runs (`uas_eh_*_handler start`) this boot that count as
/// a drive failing under UAS.
pub const UAS_RESETS_TO_ACT: u32 = 2;
/// USB resets of the drive's port this boot that, with an I/O error, count
/// as a drive failing under UAS.
pub const USB_RESETS_TO_ACT: u32 = 2;

const SYS: &str = "/sys";
const LOG_PATH: &str = "/mutable/archiveloop.log";
/// Kernel lines kept while the drive is not resolved yet, to replay then.
const PENDING_MAX: usize = 512;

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
    /// A failed command or block-layer I/O error on the disk.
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
    if on_disk
        && (msg.contains("FAILED Result: hostbyte=DID_")
            || (msg.contains("Synchronize Cache") && msg.contains("failed")))
    {
        return Some(UasEvent::IoError);
    }
    None
}

/// What this boot's kernel log said about the drive.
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

    /// Enough repeats to say the drive fails under UAS, not one glitch.
    pub fn failing(&self) -> bool {
        self.uas_resets >= UAS_RESETS_TO_ACT
            || (self.usb_resets >= USB_RESETS_TO_ACT && self.io_errors >= 1)
    }

    fn describe(&self) -> String {
        format!(
            "{} UAS resets, {} UAS aborts/errors, {} USB resets, {} I/O errors this boot",
            self.uas_resets, self.uas_errors, self.usb_resets, self.io_errors
        )
    }
}

struct Watch {
    target: Option<UsbDrive>,
    counts: Counts,
    /// Lines seen before the drive was resolved.
    pending: Vec<String>,
    /// Highest kmsg sequence number seen, so a reopened /dev/kmsg that
    /// replays the boot does not count a line twice.
    last_seq: Option<u64>,
    /// False once the drive is resolved as not applicable: stop buffering.
    wanted: bool,
}

fn watch() -> &'static Mutex<Watch> {
    static W: OnceLock<Mutex<Watch>> = OnceLock::new();
    W.get_or_init(|| {
        Mutex::new(Watch {
            target: None,
            counts: Counts::default(),
            pending: Vec::new(),
            last_seq: None,
            wanted: true,
        })
    })
}

fn trigger() -> &'static tokio::sync::Notify {
    static N: OnceLock<tokio::sync::Notify> = OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

/// Worth keeping until the drive is known: could classify as an event.
fn maybe_relevant(msg: &str) -> bool {
    msg.contains("uas")
        || msg.contains(": reset ")
        || msg.contains("I/O error")
        || msg.contains("FAILED Result")
        || msg.contains("Synchronize Cache")
}

fn count_into(w: &mut Watch, msg: &str) -> bool {
    let Some(t) = &w.target else { return false };
    let Some(e) = classify_uas_line(msg, &t.disk, t.host, &t.port) else {
        return false;
    };
    let was = w.counts.failing();
    w.counts.add(e);
    !was && w.counts.failing()
}

/// Feed one kernel message with its `/dev/kmsg` sequence number. Called by
/// the storage-health kmsg reader for every record of this boot (replayed
/// from the start on a server restart).
pub fn observe(seq: u64, msg: &str) {
    let Ok(mut w) = watch().lock() else { return };
    if !w.wanted || w.last_seq.is_some_and(|last| seq <= last) {
        return;
    }
    w.last_seq = Some(seq);
    if w.target.is_none() {
        if maybe_relevant(msg) && w.pending.len() < PENDING_MAX {
            w.pending.push(msg.to_string());
        }
        return;
    }
    if count_into(&mut w, msg) {
        trigger().notify_one();
    }
}

fn set_target(target: Option<UsbDrive>) {
    let Ok(mut w) = watch().lock() else { return };
    let pending = std::mem::take(&mut w.pending);
    w.wanted = target.is_some();
    w.target = target;
    let mut fired = false;
    for msg in pending {
        fired |= count_into(&mut w, &msg);
    }
    if fired {
        trigger().notify_one();
    }
}

fn counts() -> Counts {
    watch().lock().map(|w| w.counts).unwrap_or_default()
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

/// Add `id:u` to the `usb-storage.quirks=` parameter of the cmdline file at
/// `path`. `unlock` makes the boot partition writable and returns a guard
/// that locks it again when dropped (None when it could not). The file is
/// replaced atomically and read back; on a bad read-back the old content
/// goes back.
pub fn apply_to_cmdline<G>(path: &Path, id: &str, unlock: impl FnOnce() -> Option<G>) -> ApplyOutcome {
    let old = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => return ApplyOutcome::Failed(format!("can't read {}: {e}", path.display())),
    };
    if has_entry(&old, id) {
        return ApplyOutcome::AlreadyPresent;
    }
    let (content, added) = match plan_uas_quirks(&old, &[id]) {
        UasQuirkPlan::UpToDate => return ApplyOutcome::AlreadyPresent,
        UasQuirkPlan::Skip(reason) => {
            return ApplyOutcome::Skipped(format!(
                "{reason}; add {id}:u to usb-storage.quirks= in {} by hand",
                path.display()
            ))
        }
        UasQuirkPlan::Write { content, added } => (content, added),
    };
    let Some(guard) = unlock() else {
        return ApplyOutcome::NotUnlocked;
    };
    let outcome = match write_atomic(path, &content) {
        Err(e) => ApplyOutcome::Failed(format!("writing {}: {e}", path.display())),
        Ok(()) => {
            let back = std::fs::read_to_string(path).unwrap_or_default();
            let param = format!("{id}:u");
            if back.trim_end().lines().count() == 1 && back.contains(&param) && back == content {
                ApplyOutcome::Written { added }
            } else {
                let _ = write_atomic(path, &old);
                ApplyOutcome::Failed(format!("{} did not read back as written; restored", path.display()))
            }
        }
    };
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

async fn resolve() -> Result<UsbDrive, NotApplicable> {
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

static APPLIED: AtomicBool = AtomicBool::new(false);

/// Once per process (one server start is one boot or one update).
fn claim_once() -> bool {
    !APPLIED.swap(true, Ordering::SeqCst)
}

async fn apply(drive: UsbDrive, why: String) {
    if !claim_once() {
        return;
    }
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
    let who = format!(
        "Data drive {} (USB {}, {}, driver {})",
        drive.disk, drive.port, drive.id, drive.driver
    );
    match outcome {
        ApplyOutcome::AlreadyPresent => {}
        ApplyOutcome::Written { added } => uas_log(&format!(
            "{who}: added usb-storage.quirks entry {added} ({why}). It takes effect after the next \
             restart; the drive will then use usb-storage instead of UAS. Not restarting now."
        )),
        ApplyOutcome::Skipped(reason) => uas_log(&format!("WARNING: {who} ({why}): {reason}")),
        ApplyOutcome::NotUnlocked => uas_log(&format!(
            "WARNING: {who} ({why}): could not unlock the boot partition; UAS quirk not added"
        )),
        ApplyOutcome::Failed(e) => uas_log(&format!("WARNING: {who} ({why}): {e}")),
    }
}

/// Start the check. Called once at server start (not in dev mode).
pub fn spawn() {
    tokio::spawn(async {
        let drive = match resolve().await {
            Ok(d) => d,
            Err(why) => {
                tracing::info!("[uas-quirk] nothing to do: {why}");
                set_target(None);
                return;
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
        if has_entry(&cmdline, &drive.id) {
            uas_log(&format!(
                "Data drive {} ({}) is still on UAS although cmdline.txt has a usb-storage.quirks \
                 entry for it; it takes effect at the next restart (if it already restarted, check \
                 the entry's flags).",
                drive.disk, drive.id
            ));
            set_target(None);
            return;
        }
        set_target(Some(drive.clone()));
        if is_known(&drive.id) {
            apply(drive, "known drive".to_string()).await;
            return;
        }
        loop {
            if counts().failing() {
                let why = counts().describe();
                apply(drive, why).await;
                return;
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

    fn count(lines: &[&str]) -> Counts {
        let mut n = Counts::default();
        for l in lines {
            if let Some(e) = c(l) {
                n.add(e);
            }
        }
        n
    }

    #[test]
    fn several_resets_are_failing() {
        let storm = [
            "sd 0:0:0:0: [sda] tag#14 FAILED Result: hostbyte=DID_ERROR driverbyte=DRIVER_OK cmd_age=40s",
            "sd 0:0:0:0: [sda] tag#5 uas_eh_abort_handler 0 uas-tag 1 inflight: CMD OUT",
            "scsi host0: uas_eh_device_reset_handler start",
            "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd",
            "scsi host0: uas_eh_device_reset_handler success",
            "sd 0:0:0:0: [sda] tag#7 uas_eh_abort_handler 0 uas-tag 3 inflight: CMD IN",
            "scsi host0: uas_eh_device_reset_handler start",
            "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd",
            "I/O error, dev sda, sector 3183417296 op 0x0:(READ) flags 0x80700 phys_seg 128 prio class 2",
        ];
        let n = count(&storm);
        assert_eq!(n, Counts { uas_resets: 2, uas_errors: 2, usb_resets: 2, io_errors: 2 });
        assert!(n.failing());
        // Two USB resets plus an I/O error, even without UAS handler lines.
        assert!(count(&[storm[3], storm[7], storm[8]]).failing());
    }

    #[test]
    fn one_transient_episode_is_not_failing() {
        assert!(!count(&["usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd"]).failing());
        assert!(!count(&["I/O error, dev sda, sector 1 op 0x0:(READ) flags 0x0"]).failing());
        assert!(!count(&[
            "sd 0:0:0:0: [sda] tag#5 uas_eh_abort_handler 0 uas-tag 1 inflight: CMD OUT",
            "sd 0:0:0:0: [sda] tag#6 uas_eh_abort_handler 0 uas-tag 2 inflight: CMD OUT",
            "scsi host0: uas_eh_device_reset_handler start",
            "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd",
            "scsi host0: uas_eh_device_reset_handler success",
            "I/O error, dev sda, sector 1 op 0x0:(READ) flags 0x0",
        ])
        .failing());
    }

    #[test]
    fn lines_seen_before_the_drive_is_known_are_replayed() {
        // The only test touching the process-wide watcher.
        observe(1, "scsi host0: uas_eh_device_reset_handler start");
        observe(2, "random unrelated line");
        observe(3, "scsi host0: uas_eh_device_reset_handler start");
        // A reopened /dev/kmsg replays earlier records: not counted twice.
        observe(1, "scsi host0: uas_eh_device_reset_handler start");
        assert_eq!(counts(), Counts::default());
        set_target(Some(UsbDrive {
            disk: "sda".into(),
            port: "2-1".into(),
            interface: "2-1:1.0".into(),
            host: Some(0),
            id: "1234:5678".into(),
            driver: "uas".into(),
        }));
        assert_eq!(counts().uas_resets, 2);
        assert!(counts().failing());
        observe(4, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd");
        observe(4, "usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd");
        assert_eq!(counts().usb_resets, 1);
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
            "rootwait usb-storage.quirks=04e8:4001:u,1234:5678:mu usbcore.quirks=0781:55b0:k\n",
            "0781:55b0",
            true,
        );
        assert_eq!(outcome, ApplyOutcome::Written { added: "0781:55b0:u".into() });
        assert_eq!(
            after,
            "rootwait usb-storage.quirks=04e8:4001:u,1234:5678:mu,0781:55b0:u usbcore.quirks=0781:55b0:k\n"
        );
    }

    #[test]
    fn over_the_kernel_limit_is_skipped_with_a_hand_fix() {
        let long = ["1234:5678:u"; 10].join(",");
        let initial = format!("rootwait usb-storage.quirks={long}\n");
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
        let initial = "usb-storage.quirks=04e8:4001:u usb_storage.quirks=152d:0578:u\n";
        let (outcome, after, _) = run(initial, "0781:55b0", true);
        assert!(matches!(outcome, ApplyOutcome::Skipped(_)));
        assert_eq!(after, initial);
    }

    #[test]
    fn nothing_is_written_when_the_boot_partition_stays_locked() {
        let initial = "rootwait ro\n";
        let (outcome, after, log) = run(initial, "0781:55b0", false);
        assert_eq!(outcome, ApplyOutcome::NotUnlocked);
        assert_eq!(after, initial);
        assert_eq!(log, vec!["unlock".to_string()]);
    }
}
