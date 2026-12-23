//! Drive health percentage ("how much life is left"), for the drives that
//! report one.
//!
//! - NVMe: SMART "Percentage Used" (health = 100 - used), plus available
//!   spare, media errors and the critical-warning bits.
//! - SATA and USB-SATA SSDs: the vendor's wear attribute, normalized value
//!   (231 SSD_Life_Left, 202 Percent_Lifetime_Remain, 169, 248, 233/230
//!   Media_Wearout_Indicator, 177/173 Wear_Leveling_Count), plus reallocated,
//!   pending and uncorrectable sectors. USB bridges are asked with smartctl's
//!   own detection first, then `-d sat`; some bridges block SMART entirely.
//!   USB-NVMe drives smartctl doesn't know yet are in [`usb_smart_type`].
//! - Hard drives: no wear percentage, only SMART PASSED/FAILED and sectors.
//! - eMMC: `life_time` and `pre_eol_info` in sysfs (no tool needed).
//! - SD cards: no standard reading, so no number is shown.
//!
//! Checked a few minutes after start, then every 6 hours, and on demand from
//! the UI (at most once a minute). smartctl only reads the drive's identify
//! and SMART pages (`-i -H -A`, never self-tests), with `-n standby` so a
//! sleeping hard drive isn't spun up. The result is kept in memory and in
//! /mutable/disk_health.json. A footage drive that is worn out (under 10%),
//! fails its SMART check, or whose eMMC says urgent alerts once through the
//! footage-drive monitor (crate::storage_health).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const STATE_FILE: &str = "/mutable/disk_health.json";
const CHECK_EVERY_SECS: i64 = 6 * 3600;
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(3 * 60);
const ON_DEMAND_MIN_SECS: i64 = 60;
/// A sleeping hard drive with no earlier reading is tried again this soon.
const ASLEEP_RETRY_SECS: i64 = 30 * 60;
/// The scheduler re-reads the clock at least this often (the Pi has no RTC,
/// so the clock can jump when NTP syncs).
const SLEEP_CHUNK: Duration = Duration::from_secs(10 * 60);
/// A USB bridge that refused SMART isn't asked again for this long (some
/// bridges reset on pass-through they don't support), unless the drive
/// behind it changes.
const NO_SMART_RETRY_SECS: i64 = 7 * 24 * 3600;
const SMARTCTL_TIMEOUT: Duration = Duration::from_secs(20);
/// Below this much life left, the drive alerts.
pub const ALERT_BELOW_PERCENT: u8 = 10;
const SMARTCTL_PATHS: [&str; 4] = [
    "/usr/sbin/smartctl",
    "/sbin/smartctl",
    "/usr/local/sbin/smartctl",
    "/usr/bin/smartctl",
];

/// How a block device is attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Nvme,
    Sata,
    Usb,
    Emmc,
    Sd,
    Unknown,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Nvme => "nvme",
            Transport::Sata => "sata",
            Transport::Usb => "usb",
            Transport::Emmc | Transport::Sd => "mmc",
            Transport::Unknown => "unknown",
        }
    }
}

/// One physical drive's health.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DriveHealth {
    /// Kernel disk name, e.g. "sda", "nvme0n1", "mmcblk0".
    pub device: String,
    /// "footage" (holds /backingfiles) and/or "system" (holds /).
    pub roles: Vec<String>,
    /// "nvme" | "ssd" | "hdd" | "emmc" | "sd" | "unknown".
    pub kind: String,
    /// "nvme" | "sata" | "usb" | "mmc" | "unknown".
    pub transport: String,
    pub model: Option<String>,
    /// Whether the drive gave a health reading at all (SMART or eMMC).
    pub available: bool,
    /// Life left, 0..100, when the drive reports wear.
    pub health_percent: Option<u8>,
    /// Where the percentage came from: "nvme-percentage-used",
    /// "ata-attr-231", "emmc-life-time", ...
    pub source: Option<String>,
    /// "ok" | "warning" | "failed" | "unknown".
    pub level: String,
    /// SMART overall-health self-assessment, when reported.
    pub smart_passed: Option<bool>,
    pub power_on_hours: Option<u64>,
    /// Bytes written to the drive in its life, and its temperature (NVMe).
    #[serde(default)]
    pub written_bytes: Option<u64>,
    #[serde(default)]
    pub temp_c: Option<u64>,
    pub warnings: Vec<String>,
    /// Why there is no reading, when `available` is false.
    pub reason: Option<String>,
    pub checked_at: i64,
    /// The smartctl `-d` type that worked ("" = smartctl's own choice), or
    /// "none" when no type got a reading (see `no_smart_since`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smartctl_type: Option<String>,
    /// Serial number (or WWN), so an alert follows the drive, not its
    /// kernel name. Not shown by the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Conditions that alert: (key, plain reason).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing: Vec<Failing>,
    /// A hard drive that was asleep and had no earlier reading.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asleep: bool,
    /// When the USB bridge last refused SMART with every type tried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_smart_since: Option<i64>,
    /// sysfs vendor + model of the drive, to notice a different drive
    /// behind the same bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sys_id: Option<String>,
    /// No reading only because smartctl isn't installed (the UI then says
    /// how its automatic install is going: `disk_health.tool`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_tool: bool,
}

/// One alerting condition of a drive.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Failing {
    pub key: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DiskHealth {
    pub drives: Vec<DriveHealth>,
    pub checked_at: i64,
    /// Conditions already alerted, so each alerts once.
    #[serde(default)]
    pub alerted: Vec<String>,
}

// ── classification ──────────────────────────────────────────────────────────

/// Classify a whole disk from its name, its sysfs path (the resolved
/// `/sys/class/block/<name>` link) and, for MMC, `device/type`.
pub fn classify(name: &str, sys_path: &str, mmc_type: Option<&str>) -> Transport {
    if name.starts_with("nvme") {
        return Transport::Nvme;
    }
    if name.starts_with("mmcblk") {
        return match mmc_type.map(str::trim) {
            Some("MMC") => Transport::Emmc,
            Some("SD") => Transport::Sd,
            _ => Transport::Unknown,
        };
    }
    if name.starts_with("sd") {
        if sys_path.contains("/usb") {
            return Transport::Usb;
        }
        return Transport::Sata;
    }
    Transport::Unknown
}

/// `maj:min` of the filesystem mounted at `mountpoint`, from
/// /proc/self/mountinfo (works when the source shows as /dev/root).
pub fn mountinfo_dev(mountinfo: &str, mountpoint: &str) -> Option<String> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let devid = f.nth(2)?;
            let _root = f.next()?;
            let mp = f.next()?;
            (mp == mountpoint).then(|| devid.to_string())
        })
        .next_back()
}

/// The mount whose mountpoint holds `path` (the longest one that is a
/// prefix of it, whole components only) → its `maj:min`.
pub fn mountinfo_dev_for_path(mountinfo: &str, path: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for l in mountinfo.lines() {
        let mut f = l.split_whitespace();
        let (Some(devid), Some(_root), Some(mp)) = (f.nth(2), f.next(), f.next()) else {
            continue;
        };
        let mp = mp.replace("\\040", " ");
        let inside = mp == "/"
            || path == mp
            || path.strip_prefix(mp.as_str()).is_some_and(|rest| rest.starts_with('/'));
        if inside && best.as_ref().is_none_or(|(len, _)| mp.len() >= *len) {
            best = Some((mp.len(), devid.to_string()));
        }
    }
    best.map(|(_, id)| id)
}

/// The physical disk under a block device's sysfs directory: a partition's
/// parent or the device itself, followed down through device-mapper (LVM,
/// dm-crypt) and md slaves and through a loop device's backing file, so
/// the disk that can report health is the one checked.
fn disk_of_sys(sys: &Path) -> Option<String> {
    physical_disk(sys, 0)
}

fn physical_disk(sys: &Path, depth: u8) -> Option<String> {
    if depth > 8 {
        return None;
    }
    let real = std::fs::canonicalize(sys).ok()?;
    let dir = if real.join("partition").exists() {
        real.parent()?.to_path_buf()
    } else {
        real
    };
    let name = dir.file_name()?.to_string_lossy().into_owned();
    let slave = std::fs::read_dir(dir.join("slaves"))
        .ok()
        .and_then(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .min()
        });
    if let Some(slave) = slave {
        return physical_disk(&sys_block(&slave), depth + 1);
    }
    if name.starts_with("loop") {
        let file = read_trim(dir.join("loop/backing_file"))?;
        let file = file.strip_suffix(" (deleted)").unwrap_or(&file);
        let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let id = mountinfo_dev_for_path(&info, file)?;
        return physical_disk(Path::new(&format!("/sys/dev/block/{id}")), depth + 1);
    }
    Some(name)
}

pub(crate) fn disk_for_mount(mountpoint: &str) -> Option<String> {
    let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let id = mountinfo_dev(&info, mountpoint)?;
    disk_of_sys(Path::new(&format!("/sys/dev/block/{id}")))
}

fn disk_for_partition(part: &str) -> Option<String> {
    let name = part.strip_prefix("/dev/").unwrap_or(part);
    disk_of_sys(&sys_block(name))
}

fn sys_block(disk: &str) -> PathBuf {
    PathBuf::from(format!("/sys/class/block/{disk}"))
}

fn read_trim(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn transport_of(disk: &str) -> Transport {
    let sys = sys_block(disk);
    let real = std::fs::canonicalize(&sys)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mmc_type = read_trim(sys.join("device/type"));
    classify(disk, &real, mmc_type.as_deref())
}

// ── eMMC ────────────────────────────────────────────────────────────────────

/// One `life_time` estimate (JEDEC: 0x01 = 0-10% used ... 0x0A = 90-100%,
/// 0x0B = past its rated life) → the lower bound of percent used.
fn emmc_used(field: &str) -> Option<u8> {
    let f = field.trim();
    let n = u8::from_str_radix(f.strip_prefix("0x").or_else(|| f.strip_prefix("0X")).unwrap_or(f), 16).ok()?;
    match n {
        0x01..=0x0A => Some((n - 1) * 10),
        0x0B => Some(100),
        _ => None,
    }
}

/// eMMC `life_time` ("0x01 0x02", types A and B) and `pre_eol_info`
/// ("0x01" normal, "0x02" warning, "0x03" urgent).
pub fn assess_emmc(life_time: Option<&str>, pre_eol: Option<&str>) -> Reading {
    let mut r = Reading::default();
    let used = life_time.and_then(|s| s.split_whitespace().filter_map(emmc_used).max());
    if let Some(u) = used {
        r.health_percent = Some(100u8.saturating_sub(u));
        r.source = Some("emmc-life-time".into());
        r.got_data = true;
    }
    let eol = pre_eol
        .map(str::trim)
        .and_then(|s| u8::from_str_radix(s.trim_start_matches("0x"), 16).ok());
    match eol {
        Some(1) => r.got_data = true,
        Some(2) => {
            r.got_data = true;
            r.warnings.push("eMMC reports pre-end-of-life: warning (reserved blocks running low)".into());
        }
        Some(3) => {
            r.got_data = true;
            r.failing.push((
                "emmc-pre-eol".into(),
                "the eMMC reports it is close to end of life (pre-EOL urgent)".into(),
            ));
        }
        _ => {}
    }
    r
}

// ── smartctl ────────────────────────────────────────────────────────────────

/// What one reading says, before it becomes a DriveHealth.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub got_data: bool,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub health_percent: Option<u8>,
    pub source: Option<String>,
    pub smart_passed: Option<bool>,
    pub power_on_hours: Option<u64>,
    pub written_bytes: Option<u64>,
    pub temp_c: Option<u64>,
    /// Some(0) = SSD, Some(n>0) = spinning, None = unknown.
    pub rotation_rate: Option<u64>,
    pub nvme: bool,
    pub warnings: Vec<String>,
    /// (key, plain reason) for conditions that alert.
    pub failing: Vec<(String, String)>,
    /// smartctl's own explanation when it got nothing.
    pub message: Option<String>,
}

/// Wear attributes, in order of preference: (id, name fragments that make
/// the attribute mean "life left" in its normalized value).
const WEAR_ATTRS: [(u64, &[&str]); 8] = [
    (231, &["life_left", "life_remain"]),
    (202, &["lifetime_remain", "life_remain"]),
    (169, &["remaining_lifetime", "life_remain", "lifetime_remain"]),
    (248, &["life_remain", "lifetime_remain"]),
    (233, &["wearout"]),
    (230, &["wearout"]),
    (177, &["wear_leveling"]),
    (173, &["wear_leveling"]),
];

/// NVMe critical-warning bits that mean the drive is failing.
const NVME_FAILING_BITS: [(u64, &str, &str); 4] = [
    (0x04, "nvme-degraded", "the drive reports its reliability is degraded (media or internal errors)"),
    (0x08, "nvme-read-only", "the drive has switched itself to read-only"),
    (0x10, "nvme-backup-failed", "the drive's volatile memory backup has failed"),
    (0x20, "nvme-pmr-read-only", "the drive's persistent memory region has become read-only"),
];

/// Serial number, else the WWN, from smartctl's JSON.
fn serial_of(v: &Value) -> Option<String> {
    if let Some(s) = v["serial_number"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    let w = &v["wwn"];
    let (naa, oui, id) = (u64_at(&w["naa"])?, u64_at(&w["oui"])?, u64_at(&w["id"])?);
    Some(format!("wwn-{naa:x}-{oui:06x}-{id:x}"))
}

fn u64_at(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
}

/// smartctl 7.x `--json` output → a reading.
pub fn assess_smart(v: &Value) -> Reading {
    let mut r = Reading {
        model: v["model_name"]
            .as_str()
            .or_else(|| v["scsi_model_name"].as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        serial: serial_of(v),
        rotation_rate: u64_at(&v["rotation_rate"]),
        power_on_hours: u64_at(&v["power_on_time"]["hours"]),
        smart_passed: v["smart_status"]["passed"].as_bool(),
        ..Reading::default()
    };
    if r.smart_passed.is_some() {
        r.got_data = true;
    }
    let log = &v["nvme_smart_health_information_log"];
    // For NVMe, smartctl's PASSED/FAILED is just "no critical-warning bit
    // set", so a hot drive would read as FAILED. The bits are judged one by
    // one below instead.
    if r.smart_passed == Some(false) && !log.is_object() {
        r.failing.push((
            "smart-failed".into(),
            "the drive's own SMART health check says it is FAILING".into(),
        ));
    }

    if log.is_object() {
        r.got_data = true;
        r.nvme = true;
        if let Some(used) = u64_at(&log["percentage_used"]) {
            r.health_percent = Some(100u64.saturating_sub(used.min(100)) as u8);
            r.source = Some("nvme-percentage-used".into());
        }
        if r.power_on_hours.is_none() {
            r.power_on_hours = u64_at(&log["power_on_hours"]);
        }
        // One data unit is 1000 blocks of 512 bytes.
        r.written_bytes = u64_at(&log["data_units_written"]).filter(|n| *n > 0).map(|n| n.saturating_mul(512_000));
        r.temp_c = u64_at(&log["temperature"]).filter(|t| (1..=120).contains(t));
        let spare = u64_at(&log["available_spare"]);
        let threshold = u64_at(&log["available_spare_threshold"]);
        if let (Some(s), Some(t)) = (spare, threshold) {
            if s < t {
                r.warnings.push(format!("available spare {s}% is below its {t}% threshold"));
            }
        }
        if let Some(m) = u64_at(&log["media_errors"]).filter(|m| *m > 0) {
            r.warnings.push(format!("{m} media error{}", if m == 1 { "" } else { "s" }));
        }
        let bits = u64_at(&log["critical_warning"]).unwrap_or(0);
        if bits & 0x01 != 0 && !r.warnings.iter().any(|w| w.contains("available spare")) {
            r.warnings.push("the drive's spare capacity is below its threshold".into());
        }
        if bits & 0x02 != 0 {
            r.warnings.push("the drive reported a temperature outside its safe range".into());
        }
        for (bit, key, reason) in NVME_FAILING_BITS {
            if bits & bit != 0 {
                r.failing.push((key.into(), reason.into()));
            }
        }
        if r.smart_passed.is_some() {
            // PASSED unless a bit that means the drive is failing is set
            // (temperature and spare are warnings, shown as such).
            r.smart_passed = Some(NVME_FAILING_BITS.iter().all(|(b, _, _)| bits & b == 0));
        }
    }

    if let Some(table) = v["ata_smart_attributes"]["table"].as_array() {
        if !table.is_empty() {
            r.got_data = true;
        }
        let attr = |id: u64| table.iter().find(|a| a["id"].as_u64() == Some(id));
        if r.health_percent.is_none() {
            for (id, names) in WEAR_ATTRS {
                let Some(a) = attr(id) else { continue };
                let name = a["name"].as_str().unwrap_or("").to_ascii_lowercase();
                if !names.iter().any(|n| name.contains(n)) {
                    continue;
                }
                let Some(value) = u64_at(&a["value"]).filter(|v| *v <= 100) else {
                    continue;
                };
                r.health_percent = Some(value as u8);
                r.source = Some(format!("ata-attr-{id}"));
                break;
            }
        }
        for (id, what) in [
            (5, "reallocated sector"),
            (197, "pending sector"),
            (198, "uncorrectable sector"),
        ] {
            if let Some(n) = attr(id).and_then(|a| u64_at(&a["raw"]["value"])).filter(|n| *n > 0) {
                r.warnings.push(format!("{n} {what}{}", if n == 1 { "" } else { "s" }));
            }
        }
        if r.power_on_hours.is_none() {
            r.power_on_hours = attr(9).and_then(|a| u64_at(&a["raw"]["value"]));
        }
    }

    if !r.got_data {
        r.message = v["smartctl"]["messages"]
            .as_array()
            .and_then(|m| {
                m.iter()
                    .filter_map(|m| m["string"].as_str())
                    .find(|s| !s.trim().is_empty())
            })
            .map(|s| s.lines().next().unwrap_or(s).trim().to_string());
    }
    r
}

/// smartctl `-n standby` skipped the drive because it is spun down.
pub fn in_standby(v: &Value) -> bool {
    v["smartctl"]["messages"].as_array().is_some_and(|m| {
        m.iter().any(|m| {
            m["string"]
                .as_str()
                .is_some_and(|s| s.to_ascii_uppercase().contains("STANDBY MODE"))
        })
    })
}

/// Turn a reading into the drive's entry.
pub fn finish(device: &str, transport: Transport, r: Reading, now: i64) -> DriveHealth {
    let kind = match transport {
        Transport::Emmc => "emmc",
        Transport::Sd => "sd",
        _ if r.nvme || transport == Transport::Nvme => "nvme",
        _ if r.rotation_rate.is_some_and(|n| n > 0) => "hdd",
        _ if r.rotation_rate == Some(0) || r.health_percent.is_some() => "ssd",
        _ => "unknown",
    };
    let mut warnings = r.warnings;
    let mut failing = r.failing;
    if let Some(p) = r.health_percent.filter(|p| *p < ALERT_BELOW_PERCENT) {
        failing.push(("wear".into(), format!("the drive reports only {p}% of its rated life left")));
    }
    for (_, reason) in failing.iter().rev() {
        warnings.insert(0, reason.clone());
    }
    let level = if !r.got_data {
        "unknown"
    } else if !failing.is_empty() {
        "failed"
    } else if !warnings.is_empty() {
        "warning"
    } else {
        "ok"
    };
    let reason = (!r.got_data).then(|| match transport {
        Transport::Sd => "Not available for SD cards: they have no standard health reading".to_string(),
        Transport::Emmc => "This eMMC doesn't report its wear".to_string(),
        _ => match r.message {
            Some(m) => format!("Drive doesn't report health ({m})"),
            None => "Drive doesn't report health".to_string(),
        },
    });
    DriveHealth {
        device: device.to_string(),
        roles: Vec::new(),
        kind: kind.into(),
        transport: transport.as_str().into(),
        model: r.model,
        serial: r.serial,
        available: r.got_data,
        health_percent: r.health_percent,
        source: r.source,
        level: level.into(),
        smart_passed: r.smart_passed,
        power_on_hours: r.power_on_hours,
        written_bytes: r.written_bytes,
        temp_c: r.temp_c,
        warnings,
        reason,
        checked_at: now,
        smartctl_type: None,
        failing: failing
            .into_iter()
            .map(|(key, reason)| Failing { key, reason })
            .collect(),
        asleep: false,
        no_smart_since: None,
        sys_id: None,
        needs_tool: false,
    }
}

/// What identifies a drive in alert keys: model and serial when known
/// (so the key survives the drive coming back under another kernel name),
/// else the kernel name and model.
fn drive_id(d: &DriveHealth) -> String {
    let model = d.model.as_deref().unwrap_or("");
    match d.serial.as_deref() {
        Some(s) => format!("{model}|{s}"),
        None => format!("{}|{model}", d.device),
    }
}

/// Alert keys for a drive's failing conditions: (key, plain reason).
fn failing_keys(d: &DriveHealth) -> Vec<(String, String)> {
    let id = drive_id(d);
    d.failing
        .iter()
        .map(|f| (format!("{id}|{}", f.key), f.reason.clone()))
        .collect()
}

/// A condition to alert about: its key, the reason, and the alert line.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub key: String,
    pub reason: String,
    pub line: String,
}

/// Which conditions on footage drives are new (not yet alerted). Does not
/// change `alerted`: commit a key with [`mark_alerted`] once its alert was
/// sent, so one that couldn't be sent is tried again on the next check.
pub fn pending_alerts(h: &DiskHealth) -> Vec<Pending> {
    let mut out = Vec::new();
    for d in h.drives.iter().filter(|d| d.roles.iter().any(|r| r == "footage")) {
        for (key, reason) in failing_keys(d) {
            if h.alerted.contains(&key) || out.iter().any(|p: &Pending| p.key == key) {
                continue;
            }
            let what = match d.model.as_deref() {
                Some(m) => format!("{} ({m})", d.device),
                None => d.device.clone(),
            };
            out.push(Pending { line: format!("{what}: {reason}"), key, reason });
        }
    }
    out
}

/// Drop alerted keys whose condition has cleared, so one that clears and
/// comes back alerts again. A drive that gave no reading this time (asleep,
/// a smartctl timeout, a bridge hiccup) keeps its keys: nothing is known
/// to have cleared.
pub fn prune_alerted(h: &mut DiskHealth) {
    let read: Vec<(String, Vec<String>)> = h
        .drives
        .iter()
        .filter(|d| d.available)
        .map(|d| (format!("{}|", drive_id(d)), failing_keys(d).into_iter().map(|k| k.0).collect()))
        .collect();
    h.alerted.retain(|key| {
        match read.iter().find(|(prefix, _)| key.starts_with(prefix.as_str())) {
            Some((_, present)) => present.contains(key),
            None => true,
        }
    });
}

pub fn mark_alerted(h: &mut DiskHealth, key: &str) {
    if !h.alerted.iter().any(|k| k == key) {
        h.alerted.push(key.to_string());
    }
}

fn smartctl_path() -> Option<&'static str> {
    SMARTCTL_PATHS.into_iter().find(|p| Path::new(p).exists())
}

/// Whether smartctl is installed (`super::smart_tool` installs it if not).
pub fn smartctl_installed() -> bool {
    smartctl_path().is_some()
}

async fn run_smartctl(bin: &str, disk: &str, dtype: Option<&str>) -> Option<Value> {
    let dev = format!("/dev/{disk}");
    let mut args: Vec<&str> = vec!["--json=c", "-i", "-H", "-A", "-n", "standby"];
    if let Some(t) = dtype {
        args.extend(["-d", t]);
    }
    args.push(&dev);
    let out = tokio::time::timeout(
        SMARTCTL_TIMEOUT,
        tokio::process::Command::new(bin)
            .args(&args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    // smartctl's exit status is a bit mask (bit 2 = a SMART command failed,
    // bit 3 = disk failing, ...); the JSON is there either way.
    serde_json::from_slice(&out.stdout).ok()
}

/// sysfs vendor + model, to tell drives behind the same bridge apart.
fn sys_id_of(disk: &str) -> Option<String> {
    let dev = sys_block(disk).join("device");
    let id = [read_trim(dev.join("vendor")), read_trim(dev.join("model"))]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    (!id.is_empty()).then_some(id)
}

/// smartctl's `-d` type for USB-NVMe drives whose USB id its own list lacks.
/// Only ids known to answer it: another bridge could reset, or answer with
/// all zeros that read as a healthy new drive.
pub fn usb_smart_type(disk: &str) -> Option<&'static str> {
    let dev = std::fs::canonicalize(sys_block(disk).join("device")).ok()?;
    let usb = dev.ancestors().find(|p| p.join("idVendor").exists())?;
    smart_type_of_usb_id(&read_trim(usb.join("idVendor"))?, &read_trim(usb.join("idProduct"))?)
}

fn smart_type_of_usb_id(vendor: &str, product: &str) -> Option<&'static str> {
    match (vendor, product) {
        // SanDisk Portable SSD and Extreme Portable SSD (NVMe inside).
        ("0781", "55bb" | "55ae") => Some("sntasmedia"),
        _ => None,
    }
}

/// Whether a bridge that refused SMART last time should be left alone now.
pub fn skip_refused_bridge(prev: &DriveHealth, sys_id: Option<&str>, now: i64) -> bool {
    let Some(since) = prev.no_smart_since else { return false };
    let age = now - since;
    prev.smartctl_type.as_deref() == Some("none")
        && (0..NO_SMART_RETRY_SECS).contains(&age)
        && prev.sys_id.as_deref() == sys_id
}

async fn check_drive(disk: &str, prev: Option<&DriveHealth>, now: i64) -> DriveHealth {
    let transport = transport_of(disk);
    match transport {
        Transport::Emmc => {
            let sys = sys_block(disk).join("device");
            let mut d = finish(
                disk,
                transport,
                assess_emmc(
                    read_trim(sys.join("life_time")).as_deref(),
                    read_trim(sys.join("pre_eol_info")).as_deref(),
                ),
                now,
            );
            d.model = read_trim(sys.join("name"));
            d.serial = read_trim(sys.join("serial"));
            return d;
        }
        Transport::Sd => {
            let mut d = finish(disk, transport, Reading::default(), now);
            d.model = read_trim(sys_block(disk).join("device/name"));
            return d;
        }
        Transport::Unknown => {
            let mut d = finish(disk, transport, Reading::default(), now);
            d.reason = Some("Drive doesn't report health".into());
            return d;
        }
        _ => {}
    }
    let sys_id = sys_id_of(disk);
    let Some(bin) = smartctl_path() else {
        let mut d = finish(disk, transport, Reading::default(), now);
        d.model = read_trim(sys_block(disk).join("device/model"));
        d.reason = Some("smartmontools isn't installed, so the drive's health can't be read (install it with: sudo apt install smartmontools)".into());
        d.needs_tool = true;
        return d;
    };
    // A bridge that refused SMART with every type isn't asked again for a
    // while: some bridges reset on pass-through they don't support, and
    // the reset's kernel lines look like drive errors.
    // One whose type is known by now is asked again.
    let known = (transport == Transport::Usb).then(|| usb_smart_type(disk)).flatten();
    if let Some(p) = prev.filter(|p| known.is_none() && skip_refused_bridge(p, sys_id.as_deref(), now)) {
        let mut d = p.clone();
        d.checked_at = now;
        return d;
    }
    // The type that worked last time first, then smartctl's own detection,
    // then SAT pass-through (most USB-SATA bridges).
    let mut tries: Vec<Option<&str>> = Vec::new();
    let remembered = prev
        .and_then(|p| p.smartctl_type.clone())
        .filter(|t| t != "none");
    if let Some(t) = remembered.as_deref() {
        tries.push(if t.is_empty() { None } else { Some(t) });
    }
    if known.is_some() && !tries.contains(&known) {
        tries.insert(0, known);
    }
    for t in [None, Some("sat")] {
        if transport == Transport::Nvme && t.is_some() {
            continue;
        }
        if !tries.contains(&t) {
            tries.push(t);
        }
    }
    let mut last: Option<Reading> = None;
    let mut answered = false;
    for t in tries {
        let Some(v) = run_smartctl(bin, disk, t).await else { continue };
        answered = true;
        if in_standby(&v) {
            // A sleeping hard drive isn't woken for this: keep the last
            // reading, or say it's asleep (it does report health).
            if let Some(p) = prev.filter(|p| p.available) {
                return p.clone();
            }
            let mut d = finish(disk, transport, Reading::default(), now);
            d.model = read_trim(sys_block(disk).join("device/model"));
            d.sys_id = sys_id;
            d.asleep = true;
            d.smartctl_type = Some(t.unwrap_or("").to_string());
            d.reason = Some("Drive is asleep; health will be read when it's awake".into());
            return d;
        }
        let r = assess_smart(&v);
        if r.got_data {
            let mut d = finish(disk, transport, r, now);
            d.smartctl_type = Some(t.unwrap_or("").to_string());
            d.sys_id = sys_id;
            return d;
        }
        if last.as_ref().is_none_or(|l| l.message.is_none()) {
            last = Some(r);
        }
    }
    let mut r = last.unwrap_or_default();
    if transport == Transport::Usb && r.message.is_none() {
        r.message = Some("the USB adapter doesn't pass SMART through".into());
    }
    let mut d = finish(disk, transport, r, now);
    if d.model.is_none() {
        d.model = read_trim(sys_block(disk).join("device/model"));
    }
    d.sys_id = sys_id;
    // smartctl answered and every type got nothing: remember that, so the
    // bridge isn't asked again for a while. (Timeouts aren't remembered.)
    if answered && transport == Transport::Usb {
        d.smartctl_type = Some("none".into());
        d.no_smart_since = Some(now);
    }
    d
}

// ── state ───────────────────────────────────────────────────────────────────

fn state() -> &'static Mutex<DiskHealth> {
    static S: OnceLock<Mutex<DiskHealth>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(
            std::fs::read_to_string(STATE_FILE)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
        )
    })
}

fn save(h: &DiskHealth) {
    let Ok(json) = serde_json::to_vec_pretty(h) else { return };
    if !sentryusb_drives::storage::is_separate_mount("/mutable") {
        return;
    }
    let tmp = format!("{STATE_FILE}.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, STATE_FILE);
    }
}

pub fn current() -> DiskHealth {
    state().lock().map(|h| h.clone()).unwrap_or_default()
}

fn refresh_lock() -> &'static tokio::sync::Mutex<()> {
    static L: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    L.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// `USB_DRIVE_SMART=false` stops SMART reads of the removable USB drive.
fn usb_smart_allowed() -> bool {
    use sentryusb_config::stores::KEY_SMART;
    sentryusb_config::parse_file(sentryusb_config::find_config_path())
        .ok()
        .and_then(|(c, _)| c.get(KEY_SMART).cloned())
        .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "no" | "0" | "off"))
}

/// The drives to check: (disk, roles).
async fn drives_to_check() -> Vec<(String, Vec<String>)> {
    let footage = match disk_for_mount("/backingfiles") {
        Some(d) => Some(d),
        None => crate::storage_repair::backing_device()
            .await
            .and_then(|p| disk_for_partition(&p)),
    };
    let system = disk_for_mount("/");
    // Removable USB drive mode; not when its SMART reads are turned off.
    let usb = disk_for_mount(sentryusb_config::stores::USB_ROOT).filter(|_| usb_smart_allowed());
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (disk, role) in [(footage, "footage"), (system, "system"), (usb, "usb")] {
        let Some(disk) = disk else { continue };
        match out.iter_mut().find(|(d, _)| *d == disk) {
            Some((_, roles)) => roles.push(role.into()),
            None => out.push((disk, vec![role.into()])),
        }
    }
    out
}

/// Read every drive again now and alert on new failing conditions.
pub async fn refresh() {
    let _guard = refresh_lock().lock().await;
    refresh_locked().await;
}

async fn refresh_locked() {
    let now = chrono::Utc::now().timestamp();
    let prev = current();
    let mut drives = Vec::new();
    for (disk, roles) in drives_to_check().await {
        let old = prev.drives.iter().find(|d| d.device == disk);
        let mut d = check_drive(&disk, old, now).await;
        d.roles = roles;
        drives.push(d);
    }
    let pending = {
        let Ok(mut h) = state().lock() else { return };
        h.drives = drives;
        h.checked_at = now;
        prune_alerted(&mut h);
        save(&h);
        pending_alerts(&h)
    };
    for d in current().drives {
        tracing::info!(
            "[disk-health] {} ({}): {} {}",
            d.device,
            d.kind,
            d.health_percent.map(|p| format!("{p}%")).unwrap_or_else(|| "no %".into()),
            d.reason.as_deref().unwrap_or(&d.level)
        );
    }
    // Each key is committed only once its alert went out; one that couldn't
    // be sent is tried again on the next check.
    for p in pending {
        if super::report_condition(super::Severity::Warning, &p.reason, &p.line) {
            if let Ok(mut h) = state().lock() {
                mark_alerted(&mut h, &p.key);
                save(&h);
            }
        }
    }
}

/// Whether a check made at `checked_at` is due again after `every`
/// seconds. A check "in the future" (the clock was behind when it was
/// saved, or is behind now: the Pi has no RTC) counts as due.
pub fn due(checked_at: i64, now: i64, every: i64) -> bool {
    checked_at <= 0 || now < checked_at || now - checked_at >= every
}

/// When the next scheduled check is due: every 6 hours, or sooner for a
/// hard drive that was asleep with no earlier reading.
fn check_interval(h: &DiskHealth) -> i64 {
    if h.drives.iter().any(|d| d.asleep) {
        ASLEEP_RETRY_SECS
    } else {
        CHECK_EVERY_SECS
    }
}

static REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether an on-demand check is running (the UI polls until it isn't).
pub fn refreshing() -> bool {
    REFRESHING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Start an on-demand check in the background and return at once (a check
/// can take a while: up to 20 s per smartctl call).
pub fn start_refresh() {
    use std::sync::atomic::Ordering;
    if REFRESHING.swap(true, Ordering::Relaxed) {
        return;
    }
    tokio::spawn(async {
        refresh_on_demand().await;
        REFRESHING.store(false, Ordering::Relaxed);
    });
}

/// On demand from the UI: refresh when the last check is over a minute old.
pub async fn refresh_on_demand() {
    let _guard = refresh_lock().lock().await;
    let now = chrono::Utc::now().timestamp();
    if due(current().checked_at, now, ON_DEMAND_MIN_SECS) {
        refresh_locked().await;
    }
}

/// Check a few minutes after start (or when the saved reading is 6 hours
/// old, whichever is later), then every 6 hours. Sleeps in short steps that
/// read the clock again, so a clock that jumps (NTP after a power cut)
/// doesn't stall it.
pub async fn run() {
    tokio::time::sleep(FIRST_CHECK_AFTER).await;
    loop {
        let h = current();
        let every = check_interval(&h);
        let now = chrono::Utc::now().timestamp();
        if due(h.checked_at, now, every) {
            refresh().await;
            continue;
        }
        let left = (every - (now - h.checked_at)).clamp(60, every) as u64;
        tokio::time::sleep(Duration::from_secs(left).min(SLEEP_CHUNK)).await;
    }
}

/// For GET /api/storage/health → `disk_health`.
pub fn status_json() -> Value {
    let h = current();
    let drives: Vec<Value> = h
        .drives
        .iter()
        .map(|d| {
            let mut v = serde_json::to_value(d).unwrap_or(Value::Null);
            if let Some(o) = v.as_object_mut() {
                for k in ["smartctl_type", "serial", "failing", "asleep", "no_smart_since", "sys_id"] {
                    o.remove(k);
                }
            }
            v
        })
        .collect();
    serde_json::json!({
        "checked_at": (h.checked_at > 0).then_some(h.checked_at),
        "refreshing": refreshing(),
        "drives": drives,
        "tool": super::smart_tool::tool_json(smartctl_installed()),
    })
}

/// For device-status.json: the footage drive's `{percent?, kind, level}`,
/// when it gave a reading.
pub fn device_status_value() -> Option<Value> {
    let h = current();
    let d = h
        .drives
        .iter()
        .find(|d| d.available && d.roles.iter().any(|r| r == "footage"))?;
    let mut m = serde_json::Map::new();
    if let Some(p) = d.health_percent {
        m.insert("percent".into(), p.into());
    }
    m.insert("kind".into(), d.kind.clone().into());
    m.insert("level".into(), d.level.clone().into());
    Some(Value::Object(m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn nvme_sample() -> Value {
        json!({
            "json_format_version": [1, 0],
            "smartctl": {"version": [7, 3], "exit_status": 0},
            "device": {"name": "/dev/nvme0n1", "type": "nvme", "protocol": "NVMe"},
            "model_name": "Samsung SSD 980 1TB",
            "smart_status": {"passed": true, "nvme": {"value": 0}},
            "nvme_smart_health_information_log": {
                "critical_warning": 0, "temperature": 41, "available_spare": 100,
                "available_spare_threshold": 10, "percentage_used": 13,
                "data_units_read": 12345678, "data_units_written": 23456789,
                "power_on_hours": 4321, "unsafe_shutdowns": 87, "media_errors": 0,
                "num_err_log_entries": 0
            },
            "power_on_time": {"hours": 4321}
        })
    }

    fn ata(model: &str, rotation: u64, passed: bool, attrs: Value) -> Value {
        json!({
            "smartctl": {"version": [7, 3], "exit_status": 0},
            "device": {"name": "/dev/sda", "type": "sat", "protocol": "ATA"},
            "model_name": model,
            "rotation_rate": rotation,
            "smart_status": {"passed": passed},
            "ata_smart_attributes": {"revision": 1, "table": attrs},
            "power_on_time": {"hours": 1200}
        })
    }

    fn attr(id: u64, name: &str, value: u64, raw: u64) -> Value {
        json!({"id": id, "name": name, "value": value, "worst": value, "thresh": 0,
               "raw": {"value": raw, "string": raw.to_string()}})
    }

    #[test]
    fn nvme_percentage_used_becomes_health() {
        let r = assess_smart(&nvme_sample());
        let d = finish("nvme0n1", Transport::Nvme, r, NOW);
        assert_eq!(d.health_percent, Some(87));
        assert_eq!(d.source.as_deref(), Some("nvme-percentage-used"));
        assert_eq!((d.kind.as_str(), d.level.as_str()), ("nvme", "ok"));
        assert_eq!(d.power_on_hours, Some(4321));
        assert_eq!(d.model.as_deref(), Some("Samsung SSD 980 1TB"));
        assert!(d.available && d.reason.is_none());
    }

    #[test]
    fn nvme_worn_out_low_spare_and_errors() {
        let mut v = nvme_sample();
        v["nvme_smart_health_information_log"]["percentage_used"] = json!(255);
        v["nvme_smart_health_information_log"]["available_spare"] = json!(5);
        v["nvme_smart_health_information_log"]["media_errors"] = json!(3);
        let d = finish("nvme0n1", Transport::Usb, assess_smart(&v), NOW);
        assert_eq!(d.health_percent, Some(0));
        assert_eq!((d.kind.as_str(), d.transport.as_str(), d.level.as_str()), ("nvme", "usb", "failed"));
        assert!(d.warnings.iter().any(|w| w.contains("spare 5%")));
        assert!(d.warnings.iter().any(|w| w == "3 media errors"));
    }

    #[test]
    fn sata_ssd_life_left_231() {
        let v = ata("KINGSTON SA400S37240G", 0, true, json!([
            attr(5, "Reallocated_Sector_Ct", 100, 0),
            attr(9, "Power_On_Hours", 100, 1200),
            attr(231, "SSD_Life_Left", 94, 94),
            attr(241, "Lifetime_Writes_GiB", 100, 5000),
        ]));
        let d = finish("sda", Transport::Usb, assess_smart(&v), NOW);
        assert_eq!(d.health_percent, Some(94));
        assert_eq!(d.source.as_deref(), Some("ata-attr-231"));
        assert_eq!((d.kind.as_str(), d.level.as_str()), ("ssd", "ok"));
        assert_eq!(d.power_on_hours, Some(1200));
    }

    #[test]
    fn samsung_wear_leveling_177_and_reallocated_sectors() {
        let v = ata("Samsung SSD 870 EVO 500GB", 0, true, json!([
            attr(5, "Reallocated_Sector_Ct", 99, 2),
            attr(9, "Power_On_Hours", 98, 8000),
            attr(177, "Wear_Leveling_Count", 97, 31),
            attr(241, "Total_LBAs_Written", 99, 123456789),
        ]));
        let d = finish("sda", Transport::Sata, assess_smart(&v), NOW);
        assert_eq!(d.health_percent, Some(97));
        assert_eq!(d.source.as_deref(), Some("ata-attr-177"));
        assert_eq!(d.level, "warning");
        assert_eq!(d.warnings, vec!["2 reallocated sectors".to_string()]);
    }

    #[test]
    fn crucial_202_wins_over_173_and_vendor_reuse_is_ignored() {
        let v = ata("CT500MX500SSD1", 0, true, json!([
            attr(173, "Ave_Block-Erase_Count", 95, 70),
            attr(202, "Percent_Lifetime_Remain", 92, 8),
            // A vendor using 231 for temperature: not a life attribute.
            attr(231, "Temperature_Celsius", 35, 35),
        ]));
        let d = finish("sda", Transport::Sata, assess_smart(&v), NOW);
        assert_eq!((d.health_percent, d.source.as_deref()), (Some(92), Some("ata-attr-202")));
    }

    /// The alert loop as refresh_locked runs it, with every alert sent.
    fn alert_round(h: &mut DiskHealth) -> Vec<Pending> {
        prune_alerted(h);
        let p = pending_alerts(h);
        for a in &p {
            mark_alerted(h, &a.key);
        }
        p
    }

    #[test]
    fn worn_out_ssd_fails_and_alerts_once() {
        let v = ata("Some SSD", 0, true, json!([attr(231, "SSD_Life_Left", 7, 7)]));
        let mut d = finish("sda", Transport::Usb, assess_smart(&v), NOW);
        d.roles = vec!["footage".into()];
        assert_eq!(d.level, "failed");
        let mut h = DiskHealth { drives: vec![d.clone()], checked_at: NOW, alerted: vec![] };
        let a = alert_round(&mut h);
        assert_eq!(a.len(), 1);
        assert!(a[0].reason.contains("7%"));
        assert!(alert_round(&mut h).is_empty(), "the same condition alerts once");
        // A system-only drive doesn't alert.
        d.roles = vec!["system".into()];
        let mut h = DiskHealth { drives: vec![d], checked_at: NOW, alerted: vec![] };
        assert!(alert_round(&mut h).is_empty());
    }

    #[test]
    fn an_alert_that_was_not_sent_stays_pending() {
        let v = ata("Some SSD", 0, true, json!([attr(231, "SSD_Life_Left", 5, 5)]));
        let mut d = finish("sda", Transport::Usb, assess_smart(&v), NOW);
        d.roles = vec!["footage".into()];
        let mut h = DiskHealth { drives: vec![d], checked_at: NOW, alerted: vec![] };
        prune_alerted(&mut h);
        assert_eq!(pending_alerts(&h).len(), 1);
        // Not marked (the alert couldn't be sent): still pending next time.
        prune_alerted(&mut h);
        let p = pending_alerts(&h);
        assert_eq!(p.len(), 1);
        mark_alerted(&mut h, &p[0].key);
        assert!(pending_alerts(&h).is_empty());
    }

    #[test]
    fn alert_keys_survive_a_missed_reading_and_a_new_kernel_name() {
        let mut v = ata("Some SSD", 0, true, json!([attr(231, "SSD_Life_Left", 5, 5)]));
        v["serial_number"] = json!("S123");
        let mut d = finish("sda", Transport::Usb, assess_smart(&v), NOW);
        d.roles = vec!["footage".into()];
        let mut h = DiskHealth { drives: vec![d.clone()], checked_at: NOW, alerted: vec![] };
        assert_eq!(alert_round(&mut h).len(), 1);

        // smartctl timed out: no reading, the key stays.
        let mut missed = finish("sda", Transport::Usb, Reading::default(), NOW);
        missed.roles = vec!["footage".into()];
        h.drives = vec![missed];
        assert!(alert_round(&mut h).is_empty());
        assert_eq!(h.alerted.len(), 1);

        // Back as sdb: same model and serial, no new alert.
        let mut again = d.clone();
        again.device = "sdb".into();
        h.drives = vec![again];
        assert!(alert_round(&mut h).is_empty());

        // The condition clears on a real reading: the key goes, and it
        // alerts again if it comes back.
        let ok = ata("Some SSD", 0, true, json!([attr(231, "SSD_Life_Left", 50, 50)]));
        let mut ok = finish("sdb", Transport::Usb, assess_smart(&{ let mut o = ok; o["serial_number"] = json!("S123"); o }), NOW);
        ok.roles = vec!["footage".into()];
        h.drives = vec![ok];
        assert!(alert_round(&mut h).is_empty());
        assert!(h.alerted.is_empty());
        h.drives = vec![d];
        assert_eq!(alert_round(&mut h).len(), 1);
    }

    #[test]
    fn nvme_temperature_warning_is_not_a_failure() {
        let mut v = nvme_sample();
        v["smart_status"]["passed"] = json!(false);
        v["nvme_smart_health_information_log"]["critical_warning"] = json!(0x02);
        let d = finish("nvme0n1", Transport::Nvme, assess_smart(&v), NOW);
        assert_eq!(d.level, "warning");
        assert_eq!(d.smart_passed, Some(true));
        assert!(d.failing.is_empty());
        assert_eq!(d.warnings, vec!["the drive reported a temperature outside its safe range".to_string()]);
    }

    #[test]
    fn nvme_failing_bits_alert_in_plain_words() {
        let mut v = nvme_sample();
        v["smart_status"]["passed"] = json!(false);
        v["nvme_smart_health_information_log"]["critical_warning"] = json!(0x0C);
        let d = finish("nvme0n1", Transport::Nvme, assess_smart(&v), NOW);
        assert_eq!((d.level.as_str(), d.smart_passed), ("failed", Some(false)));
        let keys: Vec<&str> = d.failing.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys, vec!["nvme-degraded", "nvme-read-only"]);
        assert!(!d.warnings.iter().any(|w| w.contains("0x")), "{:?}", d.warnings);
        assert!(!d.warnings.iter().any(|w| w.contains("SMART health check")), "not reported twice");
        // Spare below threshold: one warning, not two.
        let mut v = nvme_sample();
        v["nvme_smart_health_information_log"]["critical_warning"] = json!(0x01);
        v["nvme_smart_health_information_log"]["available_spare"] = json!(5);
        let d = finish("nvme0n1", Transport::Nvme, assess_smart(&v), NOW);
        assert_eq!((d.level.as_str(), d.warnings.len()), ("warning", 1));
    }

    #[test]
    fn checks_are_due_when_the_clock_went_backwards() {
        assert!(due(0, NOW, CHECK_EVERY_SECS));
        assert!(!due(NOW - 100, NOW, CHECK_EVERY_SECS));
        assert!(due(NOW - CHECK_EVERY_SECS, NOW, CHECK_EVERY_SECS));
        // Saved at a later time than "now" (no RTC, clock not synced yet).
        assert!(due(NOW + 3600, NOW, CHECK_EVERY_SECS));
        assert!(due(NOW + 3600, NOW, ON_DEMAND_MIN_SECS));
        assert!(!due(NOW - 10, NOW, ON_DEMAND_MIN_SECS));
    }

    #[test]
    fn a_bridge_that_refused_smart_is_left_alone_for_a_while() {
        let mut prev = finish("sda", Transport::Usb, Reading::default(), NOW);
        prev.smartctl_type = Some("none".into());
        prev.no_smart_since = Some(NOW);
        prev.sys_id = Some("JMicron Generic".into());
        assert!(skip_refused_bridge(&prev, Some("JMicron Generic"), NOW + 6 * 3600));
        assert!(!skip_refused_bridge(&prev, Some("JMicron Generic"), NOW + NO_SMART_RETRY_SECS));
        assert!(!skip_refused_bridge(&prev, Some("ASMedia Other"), NOW + 60), "another drive");
        assert!(!skip_refused_bridge(&prev, Some("JMicron Generic"), NOW - 60), "clock went back");
        prev.smartctl_type = Some("sat".into());
        assert!(!skip_refused_bridge(&prev, Some("JMicron Generic"), NOW + 60));
    }

    #[test]
    fn usb_nvme_types_only_for_known_ids() {
        assert_eq!(smart_type_of_usb_id("0781", "55bb"), Some("sntasmedia"));
        assert_eq!(smart_type_of_usb_id("0781", "55ae"), Some("sntasmedia"));
        // The older Portable SSD is SATA inside: smartctl knows it.
        assert_eq!(smart_type_of_usb_id("0781", "55b0"), None);
        assert_eq!(smart_type_of_usb_id("152d", "0578"), None);
    }

    /// The SanDisk Portable SSD (0781:55bb), as `-d sntasmedia` reads it.
    #[test]
    fn sandisk_portable_ssd_reading() {
        let v = json!({
            "device": {"name": "/dev/sda", "type": "sntasmedia", "protocol": "NVMe"},
            "model_name": "WDC SN350QE 2TB",
            "smart_status": {"passed": true, "nvme": {"value": 0}},
            "nvme_smart_health_information_log": {
                "critical_warning": 0, "temperature": 47, "available_spare": 100,
                "available_spare_threshold": 10, "percentage_used": 9, "media_errors": 0,
                "data_units_written": 26_012_876
            },
            "temperature": {"current": 47}
        });
        let d = finish("sda", Transport::Usb, assess_smart(&v), NOW);
        assert_eq!((d.available, d.health_percent, d.level.as_str()), (true, Some(91), "ok"));
        assert_eq!((d.temp_c, d.written_bytes), (Some(47), Some(13_318_592_512_000)));
    }

    #[test]
    fn serial_or_wwn_identifies_the_drive() {
        let mut v = nvme_sample();
        assert_eq!(serial_of(&v), None);
        v["wwn"] = json!({"naa": 5, "oui": 9528, "id": 61_212_345_678u64});
        assert_eq!(serial_of(&v).as_deref(), Some("wwn-5-002538-e408a454e"));
        v["serial_number"] = json!(" S4EWNX0R123456 ");
        assert_eq!(serial_of(&v).as_deref(), Some("S4EWNX0R123456"));
    }

    #[test]
    fn hdd_has_no_percent_but_smart_status() {
        let v = ata("WDC WD20SPZX-22UA7T0", 5400, true, json!([
            attr(5, "Reallocated_Sector_Ct", 200, 0),
            attr(9, "Power_On_Hours", 97, 2500),
            attr(197, "Current_Pending_Sector", 200, 0),
        ]));
        let d = finish("sda", Transport::Usb, assess_smart(&v), NOW);
        assert_eq!((d.kind.as_str(), d.level.as_str()), ("hdd", "ok"));
        assert_eq!((d.health_percent, d.smart_passed), (None, Some(true)));
        assert!(d.available);

        let v = ata("WDC WD20SPZX-22UA7T0", 5400, false, json!([
            attr(197, "Current_Pending_Sector", 200, 8),
        ]));
        let d = finish("sda", Transport::Usb, assess_smart(&v), NOW);
        assert_eq!(d.level, "failed");
        assert!(d.warnings[0].contains("FAILING"));
        assert!(d.warnings.contains(&"8 pending sectors".to_string()));
    }

    #[test]
    fn usb_bridge_that_refuses_smart() {
        let v = json!({
            "smartctl": {"version": [7, 3], "exit_status": 1, "messages": [
                {"string": "/dev/sda: Unknown USB bridge [0x152d:0x0578 (0x508)]\nPlease specify device type with the -d option.", "severity": "error"}
            ]},
            "device": {"name": "/dev/sda", "type": "scsi", "protocol": "SCSI"}
        });
        let r = assess_smart(&v);
        assert!(!r.got_data);
        let d = finish("sda", Transport::Usb, r, NOW);
        assert!(!d.available);
        assert_eq!(d.level, "unknown");
        assert_eq!(
            d.reason.as_deref(),
            Some("Drive doesn't report health (/dev/sda: Unknown USB bridge [0x152d:0x0578 (0x508)])")
        );
    }

    #[test]
    fn standby_is_recognised() {
        let v = json!({"smartctl": {"exit_status": 2, "messages": [
            {"string": "Device is in STANDBY mode, exit(2)", "severity": "information"}
        ]}});
        assert!(in_standby(&v));
        assert!(!in_standby(&nvme_sample()));
    }

    #[test]
    fn emmc_life_time_and_pre_eol() {
        let d = finish("mmcblk0", Transport::Emmc, assess_emmc(Some("0x01 0x02"), Some("0x01")), NOW);
        assert_eq!((d.health_percent, d.source.as_deref()), (Some(90), Some("emmc-life-time")));
        assert_eq!((d.kind.as_str(), d.level.as_str()), ("emmc", "ok"));

        let d = finish("mmcblk0", Transport::Emmc, assess_emmc(Some("0x0A 0x0B"), Some("0x03")), NOW);
        assert_eq!(d.health_percent, Some(0));
        assert_eq!(d.level, "failed");
        assert!(d.warnings.iter().any(|w| w.contains("pre-EOL urgent")));

        let d = finish("mmcblk0", Transport::Emmc, assess_emmc(Some("0x00 0x00"), Some("0x02")), NOW);
        assert_eq!((d.health_percent, d.level.as_str()), (None, "warning"));

        let d = finish("mmcblk0", Transport::Emmc, assess_emmc(None, None), NOW);
        assert!(!d.available);
        assert_eq!(d.reason.as_deref(), Some("This eMMC doesn't report its wear"));
    }

    #[test]
    fn sd_cards_report_not_available() {
        let d = finish("mmcblk0", Transport::Sd, Reading::default(), NOW);
        assert_eq!((d.kind.as_str(), d.available, d.health_percent), ("sd", false, None));
        assert!(d.reason.unwrap().starts_with("Not available for SD cards"));
    }

    #[test]
    fn devices_are_classified() {
        assert_eq!(classify("nvme0n1", "/sys/devices/platform/axi/1000110000.pcie/nvme/nvme0/nvme0n1", None), Transport::Nvme);
        assert_eq!(classify("sda", "/sys/devices/platform/scb/fd500000.pcie/pci0000:00/0000:01:00.0/usb2/2-2/2-2:1.0/host0/target0:0:0/0:0:0:0/block/sda", None), Transport::Usb);
        assert_eq!(classify("sda", "/sys/devices/pci0000:00/0000:00:17.0/ata1/host0/target0:0:0/0:0:0:0/block/sda", None), Transport::Sata);
        assert_eq!(classify("mmcblk0", "/sys/devices/platform/emmc2bus/fe340000.mmc/mmc_host/mmc0/mmc0:0001/block/mmcblk0", Some("MMC\n")), Transport::Emmc);
        assert_eq!(classify("mmcblk0", "", Some("SD")), Transport::Sd);
        assert_eq!(classify("mmcblk1", "", None), Transport::Unknown);
        assert_eq!(classify("loop0", "", None), Transport::Unknown);
    }

    #[test]
    fn mountinfo_gives_the_device_id() {
        let info = "\
22 1 179:2 / / rw,noatime shared:1 - ext4 /dev/root rw
25 22 179:1 / /boot/firmware rw,relatime shared:2 - vfat /dev/mmcblk0p1 rw
31 22 8:2 / /backingfiles rw,noatime shared:5 - xfs /dev/sda2 rw,attr2
33 22 8:1 / /mutable rw shared:6 - ext4 /dev/sda1 rw";
        assert_eq!(mountinfo_dev(info, "/").as_deref(), Some("179:2"));
        assert_eq!(mountinfo_dev(info, "/backingfiles").as_deref(), Some("8:2"));
        assert_eq!(mountinfo_dev(info, "/nope"), None);
    }

    #[test]
    fn a_loop_backing_file_resolves_to_its_mount() {
        let info = "\
22 1 179:2 / / rw,noatime shared:1 - ext4 /dev/root rw
31 22 8:2 / /backingfiles rw,noatime shared:5 - xfs /dev/sda2 rw,attr2
32 22 8:3 / /backing\\040files2 rw shared:7 - ext4 /dev/sda3 rw";
        assert_eq!(mountinfo_dev_for_path(info, "/backingfiles/cam_disk.bin").as_deref(), Some("8:2"));
        assert_eq!(mountinfo_dev_for_path(info, "/backingfilesX/a.bin").as_deref(), Some("179:2"));
        assert_eq!(mountinfo_dev_for_path(info, "/backing files2/a.bin").as_deref(), Some("8:3"));
        assert_eq!(mountinfo_dev_for_path(info, "/root/img").as_deref(), Some("179:2"));
    }

    #[test]
    fn device_status_and_api_shapes() {
        let d = finish("nvme0n1", Transport::Nvme, assess_smart(&nvme_sample()), NOW);
        let v = serde_json::to_value(&d).unwrap();
        for k in ["device", "roles", "kind", "transport", "model", "available", "health_percent", "source", "level", "smart_passed", "power_on_hours", "warnings", "reason", "checked_at"] {
            assert!(v.get(k).is_some(), "{k}");
        }
    }
}
