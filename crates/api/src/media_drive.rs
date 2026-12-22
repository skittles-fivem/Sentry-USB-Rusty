//! Changes to the Music, LightShow and Boombox drives from the web app.
//!
//! The car has the same images as USB drives, and two writers on one image
//! corrupt it. So a change is made only while the car does not have them:
//! under the gadget cycle lock (nothing can connect the drives meanwhile), on
//! a read/write mount of its own that is gone again before the lock is let go.
//! The mount the web app lists files from (autofs, `/var/www/html/fs`) is
//! read-only.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::system::{DRIVE_BUSY, MediaHold, mounted_not_autofs};

pub(crate) const CAR_HAS_IT: &str =
    "The car is using this drive. Disconnect it from the car first, then change the files and connect it again.";

/// The name under `/var/www/html/fs`, and the fstab mount point.
const DRIVES: [(&str, &str); 3] =
    [("Music", "/mnt/music"), ("LightShow", "/mnt/lightshow"), ("Boombox", "/mnt/boombox")];
const WWW: &str = "/var/www/html/fs";

/// The mount point of the media drive `path` is on, and the path under it.
fn on_media_drive(path: &Path) -> Option<(&'static str, PathBuf)> {
    DRIVES.iter().find_map(|(name, mount)| {
        let rel = path.strip_prefix(Path::new(WWW).join(name)).or_else(|_| path.strip_prefix(mount)).ok()?;
        Some((*mount, Path::new(mount).join(rel)))
    })
}

/// Runs `work` with `paths` as they are to be written: unchanged, or on the
/// mounted media drive. Blocking. `Err` says why nothing was done.
pub(crate) fn change<T>(paths: &[&Path], work: impl FnOnce(&[PathBuf]) -> T) -> Result<T, String> {
    let mut mounts = Vec::new();
    let paths: Vec<PathBuf> = paths
        .iter()
        .map(|path| match on_media_drive(path) {
            Some((mount, real)) => {
                if !mounts.contains(&mount) {
                    mounts.push(mount);
                }
                real
            }
            None => path.to_path_buf(),
        })
        .collect();
    if mounts.is_empty() {
        return Ok(work(&paths));
    }
    // Asked before the wait for the lock too: the usual answer, at once.
    if sentryusb_gadget::is_bound() {
        return Err(CAR_HAS_IT.into());
    }
    let _cycle = sentryusb_gadget::cycle_lock::acquire(Duration::from_secs(15)).map_err(|_| DRIVE_BUSY.to_string())?;
    if sentryusb_gadget::is_bound() {
        return Err(CAR_HAS_IT.into());
    }
    let _no_repair = crate::storage_repair::try_pause_repairs().ok_or("A storage repair is running. Try again when it has finished.")?;
    let _media = MediaHold::take()?;
    // Also what archiveloop left mounted: its writes, not ours to add to.
    if !sentryusb_gadget::wait_images_detached(Duration::from_secs(5)) {
        return Err(DRIVE_BUSY.into());
    }
    let mut mounted = Mounted(Vec::new());
    for mount in mounts {
        // Noted first: a mount that timed out can still land.
        mounted.0.push(mount);
        let ok = Command::new("timeout").args(["20", "mount", mount]).status().is_ok_and(|s| s.success());
        if !ok || !is_mounted(mount) {
            return Err("Could not open the drive.".into());
        }
    }
    let result = work(&paths);
    if mounted.release() {
        Ok(result)
    } else {
        // Connecting the drives waits until the Pi has let go of them.
        Err("The change was made, but the drive is still in use on the Pi. Wait a moment before you connect USB.".into())
    }
}

fn is_mounted(mount: &str) -> bool {
    mounted_not_autofs(&std::fs::read_to_string("/proc/self/mounts").unwrap_or_default(), mount)
}

struct Mounted(Vec<&'static str>);

impl Mounted {
    /// Unmounted, with everything written. Never lazily: the image would stay
    /// open unseen.
    fn release(&mut self) -> bool {
        self.0.retain(|mount| {
            for attempt in 0..10 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
                if !is_mounted(mount) || Command::new("umount").arg(mount).status().is_ok_and(|s| s.success()) {
                    return false;
                }
            }
            tracing::warn!("{mount} could not be unmounted after a change");
            true
        });
        self.0.is_empty()
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_paths_are_written_on_their_own_mount() {
        for (path, mount, real) in [
            ("/var/www/html/fs/Music/A/b.mp3", "/mnt/music", "/mnt/music/A/b.mp3"),
            ("/var/www/html/fs/LightShow", "/mnt/lightshow", "/mnt/lightshow"),
            ("/mnt/boombox/horn.wav", "/mnt/boombox", "/mnt/boombox/horn.wav"),
        ] {
            assert_eq!(on_media_drive(Path::new(path)), Some((mount, PathBuf::from(real))), "{path}");
        }
        for path in ["/mutable/Wraps/a.png", "/var/www/html/fs/Musical/x", "/mnt/cam/x", "/var/www/html/fs"] {
            assert_eq!(on_media_drive(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn other_paths_are_changed_in_place() {
        let paths = change(&[Path::new("/mutable/Wraps/a.png")], |p| p.to_vec()).unwrap();
        assert_eq!(paths, [PathBuf::from("/mutable/Wraps/a.png")]);
    }

    /// `mount /mnt/music` needs the fstab lines setup writes.
    #[test]
    fn the_mount_points_are_setups() {
        let runner = include_str!("../../setup/src/runner.rs");
        for (_, mount) in DRIVES {
            assert!(runner.contains(&format!("_disk.bin\", \"{mount}\")")), "{mount}");
        }
    }
}
