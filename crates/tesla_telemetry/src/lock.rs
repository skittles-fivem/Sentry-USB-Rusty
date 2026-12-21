//! Cross-process BLE radio ownership lock shared with `run/awake_start`.
//! The file contains `<owner>\n<unix_seconds>\n`; locks older than 24 hours
//! may be reclaimed.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use tracing::{info, warn};

/// Must match `BLE_LOCK` in `run/awake_start`.
pub const LOCK_PATH: &str = "/tmp/ble_radio_owner";

/// Must match `BLE_LOCK_MAX_AGE` in `run/awake_start`.
const STALE_AFTER_SECS: i64 = 86_400;

/// Grace period for `archiveloop` to publish status before orphan detection.
const KEEP_AWAKE_ORPHAN_GRACE_SECS: i64 = 60;

/// Freshness rule must match `drives_handler::read_archive_status`.
const ARCHIVE_STATUS_PATH: &str = "/tmp/archive_status.json";
const ARCHIVE_STATUS_FRESH_SECS: u64 = 120;

/// PID file of awake_start's background keep-awake loop (the Case-3 loop, or
/// the Case-1/2 Sentry hold loop when the telemetry daemon isn't running).
const NUDGE_PID_FILE: &str = "/tmp/keep_awake_nudge_pid";

/// Must match `KEEP_AWAKE_WANTED_FLAG` in `drives_handler.rs`.
const WEBUI_WANTED_FLAG: &str = "/tmp/keep_awake_webui_wanted";

/// Sentry-hold flag. `run/awake_start` writes it when it turns Sentry Mode
/// on over BLE for keep-awake (SENTRY_CASE 1/2); `run/awake_stop` removes it
/// before turning Sentry off, and the daemon removes it when the owner sends
/// `sentry-off` through SentryUSB. While it exists (and keep-awake is in
/// effect) the sampler keeps Sentry Mode on. Must match `SENTRY_HOLD_FLAG`
/// in awake_start/awake_stop.
pub const SENTRY_HOLD_FLAG: &str = "/tmp/keep_awake_sentry_hold";

/// Attempts ownership. The stale check and write are not one atomic operation.
pub fn try_acquire(owner: &str) -> Result<bool> {
    try_acquire_at(
        Path::new(LOCK_PATH),
        Path::new(ARCHIVE_STATUS_PATH),
        Path::new(NUDGE_PID_FILE),
        owner,
    )
}

/// Path-parameterized core so tests cannot touch the production lock.
fn try_acquire_at(
    lock_path: &Path,
    archive_status: &Path,
    nudge_pid: &Path,
    owner: &str,
) -> Result<bool> {
    let now = now_secs();

    if lock_path.exists() {
        match read_lock(lock_path) {
            Ok((existing_owner, ts)) => {
                if existing_owner == owner {
                    // Refresh long-held ownership.
                    write_lock(lock_path, owner, now)?;
                    return Ok(true);
                }
                let age = now - ts;
                if age > STALE_AFTER_SECS {
                    warn!(
                        "BLE radio lock held by '{}' for {}s — assuming crashed, taking over",
                        existing_owner, age
                    );
                    write_lock(lock_path, owner, now)?;
                    return Ok(true);
                }
                // Reclaim abandoned keep-awake locks after the startup grace.
                if existing_owner == "keep_awake"
                    && age >= KEEP_AWAKE_ORPHAN_GRACE_SECS
                    && !is_archive_active_at(archive_status)
                    && !is_nudge_alive_at(nudge_pid)
                {
                    warn!(
                        "BLE radio lock owned by keep_awake but no active archive/nudge ({}s old) — orphan, taking over",
                        age
                    );
                    write_lock(lock_path, owner, now)?;
                    return Ok(true);
                }
                return Ok(false);
            }
            Err(e) => {
                warn!("BLE radio lock file unreadable ({}) — overwriting", e);
                write_lock(lock_path, owner, now)?;
                return Ok(true);
            }
        }
    }

    write_lock(lock_path, owner, now)?;
    info!("BLE radio lock acquired by '{}'", owner);
    Ok(true)
}

/// Releases the lock only when `owner` still holds it.
pub fn release(owner: &str) -> Result<()> {
    release_at(Path::new(LOCK_PATH), owner)
}

fn release_at(lock_path: &Path, owner: &str) -> Result<()> {
    if !lock_path.exists() {
        return Ok(());
    }
    match read_lock(lock_path) {
        Ok((existing_owner, _)) if existing_owner == owner => {
            fs::remove_file(lock_path)
                .with_context(|| format!("failed to remove {}", lock_path.display()))?;
            info!("BLE radio lock released by '{}'", owner);
        }
        Ok((other, _)) => {
            warn!(
                "BLE radio lock owned by '{}', not us ('{}') — not releasing",
                other, owner
            );
        }
        Err(e) => {
            warn!("BLE radio lock unreadable on release ({}) — leaving alone", e);
        }
    }
    Ok(())
}

/// Diagnostic owner lookup; acquisition decisions must use [`try_acquire`].
pub fn current_owner() -> Option<String> {
    current_owner_at(Path::new(LOCK_PATH))
}

fn current_owner_at(lock_path: &Path) -> Option<String> {
    read_lock(lock_path).ok().map(|(owner, _)| owner)
}

fn read_lock(lock_path: &Path) -> Result<(String, i64)> {
    let contents = fs::read_to_string(lock_path)
        .with_context(|| format!("failed to read {}", lock_path.display()))?;
    let mut lines = contents.lines();
    let owner = lines
        .next()
        .ok_or_else(|| anyhow!("lock file empty"))?
        .trim()
        .to_string();
    let ts = lines
        .next()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    Ok((owner, ts))
}

fn write_lock(lock_path: &Path, owner: &str, ts: i64) -> Result<()> {
    // Replace the file through a temporary path.
    let tmp = lock_path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        writeln!(f, "{}", owner)?;
        writeln!(f, "{}", ts)?;
    }
    fs::rename(&tmp, lock_path).with_context(|| {
        format!("failed to rename {} -> {}", tmp.display(), lock_path.display())
    })?;
    Ok(())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Reports whether archive status is fresh.
pub fn is_archive_active() -> bool {
    is_archive_active_at(Path::new(ARCHIVE_STATUS_PATH))
}

fn is_archive_active_at(status_path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(status_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|d| d.as_secs() < ARCHIVE_STATUS_FRESH_SECS)
        .unwrap_or(false)
}

/// Checks nudge liveness via `/proc/<pid>`; PID reuse fails safely by retaining the lock.
fn is_nudge_alive() -> bool {
    is_nudge_alive_at(Path::new(NUDGE_PID_FILE))
}

fn is_nudge_alive_at(pid_file: &Path) -> bool {
    let Ok(pid_str) = std::fs::read_to_string(pid_file) else {
        return false;
    };
    let Ok(pid) = pid_str.trim().parse::<u32>() else {
        return false;
    };
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Checks the presence-only in-process keep-awake flag.
fn is_webui_keep_awake_wanted_at(flag_path: &Path) -> bool {
    flag_path.exists()
}

/// Whether keep-awake asked the sampler to hold Sentry Mode on. A flag nobody
/// refreshed for the 24 h stale-lock age is ignored (a crashed awake_stop
/// can't pin Sentry on forever); while the hold is in effect the sampler
/// ([`refresh_sentry_hold`]) and the no-daemon hold loop in awake_start
/// refresh it, so a keep-awake longer than a day keeps holding Sentry.
///
/// The flag's mtime is wall-clock time, which jumps when NTP or
/// `clock_sync` steps a Pi's stale clock forward. So a flag this daemon
/// itself refreshed within the stale age (measured on the monotonic clock)
/// also counts as fresh: a clock step must not end a hold in progress.
pub fn sentry_hold_requested() -> bool {
    let last = *SENTRY_HOLD_REFRESHED.lock().unwrap_or_else(|e| e.into_inner());
    sentry_hold_requested_at(Path::new(SENTRY_HOLD_FLAG), last)
}

/// When this daemon last refreshed an existing hold flag (monotonic).
static SENTRY_HOLD_REFRESHED: Mutex<Option<Instant>> = Mutex::new(None);

fn sentry_hold_requested_at(flag: &Path, last_refresh: Option<Instant>) -> bool {
    let Ok(meta) = std::fs::metadata(flag) else {
        return false;
    };
    if last_refresh.is_some_and(|t| t.elapsed().as_secs() < STALE_AFTER_SECS as u64) {
        return true;
    }
    meta.modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_none_or(|age| age.as_secs() < STALE_AFTER_SECS as u64)
}

/// Bump the hold flag's mtime, if it still exists (never recreates it: a
/// flag removed by awake_stop or a sentry-off stays removed).
pub fn refresh_sentry_hold() {
    if refresh_sentry_hold_at(Path::new(SENTRY_HOLD_FLAG)) {
        *SENTRY_HOLD_REFRESHED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }
}

/// Returns whether the flag exists (and so the hold is still asked for).
fn refresh_sentry_hold_at(flag: &Path) -> bool {
    let file = match std::fs::OpenOptions::new().append(true).open(flag) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(e) => {
            warn!("could not open {} to refresh it: {e}", flag.display());
            return flag.exists();
        }
    };
    if let Err(e) = file.set_modified(SystemTime::now()) {
        warn!("could not refresh {}: {e}", flag.display());
    }
    true
}

/// The owner turned Sentry off through SentryUSB: stop holding it on until
/// keep-awake starts again.
pub fn release_sentry_hold() {
    sentryusb_tesla_ble::command::release_sentry_hold_at(Path::new(SENTRY_HOLD_FLAG));
}

/// Combines archive, nudge-loop, and in-process keep-awake signals.
pub fn keep_awake_requested() -> bool {
    is_archive_active()
        || is_nudge_alive()
        || is_webui_keep_awake_wanted_at(Path::new(WEBUI_WANTED_FLAG))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Per-test paths isolated from the production lock.
    struct Env {
        _dir: tempfile::TempDir,
        lock: std::path::PathBuf,
        archive: std::path::PathBuf,
        nudge: std::path::PathBuf,
    }

    impl Env {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Env {
                lock: dir.path().join("ble_radio_owner"),
                archive: dir.path().join("archive_status.json"),
                nudge: dir.path().join("keep_awake_nudge_pid"),
                _dir: dir,
            }
        }
        fn acquire(&self, owner: &str) -> bool {
            try_acquire_at(&self.lock, &self.archive, &self.nudge, owner).unwrap()
        }
        fn owner(&self) -> Option<String> {
            current_owner_at(&self.lock)
        }
    }

    #[test]
    fn acquire_when_unheld_succeeds() {
        let env = Env::new();
        assert!(env.acquire("telemetry"));
        assert_eq!(env.owner().as_deref(), Some("telemetry"));
    }

    #[test]
    fn acquire_when_we_already_own_succeeds() {
        let env = Env::new();
        env.acquire("telemetry");
        assert!(env.acquire("telemetry"), "self-reacquire should succeed");
    }

    #[test]
    fn acquire_when_other_owner_fresh_fails() {
        let env = Env::new();
        env.acquire("keep_awake");
        assert!(!env.acquire("telemetry"));
        assert_eq!(env.owner().as_deref(), Some("keep_awake"));
    }

    #[test]
    fn acquire_steals_stale_lock() {
        let env = Env::new();
        write_lock(&env.lock, "keep_awake", now_secs() - STALE_AFTER_SECS - 1).unwrap();
        assert!(env.acquire("telemetry"), "stale lock should be stealable");
        assert_eq!(env.owner().as_deref(), Some("telemetry"));
    }

    #[test]
    fn acquire_steals_orphaned_keep_awake_lock() {
        let env = Env::new();
        // No archive status or nudge PID remains after the grace window.
        write_lock(
            &env.lock,
            "keep_awake",
            now_secs() - KEEP_AWAKE_ORPHAN_GRACE_SECS - 5,
        )
        .unwrap();
        assert!(
            env.acquire("telemetry"),
            "orphaned keep_awake lock should be stealable after grace",
        );
        assert_eq!(env.owner().as_deref(), Some("telemetry"));
    }

    #[test]
    fn acquire_waits_for_fresh_archive_even_past_grace() {
        let env = Env::new();
        // Fresh archive status protects the lock after the grace window.
        write_lock(
            &env.lock,
            "keep_awake",
            now_secs() - KEEP_AWAKE_ORPHAN_GRACE_SECS - 5,
        )
        .unwrap();
        std::fs::write(&env.archive, b"{}").unwrap();
        assert!(
            !env.acquire("telemetry"),
            "keep_awake lock with a live archive must not be stolen",
        );
        assert_eq!(env.owner().as_deref(), Some("keep_awake"));
    }

    #[test]
    fn acquire_respects_grace_window_on_keep_awake_lock() {
        let env = Env::new();
        // Do not race archiveloop before it publishes status.
        write_lock(&env.lock, "keep_awake", now_secs()).unwrap();
        assert!(
            !env.acquire("telemetry"),
            "fresh keep_awake lock should NOT be stolen during grace",
        );
        assert_eq!(env.owner().as_deref(), Some("keep_awake"));
    }

    #[test]
    fn release_removes_when_we_own() {
        let env = Env::new();
        env.acquire("telemetry");
        release_at(&env.lock, "telemetry").unwrap();
        assert!(env.owner().is_none());
    }

    #[test]
    fn release_noop_when_other_owns() {
        let env = Env::new();
        env.acquire("keep_awake");
        release_at(&env.lock, "telemetry").unwrap();
        assert_eq!(env.owner().as_deref(), Some("keep_awake"));
    }

    #[test]
    fn webui_wanted_flag_presence_detected() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("keep_awake_webui_wanted");
        assert!(!is_webui_keep_awake_wanted_at(&flag));
        std::fs::write(&flag, b"").unwrap();
        assert!(is_webui_keep_awake_wanted_at(&flag));
        std::fs::remove_file(&flag).unwrap();
        assert!(!is_webui_keep_awake_wanted_at(&flag));
    }

    #[test]
    fn sentry_hold_flag_presence_and_staleness() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("keep_awake_sentry_hold");
        assert!(!sentry_hold_requested_at(&flag, None));
        std::fs::write(&flag, b"").unwrap();
        assert!(sentry_hold_requested_at(&flag, None));
        let old = SystemTime::now() - std::time::Duration::from_secs(STALE_AFTER_SECS as u64 + 60);
        std::fs::File::options()
            .write(true)
            .open(&flag)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!sentry_hold_requested_at(&flag, None), "a day-old flag is stale");
        // Refreshing it while the hold lasts keeps it in effect.
        assert!(refresh_sentry_hold_at(&flag));
        assert!(sentry_hold_requested_at(&flag, None), "a refreshed flag holds");
        // A removed flag is never recreated by a refresh.
        std::fs::remove_file(&flag).unwrap();
        assert!(!refresh_sentry_hold_at(&flag));
        assert!(!flag.exists());
    }

    // The wall clock is stepped forward by more than a day mid-hold (NTP or
    // clock_sync fixing a Pi that booted days behind): the flag's mtime now
    // looks a day old, but this daemon refreshed it a tick ago, so the hold
    // goes on. Without a recent refresh the 24 h crash guard still applies,
    // and a removed flag ends the hold whatever the refresh time.
    #[test]
    fn sentry_hold_survives_a_forward_clock_step() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("keep_awake_sentry_hold");
        std::fs::write(&flag, b"").unwrap();
        let stepped = SystemTime::now() - std::time::Duration::from_secs(STALE_AFTER_SECS as u64 + 3 * 86_400);
        std::fs::File::options().write(true).open(&flag).unwrap().set_modified(stepped).unwrap();
        let just_refreshed = Some(Instant::now());
        assert!(sentry_hold_requested_at(&flag, just_refreshed), "a clock step must not end the hold");
        assert!(!sentry_hold_requested_at(&flag, None), "no refresh by us: the crash guard applies");
        if let Some(long_ago) = Instant::now().checked_sub(std::time::Duration::from_secs(STALE_AFTER_SECS as u64 + 60)) {
            assert!(!sentry_hold_requested_at(&flag, Some(long_ago)), "a refresh a day ago does not count");
        }
        std::fs::remove_file(&flag).unwrap();
        assert!(!sentry_hold_requested_at(&flag, just_refreshed), "a removed flag ends the hold");
    }

    #[test]
    fn hold_flag_path_matches_the_ble_helper() {
        assert_eq!(SENTRY_HOLD_FLAG, sentryusb_tesla_ble::command::SENTRY_HOLD_FLAG);
    }
}
