//! Car-drive stores: where the car's drive image and its snapshots live.
//!
//! Every install has the `sd` store, `/backingfiles`, exactly as before. In
//! removable mode (`REMOVABLE_USB_DRIVE=true`, SD-only layout) a USB SSD adds
//! the `usb` store, `/backingfiles-usb`, which holds only the primary car
//! drive image and its snapshots. The *active* store is the one whose
//! `cam_disk.bin` is on LUN 0 of the gadget; `sentryusb drive-watch` writes it
//! to [`ACTIVE_STORE_FILE`] as one word. A missing, unreadable or unknown file
//! means `sd`, which is what every non-removable install always sees: their
//! paths are the legacy hardcoded ones.
//!
//! Shell twin: `run/stores.sh`. Keep the two in step.

use std::path::Path;

use crate::SetupConfig;

/// One of the two stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Store {
    /// `/backingfiles` on the SD card (or on the DATA_DRIVE). Always present.
    Sd,
    /// `/backingfiles-usb` on the removable USB SSD.
    Usb,
}

impl Store {
    pub const ALL: [Store; 2] = [Store::Sd, Store::Usb];

    /// The word stored in [`ACTIVE_STORE_FILE`] and used by the API.
    pub fn as_str(self) -> &'static str {
        match self {
            Store::Sd => "sd",
            Store::Usb => "usb",
        }
    }

    /// Strict parse of a store word (surrounding whitespace allowed).
    pub fn parse(word: &str) -> Option<Store> {
        match word.trim() {
            "sd" => Some(Store::Sd),
            "usb" => Some(Store::Usb),
            _ => None,
        }
    }
}

impl std::fmt::Display for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Runtime directory for the drive watcher's files (tmpfs, gone at reboot).
pub const RUN_DIR: &str = "/run/sentryusb";
/// The active store, one word. Missing means `sd`.
pub const ACTIVE_STORE_FILE: &str = "/run/sentryusb/active-store";
/// The watcher's state for the UI (JSON).
pub const DRIVE_STATE_FILE: &str = "/run/sentryusb/drive-state.json";
/// Created by the watcher (or the API) to ask archiveloop to move the car to
/// the store now named in [`ACTIVE_STORE_FILE`]. archiveloop removes it once
/// the car has the drive.
pub const DRIVE_SWITCH_REQUEST: &str = "/run/sentryusb/drive-switch-request";
/// Written by archiveloop after it carried out a switch:
/// `<store> <epoch> <ok|failed> req=<id of the request> key=ms ...`.
pub const DRIVE_SWITCH_DONE: &str = "/run/sentryusb/drive-switch-done";
/// Manual requests from the API to the watcher: `sd` (switch to SD now, then
/// unmount the SSD for unplugging) or `usb` (switch back now).
pub const DRIVE_MANUAL_REQUEST: &str = "/run/sentryusb/drive-manual-request";

/// On /mutable: the owner switched to SD (to unplug the drive). Outlives a
/// restart; goes once the drive was seen unplugged, or with Switch back now.
pub const USB_PARKED_FILE: &str = "sentryusb_usb_drive_parked";
/// On /mutable: the USB drive is not connected. The next boot then waits
/// only briefly for it.
pub const USB_AWAY_FILE: &str = "sentryusb_usb_drive_away";
/// On /mutable: the USB drive with this filesystem id (first line) failed its
/// check, for this reason (second line). It gets the car again only after a
/// full check, also over a restart.
pub const USB_FAILED_FILE: &str = "sentryusb_usb_drive_failed";

/// Root of the USB store.
pub const USB_ROOT: &str = "/backingfiles-usb";
/// XFS label of the USB store (12 characters at most; must not start with
/// `backingfiles`, which every SD label lookup matches).
pub const USB_LABEL: &str = "backingusb";

/// Where the first partition of a drive image starts, in bytes, from its MBR
/// (setup writes one, with 512-byte sectors).
///
/// Attach an image at this offset (`losetup -o`) rather than with `-P`: the
/// `loopNp1` node of a partition scan can be missing or go away again while
/// udev has the loop device open or scans it once more.
pub fn image_partition_offset(image: &std::path::Path) -> std::io::Result<u64> {
    use std::io::Read;
    let mut mbr = [0u8; 512];
    std::fs::File::open(image)?.read_exact(&mut mbr)?;
    let start = u32::from_le_bytes([mbr[454], mbr[455], mbr[456], mbr[457]]);
    // Type 0 is an empty entry, 0xee the stand-in entry of a GPT disk.
    if mbr[510..] != [0x55, 0xaa] || matches!(mbr[450], 0 | 0xee) || start == 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "the drive image has no partition"));
    }
    Ok(u64::from(start) * 512)
}
/// Marker file that proves a mounted `backingusb` filesystem is ours.
pub const USB_MARKER: &str = "/backingfiles-usb/.sentryusb-store.json";

/// Config keys of removable mode.
pub const KEY_REMOVABLE: &str = "REMOVABLE_USB_DRIVE";
pub const KEY_USB_CAM_SIZE: &str = "USB_CAM_SIZE";
pub const KEY_USB_FS_UUID: &str = "USB_STORE_FS_UUID";
pub const KEY_USB_STORE_ID: &str = "USB_STORE_ID";
pub const KEY_BOOT_WAIT: &str = "USB_DRIVE_BOOT_WAIT";
pub const KEY_HOT_C: &str = "USB_DRIVE_HOT_C";
pub const KEY_SMART: &str = "USB_DRIVE_SMART";
pub const KEY_ARCHIVE_FALLBACK_RECENTCLIPS: &str = "ARCHIVE_FALLBACK_RECENTCLIPS";

/// Every removable-mode key, for UIs and config validation.
pub const REMOVABLE_KEYS: &[&str] = &[
    KEY_REMOVABLE,
    KEY_USB_CAM_SIZE,
    KEY_USB_FS_UUID,
    KEY_USB_STORE_ID,
    KEY_BOOT_WAIT,
    KEY_HOT_C,
    KEY_SMART,
    KEY_ARCHIVE_FALLBACK_RECENTCLIPS,
];

/// The store's mount point.
pub fn store_root(store: Store) -> &'static str {
    match store {
        Store::Sd => "/backingfiles",
        Store::Usb => USB_ROOT,
    }
}

/// The store's car drive image.
pub fn cam_image(store: Store) -> &'static str {
    match store {
        Store::Sd => "/backingfiles/cam_disk.bin",
        Store::Usb => "/backingfiles-usb/cam_disk.bin",
    }
}

/// The store's snapshots directory.
pub fn snapshots_dir(store: Store) -> &'static str {
    match store {
        Store::Sd => "/backingfiles/snapshots",
        Store::Usb => "/backingfiles-usb/snapshots",
    }
}

/// The autofs root that mounts the store's snapshots on demand.
pub fn autofs_root(store: Store) -> &'static str {
    match store {
        Store::Sd => "/tmp/snapshots",
        Store::Usb => "/tmp/snapshots-usb",
    }
}

/// Prefix of the store's snapshot names in `/mutable/snapshot_log.tsv`
/// (`usb/snap-000012`); the SD store keeps the bare legacy names.
pub fn log_prefix(store: Store) -> &'static str {
    match store {
        Store::Sd => "",
        Store::Usb => "usb/",
    }
}

/// The active store as recorded in `content` (the file's text, or None when
/// it is missing or unreadable). Anything but a clean `usb` is `sd`.
pub fn parse_active_store(content: Option<&str>) -> Store {
    content.and_then(Store::parse).unwrap_or(Store::Sd)
}

/// The active store. Missing or garbage file: `sd`.
pub fn active_store() -> Store {
    active_store_at(Path::new(ACTIVE_STORE_FILE))
}

pub fn active_store_at(path: &Path) -> Store {
    parse_active_store(std::fs::read_to_string(path).ok().as_deref())
}

/// The car drive image of the active store.
pub fn active_cam_image() -> &'static str {
    cam_image(active_store())
}

/// Atomically record the active store (write a temp file, fsync, rename).
pub fn write_active_store(store: Store) -> std::io::Result<()> {
    write_active_store_at(Path::new(ACTIVE_STORE_FILE), store)
}

pub fn write_active_store_at(path: &Path, store: Store) -> std::io::Result<()> {
    write_atomic(path, format!("{}\n", store.as_str()).as_bytes())
}

/// Record the active store only when nothing has yet. At boot the watcher and
/// archiveloop (after its own wait) may both get here: the first word stands,
/// or the car could be on one drive with the other recorded. True when ours
/// was written.
pub fn write_active_store_if_unset(path: &Path, store: Store) -> std::io::Result<bool> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("new{}", std::process::id()));
    std::fs::write(&tmp, format!("{}\n", store.as_str()))?;
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// Where a store's "car drive image checked" stamp is kept (tmpfs).
pub fn checked_stamp_file(store: Store) -> String {
    format!("{RUN_DIR}/checked-{}", store.as_str())
}

/// What identifies an image's current content: size, modification time and
/// inode. Any write to the image (the car's, a mount's, a repair's) changes
/// it. Same text as `stat -c '%s %.9Y %i'` in run/stores.sh.
#[cfg(unix)]
pub fn image_stamp(image: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(image).ok().filter(|m| m.is_file())?;
    Some(format!("{} {}.{:09} {}", m.size(), m.mtime(), m.mtime_nsec(), m.ino()))
}

#[cfg(not(unix))]
pub fn image_stamp(_image: &Path) -> Option<String> {
    None
}

/// Whether the store's car drive image was checked and not written since, so
/// it can be given to the car without another check.
pub fn image_checked(store: Store) -> bool {
    let Ok(saved) = std::fs::read_to_string(checked_stamp_file(store)) else { return false };
    image_stamp(Path::new(cam_image(store))).is_some_and(|now| now == saved.trim())
}

/// Record that the store's image passed its check as it is now.
pub fn record_image_checked(store: Store) {
    if let Some(stamp) = image_stamp(Path::new(cam_image(store))) {
        let _ = write_atomic(Path::new(&checked_stamp_file(store)), stamp.as_bytes());
    }
}

/// The store's image must be checked again before the car gets it, also when
/// nothing was written to it since.
pub fn forget_image_checked(store: Store) {
    let _ = std::fs::remove_file(checked_stamp_file(store));
}

/// Write `data` to `path` through a temp file and rename, so readers see the
/// old or the new content, never a half.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn truthy(value: Option<&String>) -> bool {
    value.is_some_and(|v| {
        matches!(v.trim().trim_matches(['"', '\'']).to_ascii_lowercase().as_str(), "true" | "yes" | "1" | "on")
    })
}

/// Removable mode: `REMOVABLE_USB_DRIVE` on and no `DATA_DRIVE` (it is only
/// possible on the SD-only layout).
pub fn removable_mode(config: &SetupConfig) -> bool {
    truthy(config.get(KEY_REMOVABLE))
        && config.get("DATA_DRIVE").is_none_or(|d| d.trim().trim_matches(['"', '\'']).is_empty())
}

/// [`removable_mode`] read from the config file on disk; false when it
/// cannot be read.
pub fn removable_mode_configured() -> bool {
    crate::parse_file(crate::find_config_path())
        .map(|(config, _)| removable_mode(&config))
        .unwrap_or(false)
}

/// `ARCHIVE_FALLBACK_RECENTCLIPS`: on by default in removable mode.
pub fn archive_fallback_recentclips(config: &SetupConfig) -> bool {
    removable_mode(config)
        && config.get(KEY_ARCHIVE_FALLBACK_RECENTCLIPS).is_none_or(|v| {
            !matches!(v.trim().trim_matches(['"', '\'']).to_ascii_lowercase().as_str(), "false" | "no" | "0" | "off")
        })
}

/// Whether `root` is a mount point according to `mounts` (/proc/mounts text).
pub fn mounted_in(mounts: &str, root: &str) -> bool {
    mounts.lines().any(|l| l.split_whitespace().nth(1) == Some(root))
}

/// Whether the store's root is mounted now.
pub fn is_mounted(store: Store) -> bool {
    std::fs::read_to_string("/proc/self/mounts")
        .map(|m| mounted_in(&m, store_root(store)))
        .unwrap_or(false)
}

/// The store a link-farm target belongs to, from its prefix: the autofs root
/// or the store's snapshots dir. None for anything else.
pub fn store_of_link_target(target: &str) -> Option<Store> {
    // Longer prefixes first: "/tmp/snapshots-usb/" also starts with
    // "/tmp/snapshots".
    for store in [Store::Usb, Store::Sd] {
        for root in [autofs_root(store), snapshots_dir(store)] {
            if target.strip_prefix(root).is_some_and(|rest| rest.starts_with('/')) {
                return Some(store);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conf(pairs: &[(&str, &str)]) -> SetupConfig {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn the_partition_offset_comes_from_the_image_itself() {
        let path = std::env::temp_dir().join(format!("sentryusb-mbr-{}", std::process::id()));
        let mut mbr = [0u8; 512];
        mbr[450] = 7;
        mbr[454..458].copy_from_slice(&2048u32.to_le_bytes());
        mbr[510..].copy_from_slice(&[0x55, 0xaa]);
        std::fs::write(&path, mbr).unwrap();
        assert_eq!(image_partition_offset(&path).unwrap(), 1024 * 1024);
        for (at, value) in [(450, 0), (450, 0xee), (455, 0), (510, 0)] {
            let mut bad = mbr;
            bad[at] = value;
            std::fs::write(&path, bad).unwrap();
            assert!(image_partition_offset(&path).is_err(), "byte {at} = {value}");
        }
        std::fs::write(&path, [0u8; 100]).unwrap();
        assert!(image_partition_offset(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_or_garbage_active_store_is_sd() {
        assert_eq!(parse_active_store(None), Store::Sd);
        assert_eq!(parse_active_store(Some("")), Store::Sd);
        assert_eq!(parse_active_store(Some("garbage")), Store::Sd);
        assert_eq!(parse_active_store(Some("usb2")), Store::Sd);
        assert_eq!(parse_active_store(Some("USB")), Store::Sd);
        assert_eq!(parse_active_store(Some("usb\n")), Store::Usb);
        assert_eq!(parse_active_store(Some("sd\n")), Store::Sd);
        let dir = std::env::temp_dir().join(format!("stores-test-{}", std::process::id()));
        let file = dir.join("active-store");
        assert_eq!(active_store_at(&file), Store::Sd);
        write_active_store_at(&file, Store::Usb).unwrap();
        assert_eq!(active_store_at(&file), Store::Usb);
        write_active_store_at(&file, Store::Sd).unwrap();
        assert_eq!(active_store_at(&file), Store::Sd);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_first_active_store_word_stands() {
        let dir = std::env::temp_dir().join(format!("stores-first-{}", std::process::id()));
        let file = dir.join("active-store");
        assert!(write_active_store_if_unset(&file, Store::Sd).unwrap());
        assert!(!write_active_store_if_unset(&file, Store::Usb).unwrap());
        assert_eq!(active_store_at(&file), Store::Sd);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp file left");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_changes_the_image_stamp() {
        let file = std::env::temp_dir().join(format!("stores-stamp-{}", std::process::id()));
        std::fs::write(&file, b"a").unwrap();
        let before = image_stamp(&file).unwrap();
        assert_eq!(image_stamp(&file).unwrap(), before);
        // The shell twin prints the same text. A process started here would
        // inherit the rootfs tests' locks: take turns with them.
        let turn = crate::rootfs::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(out) = std::process::Command::new("stat").args(["-c", "%s %.9Y %i"]).arg(&file).output()
            && out.status.success()
        {
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), before);
        }
        drop(turn);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&file, b"b").unwrap();
        assert_ne!(image_stamp(&file).unwrap(), before);
        let _ = std::fs::remove_file(&file);
        assert_eq!(image_stamp(&file), None);
    }

    #[test]
    fn sd_store_keeps_the_legacy_paths() {
        assert_eq!(store_root(Store::Sd), "/backingfiles");
        assert_eq!(cam_image(Store::Sd), "/backingfiles/cam_disk.bin");
        assert_eq!(snapshots_dir(Store::Sd), "/backingfiles/snapshots");
        assert_eq!(autofs_root(Store::Sd), "/tmp/snapshots");
        assert_eq!(log_prefix(Store::Sd), "");
        assert_eq!(cam_image(Store::Usb), "/backingfiles-usb/cam_disk.bin");
        assert_eq!(snapshots_dir(Store::Usb), "/backingfiles-usb/snapshots");
        assert_eq!(autofs_root(Store::Usb), "/tmp/snapshots-usb");
        assert_eq!(log_prefix(Store::Usb), "usb/");
        assert!(USB_LABEL.len() <= 12 && !USB_LABEL.starts_with("backingfiles"));
    }

    #[test]
    fn removable_mode_needs_the_flag_and_no_data_drive() {
        assert!(!removable_mode(&conf(&[])));
        assert!(!removable_mode(&conf(&[("REMOVABLE_USB_DRIVE", "false")])));
        assert!(removable_mode(&conf(&[("REMOVABLE_USB_DRIVE", "true")])));
        assert!(removable_mode(&conf(&[("REMOVABLE_USB_DRIVE", "true"), ("DATA_DRIVE", "")])));
        assert!(!removable_mode(&conf(&[("REMOVABLE_USB_DRIVE", "true"), ("DATA_DRIVE", "/dev/sda")])));
        assert!(archive_fallback_recentclips(&conf(&[("REMOVABLE_USB_DRIVE", "true")])));
        assert!(!archive_fallback_recentclips(&conf(&[
            ("REMOVABLE_USB_DRIVE", "true"),
            ("ARCHIVE_FALLBACK_RECENTCLIPS", "false")
        ])));
        assert!(!archive_fallback_recentclips(&conf(&[])));
    }

    #[test]
    fn link_targets_name_their_store() {
        assert_eq!(store_of_link_target("/tmp/snapshots/snap-000001/TeslaCam/x.mp4"), Some(Store::Sd));
        assert_eq!(store_of_link_target("/tmp/snapshots-usb/snap-000001/TeslaCam/x.mp4"), Some(Store::Usb));
        assert_eq!(store_of_link_target("/backingfiles/snapshots/snap-000001/mnt/x"), Some(Store::Sd));
        assert_eq!(store_of_link_target("/backingfiles-usb/snapshots/snap-000001/mnt/x"), Some(Store::Usb));
        assert_eq!(store_of_link_target("/tmp/snapshotsX/snap-1/x"), None);
        assert_eq!(store_of_link_target("/elsewhere"), None);
    }

    #[test]
    fn mount_table_lookup_is_exact() {
        let m = "/dev/mmcblk0p3 /backingfiles xfs rw 0 0\n";
        assert!(mounted_in(m, "/backingfiles"));
        assert!(!mounted_in(m, "/backingfiles-usb"));
    }
}
