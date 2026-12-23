//! The removable USB car drive: what the Storage page shows, and its actions
//! (prepare a drive, switch to the SD drive, switch back, mode on or off).
//!
//! `sentryusb drive-watch` decides when the car switches and archiveloop
//! carries it out (see crates/sentryusb/src/drive_watch.rs); this module only
//! reads their state files and leaves requests for them.
//!
//! [`prepare`] is the only code that erases a drive for this mode. It runs
//! only when asked, with a typed confirmation, and only on the exact USB disk
//! the dialog showed (by-id name, serial and size are read again right before
//! anything is written). The disk must have nothing mounted, must not hold the
//! Pi's own system, and must not carry a `backingfiles` or `mutable` label.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::extract::Query;
use axum::http::StatusCode;
use sentryusb_config::rootfs::WritableRoot;
use sentryusb_config::stores::{self, Store};
use sentryusb_setup::disk_images;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Where the new drive is mounted while it is made ready. Not the store's
/// real mount point: archiveloop looks after whatever is mounted there.
const PREPARE_MOUNT: &str = "/run/sentryusb/prepare-usb";
const PREPARE_CAM_MOUNT: &str = "/run/sentryusb/prepare-cam";
const WATCH_UNIT: &str = "sentryusb-drive-watch.service";
/// Default car drive size on the USB drive: enough for 24-hour recording.
const DEFAULT_CAM_KB: u64 = 1100 * 1024 * 1024;
/// The smallest car drive worth making.
const MIN_CAM_KB: u64 = 30 * 1024 * 1024;
const EVENTS_SHOWN: usize = 100;
const OP_TIMEOUT: Duration = Duration::from_secs(300);

// ── disks ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Partition {
    pub path: String,
    pub size_bytes: u64,
    pub fstype: String,
    pub label: String,
    pub uuid: String,
    pub mounts: Vec<String>,
}

/// A whole disk as `lsblk` shows it. `parts` holds everything stacked on it
/// (partitions, and RAID/LVM/crypt volumes on those); the disk's own
/// filesystem, when it has one, is the first entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Disk {
    /// `/dev/sda`
    pub path: String,
    /// Its `/dev/disk/by-id` name.
    pub id: String,
    pub model: String,
    pub serial: String,
    pub size_bytes: u64,
    /// `usb`, `nvme`, …
    pub tran: String,
    pub parts: Vec<Partition>,
    /// The kernel has partitions here that `parts` doesn't: what the drive
    /// holds is not known, so it must not be erased.
    #[serde(skip)]
    pub parts_unknown: bool,
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

fn number(v: &Value, key: &str) -> u64 {
    let n = v.get(key);
    n.and_then(Value::as_u64)
        .or_else(|| n.and_then(Value::as_str).and_then(|s| s.trim().parse().ok()))
        .unwrap_or(0)
}

fn part_of(v: &Value) -> Partition {
    let mut mounts: Vec<String> = v
        .get("mountpoints")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let single = text(v, "mountpoint");
    if !single.is_empty() && !mounts.contains(&single) {
        mounts.push(single);
    }
    Partition {
        path: text(v, "path"),
        size_bytes: number(v, "size"),
        fstype: text(v, "fstype"),
        label: text(v, "label"),
        uuid: text(v, "uuid"),
        mounts,
    }
}

/// The kernel's name of a device (`sda1`, `dm-0`).
fn kernel_name(v: &Value) -> String {
    let name = text(v, "kname");
    if !name.is_empty() {
        return name;
    }
    text(v, "path").rsplit('/').next().unwrap_or_default().to_string()
}

/// Whether the top-level entry `v` is stacked on `parent`.
fn is_on(v: &Value, parent: &str) -> bool {
    let on = text(v, "pkname");
    if on.is_empty() {
        return text(v, "type") == "part" && crate::storage_repair::disk_of(&kernel_name(v)) == parent;
    }
    on.rsplit('/').next() == Some(parent)
}

/// Everything on `v`: its nested `children`, and the entries of a flat list
/// (`flat`) that name it as their parent.
fn collect_stacked(v: &Value, flat: &[Value], out: &mut Vec<Partition>) {
    let name = kernel_name(v);
    let nested = v.get("children").and_then(Value::as_array).into_iter().flatten();
    for child in nested.chain(flat.iter().filter(|c| is_on(c, &name))) {
        let part = part_of(child);
        // A volume over two partitions is listed under each.
        if out.iter().any(|p| p.path == part.path) {
            continue;
        }
        out.push(part);
        collect_stacked(child, flat, out);
    }
}

/// The disks in `lsblk --json` output, without by-id names. lsblk nests what
/// is on a disk under it, or (util-linux 2.41 without the NAME column) puts
/// everything next to each other; both are read.
pub fn parse_lsblk(out: &str) -> Vec<Disk> {
    let Ok(v) = serde_json::from_str::<Value>(out) else { return Vec::new() };
    let listed = v.get("blockdevices").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let mut disks = Vec::new();
    for d in listed {
        if text(d, "type") != "disk" {
            continue;
        }
        let mut parts = Vec::new();
        let own = part_of(d);
        if !own.fstype.is_empty() || !own.label.is_empty() || !own.mounts.is_empty() {
            parts.push(own);
        }
        collect_stacked(d, listed, &mut parts);
        disks.push(Disk {
            path: text(d, "path"),
            id: String::new(),
            model: text(d, "model"),
            serial: text(d, "serial"),
            size_bytes: number(d, "size"),
            tran: text(d, "tran"),
            parts,
            parts_unknown: false,
        });
    }
    disks
}

/// Whether the kernel has partitions on the disk that `lsblk` did not list,
/// or can't say. `sys_block` is `/sys/class/block`.
fn parts_missing(sys_block: &Path, d: &Disk) -> bool {
    let Some(name) = Path::new(&d.path).file_name() else { return true };
    let Ok(entries) = std::fs::read_dir(sys_block.join(name)) else { return true };
    entries.flatten().filter(|e| e.path().join("partition").exists()).any(|e| {
        let name = e.file_name();
        !d.parts.iter().any(|p| Path::new(&p.path).file_name() == Some(name.as_os_str()))
    })
}

/// The whole-disk `/dev/disk/by-id` names (`usb-…`), by kernel path.
fn by_id_names(dir: &Path) -> Vec<(String, String)> {
    let mut names: Vec<(String, String)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let dev = std::fs::canonicalize(e.path()).ok()?;
            Some((dev.to_string_lossy().into_owned(), name))
        })
        .collect();
    names.sort();
    names
}

async fn list_disks() -> Result<Vec<Disk>> {
    let out = sentryusb_shell::run_with_timeout(
        Duration::from_secs(15),
        "lsblk",
        // With NAME the list is nested, whatever the util-linux version.
        &["--json", "--bytes", "-o", "NAME,KNAME,PKNAME,PATH,TYPE,SIZE,TRAN,MODEL,SERIAL,FSTYPE,LABEL,UUID,MOUNTPOINTS"],
    )
    .await
    .context("the drives could not be listed")?;
    let names = by_id_names(Path::new("/dev/disk/by-id"));
    let mut disks = parse_lsblk(&out);
    for d in &mut disks {
        let mine = || names.iter().filter(|(dev, _)| *dev == d.path).map(|(_, n)| n);
        d.id = mine().find(|n| n.starts_with("usb-")).or_else(|| mine().next()).cloned().unwrap_or_default();
        d.parts_unknown = parts_missing(Path::new("/sys/class/block"), d);
    }
    Ok(disks)
}

/// Why this disk can never be prepared, or `None` when it may be.
/// `system_disk` is the disk the Pi runs from (`/dev/mmcblk0`).
pub fn refusal(d: &Disk, system_disk: Option<&str>) -> Option<String> {
    if system_disk == Some(d.path.as_str()) {
        return Some("The Pi runs from this drive.".into());
    }
    if d.tran != "usb" {
        return Some("This is not a USB drive.".into());
    }
    // Labels before mounts: "it is your data drive" says more than "in use".
    if let Some(p) = d.parts.iter().find(|p| p.label == "backingfiles" || p.label == "mutable") {
        return Some(format!(
            "This drive holds a Sentry USB data drive (partition {} is labelled {}). It is not erased.",
            p.path, p.label,
        ));
    }
    if d.parts_unknown {
        return Some("What is on this drive could not be read. Unplug it, plug it in again, then look again.".into());
    }
    if let Some((p, m)) = d.parts.iter().find_map(|p| p.mounts.first().map(|m| (p, m))) {
        if m == stores::store_root(Store::Usb) {
            return Some(RELEASE_FIRST.into());
        }
        if m == PREPARE_MOUNT || m == PREPARE_CAM_MOUNT {
            return Some(
                "The Pi still has this drive open from the last try. Wait a minute, then try again. If that does not \
                 help, restart the Pi."
                    .into(),
            );
        }
        return Some(format!("This drive is in use ({} is mounted at {m}).", p.path));
    }
    if d.id.is_empty() {
        return Some("This drive has no fixed name the Pi could recognise it by.".into());
    }
    None
}

/// The drive is the car's USB drive and the watcher has it mounted, whether
/// the car records on it or waits to go back to it.
const RELEASE_FIRST: &str = "This is the car's USB drive now. Turn the \"Removable USB drive\" switch off, wait half a \
                             minute, then try again.";

/// What the dialog showed of the disk. All of it must still be true.
#[derive(Debug, Clone, Deserialize)]
pub struct Chosen {
    pub id: String,
    #[serde(default)]
    pub serial: String,
    pub size_bytes: u64,
}

/// The disk the owner chose, if it is still exactly that disk and may be
/// erased.
pub fn choose<'a>(disks: &'a [Disk], chosen: &Chosen, system_disk: Option<&str>) -> Result<&'a Disk, String> {
    let d = disks
        .iter()
        .find(|d| !chosen.id.is_empty() && d.id == chosen.id)
        .ok_or("The drive you chose is not connected any more.")?;
    if d.serial != chosen.serial || d.size_bytes != chosen.size_bytes {
        return Err("The drive changed since you chose it. Choose it again.".into());
    }
    match refusal(d, system_disk).or_else(|| twin_refusal(disks, d)) {
        Some(why) => Err(why),
        None => Ok(d),
    }
}

/// Another connected disk that can't be told from `d`: many adapters report
/// the same serial. If `d` dropped off, the other would take its by-id name
/// and be erased in its place.
fn twin_refusal(disks: &[Disk], d: &Disk) -> Option<String> {
    disks
        .iter()
        .any(|o| o.path != d.path && o.serial == d.serial && o.size_bytes == d.size_bytes)
        .then(|| "Another connected drive has the same serial number and size. Unplug the other one, then try again.".into())
}

/// The size of the car drive in KB, checked against a store of `store_kb`.
pub fn cam_size_kb(raw: &str, store_kb: u64) -> Result<u64, String> {
    let kb = disk_images::dehumanize(raw)
        .map_err(|_| format!("\"{}\" is not a size: use a number with T or G (for example 1100G)", raw.trim()))?;
    if kb < MIN_CAM_KB {
        return Err("The car drive must be at least 30G.".into());
    }
    if let Some(problem) = disk_images::oversized_image(&[("cam", kb)]) {
        return Err(problem);
    }
    disk_images::store_reserve_problem("USB", store_kb, kb).map_or(Ok(kb), Err)
}

/// What an XFS store on a disk of this size holds, in KB: the partition
/// table, XFS's own metadata and its log come off (measured again once made).
pub fn estimated_store_kb(disk_bytes: u64) -> u64 {
    let kb = disk_bytes / 1024;
    kb - kb / 100
}

/// The size offered for a disk: 1100G, or what fits with the reserve.
pub fn suggested_cam_gb(disk_bytes: u64) -> u64 {
    let store_kb = estimated_store_kb(disk_bytes);
    let reserve_kb = sentryusb_gadget::space::default_reserve_bytes(store_kb.saturating_mul(1024)) / 1024;
    // One GB spare for rounding.
    let room = store_kb.saturating_sub(reserve_kb).saturating_sub(1024 * 1024);
    room.min(DEFAULT_CAM_KB) / (1024 * 1024)
}

fn system_disk() -> Option<String> {
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    let source = mounts.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        let source = f.next()?;
        (f.next() == Some("/") && source.starts_with("/dev/")).then_some(source)
    })?;
    let real = std::fs::canonicalize(source).unwrap_or_else(|_| PathBuf::from(source));
    let name = real.file_name()?.to_string_lossy().into_owned();
    Some(format!("/dev/{}", crate::storage_repair::disk_of(&name)))
}

// ── settings ─────────────────────────────────────────────────────────────

fn read_config() -> Result<sentryusb_config::SetupConfig> {
    Ok(sentryusb_config::parse_file(sentryusb_config::find_config_path())?.0)
}

fn value(c: &sentryusb_config::SetupConfig, key: &str) -> String {
    c.get(key).map(|v| v.trim().to_string()).unwrap_or_default()
}

fn prepared(c: &sentryusb_config::SetupConfig) -> bool {
    !value(c, stores::KEY_USB_FS_UUID).is_empty() && !value(c, stores::KEY_USB_STORE_ID).is_empty()
}

/// Change some settings, keeping every other one. The caller holds the root
/// writable.
fn set_config(changes: &[(&str, String)]) -> Result<()> {
    let mut c = read_config()?;
    for (k, v) in changes {
        c.insert((*k).to_string(), v.clone());
    }
    sentryusb_config::write_file(sentryusb_config::find_config_path(), &c)
}

/// The store's identity must survive a settings save from a page that was
/// opened before the drive was prepared, or from an imported older file:
/// without it the prepared drive would never be recognised again. Only
/// preparing a drive changes it; the mode keeps its current value when the
/// saved settings don't mention it.
pub fn keep_store_identity(body: &mut sentryusb_config::SetupConfig, current: &sentryusb_config::SetupConfig) {
    for key in [
        stores::KEY_REMOVABLE,
        stores::KEY_USB_CAM_SIZE,
        stores::KEY_USB_FS_UUID,
        stores::KEY_USB_STORE_ID,
    ] {
        if !body.contains_key(key) || (key != stores::KEY_REMOVABLE && prepared(current)) {
            if let Some(v) = current.get(key) {
                body.insert(key.to_string(), v.clone());
            }
        }
    }
}

/// The config file a restored backup ends up with. The drive prepared on this Pi
/// stays its drive, with the mode as it is now, whatever the backup knew: the
/// only way back to a forgotten drive would be erasing it. With none prepared
/// here the backup is taken as it is.
pub fn restored_config(backup: &str, current: &sentryusb_config::SetupConfig) -> Result<String> {
    if !prepared(current) {
        return Ok(backup.to_string());
    }
    let mut c = sentryusb_config::parse_text(backup).0;
    c.remove(stores::KEY_REMOVABLE);
    keep_store_identity(&mut c, current);
    sentryusb_config::with_config(backup, &c)
}

// ── GET /api/storage/drives ──────────────────────────────────────────────

fn events(limit: usize) -> Vec<Value> {
    let path = Path::new(sentryusb_config::mutable_dir()).join("drive-events.tsv");
    parse_events(&std::fs::read_to_string(path).unwrap_or_default(), limit)
}

/// The newest `limit` lines of the drive log, newest first. Column names come
/// from its header; numbers are numbers.
pub fn parse_events(log: &str, limit: usize) -> Vec<Value> {
    let mut lines = log.lines();
    let Some(header) = lines.next().filter(|h| h.starts_with("time\t")) else { return Vec::new() };
    let names: Vec<&str> = header.split('\t').collect();
    let rows: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
    rows.iter()
        .rev()
        .take(limit)
        .map(|row| {
            let fields = names.iter().zip(row.split('\t')).filter(|(_, v)| !v.is_empty()).map(|(k, v)| {
                let is_number = *k == "time" || k.ends_with("_ms") || k.ends_with("_c");
                let v = match v.parse::<i64>() {
                    Ok(n) if is_number => json!(n),
                    _ => json!(v),
                };
                ((*k).to_string(), v)
            });
            Value::Object(fields.collect())
        })
        .collect()
}

fn store_json(store: Store, active: Store) -> Value {
    let mounted = stores::is_mounted(store);
    let image = if mounted { std::fs::metadata(stores::cam_image(store)).ok().map(|m| m.len()) } else { None };
    json!({
        "store": store.as_str(),
        "active": store == active,
        "mounted": mounted,
        "cam_bytes": image,
        "ready": stores::image_checked(store),
    })
}

#[derive(Deserialize)]
pub struct DrivesQuery {
    /// Also list the connected USB drives (slower: asks every drive).
    #[serde(default)]
    disks: Option<String>,
    /// Also return the drive log.
    #[serde(default)]
    events: Option<String>,
}

/// GET /api/storage/drives[?disks=1][&events=1]
pub async fn drives(Query(q): Query<DrivesQuery>) -> (StatusCode, Json<Value>) {
    let mut out = tokio::task::spawn_blocking(move || {
        let c = read_config().unwrap_or_default();
        let active = stores::active_store();
        let state = std::fs::read_to_string(stores::DRIVE_STATE_FILE)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let mut out = json!({
            "removable_mode": stores::removable_mode(&c),
            "prepared": prepared(&c),
            // Why the mode can't be used at all on this install.
            "unsupported": unsupported(&c),
            "active": active.as_str(),
            "usb_cam_size": value(&c, stores::KEY_USB_CAM_SIZE),
            "stores": Store::ALL.map(|s| store_json(s, active)),
            "state": state,
            "prepare": progress(),
            // Files on the away USB drive that the last archive run left out.
            "waiting_files": waiting_files(),
        });
        if q.events.is_some() {
            out["events"] = json!(events(EVENTS_SHOWN));
        }
        out
    })
    .await
    .unwrap_or_else(|_| json!({}));
    if q.disks.is_some() {
        // A leftover of a run that was cut off must not show as "in use".
        if mounted(PREPARE_MOUNT) {
            if let Some(_slot) = PreparingSlot::take() {
                release_prepare_mounts().await;
            }
        }
        match list_disks().await {
            Ok(disks) => {
                let system = system_disk();
                let list: Vec<Value> = disks
                    .iter()
                    .filter(|d| d.tran == "usb" && d.size_bytes > 0 && system.as_deref() != Some(d.path.as_str()))
                    .map(|d| {
                        let mut v = json!(d);
                        v["refusal"] = json!(refusal(d, system.as_deref()).or_else(|| twin_refusal(&disks, d)));
                        v["suggested_gb"] = json!(suggested_cam_gb(d.size_bytes));
                        v["is_car_drive"] = json!(d.parts.iter().any(|p| p.label == stores::USB_LABEL));
                        v
                    })
                    .collect();
                out["disks"] = json!(list);
            }
            Err(e) => out["disks_error"] = json!(format!("{e:#}")),
        }
    }
    (StatusCode::OK, Json(out))
}

fn waiting_files() -> u64 {
    std::fs::read_to_string(Path::new(stores::RUN_DIR).join("waiting-for-usb"))
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0)
}

/// Why this install can't use a removable drive, in plain words.
fn unsupported(c: &sentryusb_config::SetupConfig) -> Option<&'static str> {
    if !value(c, "DATA_DRIVE").is_empty() {
        return Some(
            "Everything is on your data drive (DATA_DRIVE). A removable drive needs settings and recordings on the \
             SD card: set the Pi up again on the SD card first.",
        );
    }
    None
}

// ── switching ────────────────────────────────────────────────────────────

fn ask(word: &str) -> (StatusCode, Json<Value>) {
    if !stores::removable_mode_configured() {
        return crate::json_error(StatusCode::CONFLICT, "Removable USB drive mode is off.");
    }
    if preparing() {
        return crate::json_error(StatusCode::CONFLICT, "A drive is being prepared.");
    }
    match stores::write_atomic(Path::new(stores::DRIVE_MANUAL_REQUEST), format!("{word}\n").as_bytes()) {
        Ok(()) => (StatusCode::ACCEPTED, Json(json!({"status": "asked"}))),
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not ask for the switch: {e}")),
    }
}

/// POST /api/storage/usb/switch-to-sd: move the car to the SD drive and let
/// go of the USB drive, for unplugging it.
pub async fn switch_to_sd() -> (StatusCode, Json<Value>) {
    ask("sd")
}

/// POST /api/storage/usb/switch-back: move the car back to the USB drive now,
/// without waiting for a quiet period.
pub async fn switch_back() -> (StatusCode, Json<Value>) {
    let uuid = read_config().map(|c| value(&c, stores::KEY_USB_FS_UUID)).unwrap_or_default();
    if uuid.is_empty() || !Path::new("/dev/disk/by-uuid").join(&uuid).exists() {
        return crate::json_error(StatusCode::CONFLICT, "The USB drive is not connected.");
    }
    ask("usb")
}

#[derive(Deserialize)]
pub struct Mode {
    on: bool,
}

/// POST /api/storage/usb/mode {"on": bool}. Off moves the car to the SD drive
/// and leaves the USB drive alone. Nothing is erased either way.
pub async fn set_mode(Json(m): Json<Mode>) -> (StatusCode, Json<Value>) {
    if preparing() {
        return crate::json_error(StatusCode::CONFLICT, "A drive is being prepared.");
    }
    // Not together with the check at server start.
    let _checked = WATCHER_CHECK.lock().await;
    // Whether the mode was turned on by this.
    let done = tokio::task::spawn_blocking(move || -> Result<bool> {
        let c = read_config()?;
        if m.on {
            if let Some(why) = unsupported(&c) {
                bail!("{why}");
            }
            if !prepared(&c) {
                bail!("Prepare a USB drive first.");
            }
        }
        let _rw = WritableRoot::acquire();
        if m.on {
            install_watching()?;
        }
        set_config(&[(stores::KEY_REMOVABLE, m.on.to_string())])?;
        if m.on {
            start_watching()?;
            return Ok(!stores::removable_mode(&c));
        }
        // The watcher sees the setting within 20 s; this moves the car now.
        if let Err(e) = stores::write_atomic(Path::new(stores::DRIVE_MANUAL_REQUEST), b"sd\n") {
            tracing::warn!("[usb-store] could not ask for the move to the SD drive at once: {e}");
        }
        Ok(false)
    })
    .await;
    match done {
        Ok(Ok(turned_on)) => {
            forget_failure();
            if turned_on {
                // The UAS check ends when it finds the mode off.
                crate::uas_quirk::spawn_if_ended();
            }
            crate::json_ok()
        }
        Ok(Err(e)) => crate::json_error(StatusCode::CONFLICT, &format!("{e:#}")),
        Err(_) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, "The mode could not be changed."),
    }
}

/// Install the snapshot map and the drive watcher, without starting it. Done
/// before the settings turn the mode on, so the mode is never on without
/// them, not even after a power cut. The caller holds the root writable.
fn install_watching() -> Result<()> {
    sentryusb_setup::automount::ensure_usb_snapshot_map().context("could not install the snapshot map")?;
    sentryusb_setup::system::enable_drive_watch_blocking().context("could not install the drive watcher")?;
    update_scripts()
}

/// The watcher does this as well before it mounts the drive; here a failure
/// is told to the owner at the button. Makes the root writable itself.
fn update_scripts() -> Result<()> {
    let updated = sentryusb_setup::scripts::ensure_store_scripts()
        .context("the Pi's snapshot programs do not know the USB drive and could not be updated")?;
    if !updated.is_empty() {
        tracing::info!("[usb-store] updated {}", updated.join(", "));
    }
    Ok(())
}

fn systemctl(args: &[&str]) -> bool {
    std::process::Command::new("systemctl").args(args).status().is_ok_and(|s| s.success())
}

/// (Re)start the watcher after [`install_watching`] and the settings. The car
/// is on the SD drive now, and that is written down first: the watcher then
/// brings the USB drive in through its normal checks and a real switch.
fn start_watching() -> Result<()> {
    std::fs::create_dir_all(stores::RUN_DIR)?;
    stores::write_active_store_if_unset(Path::new(stores::ACTIVE_STORE_FILE), Store::Sd)
        .context("could not record the car's drive")?;
    // Left from turning the mode off: the drive may come back by itself.
    forget_parked(
        || {
            systemctl(&["stop", WATCH_UNIT]);
        },
        &[
            PathBuf::from(stores::DRIVE_MANUAL_REQUEST),
            Path::new(sentryusb_config::mutable_dir()).join(stores::USB_PARKED_FILE),
        ],
    );
    // A second try: the car may still be on the USB drive, never leave it
    // unwatched.
    if !systemctl(&["restart", WATCH_UNIT]) && !systemctl(&["start", WATCH_UNIT]) {
        bail!("could not start the drive watcher");
    }
    Ok(())
}

/// Held while the check at server start, a prepared drive or the mode switch
/// installs, starts or stops the watcher.
static WATCHER_CHECK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Why the check at server start must wait, if it must. Setup installs the
/// watcher itself, late in its run, and must find nothing in its way: this
/// check never takes the [`PreparingSlot`], which setup would give up on.
fn watcher_check_waits(resuming: bool, setup: std::io::Result<(bool, bool)>, preparing: bool) -> bool {
    resuming || preparing || crate::uas_quirk::setup_busy(setup, false, Duration::MAX).is_some()
}

/// At server start: the mode is on with a prepared drive, but its watcher is
/// missing or not running (a power cut or a crash while it was being set up).
/// Without it nothing would ever bring the USB drive in, or say so. Called
/// after setup had its chance to resume; waits until setup is over.
pub fn spawn_watcher_check() {
    tokio::spawn(async {
        loop {
            {
                let _checking = WATCHER_CHECK.lock().await;
                let waits = watcher_check_waits(
                    crate::setup::starting_at_boot(),
                    crate::setup::background_view(),
                    preparing(),
                );
                if !waits {
                    let _ = tokio::task::spawn_blocking(check_watcher).await;
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
}

fn check_watcher() {
    let Ok(c) = read_config() else { return };
    if !stores::removable_mode(&c) || !prepared(&c) {
        return;
    }
    let installed = Path::new(sentryusb_setup::system::DRIVE_WATCH_UNIT).exists()
        && systemctl(&["is-enabled", "--quiet", WATCH_UNIT]);
    if installed && systemctl(&["is-active", "--quiet", WATCH_UNIT]) {
        return;
    }
    tracing::warn!("[usb-store] the drive watcher is not running; starting it");
    if !installed {
        let _rw = WritableRoot::acquire();
        if let Err(e) = install_watching() {
            tracing::error!("[usb-store] {e:#}");
        }
    }
    if !systemctl(&["start", WATCH_UNIT]) {
        tracing::error!("[usb-store] could not start the drive watcher");
    }
}

/// Remove what a watcher keeps while the drive is parked. A watcher still
/// running writes it again every second, so it is stopped first.
fn forget_parked(stop_watcher: impl FnOnce(), files: &[PathBuf]) {
    stop_watcher();
    for f in files {
        let _ = std::fs::remove_file(f);
    }
}

// ── preparing a drive ────────────────────────────────────────────────────

static PREPARING: AtomicBool = AtomicBool::new(false);

/// A drive is being prepared: setup must not start (it checks this after
/// taking its own slot, and [`prepare`] checks setup after taking this one).
/// The same goes for a software update, which ends in a restart.
pub fn preparing() -> bool {
    PREPARING.load(Ordering::SeqCst)
}

pub(crate) struct PreparingSlot;

impl PreparingSlot {
    pub(crate) fn take() -> Option<Self> {
        (!PREPARING.swap(true, Ordering::SeqCst)).then_some(PreparingSlot)
    }
}

impl Drop for PreparingSlot {
    fn drop(&mut self) {
        PREPARING.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Default, Serialize)]
struct Progress {
    running: bool,
    step: String,
    error: Option<String>,
    /// With an error: the drive itself is ready, only turning it on failed.
    drive_ready: bool,
    done: bool,
    /// Seconds since it started.
    elapsed_s: u64,
    /// When it ended (unix time).
    #[serde(skip_serializing_if = "Option::is_none")]
    finished: Option<i64>,
    #[serde(skip)]
    started: Option<std::time::Instant>,
}

static PROGRESS: Mutex<Option<Progress>> = Mutex::new(None);

fn progress() -> Option<Progress> {
    let mut p = PROGRESS.lock().ok().and_then(|p| p.clone())?;
    if let Some(started) = p.started.filter(|_| p.running) {
        p.elapsed_s = started.elapsed().as_secs();
    }
    Some(p)
}

fn set_progress(p: Progress) {
    if let Ok(mut g) = PROGRESS.lock() {
        // The steps of one run share its start.
        let started = g.as_ref().filter(|old| old.running).and_then(|old| old.started);
        *g = Some(Progress { started: started.or_else(|| Some(std::time::Instant::now())), ..p });
    }
}

/// The mode was turned on or off since: an error of the last run is old news.
fn forget_failure() {
    if let Ok(mut g) = PROGRESS.lock() {
        if g.as_ref().is_some_and(|p| !p.running && p.error.is_some()) {
            *g = None;
        }
    }
}

fn step(text: &str) {
    tracing::info!("[usb-store] {text}");
    set_progress(Progress { running: true, step: text.to_string(), ..Default::default() });
}

#[derive(Debug, Clone, Deserialize)]
pub struct PrepareRequest {
    #[serde(flatten)]
    chosen: Chosen,
    cam_size: String,
    /// Must be exactly `ERASE`.
    confirm: String,
}

/// POST /api/storage/usb/prepare: erase the chosen USB drive and make it the
/// car's drive. Answers 202 once every check passed; the work goes on in the
/// background and GET /api/storage/drives shows how far it is.
pub async fn prepare(Json(req): Json<PrepareRequest>) -> (StatusCode, Json<Value>) {
    if req.confirm != "ERASE" {
        return crate::json_error(StatusCode::BAD_REQUEST, "Type ERASE to confirm.");
    }
    let Some(slot) = PreparingSlot::take() else {
        return crate::json_error(StatusCode::CONFLICT, "A drive is already being prepared.");
    };
    if crate::update::update_running() {
        return crate::json_error(
            StatusCode::CONFLICT,
            "Not now: a software update or update check is running. The drive was not touched. Try again in a few \
             minutes.",
        );
    }
    let busy = crate::uas_quirk::setup_busy(
        crate::setup::background_view(),
        // Settings left for the next restart don't run before it.
        false,
        Duration::MAX,
    );
    if let Some(why) = busy {
        return crate::json_error(StatusCode::CONFLICT, &format!("Not now: {why}. The drive was not touched."));
    }
    // Held until the drive is ready: a repair restarts the Pi when it is done.
    let Some(repairs_paused) = crate::storage_repair::try_pause_repairs() else {
        return crate::json_error(StatusCode::CONFLICT, "Not now: a storage repair is running. The drive was not touched.");
    };
    if let Err(e) = precheck(&req).await {
        return crate::json_error(StatusCode::CONFLICT, &failure_text(&e, &Run::default(), false));
    }
    step("Starting");
    tokio::spawn(async move {
        let _held = (slot, repairs_paused);
        let mut run = Run::default();
        let result = run_prepare(&req, &mut run).await;
        let mut error = None;
        if let Err(e) = &result {
            // The tools' own words, all of them, are for the log.
            tracing::error!("[usb-store] preparing the USB drive failed: {e:#}");
            error = Some(failure_text(e, &run, run.dropped().await));
        }
        set_progress(Progress {
            running: false,
            step: String::new(),
            error,
            drive_ready: run.saved && result.is_err(),
            done: result.is_ok(),
            finished: Some(chrono::Utc::now().timestamp()),
            ..Default::default()
        });
    });
    (StatusCode::ACCEPTED, Json(json!({"status": "started"})))
}

/// How far a run got, for the words of its error.
#[derive(Debug, Default)]
struct Run {
    /// The first write to the drive may have happened.
    erased: bool,
    /// The settings name the new drive.
    saved: bool,
    /// The disk last worked on, and which connection of it that was.
    disk: String,
    connection: Option<u64>,
}

impl Run {
    fn on(&mut self, disk: &str) {
        self.disk = disk.to_string();
        self.connection = connection(disk);
    }

    fn gone(&self) -> bool {
        !self.disk.is_empty() && connection(&self.disk) != self.connection
    }

    /// Whether the drive left the USB bus under the run, even if it is back.
    /// The tools fail a moment before the kernel has let go of it.
    async fn dropped(&self) -> bool {
        for _ in 0..15 {
            if self.gone() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        false
    }
}

/// Which connection of the disk this is: its sysfs directory is a new one
/// each time the drive comes back, also under the same name.
fn connection(disk: &str) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let name = Path::new(disk).file_name()?;
    std::fs::metadata(Path::new("/sys/class/block").join(name)).ok().map(|m| m.ino())
}

/// What the page says about a failed run.
fn failure_text(e: &anyhow::Error, run: &Run, dropped: bool) -> String {
    let what = format!("{e:#}");
    // Some tools add their whole usage text.
    let what = what.lines().next().unwrap_or_default().trim().trim_end_matches('.');
    if run.saved {
        return format!(
            "The USB drive is ready but could not be turned on: {what}. Turn the \"Removable USB drive\" switch off and \
             on again.",
        );
    }
    let state = if run.erased {
        "The drive was already erased, so just set it up again."
    } else {
        "Nothing on the drive was changed."
    };
    if dropped {
        return format!(
            "The USB drive disconnected. Check its cable and plug, and that the Pi's power supply is strong enough. {state}",
        );
    }
    if is_busy(e) {
        return format!(
            "Something on the Pi still has the drive open. Unplug it, plug it in again, then try again. {state}",
        );
    }
    format!("{what}. {state}")
}

/// Everything that can be refused before the drive is touched.
async fn precheck(req: &PrepareRequest) -> Result<Disk> {
    // What a run that was cut off left mounted would read as "in use".
    release_prepare_mounts().await;
    let c = read_config().context("the settings could not be read")?;
    if let Some(why) = unsupported(&c) {
        bail!("{why}");
    }
    if stores::is_mounted(Store::Sd) {
        if !Path::new(stores::cam_image(Store::Sd)).is_file() {
            bail!("The SD card has no car drive yet. Finish setup with a car drive on the SD card first.");
        }
    } else {
        bail!("The SD card's recording storage is not mounted.");
    }
    if stores::active_store() != Store::Sd {
        bail!(
            "The car is on the USB drive. Turn the \"Removable USB drive\" switch off, wait half a minute, then try again."
        );
    }
    if Path::new(stores::DRIVE_SWITCH_REQUEST).exists() {
        bail!("The car is changing drives. Try again in a minute.");
    }
    if stores::is_mounted(Store::Usb) {
        bail!(
            "The Pi still has the current USB drive open. Turn the \"Removable USB drive\" switch off, wait half a \
             minute, then try again."
        );
    }
    let disks = list_disks().await?;
    let d = choose(&disks, &req.chosen, system_disk().as_deref()).map_err(anyhow::Error::msg)?;
    cam_size_kb(&req.cam_size, estimated_store_kb(d.size_bytes)).map_err(anyhow::Error::msg)?;
    Ok(d.clone())
}

async fn cmd(name: &str, args: &[&str]) -> Result<String> {
    sentryusb_shell::run_with_timeout(OP_TIMEOUT, name, args).await.with_context(|| format!("{name} failed"))
}

/// The first partition of a disk (`/dev/sda` -> `/dev/sda1`).
fn first_partition(disk: &str) -> String {
    let p = if disk.ends_with(|c: char| c.is_ascii_digit()) { "p" } else { "" };
    format!("{disk}{p}1")
}

async fn run_prepare(req: &PrepareRequest, run: &mut Run) -> Result<()> {
    let rw = WritableRoot::acquire();
    if !rw.is_held() {
        bail!("the system disk could not be made writable");
    }
    step("Checking the tools");
    let emitter = sentryusb_setup::runner::make_emitter(|_| {}, |_, _| {});
    if !disk_images::ensure_exfat_tools(true, &emitter).await? {
        bail!("this Pi can't make an exFAT drive");
    }
    // Before anything is erased: without them the drive could not be used.
    tokio::task::spawn_blocking(update_scripts).await.context("the last step stopped")??;
    // An older USB car drive is being replaced: its watcher must not mount
    // anything meanwhile. It is started again whatever happens.
    let was_watching = stores::removable_mode_configured();
    {
        // The check at server start may be starting it just now; it does
        // nothing once a drive is being prepared.
        let _checked = WATCHER_CHECK.lock().await;
        let _ = cmd("systemctl", &["stop", WATCH_UNIT]).await;
    }
    let result = format_and_fill(req, run).await;
    release_prepare_mounts().await;
    let result = match result {
        Ok(settings) => {
            step("Turning the drive on");
            // The watcher first: the settings must not name a drive that
            // nothing looks after.
            tokio::task::spawn_blocking(move || -> Result<()> {
                install_watching()?;
                set_config(&settings).context("could not save the settings")
            })
            .await
            .context("the last step stopped")
            .and_then(|saved| saved)
        }
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        if was_watching {
            let _ = cmd("systemctl", &["start", WATCH_UNIT]).await;
        }
        return Err(e);
    }
    run.saved = true;
    tokio::task::spawn_blocking(start_watching).await.context("the last step stopped")??;
    if !was_watching {
        // The UAS check found no data drive at start; there is one now.
        crate::uas_quirk::spawn();
    }
    tracing::info!("[usb-store] the USB drive is ready; the car moves to it once it is checked and stable");
    Ok(())
}

/// Unmount what preparing a drive mounted, the car's drive first. Only for
/// the holder of the [`PreparingSlot`].
async fn release_prepare_mounts() {
    for root in [PREPARE_CAM_MOUNT, PREPARE_MOUNT] {
        if !mounted(root) {
            continue;
        }
        if root == PREPARE_MOUNT {
            // A run that was killed never detached its loop device.
            let image = format!("{PREPARE_MOUNT}/cam_disk.bin");
            let loops = cmd("losetup", &["-n", "-O", "NAME", "-j", &image]).await.unwrap_or_default();
            for dev in loops.split_whitespace() {
                let _ = cmd("losetup", &["-d", dev]).await;
            }
        }
        if let Err(e) = unmount(root).await {
            tracing::warn!("[usb-store] {root} is still mounted: {e:#}");
        }
    }
}

/// Unmount, for a few seconds if need be: udev can hold a detached loop
/// device, and with it the image on the drive, for a moment.
async fn unmount(root: &str) -> Result<()> {
    for _ in 0..10 {
        if cmd("umount", &[root]).await.is_ok() || !mounted(root) {
            return Ok(());
        }
        let _ = cmd("udevadm", &["settle", "--timeout=5"]).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    cmd("umount", &[root]).await.map(|_| ())
}

fn mounted(root: &str) -> bool {
    std::fs::read_to_string("/proc/self/mounts").is_ok_and(|m| stores::mounted_in(&m, root))
}

/// The chosen disk again, right before something is written to it: it may
/// have been swapped, renamed or mounted since.
async fn still_the_disk(req: &PrepareRequest) -> Result<String> {
    let disks = list_disks().await?;
    let d = choose(&disks, &req.chosen, system_disk().as_deref()).map_err(anyhow::Error::msg)?;
    Ok(d.path.clone())
}

/// How long the drive may take to come back, or whoever has it open (udev
/// looks at every new partition) to let go of it.
const DISK_WAIT: Duration = Duration::from_secs(20);

/// The kernel says someone has the disk open.
fn is_busy(e: &anyhow::Error) -> bool {
    let e = format!("{e:#}");
    e.contains("resource busy") || e.contains("unable to inform the kernel")
}

/// The disk went away, or udev has not made its new partition yet.
fn not_there(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("No such file or directory")
}

/// Run one of the steps that write to the bare disk (each may be repeated),
/// on the disk as it is found and checked right before every try. Tried again
/// for [`DISK_WAIT`] while the disk is held or away.
async fn on_the_disk(req: &PrepareRequest, run: &mut Run, tool: &str, args: impl Fn(&str) -> Vec<String>) -> Result<()> {
    let mut until = None;
    loop {
        let failed = match still_the_disk(req).await {
            Ok(disk) => {
                run.on(&disk);
                let args = args(&disk);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                match cmd(tool, &args).await {
                    Ok(_) => {
                        run.erased = true;
                        return Ok(());
                    }
                    Err(e) => {
                        // A held disk was not opened, so not written to.
                        run.erased |= !is_busy(&e);
                        if !is_busy(&e) && !not_there(&e) && !run.dropped().await {
                            return Err(e);
                        }
                        e
                    }
                }
            }
            Err(e) => e,
        };
        if tokio::time::Instant::now() >= *until.get_or_insert_with(|| tokio::time::Instant::now() + DISK_WAIT) {
            return Err(failed);
        }
        tracing::info!("[usb-store] trying again: {failed:#}");
        let _ = cmd("udevadm", &["settle", "--timeout=5"]).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Clear the start of the disk, where the new partition will begin. A
/// filesystem that was there before the partitions were deleted (on a PC, say)
/// would show up in the new partition with its old label, and a "mutable" one
/// would be refused on the next try. The partition begins at 1 MiB, or at up to
/// 32 MiB where the adapter reports a large transfer size.
fn clear_start_args(disk: &str) -> Vec<String> {
    // nocreat: never make a plain file of a drive that just went away.
    ["if=/dev/zero", &format!("of={disk}"), "bs=1M", "count=64", "conv=nocreat,notrunc,fsync"].map(String::from).to_vec()
}

/// Erase, partition, format and fill the drive. Returns the settings to save.
async fn format_and_fill(req: &PrepareRequest, run: &mut Run) -> Result<Vec<(&'static str, String)>> {
    // Labels are known once udev has looked at the drive.
    let _ = cmd("udevadm", &["settle", "--timeout=10"]).await;
    let disk = precheck(req).await?.path;
    step(&format!("Erasing {disk}"));
    let to_args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    // Neither is forced: both refuse a disk the kernel still has in use.
    on_the_disk(req, run, "wipefs", |disk| to_args(&["-a", disk])).await?;
    on_the_disk(req, run, "dd", clear_start_args).await?;
    on_the_disk(req, run, "parted", |disk| {
        to_args(&[disk, "--script", "mklabel", "gpt", "mkpart", "backingusb", "xfs", "0%", "100%"])
    })
    .await?;
    let _ = cmd("udevadm", &["settle", "--timeout=30"]).await;
    for _ in 0..50 {
        if Path::new(&first_partition(&run.disk)).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    step("Formatting the drive");
    // -K: no full-device TRIM (slow on large media, no use on a new partition).
    on_the_disk(req, run, "mkfs.xfs", |disk| {
        to_args(&["-f", "-K", "-m", "reflink=1", "-L", stores::USB_LABEL, &first_partition(disk)])
    })
    .await?;
    let part = first_partition(&run.disk);
    let _ = cmd("udevadm", &["settle", "--timeout=30"]).await;
    let fs_uuid = cmd("blkid", &["-p", "-s", "UUID", "-o", "value", &part]).await?.trim().to_string();
    if fs_uuid.is_empty() {
        bail!("the new filesystem has no id");
    }
    std::fs::create_dir_all(PREPARE_MOUNT)?;
    cmd("mount", &["-t", "xfs", "-o", "rw,noatime,nouuid", &part, PREPARE_MOUNT]).await?;

    let store_kb = cmd("df", &["--output=size", "--block-size=1K", PREPARE_MOUNT])
        .await?
        .lines()
        .last()
        .and_then(|l| l.trim().parse::<u64>().ok())
        .context("the new drive's size could not be read")?;
    let cam_kb = cam_size_kb(&req.cam_size, store_kb).map_err(anyhow::Error::msg)?;

    step("Making the car's drive");
    let root = Path::new(PREPARE_MOUNT);
    let emitter = sentryusb_setup::runner::make_emitter(|_| {}, |_, _| {});
    disk_images::create_drive_in(root, "cam", "CAM", cam_kb, true, &emitter).await?;
    let image = root.join("cam_disk.bin");
    make_car_folders(&image).await?;
    std::fs::create_dir_all(root.join("snapshots"))?;

    let store_id = random_id()?;
    let marker = json!({
        "format": 1,
        "store_id": store_id,
        "role": "usb",
        "cam_bytes": std::fs::metadata(&image)?.len(),
        "created": chrono::Utc::now().to_rfc3339(),
    });
    let marker_name = Path::new(stores::USB_MARKER).file_name().context("marker name")?;
    stores::write_atomic(&root.join(marker_name), marker.to_string().as_bytes())?;
    step("Writing everything to the drive");
    cmd("sync", &["-f", PREPARE_MOUNT]).await?;
    unmount(PREPARE_MOUNT).await?;
    Ok(vec![
        (stores::KEY_REMOVABLE, "true".to_string()),
        (stores::KEY_USB_CAM_SIZE, req.cam_size.trim().to_string()),
        (stores::KEY_USB_FS_UUID, fs_uuid),
        (stores::KEY_USB_STORE_ID, store_id),
    ])
}

/// The folders the car looks for on its drive.
async fn make_car_folders(image: &Path) -> Result<()> {
    let offset = stores::image_partition_offset(image).context("the car's drive could not be read back")?.to_string();
    let image = image.to_string_lossy().into_owned();
    let looped = cmd("losetup", &["-f", "--show", "-o", &offset, &image]).await?.trim().to_string();
    let result = async {
        std::fs::create_dir_all(PREPARE_CAM_MOUNT)?;
        cmd("mount", &[&looped, PREPARE_CAM_MOUNT]).await?;
        let made = ["TeslaCam", "TeslaTrackMode", "Wraps", "LicensePlate"]
            .iter()
            .try_for_each(|dir| std::fs::create_dir_all(Path::new(PREPARE_CAM_MOUNT).join(dir)))
            .and_then(|()| std::fs::write(Path::new(PREPARE_CAM_MOUNT).join(".metadata_never_index"), ""));
        unmount(PREPARE_CAM_MOUNT).await?;
        made.context("the car's folders could not be made")
    }
    .await;
    cmd("losetup", &["-d", &looped]).await?;
    result
}

fn random_id() -> Result<String> {
    // A fresh id from the kernel each time it is read.
    let id = std::fs::read_to_string("/proc/sys/kernel/random/uuid").context("no random id")?;
    Ok(id.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LSBLK: &str = r#"{"blockdevices":[
      {"path":"/dev/loop0","type":"loop","size":1,"tran":null,"model":null,"serial":null,"fstype":null,"label":null,"uuid":null,"mountpoints":[null]},
      {"path":"/dev/sda","type":"disk","size":2000365289472,"tran":"usb","model":"Portable SSD ","serial":"S1","fstype":null,"label":null,"uuid":null,"mountpoints":[null],
       "children":[{"path":"/dev/sda1","type":"part","size":2000364240896,"tran":null,"model":null,"serial":null,"fstype":"exfat","label":"SSD","uuid":"AAAA","mountpoints":[null]}]},
      {"path":"/dev/mmcblk0","type":"disk","size":500000000000,"tran":"mmc","model":null,"serial":"0x1","fstype":null,"label":null,"uuid":null,"mountpoints":[null],
       "children":[{"path":"/dev/mmcblk0p2","type":"part","size":1,"fstype":"ext4","label":"rootfs","uuid":"B","mountpoints":["/"]}]}
    ]}"#;

    fn usb() -> Disk {
        let mut d = parse_lsblk(LSBLK).into_iter().find(|d| d.path == "/dev/sda").unwrap();
        d.id = "usb-SanDisk_E30_S1-0:0".into();
        d
    }

    fn chosen() -> Chosen {
        Chosen { id: "usb-SanDisk_E30_S1-0:0".into(), serial: "S1".into(), size_bytes: 2_000_365_289_472 }
    }

    #[test]
    fn lsblk_gives_whole_disks_with_what_is_on_them() {
        let disks = parse_lsblk(LSBLK);
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].model, "Portable SSD");
        assert_eq!(disks[0].parts[0].label, "SSD");
        assert_eq!(disks[1].parts[0].mounts, vec!["/"]);
        assert!(parse_lsblk("not json").is_empty());
    }

    #[test]
    fn only_the_exact_free_usb_disk_is_erased() {
        let root = Some("/dev/mmcblk0");
        assert_eq!(choose(&[usb()], &chosen(), root).unwrap().path, "/dev/sda");
        // The disk the Pi runs from, whatever it is connected to.
        assert!(choose(&[usb()], &chosen(), Some("/dev/sda")).unwrap_err().contains("runs from"));
        // Mounted.
        let mut d = usb();
        d.parts[0].mounts.push("/media/x".into());
        assert!(choose(&[d], &chosen(), root).unwrap_err().contains("in use"));
        // Someone's Sentry USB data drive.
        for label in ["backingfiles", "mutable"] {
            let mut d = usb();
            d.parts[0].label = label.into();
            assert!(choose(&[d], &chosen(), root).unwrap_err().contains("not erased"));
        }
        // Not USB.
        let mut d = usb();
        d.tran = "nvme".into();
        assert!(choose(&[d], &chosen(), root).is_err());
        // Another disk than the dialog showed.
        for change in [
            |c: &mut Chosen| c.serial = "S2".into(),
            |c: &mut Chosen| c.size_bytes -= 512,
            |c: &mut Chosen| c.id = "usb-Other".into(),
            |c: &mut Chosen| c.id = String::new(),
        ] {
            let mut c = chosen();
            change(&mut c);
            assert!(choose(&[usb()], &c, root).is_err());
        }
        let mut d = usb();
        d.id = String::new();
        let mut c = chosen();
        c.id = String::new();
        assert!(choose(&[d], &c, root).is_err());
    }

    #[test]
    fn a_volume_mounted_deeper_in_the_disk_counts_as_in_use() {
        let nested = r#"{"blockdevices":[{"path":"/dev/sda","type":"disk","size":"100","tran":"usb","serial":"S1","children":[
            {"path":"/dev/sda1","type":"part","children":[{"path":"/dev/dm-0","type":"crypt","mountpoint":"/mnt/secret"}]}]}]}"#;
        let d = parse_lsblk(nested).remove(0);
        assert_eq!(d.size_bytes, 100);
        assert!(refusal(&d, None).unwrap().contains("/mnt/secret"));
    }

    // util-linux 2.41 with PATH but not NAME, as on Debian 13.
    const FLAT: &str = r#"{"blockdevices": [
      {"path": "/dev/sda","type": "disk","size": 2000398934016,"tran": "usb","model": "PortableSSD","serial": "S1","fstype": null,"label": null,"uuid": null,"mountpoints": []},
      {"path": "/dev/sda1","type": "part","size": 2000397795328,"tran": null,"model": null,"serial": null,"fstype": "xfs","label": "backingfiles","uuid": "2bada2a6-9549-4c9c-b799-9fed675e052b","mountpoints": ["/run/x"]},
      {"path": "/dev/sdb","type": "disk","size": 5,"tran": "usb","serial": "S2","fstype": null,"label": null,"mountpoints": []}
    ]}"#;

    #[test]
    fn a_flat_list_and_a_nested_one_are_read_the_same() {
        let nested = r#"{"blockdevices":[{"name":"sda","kname":"sda","pkname":null,"path":"/dev/sda","type":"disk","size":2000398934016,
            "tran":"usb","model":"PortableSSD","serial":"S1","fstype":null,"label":null,"uuid":null,"mountpoints":[null],
            "children":[{"name":"sda1","kname":"sda1","pkname":"sda","path":"/dev/sda1","type":"part","size":2000397795328,"tran":null,
              "fstype":"xfs","label":"backingfiles","uuid":"2bada2a6-9549-4c9c-b799-9fed675e052b","mountpoints":["/run/x"]}]},
            {"name":"sdb","kname":"sdb","pkname":null,"path":"/dev/sdb","type":"disk","size":5,"tran":"usb","serial":"S2","mountpoints":[null]}]}"#;
        let flat = parse_lsblk(FLAT);
        assert_eq!(flat, parse_lsblk(nested));
        assert_eq!(flat[0].parts.len(), 1);
        assert_eq!(flat[0].parts[0].mounts, vec!["/run/x"]);
        assert!(flat[1].parts.is_empty());
        assert!(refusal(&flat[0], None).unwrap().contains("not erased"));
    }

    #[test]
    fn a_flat_list_of_volumes_on_volumes_belongs_to_the_disk() {
        // LVM in a crypt container, by the kernel names of their parents.
        let flat = r#"{"blockdevices":[
            {"kname":"sda","pkname":null,"path":"/dev/sda","type":"disk","size":9,"tran":"usb","serial":"S1","mountpoints":[]},
            {"kname":"sda3","pkname":"sda","path":"/dev/sda3","type":"part","fstype":"crypto_LUKS","mountpoints":[]},
            {"kname":"dm-0","pkname":"sda3","path":"/dev/mapper/safe","type":"crypt","fstype":"LVM2_member","mountpoints":[]},
            {"kname":"dm-1","pkname":"dm-0","path":"/dev/mapper/vg-home","type":"lvm","fstype":"ext4","mountpoints":["/home"]},
            {"kname":"sdb","pkname":null,"path":"/dev/sdb","type":"disk","size":9,"tran":"usb","serial":"S2","mountpoints":[]}]}"#;
        let disks = parse_lsblk(flat);
        let paths: Vec<&str> = disks[0].parts.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, ["/dev/sda3", "/dev/mapper/safe", "/dev/mapper/vg-home"]);
        assert!(refusal(&disks[0], None).unwrap().contains("/home"));
        assert!(disks[1].parts.is_empty());
    }

    #[test]
    fn a_disk_with_unlisted_partitions_is_refused() {
        let sys = tempfile::tempdir().unwrap();
        let mut d = usb();
        // The kernel can't say.
        assert!(parts_missing(sys.path(), &d));
        for part in ["sda1", "sda2"] {
            std::fs::create_dir_all(sys.path().join("sda").join(part)).unwrap();
            std::fs::write(sys.path().join("sda").join(part).join("partition"), "1").unwrap();
        }
        std::fs::create_dir_all(sys.path().join("sda/queue")).unwrap();
        assert!(parts_missing(sys.path(), &d));
        d.parts.push(Partition { path: "/dev/sda2".into(), ..Default::default() });
        assert!(!parts_missing(sys.path(), &d));
        d.parts_unknown = true;
        assert!(choose(&[d], &chosen(), None).unwrap_err().contains("could not be read"));
    }

    #[test]
    fn a_disk_with_a_twin_is_refused() {
        let root = Some("/dev/mmcblk0");
        let mut twin = usb();
        twin.path = "/dev/sdb".into();
        twin.id = String::new();
        // udev gives the shared by-id name to one of them.
        assert!(choose(&[usb(), twin.clone()], &chosen(), root).unwrap_err().contains("same serial number"));
        assert!(choose(&[twin.clone(), usb()], &chosen(), root).is_err());
        for change in [|d: &mut Disk| d.serial = "S2".into(), |d: &mut Disk| d.size_bytes += 512] {
            let mut other = twin.clone();
            change(&mut other);
            assert!(choose(&[usb(), other], &chosen(), root).is_ok());
        }
        // The chosen one dropped off and the other took its name: its labels
        // are always looked at.
        twin.id = usb().id;
        twin.parts[0].label = "backingfiles".into();
        assert!(choose(&[twin], &chosen(), root).unwrap_err().contains("not erased"));
    }

    #[test]
    fn the_start_of_the_disk_is_cleared_and_no_file_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk");
        let run = |disk: &Path| {
            std::process::Command::new("dd").args(clear_start_args(disk.to_str().unwrap())).output().unwrap()
        };
        // Gone meanwhile: an error that is tried again, and no file in its place.
        let out = run(&disk);
        assert!(!out.status.success() && !disk.exists());
        assert!(not_there(&anyhow::anyhow!("{}", String::from_utf8_lossy(&out.stderr))));
        const MIB: usize = 1024 * 1024;
        std::fs::write(&disk, vec![7u8; 65 * MIB]).unwrap();
        assert!(run(&disk).status.success());
        let now = std::fs::read(&disk).unwrap();
        assert_eq!(now.len(), 65 * MIB);
        assert!(now[..64 * MIB].iter().all(|b| *b == 0) && now[64 * MIB..].iter().all(|b| *b == 7));
    }

    #[test]
    fn the_watcher_check_stays_out_of_setups_way() {
        let idle = || Ok((true, false));
        assert!(!watcher_check_waits(false, idle(), false));
        // Resumed at boot, but not running yet.
        assert!(watcher_check_waits(true, idle(), false));
        assert!(watcher_check_waits(false, Ok((false, true)), false));
        assert!(watcher_check_waits(false, Err(std::io::Error::other("x")), false));
        assert!(watcher_check_waits(false, idle(), true));
    }

    #[test]
    fn a_failure_says_what_happened_to_the_drive() {
        let e = anyhow::anyhow!("Error accessing specified device /dev/sda1\nUsage: mkfs.xfs\n[-b size=num]").context("mkfs.xfs failed");
        let untouched = Run::default();
        let erased = Run { erased: true, ..Default::default() };
        let saved = Run { erased: true, saved: true, ..Default::default() };
        assert!(failure_text(&e, &untouched, false).ends_with("/dev/sda1. Nothing on the drive was changed."));
        let text = failure_text(&e, &erased, false);
        assert!(text.contains("already erased") && !text.contains("Usage"), "{text}");
        let text = failure_text(&e, &erased, true);
        assert!(text.contains("disconnected") && text.contains("already erased") && !text.contains("mkfs"), "{text}");
        assert!(failure_text(&e, &untouched, true).contains("Nothing on the drive was changed"));
        assert!(failure_text(&e, &saved, true).contains("ready but could not be turned on"));
        // The same directory in sysfs is the same connection.
        assert_eq!(connection("/dev/no-such-disk"), None);
        assert!(!untouched.gone());
        assert!(Run { disk: "/dev/no-such-disk".into(), connection: Some(1), ..Default::default() }.gone());
    }

    #[test]
    fn a_held_disk_is_tried_again() {
        let e = |text: &'static str| anyhow::anyhow!(text).context("wipefs failed");
        assert!(is_busy(&e("wipefs: error: /dev/sda: probing initialization failed: Device or resource busy")));
        assert!(is_busy(&e("Error: Partition(s) 1 on /dev/sda have been written, but we have been unable to inform the kernel of the change")));
        let gone = e("Error: Could not stat device /dev/sda - No such file or directory.");
        assert!(!is_busy(&gone) && not_there(&gone));
        let text = failure_text(&e("Device or resource busy"), &Run::default(), false);
        assert!(text.contains("Unplug it") && !text.contains("wipefs") && text.contains("Nothing on the drive"), "{text}");
    }

    #[test]
    fn the_cars_own_drive_is_refused_with_a_way_out() {
        let mut d = usb();
        d.parts[0].mounts = vec![stores::store_root(Store::Usb).into()];
        assert!(refusal(&d, None).unwrap().contains("switch off"));
        d.parts[0].mounts = vec![PREPARE_MOUNT.into()];
        assert!(refusal(&d, None).unwrap().contains("last try"));
    }

    #[test]
    fn the_size_must_leave_the_reserve() {
        let store = estimated_store_kb(2_000_365_289_472);
        assert_eq!(cam_size_kb("1100G", store).unwrap(), 1100 * 1024 * 1024);
        assert!(cam_size_kb("1850G", store).unwrap_err().contains("USB"));
        assert!(cam_size_kb("3T", store).is_err());
        assert!(cam_size_kb("5G", store).is_err());
        assert!(cam_size_kb("big", store).is_err());
        assert_eq!(suggested_cam_gb(2_000_365_289_472), 1100);
        // A 1 TB disk is offered what fits, and that passes the check.
        let small = 1_000_204_886_016;
        let gb = suggested_cam_gb(small);
        assert!((800..932).contains(&gb), "{gb}");
        assert!(cam_size_kb(&format!("{gb}G"), estimated_store_kb(small)).is_ok());
    }

    #[test]
    fn first_partition_names() {
        assert_eq!(first_partition("/dev/sda"), "/dev/sda1");
        assert_eq!(first_partition("/dev/nvme0n1"), "/dev/nvme0n1p1");
    }

    #[test]
    fn a_stale_settings_save_keeps_the_drive() {
        let current: sentryusb_config::SetupConfig =
            [("REMOVABLE_USB_DRIVE", "true"), ("USB_STORE_FS_UUID", "u"), ("USB_STORE_ID", "i"), ("CAM_SIZE", "40G")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into();
        let mut body = sentryusb_config::SetupConfig::from([("REMOVABLE_USB_DRIVE".to_string(), "false".to_string())]);
        keep_store_identity(&mut body, &current);
        assert_eq!(body["USB_STORE_FS_UUID"], "u");
        assert_eq!(body["USB_STORE_ID"], "i");
        // Said explicitly: taken.
        assert_eq!(body["REMOVABLE_USB_DRIVE"], "false");
        assert!(!body.contains_key("CAM_SIZE"));
        // Another drive's identity, from an older file or page: not taken.
        let mut body = sentryusb_config::SetupConfig::from(
            [("USB_STORE_FS_UUID", "old"), ("USB_STORE_ID", "")].map(|(k, v)| (k.to_string(), v.to_string())),
        );
        keep_store_identity(&mut body, &current);
        assert_eq!((body["USB_STORE_FS_UUID"].as_str(), body["USB_STORE_ID"].as_str()), ("u", "i"));
        // Nothing prepared here: an imported drive is taken.
        let mut body = sentryusb_config::SetupConfig::from([("USB_STORE_FS_UUID".to_string(), "old".to_string())]);
        keep_store_identity(&mut body, &Default::default());
        assert_eq!(body["USB_STORE_FS_UUID"], "old");
    }

    #[test]
    fn a_restored_backup_keeps_the_prepared_drive() {
        let current: sentryusb_config::SetupConfig = [
            ("REMOVABLE_USB_DRIVE", "true"),
            ("USB_CAM_SIZE", "1100G"),
            ("USB_STORE_FS_UUID", "u"),
            ("USB_STORE_ID", "i"),
            ("CAM_SIZE", "40G"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let restored = |text: &str| sentryusb_config::parse_text(&restored_config(text, &current).unwrap()).0;
        // Made before the drive was prepared.
        let c = restored("export CAM_SIZE=30G\n");
        assert_eq!((c["USB_STORE_FS_UUID"].as_str(), c["USB_STORE_ID"].as_str()), ("u", "i"));
        assert_eq!((c["REMOVABLE_USB_DRIVE"].as_str(), c["CAM_SIZE"].as_str()), ("true", "30G"));
        // Made with another drive and the mode off.
        let other = "export USB_STORE_FS_UUID=old\nexport USB_STORE_ID=old\nexport REMOVABLE_USB_DRIVE=false\n";
        let c = restored(other);
        assert_eq!((c["USB_STORE_FS_UUID"].as_str(), c["USB_STORE_ID"].as_str()), ("u", "i"));
        assert_eq!(c["REMOVABLE_USB_DRIVE"], "true");
        // A new SD card gets the backup's drive back.
        assert_eq!(restored_config(other, &Default::default()).unwrap(), other);
    }

    #[test]
    fn a_running_watcher_can_not_park_the_drive_again() {
        let dir = tempfile::tempdir().unwrap();
        let parked = dir.path().join("parked");
        // The watcher's last loop, just before it stops.
        forget_parked(|| std::fs::write(&parked, "").unwrap(), std::slice::from_ref(&parked));
        assert!(!parked.exists());
    }

    #[test]
    fn events_come_newest_first_with_numbers() {
        let log = "time\tevent\treason\tssd_temp_c\tcar_gap_ms\n10\tlost\tdisconnect\t61\t\n20\treturned\t\t\t4200\n";
        let e = parse_events(log, 10);
        assert_eq!(e[0], json!({"time": 20, "event": "returned", "car_gap_ms": 4200}));
        assert_eq!(e[1], json!({"time": 10, "event": "lost", "reason": "disconnect", "ssd_temp_c": 61}));
        assert_eq!(parse_events(log, 1).len(), 1);
        assert!(parse_events("", 10).is_empty());
    }

    #[test]
    fn the_confirmation_is_exact() {
        let req: PrepareRequest = serde_json::from_value(json!({
            "id": "usb-x", "serial": "S", "size_bytes": 5, "cam_size": "1100G", "confirm": "erase"
        }))
        .unwrap();
        assert_eq!(req.chosen.id, "usb-x");
        let answer = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(prepare(Json(req)));
        assert_eq!(answer.0, StatusCode::BAD_REQUEST);
    }
}
