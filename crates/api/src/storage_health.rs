//! Footage-drive health monitor: notices XFS corruption, a filesystem
//! shutdown or drive I/O errors on `/backingfiles` while the Pi runs, and
//! tells the owner, instead of them finding out when the car says the USB
//! drive is missing.
//!
//! Three sources feed one state:
//! - the kernel log (`/dev/kmsg`), followed for the life of the process.
//!   At start it replays this boot's messages, so errors from mounting the
//!   drive at boot (XFS log recovery) count too;
//! - a liveness probe every 5 minutes: a shut-down XFS answers every access
//!   with an I/O error, even if its kernel message was missed;
//! - the boot check in `storage_repair` (the drive didn't mount at boot).
//!
//! Severity: `warning` (corruption or I/O errors reported, drive still in
//! use) or `failed` (XFS shut the drive down, or it didn't mount, so the car
//! has no USB drive). Each step up alerts once per boot, and the same
//! severity at most once a day across boots. The state is saved in
//! /mutable/storage_health.json, shown on the dashboard, in Settings →
//! Footage & Archive → Repair Storage, and in `.sentryusb/device-status.json`.
//!
//! It never runs checks of its own on the drive (no `xfs_scrub`): the car's
//! reads and writes on the same disk always come first.

pub mod disk_wear;
pub mod smart_tool;

use std::io::BufRead;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "/mutable/storage_health.json";
const KMSG: &str = "/dev/kmsg";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const BACKINGFILES: &str = "/backingfiles";
const PROBE_FILE: &str = "/backingfiles/cam_disk.bin";
const PROBE_EVERY: Duration = Duration::from_secs(5 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// The same severity alerts at most this often across boots.
const REALERT_AFTER_SECS: i64 = 24 * 3600;
const MAX_LINE: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    Ok,
    Warning,
    Failed,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Ok => "ok",
            Severity::Warning => "warning",
            Severity::Failed => "failed",
        }
    }
}

/// A past problem, kept after a reboot or a dismiss so it stays visible.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Incident {
    pub state: Severity,
    pub since_unix: i64,
    pub reason: String,
    pub first_line: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub state: Severity,
    /// When the current problem started (0 when ok).
    pub since_unix: i64,
    pub updated_unix: i64,
    /// The footage partition being watched, e.g. "mmcblk0p3".
    pub device: Option<String>,
    /// Plain-language reason for the current state.
    pub reason: String,
    /// First and newest kernel lines (or probe result) behind it.
    pub first_line: Option<String>,
    pub last_line: Option<String>,
    /// How many error lines this boot.
    pub events: u64,
    pub last_incident: Option<Incident>,
    // Bookkeeping, not shown.
    #[serde(default)]
    pub boot_id: String,
    #[serde(default)]
    pub kmsg_seq: u64,
    #[serde(default)]
    pub alerted_this_boot: Severity,
    #[serde(default)]
    pub last_alert: Severity,
    #[serde(default)]
    pub last_alert_unix: i64,
}

impl Health {
    /// Start of a new boot: the old problem becomes the last incident and
    /// the kernel log is read again from the beginning.
    fn new_boot(mut self, boot_id: &str) -> Health {
        if self.state != Severity::Ok {
            self.last_incident = Some(Incident {
                state: self.state,
                since_unix: self.since_unix,
                reason: self.reason.clone(),
                first_line: self.first_line.clone(),
            });
        }
        Health {
            device: self.device,
            last_incident: self.last_incident,
            last_alert: self.last_alert,
            last_alert_unix: self.last_alert_unix,
            boot_id: boot_id.to_string(),
            ..Health::default()
        }
    }

    /// Fold one finding in. Returns the severity to alert about, if any.
    fn record(&mut self, sev: Severity, reason: &str, line: &str, now: i64) -> Option<Severity> {
        if sev == Severity::Ok {
            return None;
        }
        let line = clip(line);
        self.events += 1;
        self.updated_unix = now;
        if self.first_line.is_none() || self.state == Severity::Ok {
            self.first_line = Some(line.clone());
        }
        self.last_line = Some(line);
        if sev > self.state {
            if self.state == Severity::Ok {
                self.since_unix = now;
            }
            self.state = sev;
            self.reason = reason.to_string();
        }
        if sev <= self.alerted_this_boot {
            return None;
        }
        self.alerted_this_boot = sev;
        if sev <= self.last_alert && now - self.last_alert_unix < REALERT_AFTER_SECS {
            return None;
        }
        self.last_alert = sev;
        self.last_alert_unix = now;
        Some(sev)
    }

    /// The owner dismissed it: keep it as the last incident.
    fn dismiss(&mut self, now: i64) {
        if self.state == Severity::Ok {
            return;
        }
        self.last_incident = Some(Incident {
            state: self.state,
            since_unix: self.since_unix,
            reason: self.reason.clone(),
            first_line: self.first_line.clone(),
        });
        self.state = Severity::Ok;
        self.since_unix = 0;
        self.reason.clear();
        self.first_line = None;
        self.last_line = None;
        self.events = 0;
        self.updated_unix = now;
        // A new error after a dismiss alerts again.
        self.alerted_this_boot = Severity::Ok;
        self.last_alert = Severity::Ok;
    }
}

fn clip(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= MAX_LINE {
        return s.to_string();
    }
    s.chars().take(MAX_LINE).collect::<String>() + "…"
}

/// A kernel message about the footage drive, judged. `part` is the footage
/// partition (`mmcblk0p3`; empty = any XFS, Sentry USB's only XFS), `disk`
/// the disk it's on (`mmcblk0`; empty = skip the disk checks).
pub fn classify(msg: &str, part: &str, disk: &str) -> Option<(Severity, &'static str)> {
    let l = msg.to_ascii_lowercase();
    let xfs = if part.is_empty() {
        l.contains("xfs (")
    } else {
        l.contains(&format!("xfs ({part})"))
    };
    if xfs {
        if l.contains("shutting down filesystem")
            || l.contains("filesystem has been shut down")
            || l.contains("shut down filesystem")
        {
            return Some((
                Severity::Failed,
                "XFS found damage and shut the footage drive down, so the car has no USB drive",
            ));
        }
        if l.contains("mounting")
            || l.contains("ending clean mount")
            || l.contains("ending clean unmount")
            || l.contains("quotacheck")
        {
            return None;
        }
        if l.contains("crc error")
            || l.contains("corrupt")
            || l.contains("metadata i/o error")
            || l.contains("i/o error")
            || l.contains("internal error")
            || l.contains("run xfs_repair")
            || l.contains("log recovery failed")
        {
            return Some((
                Severity::Warning,
                "XFS reported damage or a read error on the footage drive",
            ));
        }
        return None;
    }
    if disk.is_empty() {
        return None;
    }
    let block_error = l.contains(&format!("i/o error, dev {disk}"))
        || (!part.is_empty() && l.contains(&format!("buffer i/o error on dev {part}")))
        || (l.starts_with(&format!("{disk}: "))
            && (l.contains("error") || l.contains("timed out") || l.contains("recovery failed")))
        || (l.contains(&format!("[{disk}]"))
            && (l.contains("failed result")
                || l.contains("i/o error")
                || l.contains("medium error")));
    if block_error {
        return Some((
            Severity::Warning,
            "the footage drive reported read or write errors",
        ));
    }
    None
}

/// Damage XFS found on the removable USB drive's filesystem. Only that: a
/// drive that drops out also gives I/O errors and a shutdown, and those are
/// the drive watcher's to report, with the switch to the SD drive.
fn usb_store_damage(msg: &str) -> Option<&'static str> {
    if !msg.contains("XFS (") {
        return None;
    }
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    let source = mounts.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        let (src, target) = (f.next()?, f.next()?);
        (target == sentryusb_config::stores::USB_ROOT).then(|| src.to_string())
    })?;
    let part = source.rsplit('/').next().unwrap_or_default();
    is_xfs_damage(msg, part).then_some("XFS reported damage on the removable USB drive")
}

fn is_xfs_damage(msg: &str, part: &str) -> bool {
    let l = msg.to_ascii_lowercase();
    !part.is_empty()
        && l.contains(&format!("xfs ({part})"))
        && !l.contains("i/o error")
        && !l.contains("shut")
        && (l.contains("crc error") || l.contains("corrupt") || l.contains("run xfs_repair"))
}

/// `pri,seq,usec,flags;message` → (seq, message). Continuation lines
/// (starting with a space) carry key=value metadata and are skipped.
pub fn parse_kmsg(record: &str) -> Option<(u64, &str)> {
    if record.starts_with(' ') {
        return None;
    }
    let (header, msg) = record.split_once(';')?;
    let seq = header.split(',').nth(1)?.trim().parse().ok()?;
    Some((seq, msg.trim_end()))
}

// ── state ───────────────────────────────────────────────────────────────────

fn state() -> &'static Mutex<Health> {
    static S: OnceLock<Mutex<Health>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(load()))
}

fn load() -> Health {
    std::fs::read_to_string(STATE_FILE)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save(h: &Health) {
    let Ok(json) = serde_json::to_vec_pretty(h) else {
        return;
    };
    if !sentryusb_drives::storage::is_separate_mount("/mutable") {
        return;
    }
    let tmp = format!("{STATE_FILE}.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, STATE_FILE);
    }
}

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The current state, for the API and the device-status file.
pub fn current() -> Health {
    state().lock().map(|h| h.clone()).unwrap_or_default()
}

/// Record a finding and send the alert it calls for.
pub fn report(sev: Severity, reason: &str, line: &str) {
    let alert = {
        let Ok(mut h) = state().lock() else { return };
        let alert = h.record(sev, reason, line, now_unix());
        save(&h);
        alert.map(|a| {
            (
                a,
                h.device.clone().unwrap_or_else(|| "footage drive".into()),
            )
        })
    };
    match sev {
        Severity::Failed => tracing::error!("[storage-health] {reason}: {line}"),
        Severity::Warning => tracing::warn!("[storage-health] {reason}: {line}"),
        Severity::Ok => {}
    }
    if let Some((sev, device)) = alert {
        let (message, summary) = alert_text(sev, reason, &device);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { send(&message, &summary).await });
        } else {
            tracing::warn!("[storage-health] no runtime to send the alert: {message}");
        }
    }
}

/// A finding that keeps its own once-only dedup (drive wear and SMART, in
/// disk_wear): recorded for the banner like any other, but its alert is sent
/// even when an earlier finding already alerted this boot or today, since
/// the caller sends each condition once. Returns whether the alert was
/// handed to the notifier.
pub fn report_condition(sev: Severity, reason: &str, line: &str) -> bool {
    let device = {
        let Ok(mut h) = state().lock() else { return false };
        let _ = h.record(sev, reason, line, now_unix());
        // record() keeps the first reason of an ongoing incident; the banner
        // shows this one instead, since it is alerted on its own.
        if h.state == sev {
            h.reason = reason.to_string();
        }
        save(&h);
        h.device.clone().unwrap_or_else(|| "footage drive".into())
    };
    tracing::warn!("[storage-health] {reason}: {line}");
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        tracing::warn!("[storage-health] no runtime to send the alert: {reason}");
        return false;
    };
    let (message, summary) = alert_text(sev, reason, &device);
    rt.spawn(async move { send(&message, &summary).await });
    true
}

fn alert_text(sev: Severity, reason: &str, device: &str) -> (String, String) {
    match sev {
        Severity::Failed => (
            format!(
                "The footage drive ({device}) has failed: {reason}. Reboot the Pi. If the drive doesn't come back, open Settings → Footage & Archive → Repair Storage (if automatic storage repair is on, the Pi repairs it at boot by itself)."
            ),
            "Footage drive failed: the car has no USB drive. Reboot the Pi.".into(),
        ),
        _ => (
            format!(
                "The footage drive ({device}) reported errors: {reason}. It's still recording, but the drive may be failing. Make sure the next archive finishes, and if this comes back, replace the SD card or SSD (check its power and cable)."
            ),
            "Footage drive errors: it may be failing.".into(),
        ),
    }
}

async fn send(message: &str, summary: &str) {
    let (active, _) =
        sentryusb_config::parse_file(sentryusb_config::find_config_path()).unwrap_or_default();
    let title = active
        .get("NOTIFICATION_TITLE")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "SentryUSB".to_string());
    if crate::notifications::dispatch_and_record(
        &title,
        message,
        Some("storage_repair"),
        None,
        None,
        Some(summary),
    )
    .await
    .is_none()
    {
        tracing::info!("[storage-health] alert not sent (storage notifications are off)");
    }
}

// ── watchers ────────────────────────────────────────────────────────────────

/// Start the kernel-log watcher and the liveness probe. Called once at
/// server start (not in dev mode).
pub fn spawn() {
    tokio::spawn(async {
        let part_dev = crate::storage_repair::backing_device().await;
        let part = part_dev
            .as_deref()
            .map(|d| d.strip_prefix("/dev/").unwrap_or(d).to_string())
            .unwrap_or_default();
        let disk = if part.is_empty() {
            String::new()
        } else {
            crate::storage_repair::disk_of(&part)
        };
        let boot_id = std::fs::read_to_string(BOOT_ID)
            .unwrap_or_default()
            .trim()
            .to_string();
        if let Ok(mut h) = state().lock() {
            if h.boot_id != boot_id {
                *h = std::mem::take(&mut *h).new_boot(&boot_id);
            }
            if !part.is_empty() {
                h.device = Some(part.clone());
            }
            save(&h);
        }
        tracing::info!(
            "[storage-health] watching {} for XFS and drive errors",
            if part.is_empty() {
                "any XFS filesystem"
            } else {
                part.as_str()
            }
        );
        let rt = tokio::runtime::Handle::current();
        let (p, d) = (part.clone(), disk.clone());
        let _ = std::thread::Builder::new()
            .name("storage-health-kmsg".into())
            .spawn(move || {
                let _guard = rt.enter();
                watch_kmsg(&p, &d);
            });
        tokio::spawn(disk_wear::run());
        probe_loop().await;
    });
}

fn watch_kmsg(part: &str, disk: &str) {
    loop {
        let file = match std::fs::File::open(KMSG) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("[storage-health] can't read the kernel log ({e}); only the liveness probe runs");
                return;
            }
        };
        // Each read of /dev/kmsg returns one record; a record overwritten
        // before we read it gives EPIPE, and reading simply goes on.
        let reader = std::io::BufReader::with_capacity(16 * 1024, file);
        for line in reader.split(b'\n') {
            let Ok(bytes) = line else { continue };
            let record = String::from_utf8_lossy(&bytes);
            let Some((seq, msg)) = parse_kmsg(&record) else {
                continue;
            };
            // Before the seq skip: a server restart replays the whole boot
            // into the UAS check's per-boot counters.
            crate::uas_quirk::observe(seq, crate::uas_quirk::kmsg_ts_us(&record), msg);
            let seen = state().lock().map(|h| h.kmsg_seq).unwrap_or(0);
            if seq <= seen && seen != 0 {
                continue;
            }
            if let Some(reason) = usb_store_damage(msg) {
                report(Severity::Warning, reason, msg);
            }
            if let Some((sev, reason)) = classify(msg, part, disk) {
                if let Ok(mut h) = state().lock() {
                    h.kmsg_seq = seq;
                }
                report(sev, reason, msg);
            } else if seq % 64 == 0 {
                if let Ok(mut h) = state().lock() {
                    h.kmsg_seq = seq;
                }
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Is this error what a shut-down or failing filesystem answers with?
pub fn is_dead_fs_error(e: &std::io::Error) -> bool {
    // EIO, EUCLEAN ("Structure needs cleaning", XFS corruption), EBADMSG.
    matches!(e.raw_os_error(), Some(5) | Some(117) | Some(74))
}

async fn probe_loop() {
    loop {
        tokio::time::sleep(PROBE_EVERY).await;
        // Two small files, once a round: not worth a loop of its own.
        crate::ble::tell_when_key_rejected().await;
        let mounted = std::fs::read_to_string("/proc/mounts")
            .map(|m| {
                m.lines()
                    .any(|l| l.split_whitespace().nth(1) == Some(BACKINGFILES))
            })
            .unwrap_or(false);
        if !mounted {
            continue;
        }
        let probe = tokio::task::spawn_blocking(|| std::fs::metadata(PROBE_FILE).map(|_| ()));
        match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
            Ok(Ok(Err(e))) if is_dead_fs_error(&e) => report(
                Severity::Failed,
                "the footage drive answers every read with an error (XFS has shut it down), so the car has no USB drive",
                &format!("stat {PROBE_FILE}: {e}"),
            ),
            Ok(_) => {}
            Err(_) => report(
                Severity::Warning,
                "the footage drive stopped answering for over 30 seconds",
                &format!("stat {PROBE_FILE}: no answer in {} s", PROBE_TIMEOUT.as_secs()),
            ),
        }
    }
}

// ── API ─────────────────────────────────────────────────────────────────────

/// The monitor's part of GET /api/storage/health.
pub fn status_json() -> serde_json::Value {
    let h = current();
    serde_json::json!({
        "state": h.state.as_str(),
        "since_unix": (h.since_unix > 0).then_some(h.since_unix),
        "device": h.device,
        "reason": (!h.reason.is_empty()).then_some(h.reason),
        "first_line": h.first_line,
        "last_line": h.last_line,
        "events": h.events,
        "last_incident": h.last_incident,
    })
}

/// POST /api/storage/health/dismiss — clears a warning (or a failure the
/// owner has dealt with); it stays listed as the last incident.
pub async fn dismiss() -> (StatusCode, Json<serde_json::Value>) {
    if let Ok(mut h) = state().lock() {
        h.dismiss(now_unix());
        save(&h);
    }
    (StatusCode::OK, Json(status_json()))
}

/// For `.sentryusb/device-status.json`: `{state, since_unix?, reason?}`.
pub fn device_status_value() -> serde_json::Value {
    let h = current();
    let mut m = serde_json::Map::new();
    m.insert("state".into(), h.state.as_str().into());
    if h.state != Severity::Ok {
        if h.since_unix > 0 {
            m.insert("since_unix".into(), h.since_unix.into());
        }
        if !h.reason.is_empty() {
            m.insert("reason".into(), clip(&h.reason).into());
        }
        if let Some(l) = &h.first_line {
            m.insert("first_line".into(), clip(l).into());
        }
    }
    if let Some(d) = disk_wear::device_status_value() {
        m.insert("drive_health".into(), d);
    }
    serde_json::Value::Object(m)
}

/// Whether the footage drive is known to be shut down right now.
pub fn is_failed() -> bool {
    current().state == Severity::Failed
}

#[cfg(test)]
mod tests {
    use super::*;

    // The lines from the owner's report (2026-10-11), as the kernel logs them.
    const REPORT: [&str; 5] = [
        "XFS (mmcblk0p3): Metadata CRC error detected at xfs_refcountbt_read_verify+0x28/0x110 [xfs], xfs_refcountbt block 0x320",
        "XFS (mmcblk0p3): First 128 bytes of corrupted metadata buffer:",
        "XFS (mmcblk0p3): metadata I/O error in \"xfs_btree_read_buf_block+0xa0/0x140 [xfs]\" at daddr 0x320 len 8 error 74",
        "XFS (mmcblk0p3): Metadata I/O Error (0x1) detected at xfs_trans_read_buf_map+0x1ec/0x3a0 [xfs] (fs/xfs/xfs_trans_buf.c:311).  Shutting down filesystem.",
        "XFS (mmcblk0p3): Internal error xfs_refcount_recover_work at line 555 of file fs/xfs/xfs_refcount_item.c.  Caller xfs_defer_finish_recovery+0x38/0xe8",
    ];

    #[test]
    fn the_reported_incident_warns_then_fails() {
        let got: Vec<_> = REPORT
            .iter()
            .map(|l| classify(l, "mmcblk0p3", "mmcblk0").map(|c| c.0))
            .collect();
        assert_eq!(
            got,
            vec![
                Some(Severity::Warning),
                Some(Severity::Warning),
                Some(Severity::Warning),
                Some(Severity::Failed),
                Some(Severity::Warning),
            ]
        );
        // Unknown device: any XFS counts.
        assert_eq!(
            classify(REPORT[3], "", "").map(|c| c.0),
            Some(Severity::Failed)
        );
    }

    #[test]
    fn other_devices_and_normal_messages_are_ignored() {
        assert_eq!(classify(REPORT[0], "sda2", "sda"), None);
        for l in [
            "XFS (mmcblk0p3): Mounting V5 Filesystem 1234-abcd",
            "XFS (mmcblk0p3): Ending clean mount",
            "XFS (mmcblk0p3): Unmounting Filesystem 1234-abcd",
            "EXT4-fs (mmcblk0p2): mounted filesystem with ordered data mode",
            "mmc0: new high speed SDXC card at address aaaa",
            "sd 0:0:0:0: [sda] Write Protect is off",
        ] {
            assert_eq!(classify(l, "mmcblk0p3", "mmcblk0"), None, "{l}");
        }
    }

    #[test]
    fn drive_io_errors_warn() {
        for (l, part, disk) in [
            ("I/O error, dev mmcblk0, sector 123456 op 0x1:(WRITE) flags 0x800 phys_seg 1 prio class 2", "mmcblk0p3", "mmcblk0"),
            ("mmcblk0: error -110 transferring data, sector 2048, nr 8, cmd response 0x900, card status 0xc00", "mmcblk0p3", "mmcblk0"),
            ("Buffer I/O error on dev sda2, logical block 77, async page read", "sda2", "sda"),
            ("sd 0:0:0:0: [sda] tag#3 FAILED Result: hostbyte=DID_ERROR driverbyte=DRIVER_OK", "sda2", "sda"),
        ] {
            assert_eq!(classify(l, part, disk).map(|c| c.0), Some(Severity::Warning), "{l}");
        }
        // Errors on another disk don't count.
        assert_eq!(
            classify("I/O error, dev sdb, sector 1", "sda2", "sda"),
            None
        );
    }

    #[test]
    fn kmsg_records_parse() {
        assert_eq!(
            parse_kmsg("3,1712,45212345,-;XFS (sda2): Ending clean mount"),
            Some((1712, "XFS (sda2): Ending clean mount"))
        );
        assert_eq!(parse_kmsg(" SUBSYSTEM=block"), None);
        assert_eq!(parse_kmsg("garbage"), None);
    }

    #[test]
    fn alerts_once_per_step_up_and_not_again_the_same_day() {
        let mut h = Health::default().new_boot("b1");
        let t = 1_800_000_000;
        assert_eq!(
            h.record(Severity::Warning, "w", REPORT[0], t),
            Some(Severity::Warning)
        );
        assert_eq!(h.record(Severity::Warning, "w", REPORT[1], t + 1), None);
        assert_eq!(
            h.record(Severity::Failed, "f", REPORT[3], t + 2),
            Some(Severity::Failed)
        );
        assert_eq!(h.record(Severity::Warning, "w", REPORT[4], t + 3), None);
        assert_eq!((h.state, h.events, h.since_unix), (Severity::Failed, 4, t));
        assert_eq!(h.first_line.as_deref(), Some(REPORT[0]));
        assert_eq!(h.reason, "f");

        // Next boot, still broken an hour later: no repeat alert that day.
        let mut h = h.new_boot("b2");
        assert_eq!(h.state, Severity::Ok);
        assert_eq!(
            h.last_incident.as_ref().map(|i| i.state),
            Some(Severity::Failed)
        );
        assert_eq!(h.record(Severity::Failed, "f", REPORT[3], t + 3600), None);
        assert_eq!(h.state, Severity::Failed);
        // A day later it alerts again.
        let mut h = h.new_boot("b3");
        assert_eq!(
            h.record(Severity::Failed, "f", REPORT[3], t + 90_000),
            Some(Severity::Failed)
        );
    }

    #[test]
    fn dismiss_keeps_the_incident_and_rearms_alerts() {
        let mut h = Health::default().new_boot("b1");
        let t = 1_800_000_000;
        h.record(Severity::Warning, "w", REPORT[0], t);
        h.dismiss(t + 10);
        assert_eq!(h.state, Severity::Ok);
        assert_eq!(
            h.last_incident.as_ref().map(|i| i.reason.as_str()),
            Some("w")
        );
        assert_eq!(
            h.record(Severity::Warning, "w", REPORT[1], t + 20),
            Some(Severity::Warning)
        );
    }

    #[test]
    fn dead_filesystem_errors_are_recognised() {
        assert!(is_dead_fs_error(&std::io::Error::from_raw_os_error(5)));
        assert!(is_dead_fs_error(&std::io::Error::from_raw_os_error(117)));
        assert!(!is_dead_fs_error(&std::io::Error::from_raw_os_error(2)));
    }

    #[test]
    fn device_status_value_is_small_and_plain() {
        let mut h = Health::default();
        assert_eq!(
            serde_json::to_string(&serde_json::json!({"state": h.state.as_str()})).unwrap(),
            r#"{"state":"ok"}"#
        );
        h.record(Severity::Failed, "r", &"x".repeat(1000), 5);
        assert!(clip(h.first_line.as_deref().unwrap()).chars().count() <= MAX_LINE + 1);
    }
}
