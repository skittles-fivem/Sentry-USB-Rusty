//! The setup markers on the boot partition, and what they let the partition
//! phase do.
//!
//! `SENTRYUSB_SETUP_FINISHED` is gone while a run is in progress, so it
//! can't tell a later attempt (after a failure, or a restart in the middle)
//! that this Pi was set up before. `SETUP_FINISHED_ONCE` can: it is written
//! when setup completes (or when a finished Pi starts another run) and
//! nothing removes it.

use std::path::PathBuf;

use crate::ConfigError;

const FINISHED: &str = "SENTRYUSB_SETUP_FINISHED";
const STARTED: &str = "SENTRYUSB_SETUP_STARTED";
const ERROR: &str = "SENTRYUSB_SETUP_ERROR";
const FINISHED_ONCE: &str = "SETUP_FINISHED_ONCE";
/// The DATA_DRIVE of the last partition phase that completed on a finished
/// Pi; empty means the SD card. Missing on installs from before the record.
const LAST_DATA_DRIVE: &str = "last-data-drive";

pub(crate) struct Markers {
    dir: PathBuf,
    /// Where older releases kept the FINISHED marker.
    old_finished: &'static [&'static str],
}

impl Markers {
    pub(crate) fn boot() -> Self {
        Markers {
            old_finished: &["/boot/firmware/SENTRYUSB_SETUP_FINISHED", "/boot/SENTRYUSB_SETUP_FINISHED"],
            ..Self::at("/sentryusb")
        }
    }

    pub(crate) fn at(dir: impl Into<PathBuf>) -> Self {
        Markers { dir: dir.into(), old_finished: &[] }
    }

    fn has(&self, name: &str) -> bool {
        // A marker that can't be read counts as there: that never erases.
        self.dir.join(name).try_exists().unwrap_or(true)
    }

    fn put(&self, name: &str, text: &str) -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(self.dir.join(name))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    }

    fn drop(&self, name: &str) {
        let _ = std::fs::remove_file(self.dir.join(name));
    }

    pub(crate) fn resuming(&self) -> bool {
        self.dir.join(STARTED).exists()
    }

    /// Whether setup has ever finished on this Pi.
    pub(crate) fn finished_before(&self) -> bool {
        self.has(FINISHED) || self.has(FINISHED_ONCE) || self.has(LAST_DATA_DRIVE)
            || self.old_finished.iter().any(|p| std::path::Path::new(p).exists())
    }

    /// Start a run. Returns [`Self::finished_before`], which stays true for
    /// every later attempt: `FINISHED` goes only once that is recorded.
    pub(crate) fn begin(&self) -> std::io::Result<bool> {
        let _ = std::fs::create_dir_all(&self.dir);
        let finished = self.finished_before();
        if finished && !self.dir.join(FINISHED_ONCE).exists() {
            self.put(FINISHED_ONCE, "")?;
        }
        self.drop(FINISHED);
        // A new attempt supersedes the prior failure.
        self.drop(ERROR);
        let _ = self.put(STARTED, "");
        Ok(finished)
    }

    /// The run was refused before it changed anything: this Pi is still set
    /// up, and nothing may start setup again by itself.
    pub(crate) fn refused(&self) {
        let _ = self.put(FINISHED, "");
        self.drop(STARTED);
    }

    pub(crate) fn complete(&self) -> std::io::Result<()> {
        self.drop(STARTED);
        self.drop(ERROR);
        let once = self.put(FINISHED_ONCE, "");
        self.put(FINISHED, "").and(once)
    }

    pub(crate) fn last_drive(&self) -> Option<String> {
        std::fs::read_to_string(self.dir.join(LAST_DATA_DRIVE)).ok().map(|s| s.trim().to_string())
    }

    pub(crate) fn record_drive(&self, drive: &str) {
        let _ = self.put(LAST_DATA_DRIVE, drive);
    }

    pub(crate) fn plan(&self, finished_before: bool, current_drive: &str, partitions_present: bool) -> PartitionPlan {
        partition_plan(finished_before, self.last_drive().as_deref(), current_drive, partitions_present)
    }
}

/// How an owner lets setup erase the drives of a Pi that was set up before.
const ERASE_ANYWAY: &str = "Only if the drive really must be erased: delete SETUP_FINISHED_ONCE, \
     SENTRYUSB_SETUP_FINISHED and last-data-drive from the boot partition (/sentryusb), then run setup again.";

/// What the partition phase may do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PartitionPlan {
    /// Finished before, same DATA_DRIVE, partitions present: nothing to do.
    Skip,
    /// Never erase: finished before with this same DATA_DRIVE, but its
    /// partitions are missing or not ours (unplugged, renamed, another disk
    /// at that /dev name).
    Stop(String),
    /// Run it. `may_erase` only for a first setup, or a deliberate change of
    /// DATA_DRIVE (the web warns first).
    Run { may_erase: bool },
}

fn partition_plan(
    finished_before: bool,
    last_drive: Option<&str>,
    current_drive: &str,
    partitions_present: bool,
) -> PartitionPlan {
    if !finished_before {
        return PartitionPlan::Run { may_erase: true };
    }
    match last_drive {
        Some(last) if last != current_drive => return PartitionPlan::Run { may_erase: true },
        // No record: this may well be the drive in use. Ours is kept, any
        // other content is left alone.
        None if !current_drive.is_empty() => return PartitionPlan::Run { may_erase: false },
        _ => {}
    }
    if partitions_present {
        return PartitionPlan::Skip;
    }
    let what = if current_drive.is_empty() { "SD card data partitions".to_string() } else { format!("data drive {current_drive}") };
    PartitionPlan::Stop(format!(
        "Setup finished before on this Pi, but the {what} can't be found or is not the one set up. \
         Nothing was erased or changed. Plug the drive back in and apply the settings again. {ERASE_ANYWAY}"
    ))
}

/// The check right before setup would erase `target`.
pub(crate) fn refuse_erase(target: &str, may_erase: bool, seen: &str) -> Result<(), ConfigError> {
    if may_erase {
        return Ok(());
    }
    Err(ConfigError(format!(
        "Refusing to erase {target}: setup finished before on this Pi, but {seen}. \
         Nothing on it was changed. {ERASE_ANYWAY}"
    )))
}

#[cfg(test)]
fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sentryusb-markers-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERASE: PartitionPlan = PartitionPlan::Run { may_erase: true };
    const KEEP: PartitionPlan = PartitionPlan::Run { may_erase: false };

    /// What auto-resume looks at (crates/api/src/setup.rs).
    fn would_resume(m: &Markers) -> bool {
        m.has(STARTED) && !m.has(FINISHED)
    }

    #[test]
    fn a_finished_setup_with_its_drive_gone_stops_on_every_attempt() {
        for (name, drive, record) in [("usb", "/dev/sda", true), ("sd", "", true), ("sd-old", "", false)] {
            let m = Markers::at(scratch_dir(name));
            m.put(FINISHED, "").unwrap();
            if record {
                m.record_drive(drive);
            }
            for attempt in 1..=3 {
                let finished = m.begin().unwrap();
                assert!(matches!(m.plan(finished, drive, false), PartitionPlan::Stop(_)), "{name} attempt {attempt}");
                m.refused();
                assert!(m.has(FINISHED) && !would_resume(&m), "{name} attempt {attempt}");
            }
            std::fs::remove_dir_all(&m.dir).unwrap();
        }
    }

    #[test]
    fn a_restart_in_the_middle_of_a_rerun_keeps_the_protection() {
        let m = Markers::at(scratch_dir("reboot"));
        m.put(FINISHED, "").unwrap();
        m.record_drive("/dev/sda");
        assert!(m.begin().unwrap());
        // Setup restarted the Pi (dwc2, cmdline.txt) or failed: resumed.
        assert!(would_resume(&m));
        let finished = m.begin().unwrap();
        assert!(finished);
        assert!(matches!(m.plan(finished, "/dev/sda", false), PartitionPlan::Stop(_)));
        assert_eq!(m.plan(finished, "/dev/sda", true), PartitionPlan::Skip);
        // The same without a drive record: only the FINISHED marker existed.
        let old = Markers::at(scratch_dir("reboot-old"));
        old.put(FINISHED, "").unwrap();
        old.begin().unwrap();
        assert!(old.begin().unwrap());
        assert_eq!(old.plan(true, "/dev/sda", false), KEEP);
        for m in [m, old] {
            std::fs::remove_dir_all(&m.dir).unwrap();
        }
    }

    #[test]
    fn a_first_setup_may_erase_after_a_restart_too() {
        let m = Markers::at(scratch_dir("first"));
        for _ in 0..2 {
            let finished = m.begin().unwrap();
            assert!(!finished);
            assert_eq!(m.plan(finished, "/dev/sda", false), ERASE);
        }
        m.record_drive("/dev/sda");
        m.complete().unwrap();
        assert!(m.finished_before() && !m.resuming());
        std::fs::remove_dir_all(&m.dir).unwrap();
    }

    #[test]
    fn changing_or_clearing_the_data_drive_still_works() {
        // DATA_DRIVE changed, then cleared (back to the SD card), and set
        // on an SD-only Pi: the web warned about each.
        assert_eq!(partition_plan(true, Some("/dev/sda"), "/dev/sdb", false), ERASE);
        assert_eq!(partition_plan(true, Some("/dev/sda"), "", false), ERASE);
        assert_eq!(partition_plan(true, Some(""), "/dev/sda", true), ERASE);
        assert!(refuse_erase("/dev/sdb", true, "").is_ok());
        // Once done and recorded, the new drive is protected the same way.
        assert!(matches!(partition_plan(true, Some("/dev/sdb"), "/dev/sdb", false), PartitionPlan::Stop(_)));
        // No record of the old one: keep what is ours, erase nothing.
        assert_eq!(partition_plan(true, None, "/dev/sda", false), KEEP);
        let e = refuse_erase("/dev/sda", false, "its labels are missing").unwrap_err();
        assert!(e.0.contains("/dev/sda") && e.0.contains("labels are missing"));
    }
}
