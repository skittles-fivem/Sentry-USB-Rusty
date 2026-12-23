//! Disk image creation — replaces `create-backingfiles.sh`.
//!
//! Creates FAT32/exFAT disk images for cam, music, lightshow, and boombox
//! drives in /backingfiles/. Wraps & License Plates live as folders on the
//! cam drive — no dedicated partition.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::env::SetupEnv;
use crate::SetupEmitter;

pub(crate) const BACKINGFILES: &str = "/backingfiles";

/// Disk image spec.
struct DriveSpec {
    name: &'static str,
    label: &'static str,
    config_key: &'static str,
    default_fallback: &'static str,
}

const DRIVE_SPECS: &[DriveSpec] = &[
    DriveSpec { name: "cam", label: "CAM", config_key: "CAM_SIZE", default_fallback: "30G" },
    DriveSpec { name: "music", label: "MUSIC", config_key: "MUSIC_SIZE", default_fallback: "4G" },
    DriveSpec { name: "lightshow", label: "LIGHTSHOW", config_key: "LIGHTSHOW_SIZE", default_fallback: "1G" },
    DriveSpec { name: "boombox", label: "BOOMBOX", config_key: "BOOMBOX_SIZE", default_fallback: "100M" },
];

/// One-time cleanup for installs that previously had a dedicated wraps disk.
/// The 4 GB image is no longer used — Wraps & LicensePlate are now folders
/// on the cam drive. Reclaim the space on the next setup re-run.
fn purge_legacy_wraps_disk() {
    let _ = std::fs::remove_file(format!("{}/wraps_disk.bin", BACKINGFILES));
    let _ = std::fs::remove_file(format!("{}/wraps_disk.bin.opts", BACKINGFILES));
    let _ = std::fs::remove_dir("/mnt/wraps");
}

/// The number of a size: digits with at most one decimal point. Signs,
/// exponents, spaces, "inf" and "NaN" are refused (`f64::from_str` takes
/// them all, and a negative or NaN size would cast to 0, "no drive").
fn size_number(s: &str) -> Result<f64> {
    if !s.bytes().any(|b| b.is_ascii_digit()) || !s.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        bail!("not a size: {:?}", s);
    }
    Ok(s.parse()?)
}

/// Parse a human-readable size like "1T", "30G", "4G", "100M" into KB.
/// Units are powers of two (1T = 1024G) and case-insensitive; a number
/// may have decimals ("1.5T"); a bare number is bytes.
pub fn dehumanize(s: &str) -> Result<u64> {
    let s = s.trim().to_uppercase()
        .replace("TB", "T")
        .replace("GB", "G")
        .replace("MB", "M")
        .replace("KB", "K");

    if s == "0" || s.is_empty() {
        return Ok(0);
    }

    let kb_per_unit = match s.as_bytes()[s.len() - 1] {
        b'T' => Some(1024.0 * 1024.0 * 1024.0),
        b'G' => Some(1024.0 * 1024.0),
        b'M' => Some(1024.0),
        b'K' => Some(1.0),
        _ => None,
    };
    match kb_per_unit {
        Some(kb) => Ok((size_number(&s[..s.len() - 1])? * kb) as u64),
        // Assume bytes
        None => {
            let n: u64 = s.parse()?;
            Ok(n / 1024)
        }
    }
}

/// Capacity of /backingfiles in KB.
async fn backingfiles_total_kb() -> Result<u64> {
    let output = sentryusb_shell::run(
        "df", &["--output=size", "--block-size=1K", &format!("{}/", BACKINGFILES)],
    ).await?;
    Ok(output.lines().last().unwrap_or("0").trim().parse().unwrap_or(0))
}

const GIB_KB: u64 = 1024 * 1024;

/// The largest drive image: an exFAT/FAT image has an MBR partition table,
/// which can't address 2 TiB or more (2 TiB less 1 MiB, i.e. 2047G and a bit).
pub const MAX_IMAGE_KB: u64 = 2 * 1024 * GIB_KB - 1024;

/// From this dashcam size on, setup keeps [`snapshot_floor_kb`] free for
/// snapshots. Smaller drives are checked exactly as before.
pub const LARGE_CAM_KB: u64 = 512 * GIB_KB;

/// What the car rewrites in an hour with 24-hour recording: about 1 TB a
/// day is ~12 MB/s, ~42 GiB an hour.
pub const CAR_WRITE_GIB_PER_HOUR: u64 = 42;

/// Hourly snapshots the partition must have room for on top of the
/// runtime cleanup reserve: the newest is never released, one may be in
/// use (archive or viewer), and cleanup needs at least two it can release.
pub const SNAPSHOT_HOURS: u64 = 4;

/// Safety padding setup leaves unused: 10% of the partition, 2-10 GiB.
pub fn safety_padding_kb(total_kb: u64) -> u64 {
    (total_kb / 10).clamp(2 * GIB_KB, 10 * GIB_KB)
}

/// Space a dashcam drive of `cam_kb` needs kept free for snapshots on a
/// partition of `total_kb`: 0 below [`LARGE_CAM_KB`]; otherwise the
/// runtime cleanup reserve (10 GiB + 3%, as archiveloop's
/// freespacemanager) plus [`SNAPSHOT_HOURS`] hours of car writes.
pub fn snapshot_floor_kb(total_kb: u64, cam_kb: u64) -> u64 {
    if cam_kb < LARGE_CAM_KB {
        return 0;
    }
    sentryusb_gadget::space::default_reserve_bytes(total_kb.saturating_mul(1024)) / 1024
        + SNAPSHOT_HOURS * CAR_WRITE_GIB_PER_HOUR * GIB_KB
}

/// An image over [`MAX_IMAGE_KB`], explained, if there is one.
pub fn oversized_image(images: &[(&str, u64)]) -> Option<String> {
    images.iter().find(|(_, kb)| *kb > MAX_IMAGE_KB).map(|(name, kb)| format!(
        "The {} drive is {} GB, but an exFAT/FAT drive image uses an MBR partition \
         table and can't exceed 2 TB (2047G). Choose a smaller size.",
        name, kb / GIB_KB,
    ))
}

/// Whether setup keeps [`snapshot_floor_kb`] free for this dashcam drive:
/// only when it is made or grown. A large dashcam drive that stays as it is
/// (only another drive or the filesystem changes) is not judged again, so a
/// Pi that works today isn't refused an unrelated change.
fn cam_floor_applies(cam_kb: u64, existing_cam_kb: Option<u64>) -> bool {
    existing_cam_kb.is_none_or(|existing| cam_kb >= existing + 10240)
}

/// Size in KB of an existing drive image, `None` when there is none.
pub fn existing_image_kb(file: &Path) -> Option<u64> {
    std::fs::metadata(file).ok().filter(|m| m.is_file()).map(|m| m.len() / 1024)
}

/// Why images of these sizes (name, KB) can't be made on a partition of
/// `total_kb`, or `None` when they fit. Images are sparse, so this is
/// checked against capacity, not current free space. `existing_cam_kb` is
/// the dashcam image there now (see [`cam_floor_applies`]). Shared by setup
/// and the wizard's pre-flight so both give the same answer.
pub fn space_shortfall(total_kb: u64, images: &[(&str, u64)], existing_cam_kb: Option<u64>) -> Option<String> {
    if let Some(problem) = oversized_image(images) {
        return Some(problem);
    }
    let requested: u64 = images.iter().map(|(_, kb)| kb).sum();
    let cam_kb = images.iter().find(|(name, _)| *name == "cam").map_or(0, |(_, kb)| *kb);
    let floor = if cam_floor_applies(cam_kb, existing_cam_kb) { snapshot_floor_kb(total_kb, cam_kb) } else { 0 };
    let available = total_kb.saturating_sub(safety_padding_kb(total_kb));
    if requested.saturating_add(floor) <= available {
        return None;
    }
    let gb = |kb: u64| kb.div_ceil(GIB_KB);
    if floor == 0 {
        return Some(format!(
            "Disk images need {} GB but backingfiles has only {} GB \
             (after safety reserve). Choose smaller drive sizes or a larger data drive.",
            gb(requested), available / GIB_KB,
        ));
    }
    Some(format!(
        "Disk images need {} GB, and a dashcam drive this large also needs {} GB kept \
         free for snapshots: with 24-hour recording the car rewrites about 1 TB a day \
         (~{} GB an hour), and the Pi needs room for about {} hourly snapshots on top of \
         its automatic cleanup reserve (10 GB + 3%), so the car's writes never run out \
         of space. This partition has {} GB (after safety reserve). Choose a smaller \
         dashcam size or a larger data drive.",
        gb(requested), gb(floor), CAR_WRITE_GIB_PER_HOUR, SNAPSHOT_HOURS, available / GIB_KB,
    ))
}

/// Removable-drive mode: why a store's images (total `images_kb`) leave no
/// room for the runtime cleanup reserve (10 GiB + 3%) on a filesystem of
/// `total_kb`, or `None` when they fit. Used for the SD fallback (`CAM_SIZE`
/// plus the media images) and for `USB_CAM_SIZE` on the SSD at prepare time.
pub fn store_reserve_problem(store: &str, total_kb: u64, images_kb: u64) -> Option<String> {
    let reserve_kb = sentryusb_gadget::space::default_reserve_bytes(total_kb.saturating_mul(1024)) / 1024;
    if images_kb.saturating_add(reserve_kb) <= total_kb {
        return None;
    }
    let gb = |kb: u64| kb.div_ceil(GIB_KB);
    Some(format!(
        "The {store} drive images need {} GB plus {} GB kept free for snapshots and cleanup, \
         but the {store} store has only {} GB. Choose a smaller size.",
        gb(images_kb), gb(reserve_kb), total_kb / GIB_KB,
    ))
}

/// Removable-drive mode never recreates an existing SD car drive because
/// `CAM_SIZE` asks for another size: the request becomes the size it has, so
/// the fallback drive and its footage stay (resizing it is a deliberate
/// action of its own). Returns the kept size in KB when it changed anything.
fn keep_existing_cam_size(images: &mut [RequestedImage], removable: bool) -> Option<u64> {
    if !removable {
        return None;
    }
    let (_, _, kb, file) = images.iter_mut().find(|(name, _, _, _)| *name == "cam")?;
    let existing = existing_image_kb(file)?;
    if image_matches(file, *kb, None) {
        return None;
    }
    *kb = existing;
    Some(existing)
}

/// `kb` as a size setting the web can show (whole GB, else MB).
pub(crate) fn size_setting(kb: u64) -> String {
    if kb >= GIB_KB && kb.is_multiple_of(GIB_KB) { format!("{}G", kb / GIB_KB) } else { format!("{}M", kb / 1024) }
}

/// Save the kept size as `CAM_SIZE`: the setting and the drive must agree, or
/// a setup after the mode is turned off would recreate the drive for it.
fn save_kept_cam_size(config_path: &str, kb: u64) -> Result<()> {
    let (mut active, _) = sentryusb_config::parse_file(config_path)?;
    active.insert("CAM_SIZE".into(), size_setting(kb));
    sentryusb_config::write_file(config_path, &active)
}

/// The filesystem inside a drive image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FsType {
    Fat32,
    Exfat,
}

impl FsType {
    fn from_use_exfat(use_exfat: bool) -> Self {
        if use_exfat { FsType::Exfat } else { FsType::Fat32 }
    }

    fn name(self) -> &'static str {
        match self {
            FsType::Fat32 => "FAT32",
            FsType::Exfat => "exFAT",
        }
    }
}

/// The filesystem a boot sector announces: exFAT carries its name at
/// offset 3, FAT32 at offset 82.
fn boot_sector_fs(sector: &[u8; 512]) -> Option<FsType> {
    if &sector[3..11] == b"EXFAT   " {
        Some(FsType::Exfat)
    } else if &sector[82..90] == b"FAT32   " {
        Some(FsType::Fat32)
    } else {
        None
    }
}

/// Read the filesystem type out of an existing drive image, `None` when it
/// can't be told. `create_drive` has `sfdisk` write an MBR with a single
/// partition and formats that partition, so the type is in the first sector
/// of the first MBR partition (512-byte sectors, as `sfdisk` uses for a
/// regular file). Read from the image itself rather than a remembered
/// setting, so it is right for images made by any earlier version.
fn image_fs_type(file: &Path) -> Option<FsType> {
    let mut image = std::fs::File::open(file).ok()?;
    let mut sector = [0u8; 512];
    image.read_exact(&mut sector).ok()?;
    // An image formatted without a partition table.
    if let Some(fs) = boot_sector_fs(&sector) {
        return Some(fs);
    }
    if sector[510..512] != [0x55, 0xAA] {
        return None;
    }
    let entry = sector[446..510].as_chunks::<16>().0.iter().find(|entry| entry[4] != 0)?;
    let start_lba = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as u64;
    if start_lba == 0 {
        return None;
    }
    image.seek(SeekFrom::Start(start_lba * 512)).ok()?;
    image.read_exact(&mut sector).ok()?;
    boot_sector_fs(&sector)
}

pub const FILESYSTEM_CHANGE_MARKER: &str = "/mutable/sentryusb-filesystem-change";

const FILESYSTEM_CHANGE_LOCK: &str = "/run/sentryusb-filesystem-change.lock";

pub struct FilesystemChangeLock {
    _file: std::fs::File,
}

pub fn lock_filesystem_change() -> std::io::Result<FilesystemChangeLock> {
    if std::env::var_os("SENTRYUSB_CONFIG_PATH").is_some_and(|v| !v.is_empty()) {
        lock_filesystem_change_at(&std::env::temp_dir().join("sentryusb-filesystem-change.lock"))
    } else {
        lock_filesystem_change_at(Path::new(FILESYSTEM_CHANGE_LOCK))
    }
}

fn lock_filesystem_change_at(path: &Path) -> std::io::Result<FilesystemChangeLock> {
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    file.lock()?;
    Ok(FilesystemChangeLock { _file: file })
}

fn is_own_filesystem(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(dir), dir.parent().map(std::fs::metadata)) {
        (Ok(dir), Some(Ok(parent))) => dir.dev() != parent.dev(),
        _ => false,
    }
}

pub fn exfat_setting(value: Option<&str>) -> bool {
    value == Some("true")
}

fn saved_exfat_setting() -> Option<bool> {
    sentryusb_config::parse_file(sentryusb_config::find_config_path())
        .ok()
        .map(|(active, _)| exfat_setting(active.get("USE_EXFAT").map(String::as_str)))
}

pub struct FilesystemChangeRecord {
    marker: PathBuf,
    previous: Option<String>,
}

impl FilesystemChangeRecord {
    pub fn undo(self) {
        let _ = match self.previous {
            Some(previous) => std::fs::write(&self.marker, previous),
            None => std::fs::remove_file(&self.marker),
        };
    }
}

/// Call with `lock_filesystem_change` held, before the config is written.
pub fn record_filesystem_change(
    before: Option<&str>,
    after: Option<&str>,
    setup_finished: bool,
) -> std::io::Result<Option<FilesystemChangeRecord>> {
    let marker = Path::new(FILESYSTEM_CHANGE_MARKER);
    if setup_finished
        && exfat_change(before, after).is_some()
        && !marker.parent().is_some_and(is_own_filesystem)
    {
        return Err(std::io::Error::other("/mutable is not mounted"));
    }
    record_filesystem_change_at(marker, before, after, setup_finished)
}

/// `None` unless the save sets USE_EXFAT to the other value.
fn exfat_change(before: Option<&str>, after: Option<&str>) -> Option<bool> {
    let after = exfat_setting(Some(after.filter(|value| !value.trim().is_empty())?));
    (exfat_setting(before) != after).then_some(after)
}

fn record_filesystem_change_at(
    marker: &Path,
    before: Option<&str>,
    after: Option<&str>,
    setup_finished: bool,
) -> std::io::Result<Option<FilesystemChangeRecord>> {
    if !setup_finished && !marker.parent().is_some_and(Path::is_dir) {
        return Ok(None);
    }
    let previous = std::fs::read_to_string(marker).ok();
    let stale = previous
        .as_deref()
        .is_some_and(|recorded| !change_is_to(Some(recorded), exfat_setting(before)));
    match exfat_change(before, after) {
        Some(after) => std::fs::write(marker, if after { "true" } else { "false" })?,
        None if stale => std::fs::remove_file(marker)?,
        None => return Ok(None),
    }
    Ok(Some(FilesystemChangeRecord { marker: marker.to_path_buf(), previous }))
}

fn filesystem_change_pending_at(marker: &Path, use_exfat: bool) -> bool {
    change_is_to(std::fs::read_to_string(marker).ok().as_deref(), use_exfat)
}

fn change_is_to(recorded: Option<&str>, use_exfat: bool) -> bool {
    match recorded.map(str::trim) {
        Some("true") => use_exfat,
        Some("false") => !use_exfat,
        _ => false,
    }
}

fn finish_filesystem_change(marker: &Path, read: Option<&str>, acted: bool, saved: Option<bool>) {
    let Some(read) = read else { return };
    if std::fs::read_to_string(marker).ok().as_deref() != Some(read) {
        return;
    }
    let waiting = !acted && saved.is_some_and(|saved| change_is_to(Some(read), saved));
    if !waiting {
        let _ = std::fs::remove_file(marker);
    }
}

async fn finish_filesystem_change_locked(read: Option<String>, acted: bool) {
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(_lock) = lock_filesystem_change() {
            let marker = Path::new(FILESYSTEM_CHANGE_MARKER);
            finish_filesystem_change(marker, read.as_deref(), acted, saved_exfat_setting());
        }
    })
    .await;
}

fn filesystem_change_after_save_at(marker: &Path, saved: Option<bool>, requested: &str) -> bool {
    let use_exfat = exfat_setting(Some(requested));
    match saved {
        Some(saved) if saved != use_exfat => !requested.trim().is_empty(),
        _ => filesystem_change_pending_at(marker, use_exfat),
    }
}

/// Check if an existing image file matches the requested size (within 10MB)
/// and holds the wanted filesystem (if any). An image whose filesystem can't be read
/// counts as matching: it is never recreated on a guess.
fn image_matches(file: &Path, requested_kb: u64, wanted: Option<FsType>) -> bool {
    if requested_kb == 0 {
        return !file.exists();
    }
    let Ok(meta) = std::fs::metadata(file) else {
        return false;
    };
    let current_kb = meta.len() / 1024;
    let diff = (current_kb as i64 - requested_kb as i64).unsigned_abs();
    if diff >= 10240 {
        return false;
    }
    wanted.is_none_or(|wanted| image_fs_type(file).is_none_or(|found| found == wanted))
}

/// A drive image setup has been asked for: name, label, size in KB, file.
type RequestedImage = (&'static str, &'static str, u64, PathBuf);

/// The image each `*_SIZE` setting asks for. `requested` returns the value
/// of a setting, empty when unset.
fn requested_images(dir: &Path, requested: impl Fn(&str) -> String) -> Result<Vec<RequestedImage>> {
    DRIVE_SPECS
        .iter()
        .map(|spec| {
            let raw = requested(spec.config_key);
            let size_kb = if raw.contains('%') {
                dehumanize(spec.default_fallback)?
            } else {
                dehumanize(&raw).with_context(|| format!(
                    "{} \"{}\" is not a size: use a number with T, G or M (for example 1100G or 1.2T)",
                    spec.config_key, raw.trim(),
                ))?
            };
            Ok((spec.name, spec.label, size_kb, dir.join(format!("{}_disk.bin", spec.name))))
        })
        .collect()
}

fn all_images_match(images: &[RequestedImage], wanted: Option<FsType>) -> bool {
    images.iter().all(|(_, _, size_kb, file)| image_matches(file, *size_kb, wanted))
}

/// Whether the kernel can mount exFAT. Without it setup makes FAT32 images
/// whatever `USE_EXFAT` says.
async fn exfat_kernel_support() -> bool {
    sentryusb_shell::run(
        "bash", &["-c", "grep -q exfat /proc/filesystems || modprobe -n exfat"],
    ).await.is_ok()
}

/// The filesystem setup would give every drive with this `USE_EXFAT`; `None`
/// while the setting is not being changed.
async fn wanted_filesystem(requested_exfat: &str) -> Option<FsType> {
    if !filesystem_change_after_save_at(Path::new(FILESYSTEM_CHANGE_MARKER), saved_exfat_setting(), requested_exfat) {
        return None;
    }
    Some(FsType::from_use_exfat(exfat_setting(Some(requested_exfat)) && exfat_kernel_support().await))
}

/// Whether setup will leave the disk images alone: every requested image
/// already exists at its requested size (and filesystem, if `USE_EXFAT` changes), and
/// no legacy wraps disk is waiting to be removed. `create_disk_images` skips
/// all its work on the same test, so a caller can tell beforehand that the
/// images need no free space. `requested` returns the value of a setting
/// (`*_SIZE`, `USE_EXFAT`), empty when unset.
pub async fn images_already_match(requested: impl Fn(&str) -> String) -> bool {
    let wanted = wanted_filesystem(&requested("USE_EXFAT")).await;
    images_already_match_in(Path::new(BACKINGFILES), requested, wanted)
}

/// The wizard pre-flight's view of the requested images.
pub struct PreflightImages {
    /// Each image's name and size in KB.
    pub images: Vec<(&'static str, u64)>,
    /// KB of the images setup would (re)create, i.e. those that don't
    /// already exist at that size and filesystem.
    pub new_kb: u64,
    /// The dashcam image there now, in KB.
    pub existing_cam_kb: Option<u64>,
}

/// The wizard pre-flight's view of the requested images. Errors when a
/// size can't be read, naming the setting.
pub async fn preflight_images(requested: impl Fn(&str) -> String) -> Result<PreflightImages> {
    let wanted = wanted_filesystem(&requested("USE_EXFAT")).await;
    let images = requested_images(Path::new(BACKINGFILES), requested)?;
    let (named, new_kb) = split_new_images(&images, wanted);
    let existing_cam_kb = existing_image_kb(&Path::new(BACKINGFILES).join("cam_disk.bin"));
    Ok(PreflightImages { images: named, new_kb, existing_cam_kb })
}

fn split_new_images(images: &[RequestedImage], wanted: Option<FsType>) -> (Vec<(&'static str, u64)>, u64) {
    let named = images.iter().map(|(name, _, kb, _)| (*name, *kb)).collect();
    let new_kb = images
        .iter()
        .filter(|(_, _, kb, file)| !image_matches(file, *kb, wanted))
        .map(|(_, _, kb, _)| kb)
        .sum();
    (named, new_kb)
}

/// A drive image setup would delete or make anew, with what is on it.
pub(crate) struct ImageLoss {
    /// The setting for its size.
    pub key: &'static str,
    pub from_kb: u64,
    /// 0 when the drive is removed.
    pub to_kb: u64,
    /// The filesystem it has and the one it gets, when only that differs.
    pub filesystem: Option<(&'static str, &'static str)>,
}

/// The images in `dir` that [`create_disk_images`] would lose with these
/// settings, by the same tests it makes itself.
pub(crate) async fn images_lost(dir: &Path, requested: impl Fn(&str) -> String, removable: bool) -> Result<Vec<ImageLoss>> {
    let wanted = wanted_filesystem(&requested("USE_EXFAT")).await;
    let mut images = requested_images(dir, &requested)?;
    keep_existing_cam_size(&mut images, removable);
    Ok(images
        .iter()
        .zip(DRIVE_SPECS)
        .filter(|((_, _, kb, file), _)| file.exists() && !image_matches(file, *kb, wanted))
        .map(|((_, _, to_kb, file), spec)| ImageLoss {
            key: spec.config_key,
            from_kb: std::fs::metadata(file).map_or(0, |m| m.len() / 1024),
            to_kb: *to_kb,
            filesystem: wanted
                .filter(|_| image_matches(file, *to_kb, None))
                .zip(image_fs_type(file))
                .map(|(wanted, found)| (found.name(), wanted.name())),
        })
        .collect())
}

fn images_already_match_in(dir: &Path, requested: impl Fn(&str) -> String, wanted: Option<FsType>) -> bool {
    if dir.join("wraps_disk.bin").exists() {
        return false;
    }
    // An unreadable size is left for the real check to report.
    requested_images(dir, requested).is_ok_and(|images| all_images_match(&images, wanted))
}

/// Create a single drive image file with a partition table and filesystem.
async fn create_drive(
    name: &str,
    label: &str,
    size_kb: u64,
    use_exfat: bool,
    emitter: &SetupEmitter,
) -> Result<()> {
    create_drive_in(Path::new(BACKINGFILES), name, label, size_kb, use_exfat, emitter).await
}

/// How long one step of making a drive image may take. A USB drive that the
/// kernel resets answers again only after 30 s.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(300);

async fn image_cmd(name: &str, args: &[&str]) -> Result<String> {
    sentryusb_shell::run_with_timeout(IMAGE_TIMEOUT, name, args).await
}

/// [`create_drive`] in another store directory (the removable USB store's
/// `/backingfiles-usb`).
pub async fn create_drive_in(
    dir: &Path,
    name: &str,
    label: &str,
    size_kb: u64,
    use_exfat: bool,
    emitter: &SetupEmitter,
) -> Result<()> {
    let filename = format!("{}/{}_disk.bin", dir.display(), name);
    let mountpoint = format!("/mnt/{}", name);

    if size_kb == 0 {
        let _ = std::fs::remove_file(&filename);
        let _ = std::fs::remove_file(format!("{}.opts", filename));
        let _ = std::fs::remove_dir(&mountpoint);
        return Ok(());
    }

    emitter.progress(&format!("Allocating {}K for {}...", size_kb, filename));
    let _ = std::fs::remove_file(&filename);
    // The autofs mount-option cache describes the old image's partition
    // layout and filesystem. archiveloop keeps a cache whose image is not
    // newer than it, so drop it here rather than rely on mtimes alone (a
    // clock stepped back can make a recreated image look older).
    let _ = std::fs::remove_file(format!("{}.opts", filename));
    image_cmd("truncate", &["--size", &format!("{}K", size_kb), &filename]).await
        .context("truncate failed")?;

    // Create partition table
    let sfdisk_type = if use_exfat { "type=7" } else { "type=c" };
    image_cmd(
        "bash", &["-c", &format!("echo '{}' | sfdisk '{}'", sfdisk_type, filename)],
    ).await.context("sfdisk failed on disk image")?;

    // Find partition offset
    let offset = get_partition_offset(&filename).await?;

    // Set up loop device
    let loopdev = image_cmd(
        "losetup", &["-f", "--show", "-o", &offset.to_string(), &filename],
    ).await.context("losetup failed")?.trim().to_string();

    let _ = image_cmd("udevadm", &["settle", "--timeout=5"]).await;

    // Format
    emitter.progress(&format!("Creating filesystem with label '{}'", label));
    let format_result = if use_exfat {
        image_cmd("mkfs.exfat", &[&loopdev, "-L", label]).await
    } else {
        image_cmd("mkfs.vfat", &[&loopdev, "-F", "32", "-n", label]).await
    };

    let _ = image_cmd("losetup", &["-d", &loopdev]).await;
    format_result.context("filesystem creation failed")?;

    let _ = std::fs::create_dir_all(&mountpoint);
    emitter.progress(&format!("Drive image {} ready.", filename));
    Ok(())
}

/// Get the byte offset of the first partition in a disk image.
async fn get_partition_offset(filename: &str) -> Result<u64> {
    let bytes_out = image_cmd(
        "bash", &["-c", &format!("sfdisk -l -o Size -q --bytes '{}' | tail -1", filename)],
    ).await?;
    let size_in_bytes: u64 = bytes_out.trim().parse().context("parse size")?;

    let sectors_out = image_cmd(
        "bash", &["-c", &format!("sfdisk -l -o Sectors -q '{}' | tail -1", filename)],
    ).await?;
    let size_in_sectors: u64 = sectors_out.trim().parse().context("parse sectors")?;

    let sector_size = size_in_bytes / size_in_sectors;

    let start_out = image_cmd(
        "bash", &["-c", &format!("sfdisk -l -o Start -q '{}' | tail -1", filename)],
    ).await?;
    let start_sector: u64 = start_out.trim().parse().context("parse start")?;

    Ok(start_sector * sector_size)
}

/// Release all loop devices and unmount all drive image mount points.
async fn release_all_images() {
    let _ = sentryusb_shell::run("bash", &["-c", "killall archiveloop 2>/dev/null"]).await;
    // Use the usb_gadget crate to disable
    let _ = sentryusb_gadget::disable();
    // /mnt/wraps stays in the list to drain any leftover mount from a
    // pre-migration install before purge_legacy_wraps_disk runs.
    for mount in &["/mnt/cam", "/mnt/music", "/mnt/lightshow", "/mnt/boombox", "/mnt/wraps"] {
        let _ = sentryusb_shell::run("umount", &["-d", mount]).await;
    }
    let _ = sentryusb_shell::run(
        "bash", &["-c", "umount -d /backingfiles/snapshots/snap*/mnt 2>/dev/null"],
    ).await;
}

/// Ensure exfat tools are available if needed.
pub async fn ensure_exfat_tools(use_exfat: bool, emitter: &SetupEmitter) -> Result<bool> {
    if !use_exfat {
        return Ok(false);
    }

    if !exfat_kernel_support().await {
        // Surface to the wizard log — a silent fallback would let the
        // user think they got an exFAT cam disk when they actually
        // got FAT32 (and FAT32's 4 GB per-file cap silently truncates
        // long Tesla clips).
        emitter.progress("WARNING: kernel does not support ExFAT — falling back to FAT32");
        return Ok(false);
    }

    // Install exfatprogs if needed
    if sentryusb_shell::run("which", &["mkfs.exfat"]).await.is_err() {
        if crate::apt::apt_install(
            |m| emitter.progress(m),
            &["exfatprogs"],
            Duration::from_secs(600),
        ).await.is_err() {
            emitter.progress("WARNING: could not install exfatprogs — falling back to FAT32");
            return Ok(false);
        }
    }

    Ok(true)
}

/// A warning for a 24-hour-size dashcam drive (1000 GB or more) that will
/// be FAT32: Tesla asks for exFAT on drives this large.
fn large_fat32_warning(cam_kb: u64, fs: FsType) -> Option<String> {
    (fs == FsType::Fat32 && cam_kb >= 1000 * GIB_KB).then(|| format!(
        "WARNING: the {} GB dashcam drive will be FAT32, not exFAT. For 24-hour recording on a drive \
         of 1 TB or more the car needs exFAT: turn on \"Use ExFAT filesystem\" (USE_EXFAT=true). If it \
         is on, this Pi could not make exFAT (see the warning above).",
        cam_kb / GIB_KB,
    ))
}

/// Ensure dosfstools is available.
async fn ensure_vfat_tools(emitter: &SetupEmitter) -> Result<()> {
    if sentryusb_shell::run("which", &["mkfs.vfat"]).await.is_err() {
        crate::apt::apt_install(
            |m| emitter.progress(m),
            &["dosfstools"],
            Duration::from_secs(600),
        ).await.context("failed to install dosfstools")?;
    }
    Ok(())
}

/// Create all disk images based on config settings. Returns true if any work was performed.
pub async fn create_disk_images(env: &SetupEnv, emitter: &SetupEmitter) -> Result<bool> {
    let use_exfat_cfg = env.get_bool("USE_EXFAT", false);

    // Calculate requested sizes first (before any heavy work) so we can
    // short-circuit when everything already matches.
    let mut sizes = requested_images(Path::new(BACKINGFILES), |key| env.get(key, "0"))?;
    let removable = sentryusb_config::stores::removable_mode(&env.config);
    if let Some(kept) = keep_existing_cam_size(&mut sizes, removable) {
        emitter.progress(&format!(
            "Removable USB drive mode: keeping the SD fallback car drive at its size ({} GB); \
             CAM_SIZE is not applied to an existing drive and is set back to this size.",
            kept.div_ceil(GIB_KB),
        ));
        save_kept_cam_size(sentryusb_config::find_config_path(), kept)
            .context("could not save the SD car drive's real size as CAM_SIZE")?;
    }

    // Reclaim the 4 GB the dedicated wraps disk used to occupy. Runs before
    // the all-match early exit so a pre-migration install gets cleaned up
    // even when the user hasn't changed any sizes.
    let legacy_wraps_path = format!("{}/wraps_disk.bin", BACKINGFILES);
    let legacy_wraps = Path::new(&legacy_wraps_path).exists();
    if legacy_wraps {
        emitter.progress("Removing legacy wraps disk image — using cam drive folders now...");
        let _ = sentryusb_shell::run("umount", &["-d", "/mnt/wraps"]).await;
        purge_legacy_wraps_disk();
    }

    // Without kernel exFAT the images are made FAT32, so a FAT32 image is
    // what this setting gives here and is not recreated on every run.
    let marker = Path::new(FILESYSTEM_CHANGE_MARKER);
    let recorded = std::fs::read_to_string(marker).ok();
    let reformat = change_is_to(recorded.as_deref(), use_exfat_cfg);
    let wanted_cfg = FsType::from_use_exfat(use_exfat_cfg && exfat_kernel_support().await);
    if all_images_match(&sizes, reformat.then_some(wanted_cfg)) && !legacy_wraps {
        for (name, _, _, filename) in &sizes {
            if let Some(found) = image_fs_type(filename).filter(|found| *found != wanted_cfg) {
                emitter.progress(&filesystem_note(name, found, wanted_cfg, false));
            }
        }
        finish_filesystem_change_locked(recorded, reformat).await;
        return Ok(false);
    }

    emitter.begin_phase("disk_images", "Disk images");
    emitter.progress("Creating disk images...");

    let use_exfat = ensure_exfat_tools(use_exfat_cfg, emitter).await?;
    ensure_vfat_tools(emitter).await?;

    // What the images will really be formatted as. When the exFAT tools
    // could not be installed either, FAT32 images are already what this run
    // would make.
    let wanted = FsType::from_use_exfat(use_exfat);
    let cam_kb = sizes.iter().find(|(name, _, _, _)| *name == "cam").map_or(0, |(_, _, kb, _)| *kb);
    if let Some(warning) = large_fat32_warning(cam_kb, wanted) {
        emitter.progress(&warning);
    }
    if reformat && wanted != wanted_cfg && all_images_match(&sizes, Some(wanted)) && !legacy_wraps {
        emitter.progress("Drive images kept as FAT32.");
        finish_filesystem_change_locked(recorded, true).await;
        return Ok(false);
    }

    let fs_rule = reformat.then_some(wanted);
    for (name, _, size_kb, filename) in &sizes {
        if *size_kb == 0 || !filename.exists() {
            continue;
        }
        match image_fs_type(filename) {
            None => emitter.progress(&format!(
                "WARNING: could not read the filesystem type of the {} drive image — keeping it as it is",
                name,
            )),
            Some(found) if found != wanted => emitter.progress(&filesystem_note(
                name, found, wanted, !image_matches(filename, *size_kb, fs_rule),
            )),
            Some(_) => {}
        }
    }

    // Space check. teslausb auto-shrinks because it has no UI to ask
    // the user; we have a UI, so we reject explicitly with a clear
    // breakdown, before anything is released or deleted. The wizard
    // pre-flight runs the same check before submit, and the shell setup
    // (create-backingfiles.sh) refuses the same way. Never auto-delete
    // snapshots as a side effect of a settings change.
    let total_kb = backingfiles_total_kb().await.unwrap_or(0);
    let named: Vec<(&str, u64)> = sizes.iter().map(|(name, _, kb, _)| (*name, *kb)).collect();
    let existing_cam_kb = existing_image_kb(&Path::new(BACKINGFILES).join("cam_disk.bin"));
    if let Some(problem) = space_shortfall(total_kb, &named, existing_cam_kb) {
        bail!("{}", problem);
    }
    if removable {
        let images_kb: u64 = named.iter().map(|(_, kb)| kb).sum();
        if let Some(problem) = store_reserve_problem("SD", total_kb, images_kb) {
            bail!("{}", problem);
        }
    }

    // Release everything that might be using the images
    release_all_images().await;

    // Create/update each drive
    for (name, label, size_kb, filename) in &sizes {
        if image_matches(filename, *size_kb, fs_rule) {
            continue;
        }
        emitter.progress(&format!("Recreating {} drive ({}K)...", name, size_kb));
        create_drive(name, label, *size_kb, use_exfat, emitter).await?;
    }

    finish_filesystem_change_locked(recorded, reformat).await;
    emitter.progress("Disk image creation complete.");
    Ok(true)
}

fn filesystem_note(name: &str, found: FsType, wanted: FsType, recreated: bool) -> String {
    if recreated {
        format!("Filesystem type of the {} drive changes from {} to {}.", name, found.name(), wanted.name())
    } else {
        format!(
            "The {} drive stays {}: USE_EXFAT asks for {} but was not changed, so its footage is kept.",
            name, found.name(), wanted.name(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn image(dir: &Path, name: &str, mib: u64) {
        std::fs::File::create(dir.join(name)).unwrap().set_len(mib * 1024 * 1024).unwrap();
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sentryusb-images-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn boot_sector(fs: FsType) -> [u8; 512] {
        let mut sector = [0u8; 512];
        match fs {
            FsType::Exfat => sector[3..11].copy_from_slice(b"EXFAT   "),
            FsType::Fat32 => {
                sector[3..11].copy_from_slice(b"mkfs.fat");
                sector[82..90].copy_from_slice(b"FAT32   ");
            }
        }
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    /// An image laid out as `create_drive` leaves it: an MBR whose one
    /// partition starts at sector 2048, and that partition's boot sector.
    /// `fs: None` leaves the partition blank.
    fn formatted(dir: &Path, name: &str, mib: u64, fs: Option<FsType>) {
        let mut file = std::fs::File::create(dir.join(name)).unwrap();
        file.set_len(mib * 1024 * 1024).unwrap();
        let mut mbr = [0u8; 512];
        mbr[446 + 4] = if fs == Some(FsType::Exfat) { 0x07 } else { 0x0c };
        mbr[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
        mbr[446 + 12..446 + 16].copy_from_slice(&((mib * 2048 - 2048) as u32).to_le_bytes());
        mbr[510..512].copy_from_slice(&[0x55, 0xAA]);
        file.write_all(&mbr).unwrap();
        if let Some(fs) = fs {
            file.seek(SeekFrom::Start(2048 * 512)).unwrap();
            file.write_all(&boot_sector(fs)).unwrap();
        }
    }

    fn cam(size: &'static str) -> impl Fn(&str) -> String {
        move |key: &str| if key == "CAM_SIZE" { size.to_string() } else { String::new() }
    }

    #[test]
    fn removable_mode_never_recreates_the_sd_car_drive_for_a_new_size() {
        let dir = scratch("keep-cam");
        image(&dir, "cam_disk.bin", 64);
        let mut sizes = requested_images(&dir, |k| if k == "CAM_SIZE" { "1100G".into() } else { "0".into() }).unwrap();
        // Not removable: today's behaviour (the image would be recreated).
        assert_eq!(keep_existing_cam_size(&mut sizes.clone(), false), None);
        // Removable: the request becomes the size the image has.
        assert_eq!(keep_existing_cam_size(&mut sizes, true), Some(64 * 1024));
        assert!(all_images_match(&sizes, None));
        // The setting is put right with it, so that with the mode off again
        // the next setup finds nothing to recreate.
        let conf = dir.join("sentryusb.conf");
        std::fs::write(&conf, "export CAM_SIZE=1100G\nexport USE_EXFAT=true\n").unwrap();
        save_kept_cam_size(conf.to_str().unwrap(), 64 * 1024).unwrap();
        let (saved, _) = sentryusb_config::parse_file(conf.to_str().unwrap()).unwrap();
        assert_eq!(saved["USE_EXFAT"], "true");
        let after = requested_images(&dir, |k| if k == "CAM_SIZE" { saved["CAM_SIZE"].clone() } else { "0".into() }).unwrap();
        assert_eq!(keep_existing_cam_size(&mut after.clone(), false), None);
        assert!(all_images_match(&after, None));
        assert_eq!((size_setting(40 * GIB_KB), size_setting(GIB_KB / 2)), ("40G".into(), "512M".into()));
        // No image yet: nothing to keep, it is made as requested.
        std::fs::remove_file(dir.join("cam_disk.bin")).unwrap();
        let mut fresh = requested_images(&dir, |k| if k == "CAM_SIZE" { "1G".into() } else { "0".into() }).unwrap();
        assert_eq!(keep_existing_cam_size(&mut fresh, true), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_fallback_size_check_keeps_the_reserve() {
        let gib = 1024 * 1024;
        // 400 GiB store: reserve is 10 GiB + ~12 GiB.
        assert!(store_reserve_problem("SD", 400 * gib, 40 * gib).is_none());
        assert!(store_reserve_problem("SD", 400 * gib, 380 * gib).is_some_and(|m| m.contains("SD")));
        // 1.8 TiB SSD with a 1100 GiB image fits; 1800 GiB does not.
        assert!(store_reserve_problem("USB", 1863 * gib, 1100 * gib).is_none());
        assert!(store_reserve_problem("USB", 1863 * gib, 1850 * gib).is_some());
    }

    #[test]
    fn existing_images_at_the_requested_sizes_need_no_work() {
        let dir = scratch("sizes");
        image(&dir, "cam_disk.bin", 64);
        let fat = Some(FsType::Fat32);

        // A full drive is fine when the image is already there at that size.
        assert!(images_already_match_in(&dir, cam("64M"), fat));
        assert!(images_already_match_in(&dir, cam("64MB"), fat));
        // A different size means the image would be recreated.
        assert!(!images_already_match_in(&dir, cam("128M"), fat));
        // So does asking for an image that doesn't exist yet,
        assert!(!images_already_match_in(&dir, |key| if key == "MUSIC_SIZE" { "4G".into() } else { "64M".into() }, fat));
        // or having one that is no longer wanted.
        image(&dir, "music_disk.bin", 16);
        assert!(!images_already_match_in(&dir, cam("64M"), fat));
        std::fs::remove_file(dir.join("music_disk.bin")).unwrap();
        // A size that can't be read is left for the real check.
        assert!(!images_already_match_in(&dir, cam("lots"), fat));
        // The legacy wraps disk still has to be removed.
        image(&dir, "wraps_disk.bin", 1);
        assert!(!images_already_match_in(&dir, cam("64M"), fat));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_filesystem_type_is_read_from_the_image() {
        let dir = scratch("detect");
        formatted(&dir, "exfat.bin", 4, Some(FsType::Exfat));
        formatted(&dir, "fat32.bin", 4, Some(FsType::Fat32));
        formatted(&dir, "blank.bin", 4, None);
        image(&dir, "zeros.bin", 4);
        std::fs::write(dir.join("short.bin"), [0u8; 100]).unwrap();
        // A partition table that points past the end of the file.
        let mut mbr = [0u8; 512];
        mbr[446 + 4] = 0x07;
        mbr[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
        mbr[510..512].copy_from_slice(&[0x55, 0xAA]);
        std::fs::write(dir.join("truncated.bin"), mbr).unwrap();
        // Formatted with no partition table at all.
        std::fs::write(dir.join("bare.bin"), boot_sector(FsType::Fat32)).unwrap();

        assert_eq!(image_fs_type(&dir.join("exfat.bin")), Some(FsType::Exfat));
        assert_eq!(image_fs_type(&dir.join("fat32.bin")), Some(FsType::Fat32));
        assert_eq!(image_fs_type(&dir.join("bare.bin")), Some(FsType::Fat32));
        for unreadable in ["blank.bin", "zeros.bin", "short.bin", "truncated.bin", "missing.bin"] {
            assert_eq!(image_fs_type(&dir.join(unreadable)), None, "{unreadable}");
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_image_is_kept_only_with_the_requested_filesystem() {
        let dir = scratch("fstype");
        let kb = 64 * 1024;
        let file = dir.join("cam_disk.bin");

        // The same type keeps the image; the other type recreates it.
        formatted(&dir, "cam_disk.bin", 64, Some(FsType::Exfat));
        assert!(image_matches(&file, kb, Some(FsType::Exfat)));
        assert!(!image_matches(&file, kb, Some(FsType::Fat32)));
        formatted(&dir, "cam_disk.bin", 64, Some(FsType::Fat32));
        assert!(image_matches(&file, kb, Some(FsType::Fat32)));
        assert!(!image_matches(&file, kb, Some(FsType::Exfat)));
        // A size change still recreates it whatever it holds.
        assert!(!image_matches(&file, 2 * kb, Some(FsType::Fat32)));

        // A type that can't be read never costs the image.
        formatted(&dir, "cam_disk.bin", 64, None);
        assert!(image_matches(&file, kb, Some(FsType::Exfat)));
        assert!(image_matches(&file, kb, Some(FsType::Fat32)));

        // A removed drive is still a removed drive.
        assert!(!image_matches(&file, 0, Some(FsType::Fat32)));
        assert!(image_matches(&dir.join("music_disk.bin"), 0, Some(FsType::Exfat)));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_filesystem_change_is_work_for_the_preflight_too() {
        let dir = scratch("preflight");
        let sizes = |key: &str| match key {
            "CAM_SIZE" => "64M".to_string(),
            "MUSIC_SIZE" => "16M".to_string(),
            _ => String::new(),
        };
        formatted(&dir, "cam_disk.bin", 64, Some(FsType::Exfat));
        formatted(&dir, "music_disk.bin", 16, Some(FsType::Exfat));

        for wanted in [FsType::Exfat, FsType::Fat32] {
            // The answer the preflight gets is the one setup acts on.
            let images = requested_images(&dir, sizes).unwrap();
            assert_eq!(images_already_match_in(&dir, sizes, Some(wanted)), all_images_match(&images, Some(wanted)));
            assert_eq!(images_already_match_in(&dir, sizes, Some(wanted)), wanted == FsType::Exfat);
        }
        // One image of the other type is enough.
        formatted(&dir, "music_disk.bin", 16, Some(FsType::Fat32));
        assert!(!images_already_match_in(&dir, sizes, Some(FsType::Exfat)));
        assert!(!images_already_match_in(&dir, sizes, Some(FsType::Fat32)));
        assert!(images_already_match_in(&dir, sizes, None));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fat32_images_made_because_exfat_was_unavailable_are_kept() {
        let dir = scratch("fallback");
        formatted(&dir, "cam_disk.bin", 64, Some(FsType::Fat32));

        // USE_EXFAT=true where exFAT can't be made asks for FAT32, which is
        // what the earlier run left behind: nothing to do, run after run.
        let (use_exfat_cfg, exfat_available) = (true, false);
        let wanted = FsType::from_use_exfat(use_exfat_cfg && exfat_available);
        assert_eq!(wanted, FsType::Fat32);
        assert!(images_already_match_in(&dir, cam("64M"), Some(wanted)));
        assert!(images_already_match_in(&dir, cam("64M"), Some(wanted)));
        // Once exFAT works the setting takes effect.
        assert!(!images_already_match_in(&dir, cam("64M"), Some(FsType::from_use_exfat(true))));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_drive_is_reformatted_only_after_a_save_changed_the_setting() {
        let dir = scratch("marker");
        let marker = dir.join("filesystem-change");

        assert!(!filesystem_change_pending_at(&marker, true));
        assert!(!filesystem_change_pending_at(&marker, false));

        for (before, after) in [
            (Some("true"), Some("true")),
            (None, Some("false")),
            (Some("false"), None),
            (None, None),
            (Some("true"), None),
            (Some("true"), Some("")),
            (Some("true"), Some("  ")),
        ] {
            assert!(record_filesystem_change_at(&marker, before, after, true).unwrap().is_none());
        }
        assert!(!marker.exists());

        assert!(record_filesystem_change_at(&marker, None, Some("true"), true).unwrap().is_some());
        assert!(filesystem_change_pending_at(&marker, true));
        assert!(!filesystem_change_pending_at(&marker, false));
        assert!(record_filesystem_change_at(&marker, Some("true"), Some("true"), true).unwrap().is_none());
        assert!(filesystem_change_pending_at(&marker, true));
        assert!(record_filesystem_change_at(&marker, Some("true"), None, true).unwrap().is_none());
        assert!(filesystem_change_pending_at(&marker, true));
        let back = record_filesystem_change_at(&marker, Some("true"), Some("false"), true).unwrap().unwrap();
        assert!(filesystem_change_pending_at(&marker, false));
        assert!(!filesystem_change_pending_at(&marker, true));
        back.undo();
        assert!(filesystem_change_pending_at(&marker, true));
        std::fs::remove_file(&marker).unwrap();
        record_filesystem_change_at(&marker, None, Some("true"), true).unwrap().unwrap().undo();
        assert!(!marker.exists());

        std::fs::write(&marker, "false").unwrap();
        let cleared = record_filesystem_change_at(&marker, Some("true"), None, true).unwrap().unwrap();
        assert!(!marker.exists());
        cleared.undo();
        assert!(filesystem_change_pending_at(&marker, false));
        assert!(record_filesystem_change_at(&marker, Some("false"), None, true).unwrap().is_none());
        assert!(record_filesystem_change_at(&marker, None, Some(""), true).unwrap().is_none());
        assert!(filesystem_change_pending_at(&marker, false));
        assert!(record_filesystem_change_at(&marker, Some("true"), Some("true"), true).unwrap().is_some());
        assert!(!marker.exists());

        std::fs::write(&marker, "yes").unwrap();
        assert!(!filesystem_change_pending_at(&marker, true));
        assert!(!filesystem_change_pending_at(&marker, false));

        let missing = dir.join("no-such-dir").join("filesystem-change");
        assert!(record_filesystem_change_at(&missing, None, Some("true"), false).unwrap().is_none());
        assert!(record_filesystem_change_at(&missing, None, Some("true"), true).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_change_lock_is_held_until_dropped() {
        let dir = scratch("lock");
        let path = dir.join("change.lock");
        let held = lock_filesystem_change_at(&path).unwrap();
        let other = std::fs::File::open(&path).unwrap();
        assert!(other.try_lock().is_err());
        drop(held);
        assert!(other.try_lock().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_mount_point_is_told_from_a_plain_directory() {
        let dir = scratch("mount");
        assert!(!is_own_filesystem(&dir));
        assert!(!is_own_filesystem(&dir.join("missing")));
        assert!(!is_own_filesystem(Path::new("/")));
        assert!(is_own_filesystem(Path::new("/proc")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_run_clears_only_the_change_it_is_done_with() {
        let dir = scratch("finish");
        let marker = dir.join("filesystem-change");

        std::fs::write(&marker, "true").unwrap();
        finish_filesystem_change(&marker, Some("true"), true, Some(true));
        assert!(!marker.exists());
        std::fs::write(&marker, "yes").unwrap();
        finish_filesystem_change(&marker, Some("yes"), false, Some(true));
        assert!(!marker.exists());
        std::fs::write(&marker, "true").unwrap();
        finish_filesystem_change(&marker, Some("true"), false, Some(false));
        assert!(!marker.exists());
        std::fs::write(&marker, "true").unwrap();
        finish_filesystem_change(&marker, Some("true"), false, Some(true));
        assert!(filesystem_change_pending_at(&marker, true));
        std::fs::write(&marker, "false").unwrap();
        finish_filesystem_change(&marker, Some("true"), true, Some(false));
        assert!(filesystem_change_pending_at(&marker, false));
        finish_filesystem_change(&marker, None, false, Some(true));
        assert!(marker.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_drive_that_disagrees_with_an_unchanged_setting_is_kept() {
        let dir = scratch("unchanged");
        let kb = 64 * 1024;
        let file = dir.join("cam_disk.bin");

        formatted(&dir, "cam_disk.bin", 64, Some(FsType::Exfat));
        assert!(image_matches(&file, kb, None));
        assert!(images_already_match_in(&dir, cam("64M"), None));
        formatted(&dir, "cam_disk.bin", 64, Some(FsType::Fat32));
        assert!(image_matches(&file, kb, None));
        assert!(images_already_match_in(&dir, cam("64M"), None));
        assert!(!image_matches(&file, 2 * kb, None));
        assert!(!images_already_match_in(&dir, cam("128M"), None));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_preflight_sees_the_change_a_save_would_record() {
        let dir = scratch("after-save");
        let marker = dir.join("filesystem-change");

        assert!(!filesystem_change_after_save_at(&marker, Some(false), "false"));
        assert!(!filesystem_change_after_save_at(&marker, Some(true), "true"));
        assert!(filesystem_change_after_save_at(&marker, Some(false), "true"));
        assert!(filesystem_change_after_save_at(&marker, Some(true), "false"));
        assert!(!filesystem_change_after_save_at(&marker, Some(true), ""));
        assert!(!filesystem_change_after_save_at(&marker, Some(true), " "));
        std::fs::write(&marker, "true").unwrap();
        assert!(filesystem_change_after_save_at(&marker, Some(true), "true"));
        assert!(filesystem_change_after_save_at(&marker, None, "true"));
        assert!(!filesystem_change_after_save_at(&marker, None, "false"));
        assert!(!filesystem_change_after_save_at(&marker, Some(true), ""));
        std::fs::write(&marker, "false").unwrap();
        assert!(!filesystem_change_after_save_at(&marker, Some(true), ""));
        assert!(filesystem_change_after_save_at(&marker, Some(false), ""));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_setup_log_says_whether_a_drive_is_remade_or_kept() {
        assert_eq!(
            filesystem_note("cam", FsType::Exfat, FsType::Fat32, true),
            "Filesystem type of the cam drive changes from exFAT to FAT32.",
        );
        let kept = filesystem_note("cam", FsType::Exfat, FsType::Fat32, false);
        assert!(kept.starts_with("The cam drive stays exFAT"), "{kept}");
    }

    #[test]
    fn sizes_parse_in_every_unit() {
        for (raw, kb) in [
            // Every format accepted before, unchanged.
            ("30G", 31_457_280), ("4GB", 4_194_304), ("100M", 102_400), ("50M", 51_200),
            ("1K", 1), ("1KB", 1), ("1048576", 1024), ("0", 0), ("", 0), (" 40G ", 41_943_040),
            ("0.5G", 524_288), ("30g", 31_457_280), ("4gb", 4_194_304),
            // Terabytes, as powers of two like the other units.
            ("1T", 1_073_741_824), ("1TB", 1_073_741_824), ("1t", 1_073_741_824), ("1tb", 1_073_741_824),
            ("1.5T", 1_610_612_736), ("1.2T", 1_288_490_188), ("0T", 0), ("1100G", 1_153_433_600),
        ] {
            assert_eq!(dehumanize(raw).unwrap(), kb, "{raw:?}");
        }
        for bad in ["T", "1.2.3T", "abc", "1X", "1.5", "-1T", "-1G", "NaNT", "infG", "1E3G", "+5G", "1 T", "1TT", ".T"] {
            assert!(dehumanize(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn requested_images_accept_terabytes_and_name_a_bad_size() {
        let dir = scratch("tera");
        let images = requested_images(&dir, |key| if key == "CAM_SIZE" { "1T".into() } else { String::new() }).unwrap();
        assert_eq!(images[0].0, "cam");
        assert_eq!(images[0].2, 1_073_741_824);
        let err = requested_images(&dir, |key| if key == "CAM_SIZE" { "1Q".into() } else { String::new() }).unwrap_err();
        assert!(err.to_string().contains("CAM_SIZE \"1Q\" is not a size"), "{err}");
        // A percentage still means the default size.
        let images = requested_images(&dir, |key| if key == "CAM_SIZE" { "50%".into() } else { String::new() }).unwrap();
        assert_eq!(images[0].2, 31_457_280);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    const GIB: u64 = 1024 * 1024;

    #[test]
    fn snapshot_floor_only_for_large_dashcam_drives() {
        let two_tb = 1861 * GIB;
        assert_eq!(snapshot_floor_kb(two_tb, 40 * GIB), 0);
        assert_eq!(snapshot_floor_kb(two_tb, 511 * GIB), 0);
        // 10 GiB + 3% of 1861 GiB (56 GiB) + 4 h x 42 GiB.
        let floor = snapshot_floor_kb(two_tb, 1100 * GIB);
        assert_eq!(floor, 10 * GIB + two_tb / 33 + 168 * GIB);
        assert_eq!(floor.div_ceil(GIB), 235);
        assert_eq!(snapshot_floor_kb(two_tb, LARGE_CAM_KB), floor);
    }

    #[test]
    fn small_drives_are_checked_as_before() {
        // 10% padding clamped to 2-10 GiB, nothing else.
        let sd = 64 * GIB;
        assert_eq!(safety_padding_kb(sd), sd / 10);
        assert!(space_shortfall(sd, &[("cam", 40 * GIB), ("music", 4 * GIB)], None).is_none());
        let avail = sd - safety_padding_kb(sd);
        assert!(space_shortfall(sd, &[("cam", avail)], None).is_none());
        let err = space_shortfall(sd, &[("cam", avail + 1)], None).unwrap();
        assert!(err.starts_with("Disk images need"), "{err}");
        assert!(!err.contains("snapshots"), "{err}");
        assert_eq!(safety_padding_kb(8 * GIB), 2 * GIB);
        assert_eq!(safety_padding_kb(2000 * GIB), 10 * GIB);
    }

    #[test]
    fn a_24_hour_drive_needs_room_for_snapshots() {
        // 2 TB SSD: backingfiles is about 1861 GiB.
        assert!(space_shortfall(1861 * GIB, &[("cam", 1100 * GIB), ("music", 4 * GIB)], None).is_none());
        // 1.5 TB: about 1397 GiB, still fits.
        assert!(space_shortfall(1397 * GIB, &[("cam", 1100 * GIB)], None).is_none());
        // 1 TB: refused, explaining the snapshot reserve.
        let err = space_shortfall(929 * GIB, &[("cam", 1100 * GIB)], None).unwrap();
        assert!(err.contains("kept free for snapshots"), "{err}");
        assert!(err.contains("about 1 TB a day"), "{err}");
        // Fits by size alone but not with the floor.
        let err = space_shortfall(1200 * GIB, &[("cam", 1100 * GIB)], None).unwrap();
        assert!(err.contains("10 GB + 3%"), "{err}");
    }

    /// The snapshot floor is kept only when the dashcam drive is made or
    /// grown: a working 1 TB SSD with a 750G dashcam drive can still change
    /// its music drive or filesystem.
    #[test]
    fn an_unchanged_large_dashcam_drive_is_not_judged_again() {
        let one_tb = 919 * GIB;
        let images = [("cam", 750 * GIB), ("music", 8 * GIB)];
        assert!(space_shortfall(one_tb, &images, Some(750 * GIB)).is_none());
        assert!(space_shortfall(one_tb, &images, Some(750 * GIB + 5000)).is_none(), "within setup's 10 MB tolerance");
        // Made fresh, or grown: the floor applies.
        assert!(space_shortfall(one_tb, &images, None).unwrap().contains("kept free for snapshots"));
        assert!(space_shortfall(one_tb, &images, Some(700 * GIB)).unwrap().contains("kept free for snapshots"));
        // Plain capacity is still checked.
        assert!(space_shortfall(one_tb, &[("cam", 950 * GIB)], Some(950 * GIB)).is_some());
    }

    #[test]
    fn a_24_hour_fat32_drive_is_warned_about() {
        assert!(large_fat32_warning(1100 * GIB, FsType::Fat32).unwrap().contains("1100 GB dashcam drive will be FAT32"));
        assert!(large_fat32_warning(1100 * GIB, FsType::Exfat).is_none());
        assert!(large_fat32_warning(40 * GIB, FsType::Fat32).is_none());
    }

    #[test]
    fn images_over_2_tib_are_refused() {
        assert!(dehumanize("2047G").unwrap() <= MAX_IMAGE_KB);
        assert!(oversized_image(&[("cam", dehumanize("2047G").unwrap())]).is_none());
        let err = oversized_image(&[("cam", dehumanize("2T").unwrap())]).unwrap();
        assert!(err.contains("can't exceed 2 TB"), "{err}");
        let err = space_shortfall(8000 * GIB, &[("cam", dehumanize("3T").unwrap())], Some(0)).unwrap();
        assert!(err.contains("MBR"), "{err}");
    }

    #[test]
    fn preflight_counts_only_images_setup_would_make() {
        let dir = scratch("newkb");
        image(&dir, "cam_disk.bin", 64);
        let sizes = |key: &str| match key {
            "CAM_SIZE" => "64M".to_string(),
            "MUSIC_SIZE" => "32M".to_string(),
            _ => String::new(),
        };
        let images = requested_images(&dir, sizes).unwrap();
        let (named, new_kb) = split_new_images(&images, None);
        assert_eq!(named[0], ("cam", 65_536));
        assert_eq!(new_kb, 32_768, "only the music image is new");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
