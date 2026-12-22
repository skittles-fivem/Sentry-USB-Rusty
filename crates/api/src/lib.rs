pub mod auth;
pub mod ai_local_actions;
pub mod ble;
pub mod degraded;
pub mod ble_debug;
pub mod router;
pub mod drives_handler;
pub mod status;
pub mod system;
pub mod power;
pub mod system_packages;
pub mod time_sync;
pub mod files;
pub mod lock_chime;
pub mod terminal;
pub mod keep_awake;
pub mod live_status;
pub mod holiday_schedule;
pub mod away_mode;
pub mod travel_mode;
pub mod notifications;
pub mod notification_center;
pub mod notification_providers;
pub mod push_retry;
// Clippy cleanup of setup.rs waits for PR #263, which edits it.
#[allow(clippy::needless_borrows_for_generic_args, clippy::manual_div_ceil, clippy::unnecessary_map_or)]
pub mod setup;
/// Moved into `sentryusb-drives` so the drive-data archive sync can take
/// the same ownership lock as archiveloop and the backup API. Re-exported
/// here so existing call sites keep working.
pub use sentryusb_drives::archive_mount_lock;
pub mod backup;
pub mod update;
pub mod release_download;
pub mod release_signature;
pub mod device_reporting;
pub mod support;
pub mod community;
pub mod healthcheck;
pub mod clips;
pub mod clips_refresh;
pub mod teslacam_media;
pub mod preferences;
pub mod auto_update;
pub mod update_attempt;
pub mod update_log;
mod update_restart;
pub mod runtime_patches;
pub mod update_file;
pub mod ttl_cache;
mod media_drive;
pub mod memory;
pub mod logs;
pub mod devices;
pub mod cloud;
pub mod snapshots;
pub mod archive_verify;
pub mod keep_accessory;
pub mod charging;
pub mod climate;
pub mod schedules;
pub mod mqtt_wire;
pub mod sentry_mate_mqtt;
pub mod carlink;
pub mod winter_precondition;
pub mod battery_heat;
pub mod storage_repair;
pub mod storage_health;
pub mod usb_store;
pub mod uas_quirk;
pub mod profile;
pub mod wifi_firmware;
pub mod device_status;
pub mod integration;

pub use auth::{AuthState, init_auth};
pub use router::build_router;

use axum::Json;
use axum::http::StatusCode;
use serde::Serialize;

/// Standard JSON response helper.
pub fn json_response<T: Serialize>(status: StatusCode, data: T) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::to_value(data).unwrap_or_default()))
}

/// Standard error response.
pub fn json_error(status: StatusCode, msg: &str) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({"error": msg})))
}

/// Standard success response.
pub fn json_ok() -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::OK, Json(serde_json::json!({"success": true})))
}

/// Canonicalize longitudes to [-180, 180) for map world copies and storage.
/// Geofence calculations tolerate ±360; this keeps displayed values consistent.
pub fn normalize_lon(lon: f64) -> f64 {
    (lon + 180.0).rem_euclid(360.0) - 180.0
}

/// Process-wide shared `reqwest` client for the outbound community /
/// notification proxies.
///
/// Call sites set request-specific timeouts; the client timeout is only a
/// backstop. Sharing preserves connection pooling across requests.
pub fn http_client() -> &'static reqwest::Client {
    use std::sync::OnceLock;
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        sentryusb_tls::client_builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| sentryusb_tls::client())
    })
}

#[cfg(test)]
mod tests {
    use super::normalize_lon;

    #[test]
    fn normalize_lon_wraps_world_copies() {
        assert!((normalize_lon(-221.5) - 138.5).abs() < 1e-9);
        assert!((normalize_lon(538.5) - 178.5).abs() < 1e-9);
        assert!((normalize_lon(-540.0) - (-180.0)).abs() < 1e-9);
        assert!((normalize_lon(540.0) - (-180.0)).abs() < 1e-9);
    }

    /// `/root/bin/remountfs_rw` leaves / and the boot partition writable
    /// until the next reboot: a settings save takes a `WritableRoot` guard,
    /// which puts read-only back, instead (or nothing, for a file on /mutable).
    #[test]
    fn no_settings_save_runs_the_raw_remount() {
        let raw = ["\"-c\", \"/root/bin/", "remountfs_rw\""].concat();
        let mut dirs = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut seen = 0;
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    seen += 1;
                    let text = std::fs::read_to_string(&p).unwrap();
                    assert!(!text.contains(&raw), "{} runs the raw remountfs_rw", p.display());
                }
            }
        }
        assert!(seen > 10);
    }

    #[test]
    fn normalize_lon_half_open_range() {
        assert!((normalize_lon(180.0) - (-180.0)).abs() < 1e-9);
        assert!((normalize_lon(-180.0) - (-180.0)).abs() < 1e-9);
    }

    #[test]
    fn normalize_lon_in_range_unchanged() {
        for v in [-179.999, -98.35, 0.0, 138.6, 179.999] {
            assert!((normalize_lon(v) - v).abs() < 1e-9);
        }
    }
}
