//! Holds on the stuck-Pi recovery (`sentryusb stuck-guard`): work that may
//! keep the Pi busy or its services down (an update, setup, a storage repair,
//! checking the drive images) asks the guard not to restart the Pi meanwhile.
//!
//! One small file per kind of work in [`DIR`] (tmpfs, so a restart clears
//! it). It holds the uptime, in whole seconds, at which the hold ends:
//! uptime and not clock time, because the clock can jump by weeks when a Pi
//! without an RTC gets network time. Holds always end by themselves, so a
//! crashed holder can't switch the guard off for good, and one further away
//! than [`MAX`] is not honoured at all. `health_hold` in run/archiveloop and
//! setup/pi/setup-sentryusb writes the same files from bash.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DIR: &str = "/run/sentryusb-health-hold";
/// The longest hold the guard honours.
pub const MAX: Duration = Duration::from_secs(2 * 3600);

/// Ends when dropped, or at its expiry if the holder never gets that far.
#[must_use = "the hold ends as soon as this is dropped"]
pub struct Hold(PathBuf);

impl Drop for Hold {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Hold the guard off for at most `ttl`. Best effort: if the hold can't be
/// recorded the work goes on without it (the guard only acts on a Pi that has
/// stopped working for minutes, which healthy work doesn't look like).
pub fn take(name: &str, ttl: Duration) -> Hold {
    take_in(Path::new(DIR), uptime_secs().unwrap_or(0), name, ttl)
}

pub fn take_in(dir: &Path, uptime: u64, name: &str, ttl: Duration) -> Hold {
    let path = dir.join(name);
    let staged = dir.join(format!(".{name}.new"));
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&staged, format!("{}\n", uptime + ttl.min(MAX).as_secs())))
        .and_then(|()| std::fs::rename(&staged, &path));
    if let Err(e) = written {
        tracing::debug!("stuck-guard hold {name} not recorded: {e}");
    }
    Hold(path)
}

/// How long the guard is still held off, or `None` with no valid hold.
pub fn remaining(dir: &Path, uptime: u64) -> Option<Duration> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok()?.trim().parse::<u64>().ok())
        .filter(|until| *until > uptime && until - uptime <= MAX.as_secs())
        .max()
        .map(|until| Duration::from_secs(until - uptime))
}

/// Whole seconds since boot.
pub fn uptime_secs() -> Option<u64> {
    std::fs::read_to_string("/proc/uptime").ok()?.split(['.', ' ']).next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sentryusb-hold-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_hold_lasts_until_dropped_or_expired() {
        let d = dir("basic");
        assert_eq!(remaining(&d, 100), None, "no folder, no hold");
        let hold = take_in(&d, 100, "update", Duration::from_secs(600));
        assert_eq!(remaining(&d, 100), Some(Duration::from_secs(600)));
        assert_eq!(remaining(&d, 699), Some(Duration::from_secs(1)));
        assert_eq!(remaining(&d, 700), None, "expired by itself");
        drop(hold);
        assert_eq!(remaining(&d, 100), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn one_holder_finishing_leaves_the_others_held() {
        let d = dir("several");
        let update = take_in(&d, 0, "update", Duration::from_secs(60));
        let repair = take_in(&d, 0, "storage-repair", Duration::from_secs(600));
        drop(repair);
        assert_eq!(remaining(&d, 0), Some(Duration::from_secs(60)));
        drop(update);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn no_hold_outlasts_the_cap() {
        let d = dir("cap");
        let long = take_in(&d, 10, "setup", Duration::from_secs(999_999));
        assert_eq!(remaining(&d, 10), Some(MAX));
        // Garbage, a half-written file and a clock time don't hold at all.
        std::fs::write(&long.0, "soon\n").unwrap();
        std::fs::write(d.join("other"), "1765000000\n").unwrap();
        std::fs::write(d.join(".update.new"), "500\n").unwrap();
        assert_eq!(remaining(&d, 10), None);
        drop(long);
        let _ = std::fs::remove_dir_all(&d);
    }
}
