//! What a setup run with a given config would erase or recreate: the list
//! the owner confirms before it starts. It is read from the drives and
//! images that are really there, so a config that was restored or edited by
//! hand is judged as well as one changed in Settings.

use std::path::Path;
use std::time::Duration;

use sentryusb_config::SetupConfig;

use crate::disk_images::{self, ImageLoss};
use crate::markers::{Markers, PartitionPlan};
use crate::partition;

/// One thing a setup run would erase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Erasure {
    /// Names exactly this erasure; a confirmation repeats it.
    pub id: String,
    /// The setting that asks for it.
    pub key: &'static str,
    pub label: String,
    pub reason: String,
    /// The value of `key` that keeps the data, where there is one.
    pub keep: Option<String>,
}

/// The erasures in `found` that `confirmed` does not name.
pub fn unconfirmed<'a>(found: &'a [Erasure], confirmed: &[String]) -> Vec<&'a Erasure> {
    found.iter().filter(|e| !confirmed.contains(&e.id)).collect()
}

/// What setup would erase with the config saved on this Pi.
pub async fn saved_config_erasures() -> anyhow::Result<Vec<Erasure>> {
    let (config, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path())?;
    Ok(erasures(&config).await)
}

/// What setup would erase with `config`, saved or not.
pub async fn erasures(config: &SetupConfig) -> Vec<Erasure> {
    let mut config = config.clone();
    crate::env::migrate_legacy_config_keys(&mut config);
    let drive = config.get("DATA_DRIVE").cloned().unwrap_or_default();

    let markers = Markers::boot();
    let plan = markers.plan(markers.finished_before(), &drive, partition::partitions_exist().await);
    if !drive.is_empty() && plan == (PartitionPlan::Run { may_erase: true }) && !partition::is_our_data_drive(&drive).await {
        return vec![Erasure {
            id: format!("drive:{drive}"),
            key: "DATA_DRIVE",
            label: format!("External data drive: {drive}"),
            reason: "WARNING: The selected drive will be wiped. Everything on it will be lost.".into(),
            keep: markers.last_drive(),
        }];
    }

    let device = if drive.is_empty() {
        "/dev/disk/by-label/backingfiles".to_string()
    } else {
        partition::backingfiles_partition(&drive)
    };
    match ImagesDir::find(&device).await {
        ImagesDir::None => Vec::new(),
        ImagesDir::At(dir) => image_erasures(Path::new(&dir), &config).await,
        ImagesDir::Looked(dir) => {
            let found = image_erasures(Path::new(&dir), &config).await;
            release_look(&dir).await;
            found
        }
        ImagesDir::Unreadable => vec![Erasure {
            id: format!("unread:{device}"),
            key: "CAM_SIZE",
            label: "Drives the car sees".into(),
            reason: "The drive images on the Pi could not be read. A drive whose size differs from the settings \
                     would be recreated, and its clips lost."
                .into(),
            keep: None,
        }],
    }
}

/// Where the drive images can be read.
enum ImagesDir {
    /// There is no partition with images yet.
    None,
    At(String),
    /// Mounted by us, read-only, for this look.
    Looked(String),
    Unreadable,
}

impl ImagesDir {
    async fn find(device: &str) -> Self {
        let Ok(wanted) = std::fs::canonicalize(device) else { return ImagesDir::None };
        let mounted = sentryusb_shell::run("findmnt", &["-n", "-o", "SOURCE", "--mountpoint", disk_images::BACKINGFILES]).await;
        if let Ok(source) = &mounted {
            if std::fs::canonicalize(source.trim()).is_ok_and(|source| source == wanted) {
                return ImagesDir::At(disk_images::BACKINGFILES.into());
            }
        }
        // Not mounted (a new SD card with the old drive, or early in the
        // boot): a read-only look that does not even replay the journal.
        let dir = format!("/run/sentryusb-image-look-{}-{}", std::process::id(), LOOKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        if std::fs::create_dir_all(&dir).is_err() {
            return ImagesDir::Unreadable;
        }
        let look = sentryusb_shell::run_with_timeout(
            Duration::from_secs(30), "mount", &["-t", "xfs", "-o", "ro,norecovery,nouuid", &wanted.to_string_lossy(), &dir],
        ).await;
        if look.is_ok() {
            return ImagesDir::Looked(dir);
        }
        release_look(&dir).await;
        // It may have been mounted in its place meanwhile.
        match sentryusb_shell::run("findmnt", &["-n", "-o", "TARGET", "--source", &wanted.to_string_lossy()]).await {
            Ok(at) => match at.lines().next().map(str::trim).filter(|at| !at.is_empty()) {
                Some(at) => ImagesDir::At(at.into()),
                None => ImagesDir::Unreadable,
            },
            Err(_) => ImagesDir::Unreadable,
        }
    }
}

static LOOKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

async fn release_look(dir: &str) {
    let _ = sentryusb_shell::run_with_timeout(Duration::from_secs(15), "umount", &[dir]).await;
    // Not remove_dir_all: were it still mounted, that would be the images.
    let _ = std::fs::remove_dir(dir);
}

async fn image_erasures(dir: &Path, config: &SetupConfig) -> Vec<Erasure> {
    let removable = sentryusb_config::stores::removable_mode(config);
    let value = |key: &str| config.get(key).cloned().unwrap_or_default();
    // A size setup can't read stops it before it touches a drive.
    let losses = disk_images::images_lost(dir, value, removable).await.unwrap_or_default();
    losses.into_iter().map(image_erasure).collect()
}

fn image_erasure(loss: ImageLoss) -> Erasure {
    let label = match loss.key {
        "CAM_SIZE" => "Dashcam drive (live clips inside)",
        "MUSIC_SIZE" => "Music drive",
        "LIGHTSHOW_SIZE" => "Lightshow drive",
        _ => "Boombox drive",
    };
    let (from, to) = (disk_images::size_setting(loss.from_kb), disk_images::size_setting(loss.to_kb));
    let lost = if loss.key == "CAM_SIZE" {
        "Live clips currently inside the dashcam drive will be lost. Snapshots are not affected."
    } else {
        "Everything on it will be lost."
    };
    if let Some((had, gets)) = loss.filesystem {
        return Erasure {
            id: format!("{}:{had}->{gets}:{}", loss.key, loss.to_kb),
            key: "USE_EXFAT",
            label: label.into(),
            reason: format!("The drive is {had} and will be recreated as {gets}. {lost}"),
            keep: Some(if had == "exFAT" { "true" } else { "false" }.into()),
        };
    }
    Erasure {
        id: format!("{}:{}->{}", loss.key, loss.from_kb, loss.to_kb),
        key: loss.key,
        label: label.into(),
        reason: if loss.to_kb == 0 {
            format!("The drive is {from} and will be removed. {lost}")
        } else {
            format!("The drive is {from} and will be recreated as {to}. {lost}")
        },
        keep: Some(from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(dir: &Path, name: &str, mib: u64) {
        std::fs::File::create(dir.join(name)).unwrap().set_len(mib * 1024 * 1024).unwrap();
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sentryusb-erase-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config(pairs: &[(&str, &str)]) -> SetupConfig {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[tokio::test]
    async fn a_size_that_differs_from_the_real_drive_must_be_confirmed() {
        let dir = scratch("size");
        image(&dir, "cam_disk.bin", 64);
        image(&dir, "music_disk.bin", 32);
        // As a restored backup may say it, without anything staged.
        let found = image_erasures(&dir, &config(&[("CAM_SIZE", "128M")])).await;
        let seen: Vec<_> = found.iter().map(|e| (e.key, e.id.as_str(), e.keep.as_deref())).collect();
        assert_eq!(seen, [
            ("CAM_SIZE", "CAM_SIZE:65536->131072", Some("64M")),
            // Not in the backup at all: setup would remove it.
            ("MUSIC_SIZE", "MUSIC_SIZE:32768->0", Some("32M")),
        ]);
        assert!(found[1].reason.contains("will be removed"), "{}", found[1].reason);

        // Keeping what is there needs no confirmation.
        let kept = config(&found.iter().map(|e| (e.key, e.keep.as_deref().unwrap())).collect::<Vec<_>>());
        assert_eq!(image_erasures(&dir, &kept).await, []);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn new_drives_and_a_kept_sd_drive_need_no_confirmation() {
        let dir = scratch("none");
        assert_eq!(image_erasures(&dir, &config(&[("CAM_SIZE", "64M")])).await, []);
        image(&dir, "cam_disk.bin", 64);
        let removable = config(&[
            ("CAM_SIZE", "1100G"), ("REMOVABLE_USB_DRIVE", "true"),
            ("USB_STORE_FS_UUID", "u"), ("USB_STORE_ID", "i"),
        ]);
        assert!(sentryusb_config::stores::removable_mode(&removable));
        assert_eq!(image_erasures(&dir, &removable).await, []);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_confirmation_covers_only_what_it_names() {
        let found = [
            image_erasure(ImageLoss { key: "CAM_SIZE", from_kb: 65536, to_kb: 131072, filesystem: None }),
            image_erasure(ImageLoss { key: "MUSIC_SIZE", from_kb: 32768, to_kb: 32768, filesystem: Some(("FAT32", "exFAT")) }),
        ];
        assert_eq!(unconfirmed(&found, &[]).len(), 2);
        assert_eq!(unconfirmed(&found, &["CAM_SIZE:65536->131072".into()]), [&found[1]]);
        // The same drive at another size was not agreed to.
        assert_eq!(unconfirmed(&found[..1], &["CAM_SIZE:65536->262144".into()]).len(), 1);
        assert_eq!((found[1].key, found[1].keep.as_deref()), ("USE_EXFAT", Some("false")));
    }
}
