//! Sentry Mate car control on the BLE side (docs/car-control-pi-design.md,
//! piece 3, build step B1): typed commands ([`cmd`]), typed readings ([`read`])
//! and the lease protocol the API's executor drives ([`lease`]). The Park gate,
//! the deadline rules and the result fields live in the API (`crates/api/src/carlink`);
//! this side only reads, sends one guarded frame at a time and reports what the car
//! answered.

pub mod cmd;
pub mod lease;
pub mod read;
pub mod readings;

use std::path::{Path, PathBuf};

/// The control folder's name under the mutable dir (must match
/// `crates/api/src/carlink::DIR_NAME`).
const CONTROL_DIR: &str = "sentry-mate-control";
/// The Sentry hold file's name in the control folder.
pub const SENTRY_HOLD_FILE: &str = "sentry-hold";

/// `<mutable_dir>/sentry-mate-control/sentry-hold`: present while a remote
/// `sentry-off` holds Sentry Mode off (P3.5, I.6).
pub fn sentry_hold_path() -> PathBuf {
    PathBuf::from(sentryusb_config::mutable_dir()).join(CONTROL_DIR).join(SENTRY_HOLD_FILE)
}

/// The hold at `path` is in effect: the file exists and parses as
/// `{"v":1,"set_ms":…,"id":"…"}`. A file that does not parse still holds
/// (SPEC-Q87, conservative: a damaged hold must not let keep-awake turn Sentry
/// back on); only a missing file releases it.
pub fn sentry_hold_active_at(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        // Cannot tell: hold (conservative).
        Err(_) => true,
    }
}

/// [`sentry_hold_active_at`] on [`sentry_hold_path`].
pub fn carlink_sentry_hold_active() -> bool {
    sentry_hold_active_at(&sentry_hold_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_is_the_file_in_the_control_folder() {
        let p = sentry_hold_path();
        assert!(p.ends_with("sentry-mate-control/sentry-hold"), "{}", p.display());
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join(SENTRY_HOLD_FILE);
        assert!(!sentry_hold_active_at(&f));
        std::fs::write(&f, br#"{"v":1,"set_ms":1,"id":"01ARZ3NDEKTSV4RRFFQ69G5FAV"}"#).unwrap();
        assert!(sentry_hold_active_at(&f));
        std::fs::write(&f, b"garbage").unwrap();
        assert!(sentry_hold_active_at(&f), "a damaged hold still holds");
        std::fs::remove_file(&f).unwrap();
        assert!(!sentry_hold_active_at(&f));
    }
}
