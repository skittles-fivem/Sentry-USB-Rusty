//! System actions: reboot, toggle drives, BLE pair, speedtest, SSH, diagnostics, RTC.

use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use sentryusb_ble_health::{
    DEFAULT_HEALTH_PATH, FaultKind, clear_all_at, read_at, record_fault_at,
};
use crate::router::AppState;

/// POST /api/system/reboot
///
/// Goes through the bounded path (crate::power): a guard forces the reboot if
/// a hung stop holds it up, and the shutdown log records how far it got.
pub async fn reboot() -> (StatusCode, Json<serde_json::Value>) {
    tokio::spawn(async {
        if let Err(e) = crate::power::request_reboot("Reboot button in the web UI").await {
            tracing::error!("reboot: {e:#}");
        }
    });
    crate::json_ok()
}

/// Starts shutdown asynchronously through the same bounded path as reboot.
pub async fn shutdown() -> (StatusCode, Json<serde_json::Value>) {
    tokio::spawn(async {
        if let Err(e) = crate::power::request_poweroff("Shut down button in the web UI").await {
            tracing::error!("poweroff: {e:#}");
        }
    });
    crate::json_ok()
}

/// Tells archiveloop's drive watchdog that the user turned the USB drives off
/// on purpose, so it doesn't reconnect them after 5 minutes. In /tmp, so a
/// reboot clears it; the watchdog also clears it once the drive is presented.
const DRIVES_USER_OFF_MARKER: &str = "/tmp/sentryusb_drives_user_off";

fn set_drives_user_off(off: bool) {
    let r = if off {
        std::fs::write(DRIVES_USER_OFF_MARKER, b"off\n")
    } else {
        match std::fs::remove_file(DRIVES_USER_OFF_MARKER) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    };
    if let Err(e) = r {
        tracing::warn!("drives-off marker {}: {}", DRIVES_USER_OFF_MARKER, e);
    }
}

/// What a drives request asks for: `Some(true)` connect, `Some(false)`
/// disconnect, `None` (no body, an older page) the opposite of what is now.
fn wanted_drives(body: &str) -> Result<Option<bool>, serde_json::Error> {
    #[derive(serde::Deserialize)]
    struct Wanted {
        connected: bool,
    }
    if body.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str::<Wanted>(body).map(|w| Some(w.connected))
}

pub(crate) const DRIVE_BUSY: &str = "The Pi is working on the drive. It reconnects to the car when it is done.";

/// POST /api/system/toggle-drives — `{"connected": true | false}`. Does nothing
/// when the drives are that way already.
pub async fn toggle_drives(State(_s): State<AppState>, body: String) -> (StatusCode, Json<serde_json::Value>) {
    let Ok(wanted) = wanted_drives(&body) else {
        return crate::json_error(StatusCode::BAD_REQUEST, "Expected {\"connected\": true} or {\"connected\": false}");
    };
    // Serialize user toggles with archive and watchdog gadget cycles.
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        if wanted == Some(true) {
            // Whatever happens below, archiveloop's watchdog may reconnect.
            set_drives_user_off(false);
        }
        // archiveloop holds this from taking the drive down until the Pi has
        // unmounted it again.
        let _cycle = sentryusb_gadget::cycle_lock::acquire(Duration::from_secs(30)).map_err(|e| {
            tracing::info!("drives request: {e}");
            DRIVE_BUSY.to_string()
        })?;
        // The previous lock holder may have changed state.
        let was_active = sentryusb_gadget::is_active();
        let connect = wanted.unwrap_or(!was_active);
        if connect == was_active {
            set_drives_user_off(!connect);
            return Ok(());
        }
        let r = if connect {
            // As in gadget_enable: not while a repair works on the storage.
            let _no_repair = crate::storage_repair::try_pause_repairs()
                .ok_or("A storage repair is running. The USB drive reconnects when it finishes.")?;
            let _media = MediaHold::take()?;
            if !sentryusb_gadget::wait_images_detached(Duration::from_secs(5)) {
                return Err(DRIVE_BUSY.into());
            }
            sentryusb_gadget::enable()
        } else {
            // Marked before disabling, so the watchdog never sees the drive
            // gone without it.
            set_drives_user_off(true);
            sentryusb_gadget::disable()
        };
        // Turned on, or a turn-off that failed and left the drive presented.
        if (r.is_ok() && connect) || (r.is_err() && !connect && sentryusb_gadget::is_active()) {
            set_drives_user_off(false);
        }
        r.map_err(|e| format!("Could not {} the USB drives: {e}", if connect { "connect" } else { "disconnect" }))
    })
    .await;
    match result {
        Ok(Ok(())) => crate::json_ok(),
        Ok(Err(msg)) => crate::json_error(StatusCode::CONFLICT, &msg),
        Err(e) => crate::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("USB gadget task panicked: {}", e),
        ),
    }
}

/// Keeps the web UI's Music, LightShow and Boombox mounts (autofs) away while
/// the drives go to the car, like archiveloop's release_www_media_mounts.
/// Only with the gadget cycle lock held.
pub(crate) struct MediaHold;

impl MediaHold {
    /// Must match WWW_MEDIA_HOLD in run/archiveloop and run/auto.www.
    const PATH: &str = "/run/sentryusb-media-held";

    pub(crate) fn take() -> Result<Self, String> {
        if let Err(e) = std::fs::write(Self::PATH, b"") {
            tracing::warn!("{}: {e}", Self::PATH);
        }
        let hold = MediaHold;
        for name in ["Music", "LightShow", "Boombox"] {
            let dir = format!("/var/www/html/fs/{name}");
            for attempt in 0..5 {
                let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
                if !mounted_not_autofs(&mounts, &dir) {
                    break;
                }
                if attempt > 0 {
                    std::thread::sleep(Duration::from_secs(1));
                }
                let done = std::process::Command::new("umount").arg(&dir).status().is_ok_and(|s| s.success());
                if !done && attempt == 4 {
                    return Err(format!("{name} is in use in Files. Close it and try again."));
                }
            }
        }
        Ok(hold)
    }
}

impl Drop for MediaHold {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(Self::PATH);
    }
}

pub(crate) fn mounted_not_autofs(mounts: &str, dir: &str) -> bool {
    mounts.lines().any(|line| {
        let mut fields = line.split_whitespace().skip(1);
        fields.next() == Some(dir) && fields.next().is_some_and(|fstype| fstype != "autofs")
    })
}

/// Idempotently enables the gadget without reacquiring archiveloop's cycle lock.
pub async fn gadget_enable() -> (StatusCode, Json<serde_json::Value>) {
    // A repair mounts the drive briefly to replay its log; presenting it to
    // the car then would put the car on a filesystem under repair.
    let Some(_no_repair) = crate::storage_repair::try_pause_repairs() else {
        return crate::json_error(
            StatusCode::CONFLICT,
            "A storage repair is running. The USB drive reconnects when it finishes.",
        );
    };
    match tokio::task::spawn_blocking(|| {
        sentryusb_gadget::validate_storage()?;
        anyhow::ensure!(
            sentryusb_gadget::is_active() || !sentryusb_gadget::car_drive_mounted_rw(),
            "the Pi still has the car's drive mounted"
        );
        if sentryusb_gadget::is_active() { Ok(()) } else { sentryusb_gadget::enable() }
            .inspect(|()| set_drives_user_off(false))
    }).await {
        Ok(Ok(())) => crate::json_ok(),
        Ok(Err(e)) => crate::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("USB gadget enable failed: {}", e),
        ),
        Err(e) => crate::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("USB gadget task panicked: {}", e),
        ),
    }
}

/// POST /api/system/gadget-disable — idempotent set-to-inactive.
pub async fn gadget_disable() -> (StatusCode, Json<serde_json::Value>) {
    if !sentryusb_gadget::is_active() {
        return crate::json_ok();
    }
    set_drives_user_off(true);
    match tokio::task::spawn_blocking(sentryusb_gadget::disable).await {
        Ok(Ok(())) => crate::json_ok(),
        Ok(Err(e)) => crate::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("USB gadget disable failed: {}", e),
        ),
        Err(e) => crate::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("USB gadget task panicked: {}", e),
        ),
    }
}

/// The request archiveloop's waits look for every second or so; the archive
/// cycle that starts uses it up. Must match run/archiveloop.
const ARCHIVE_REQUEST: &str = "/tmp/archive_is_reachable";

/// POST /api/system/trigger-sync — start an archive as soon as possible: now,
/// or right after the archive or check that is running (a check at home stops
/// early for it). `started` is true once a cycle runs because of it.
pub async fn trigger_sync(State(_s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    let archive_system = tokio::task::spawn_blocking(|| {
        sentryusb_config::parse_file(sentryusb_config::find_config_path())
            .ok()
            .and_then(|(active, _)| active.get("ARCHIVE_SYSTEM").cloned())
    })
    .await
    .ok()
    .flatten();
    if archive_system.as_deref() == Some("none") {
        return crate::json_error(StatusCode::BAD_REQUEST, "No archive server is set up");
    }
    let control = sentryusb_drives::archive_control::ArchiveControl::default;
    let busy = control().active_cycle().is_some();
    if let Err(e) = std::fs::write(ARCHIVE_REQUEST, b"") {
        return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not save the request: {e}"));
    }
    let mut started = false;
    let mut reachable = true;
    if !busy {
        // Travel Mode's timeouts: a slow link is not an absent server.
        let probe = format!("export ARCHIVE_PING_TIMEOUT=4 ARCHIVE_SSH_TIMEOUT=8; {}", crate::auto_update::ARCHIVE_REACHABILITY_PROBE);
        reachable = sentryusb_shell::run_with_timeout(Duration::from_secs(15), "bash", &["-c", &probe]).await.is_ok();
        for _ in 0..if reachable { 12 } else { 0 } {
            started = control().active_cycle().is_some();
            if started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    (StatusCode::OK, Json(serde_json::json!({
        "success": true,
        "started": started,
        "message": trigger_sync_message(busy, reachable, started),
    })))
}

fn trigger_sync_message(busy: bool, reachable: bool, started: bool) -> &'static str {
    if busy {
        "An archive or check is running. The next archive starts when it finishes."
    } else if !reachable {
        "The archive server can't be reached. Archiving starts when it can."
    } else if started {
        "Archiving started."
    } else {
        "Archiving starts in a moment."
    }
}

#[derive(serde::Deserialize)]
pub struct CancelArchiveRequest {
    cycle_id: String,
}

/// Cancel only the cycle the dashboard displayed. Cleanup remains owned by
/// archiveloop; acknowledging this request does not claim that it has stopped.
pub async fn cancel_archive(
    State(state): State<AppState>,
    Json(request): Json<CancelArchiveRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    let result = tokio::task::spawn_blocking(move ||
        sentryusb_drives::archive_control::ArchiveControl::default().request_cancel(&request.cycle_id)
    ).await.unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
    match result {
        Ok(_guard) => {
            // Also an archive asked for while this one ran.
            let _ = std::fs::remove_file(ARCHIVE_REQUEST);
            state.cloud.uploader.cancel_archive_work();
            crate::json_response(StatusCode::ACCEPTED, serde_json::json!({"success": true}))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::json_error(StatusCode::CONFLICT, "archive cycle has already ended; refresh status")
        }
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BlePairRequest {
    #[serde(default)]
    driver_key: bool,
}

fn ble_pair_role(body: &str) -> Result<sentryusb_tesla_ble::pairing::PairingRole, serde_json::Error> {
    // Older clients post an empty body. Preserve Owner unless explicitly opted in.
    let request: BlePairRequest = if body.trim().is_empty() {
        BlePairRequest::default()
    } else {
        serde_json::from_str(body)?
    };
    Ok(if request.driver_key {
        sentryusb_tesla_ble::pairing::PairingRole::Driver
    } else {
        sentryusb_tesla_ble::pairing::PairingRole::Owner
    })
}

/// POST /api/system/ble-pair
pub async fn ble_pair(State(s): State<AppState>, body: String) -> (StatusCode, Json<serde_json::Value>) {
    let role = match ble_pair_role(&body) {
        Ok(role) => role,
        Err(_) => return crate::json_error(
            StatusCode::BAD_REQUEST,
            "Expected a JSON object with an optional driver_key boolean",
        ),
    };
    // BLE enablement is the security boundary for vehicle key operations.
    if !crate::ble::is_ble_enabled() {
        return crate::json_error(
            StatusCode::BAD_REQUEST,
            "BLE is disabled in settings — enable it before pairing",
        );
    }

    let config_path = sentryusb_config::find_config_path();
    let vin = match sentryusb_config::parse_file(config_path) {
        Ok((active, _)) => active.get("TESLA_BLE_VIN").cloned().unwrap_or_default(),
        Err(_) => String::new(),
    };

    if vin.is_empty() {
        return crate::json_error(StatusCode::BAD_REQUEST, "TESLA_BLE_VIN not configured");
    }

    let hub = s.hub.clone();
    tokio::spawn(async move {
        hub.broadcast("ble_status", serde_json::json!({"status": "pairing"}));

        // Prefer the telemetry daemon's existing vehicle connection to avoid
        // consuming another BLE slot; the action binary can connect directly.
        // Successful WithResponse writes confirm delivery of the pairing request.
        let result = sentryusb_shell::run_with_timeout(
            Duration::from_secs(120),
            "/root/bin/sentryusb-ble-action",
            &[role.pair_verb()],
        ).await;

        match result {
            Ok(output) => {
                hub.broadcast(
                    "ble_status",
                    serde_json::json!({"status": "waiting", "output": output.trim()}),
                );
            }
            Err(e) => {
                // Translate slot exhaustion into actionable guidance.
                let detail = e.to_string();
                let lower = detail.to_lowercase();
                let msg = if lower.contains("maximum number of ble")
                    || lower.contains("slot likely held")
                    || lower.contains("connect timed out")
                    || lower.contains("could not reach vehicle")
                {
                    "Couldn't reach the car to send the pairing request — its Bluetooth \
                     connection slots are likely full. Turn off Bluetooth on any phones near \
                     the car (and move other paired phones away), make sure the car is awake \
                     and within a few metres, then retry pairing."
                        .to_string()
                } else if lower.contains("is empty (0 bytes)")
                    || lower.contains("malformedframing")
                    || lower.contains("parsing pem envelope")
                {
                    // A truncated/empty key file. Previously this fell through
                    // to the raw `detail`, so the UI showed the bare upstream
                    // string "parsing PEM envelope: malformedframing", which
                    // tells a user nothing. Pairing cannot proceed until the
                    // key is rebuilt, and rebuilding invalidates any existing
                    // enrolment, so say both things.
                    "The BLE key file is empty or corrupt — key generation was interrupted \
                     (most often by a power cut or a read-only filesystem). Regenerate the \
                     key from Settings, or on the Pi run: sentryusb-ble-action keygen. \
                     You will then need to pair with the car again — hold your NFC key card \
                     against the card reader when the car prompts you."
                        .to_string()
                } else {
                    detail
                };
                hub.broadcast(
                    "ble_status",
                    serde_json::json!({"status": "error", "error": msg}),
                );
            }
        }
    });

    (StatusCode::OK, Json(serde_json::json!({"status": "pairing_started"})))
}

/// Keeps the protected root filesystem writable while the guard is held.
fn remount_root_rw() -> sentryusb_config::rootfs::WritableRoot {
    sentryusb_config::rootfs::WritableRoot::acquire()
}

/// Persists pairing state on the read-only-root image after remounting.
fn set_ble_paired_marker(paired: bool) {
    let _rw = remount_root_rw();
    // Missing markers are already unpaired.
    let ignore_missing = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    if paired {
        if let Err(e) = std::fs::write("/root/.ble/paired", "1") {
            tracing::warn!("failed to write /root/.ble/paired: {e}");
        }
        if let Err(e) = std::fs::remove_file("/root/.ble/key_pending_pairing") {
            if !ignore_missing(&e) {
                tracing::warn!("failed to clear /root/.ble/key_pending_pairing: {e}");
            }
        }
    } else if let Err(e) = std::fs::remove_file("/root/.ble/paired") {
        if !ignore_missing(&e) {
            tracing::warn!("failed to remove /root/.ble/paired: {e}");
        }
    }
}

/// Clears phone-side bonds and claim state without disrupting the vehicle link.
/// The app generates and pushes a fresh PIN during the subsequent re-claim.
pub async fn ble_reset_pair(State(_s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    // Preserve vehicle and other keyless cache entries.
    let removed = remove_phone_bonds().await;

    // Clear the app PIN so a fresh claim can succeed.
    let rw = remount_root_rw();
    let mut pin_cleared = false;
    for p in ["/root/.sentryusb/ble-pin", "/boot/firmware/BLE_PIN"] {
        match std::fs::remove_file(p) {
            Ok(()) => pin_cleared = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("ble-reset: failed to remove {p}: {e}"),
        }
    }
    // The claim's web-login binding goes with it (the next claim rewrites it).
    if let Err(e) = std::fs::remove_file("/root/.sentryusb/ble-pin-web-auth") {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!("ble-reset: failed to remove web login binding: {e}");
        }
    }
    drop(rw);

    // Restart only the phone-facing GATT server.
    let restarted = sentryusb_shell::run_with_timeout(
        Duration::from_secs(20),
        "systemctl",
        &["restart", "sentryusb-ble.service"],
    )
    .await
    .is_ok();

    (StatusCode::OK, Json(serde_json::json!({
        "status": "reset",
        "removed_bonds": removed,
        "pin_cleared": pin_cleared,
        "ble_service_restarted": restarted,
    })))
}

/// Removes bonded phone clients while preserving the keyless vehicle peer.
async fn remove_phone_bonds() -> Vec<String> {
    let mut removed = Vec::new();
    let adapters = match std::fs::read_dir("/var/lib/bluetooth") {
        Ok(d) => d,
        Err(_) => return removed,
    };
    for adapter in adapters.flatten() {
        let apath = adapter.path();
        if !apath.is_dir() {
            continue;
        }
        let peers = match std::fs::read_dir(&apath) {
            Ok(d) => d,
            Err(_) => continue,
        };
        for peer in peers.flatten() {
            let ppath = peer.path();
            let mac = peer.file_name().to_string_lossy().to_string();
            if !is_mac_dir(&mac) {
                continue;
            }
            let info = std::fs::read_to_string(ppath.join("info")).unwrap_or_default();
            if is_tesla_peer(&info) || !has_bond_key(&info) {
                continue;
            }
            let _ = sentryusb_shell::run_with_timeout(
                Duration::from_secs(10),
                "bluetoothctl",
                &["remove", &mac],
            )
            .await;
            // Remove on-disk state if BlueZ did not know the bond.
            let _ = std::fs::remove_dir_all(&ppath);
            removed.push(mac);
        }
    }
    removed
}

/// `XX:XX:XX:XX:XX:XX` — a BlueZ peer directory name.
fn is_mac_dir(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The peer's advertised `Name=` from its BlueZ `info` file, if present.
fn info_name(info: &str) -> Option<&str> {
    info.lines().find_map(|l| l.strip_prefix("Name=").map(str::trim))
}

/// Recognizes the vehicle's `S<hex>C` advertised-name format.
fn is_tesla_peer(info: &str) -> bool {
    match info_name(info) {
        Some(name) => {
            let b = name.as_bytes();
            b.len() >= 10
                && b[0] == b'S'
                && b[b.len() - 1] == b'C'
                && b[1..b.len() - 1].iter().all(u8::is_ascii_hexdigit)
        }
        None => false,
    }
}

/// Returns true when a BlueZ peer has persisted bond material.
fn has_bond_key(info: &str) -> bool {
    info.contains("[LinkKey]")
        || info.contains("[LongTermKey]")
        || info.contains("[PeripheralLongTermKey]")
        || info.contains("[SlaveLongTermKey]")
}

/// GET /api/system/ble-status
pub async fn ble_status(
    State(_s): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let pub_exists = std::path::Path::new("/root/.ble/key_public.pem").exists();
    let priv_exists = std::path::Path::new("/root/.ble/key_private.pem").exists();

    // Every response includes the VIN for the pairing form.
    let config_path = sentryusb_config::find_config_path();
    let vin = match sentryusb_config::parse_file(config_path) {
        Ok((active, _)) => active.get("TESLA_BLE_VIN").cloned().unwrap_or_default(),
        Err(_) => String::new(),
    };
    // Installation requires the native action binary and generated private key.
    let binaries_installed = std::path::Path::new("/root/bin/sentryusb-ble-action").exists()
        && priv_exists;

    if !pub_exists || !priv_exists {
        return (StatusCode::OK, Json(serde_json::json!({
            "status": "not_paired",
            "vin": vin,
            "binaries_installed": binaries_installed,
        })));
    }

    if vin.is_empty() {
        return (StatusCode::OK, Json(serde_json::json!({
            "status": "keys_generated",
            "vin": "",
            "binaries_installed": binaries_installed,
        })));
    }

    let health_path = std::path::Path::new(DEFAULT_HEALTH_PATH);
    let repair_required = match read_at(health_path) {
        Ok(record) => record.is_some_and(|record| record.fault == FaultKind::RepairRequired),
        Err(e) => {
            tracing::warn!("could not read BLE health record for pairing status: {e}");
            false
        }
    };

    // Avoid a vehicle probe for lightweight status polling.
    if params.get("quick").map(|v| v.as_str()) == Some("true") {
        if repair_required {
            return (StatusCode::OK, Json(serde_json::json!({
                "status": "repair_required",
                "vin": vin,
                "binaries_installed": binaries_installed,
                "note": "Re-pair from the BLE card and tap your key card on the center console",
            })));
        }
        if std::path::Path::new("/root/.ble/paired").exists() {
            return (StatusCode::OK, Json(serde_json::json!({
                "status": "paired",
                "vin": vin,
                "binaries_installed": binaries_installed,
            })));
        }
        if std::path::Path::new("/root/.ble/key_pending_pairing").exists() {
            return (StatusCode::OK, Json(serde_json::json!({
                "status": "keys_generated",
                "vin": vin,
                "binaries_installed": binaries_installed,
            })));
        }
        set_ble_paired_marker(true);
        return (StatusCode::OK, Json(serde_json::json!({
            "status": "paired",
            "vin": vin,
            "binaries_installed": binaries_installed,
        })));
    }

    // The action binary reuses daemon IPC when available and emits one status token.
    let probe = sentryusb_shell::run_with_timeout(
        Duration::from_secs(20),
        "/root/bin/sentryusb-ble-action",
        &["session-info"],
    )
    .await;
    let token = probe.as_deref().map(str::trim).unwrap_or("");

    match token {
        "PAIRED" => {
            // Refresh the live BLE-success timestamp.
            crate::ble::mark_ble_success();
            if let Err(e) = clear_all_at(health_path) {
                tracing::warn!("could not clear BLE repair-required health after pairing: {e}");
            }
            set_ble_paired_marker(true);
            (StatusCode::OK, Json(serde_json::json!({
                "status": "paired",
                "vin": vin,
                "binaries_installed": binaries_installed,
            })))
        }
        "NOT_PAIRED" => {
            // Clear pairing only after an explicit vehicle rejection.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0);
            if let Err(e) = record_fault_at(health_path, FaultKind::RepairRequired, now) {
                tracing::warn!("could not persist BLE repair-required health: {e}");
            }
            set_ble_paired_marker(false);
            (StatusCode::OK, Json(serde_json::json!({
                "status": "keys_generated",
                "vin": vin,
                "binaries_installed": binaries_installed,
                "note": "Car reports this key is not paired -- re-pair from the BLE card and tap your card on the console",
            })))
        }
        _ => {
            // Transport or configuration failure cannot disprove pairing.
            if let Err(e) = &probe {
                tracing::warn!(
                    "ble session-info probe could not run ({e:#}); leaving paired marker unchanged"
                );
            }
            let paired = std::path::Path::new("/root/.ble/paired").exists();
            (StatusCode::OK, Json(serde_json::json!({
                "status": if paired { "paired" } else { "keys_generated" },
                "vin": vin,
                "binaries_installed": binaries_installed,
                "note": "Could not verify pairing right now (car asleep or BLE radio busy); status unchanged",
            })))
        }
    }
}

/// Streams 64 MB using one process-cached random 64 KiB chunk.
static SPEEDTEST_CHUNK: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

fn speedtest_chunk() -> &'static Vec<u8> {
    SPEEDTEST_CHUNK.get_or_init(|| {
        let mut buf = vec![0u8; 65536];
        for chunk in buf.chunks_mut(8) {
            let val = rand::random::<u64>();
            let bytes = val.to_le_bytes();
            let len = chunk.len().min(8);
            chunk[..len].copy_from_slice(&bytes[..len]);
        }
        buf
    })
}

pub async fn speedtest(State(_s): State<AppState>) -> impl IntoResponse {
    use axum::body::Body;

    let chunk = speedtest_chunk();
    let stream = tokio_stream::iter(
        (0..1000).map(move |_| Ok::<_, std::convert::Infallible>(chunk.clone()))
    );

    (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "application/octet-stream"),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        Body::from_stream(stream),
    )
}

/// Upload speedtests stop counting past this many bytes.
const SPEEDTEST_UPLOAD_MAX_BYTES: u64 = 1 << 30;

/// POST /api/system/speedtest/upload counts and discards the request body
/// as it streams in (nothing is buffered), replying `{"bytes", "ms"}`.
/// Clients run several in parallel, like the download test.
pub async fn speedtest_upload(body: axum::body::Body) -> impl IntoResponse {
    use futures_util::StreamExt;

    let started = std::time::Instant::now();
    let mut bytes: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => {
                bytes += chunk.len() as u64;
                if bytes > SPEEDTEST_UPLOAD_MAX_BYTES {
                    return crate::json_error(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "speedtest upload is limited to 1 GiB",
                    );
                }
            }
            Err(e) => {
                return crate::json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("speedtest upload interrupted: {e}"),
                );
            }
        }
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "bytes": bytes,
            "ms": started.elapsed().as_millis() as u64,
        })),
    )
}

/// GET /api/system/ping answers immediately with a tiny uncached body for
/// latency and jitter measurement.
pub async fn ping() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "ok": true })),
    )
}

/// GET /api/system/rtc-status
pub async fn get_rtc_status(State(_s): State<AppState>) -> impl IntoResponse {
    let rtc_exists = std::path::Path::new("/dev/rtc0").exists();
    let mut rtc_time = String::new();
    if rtc_exists {
        if let Ok(out) = sentryusb_shell::run("hwclock", &["-r"]).await {
            rtc_time = out.trim().to_string();
        }
    }
    // RTC presence is stable at runtime, so cache it for five minutes.
    (
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "private, max-age=300")],
        Json(serde_json::json!({
            "available": rtc_exists,
            "time": rtc_time,
        })),
    )
}

/// Reports whether the clock is credible from NTP, RTC, or a recent epoch.
pub async fn get_clock_status(
    State(_s): State<AppState>,
) -> impl IntoResponse {
    let ntp_synced =
        std::path::Path::new("/run/systemd/timesync/synchronized").exists();
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 2025-01-01 00:00:00 UTC = 1735689600.
    let year_looks_recent = secs > 1_735_689_600;
    let synced = ntp_synced || year_looks_recent;
    let has_rtc = std::path::Path::new("/dev/rtc0").exists();

    // A short cache preserves visible NTP transitions while reducing polling.
    (
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "private, max-age=10")],
        Json(serde_json::json!({
            "synced": synced,
            "has_rtc": has_rtc,
            "ntp_synced": ntp_synced,
            // RTC users do not need the unsynchronized-clock warning.
            "show_warning": !synced && !has_rtc,
        })),
    )
}

/// GET /api/system/ssh-pubkey
pub async fn get_ssh_pubkey(State(_s): State<AppState>) -> impl IntoResponse {
    let pub_key = std::fs::read_to_string("/root/.ssh/id_ed25519.pub")
        .or_else(|_| std::fs::read_to_string("/root/.ssh/id_rsa.pub"))
        .unwrap_or_default();
    // Public keys change only through explicit regeneration.
    (
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "private, max-age=3600")],
        Json(serde_json::json!({"public_key": pub_key.trim()})),
    )
}

/// POST /api/system/ssh-keygen
pub async fn generate_ssh_key(State(_s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();

    let key_path = "/root/.ssh/id_ed25519";
    let _ = std::fs::remove_file(key_path);
    let _ = std::fs::remove_file(format!("{}.pub", key_path));
    let _ = std::fs::create_dir_all("/root/.ssh");

    match sentryusb_shell::run_with_timeout(
        Duration::from_secs(15),
        "ssh-keygen",
        &["-t", "ed25519", "-f", key_path, "-N", "", "-C", "sentryusb"],
    ).await {
        Ok(_) => {
            let pub_key = std::fs::read_to_string(format!("{}.pub", key_path)).unwrap_or_default();
            (StatusCode::OK, Json(serde_json::json!({"public_key": pub_key.trim()})))
        }
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Failed to generate SSH key: {}", e)),
    }
}

#[cfg(test)]
mod pairing_role_tests {
    use super::ble_pair_role;
    use sentryusb_tesla_ble::pairing::PairingRole;

    #[test]
    fn owner_is_default_and_driver_requires_explicit_opt_in() {
        for body in ["", "  ", "{}", r#"{"driver_key":false}"#] {
            assert_eq!(ble_pair_role(body).unwrap(), PairingRole::Owner);
        }
        assert_eq!(ble_pair_role(r#"{"driver_key":true}"#).unwrap(), PairingRole::Driver);
    }

    #[test]
    fn malformed_requests_do_not_silently_pair_as_owner() {
        for body in ["null", "true", "{", r#"{"driver_key":"true"}"#, r#"{"role":"driver"}"#] {
            assert!(ble_pair_role(body).is_err(), "accepted {body}");
        }
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;

    #[test]
    fn drives_requests_name_the_wanted_state() {
        assert_eq!(wanted_drives("").unwrap(), None);
        assert_eq!(wanted_drives(r#"{"connected":true}"#).unwrap(), Some(true));
        assert_eq!(wanted_drives(r#"{"connected": false}"#).unwrap(), Some(false));
        for body in ["{}", "true", r#"{"connected":"yes"}"#, "{"] {
            assert!(wanted_drives(body).is_err(), "accepted {body}");
        }
    }

    #[test]
    fn an_autofs_trigger_is_not_a_media_mount() {
        let mounts = "auto /var/www/html/fs/Music autofs rw 0 0\n/dev/loop3p1 /var/www/html/fs/Boombox vfat rw 0 0\n";
        assert!(!mounted_not_autofs(mounts, "/var/www/html/fs/Music"));
        assert!(mounted_not_autofs(mounts, "/var/www/html/fs/Boombox"));
        assert!(!mounted_not_autofs(mounts, "/var/www/html/fs/LightShow"));
    }

    #[test]
    fn archive_now_says_what_happens() {
        assert!(trigger_sync_message(true, true, false).contains("when it finishes"));
        assert!(trigger_sync_message(false, false, false).contains("can't be reached"));
        assert_eq!(trigger_sync_message(false, true, true), "Archiving started.");
    }

    /// The two sides of the shared files are in different languages.
    #[test]
    fn shell_scripts_use_the_same_files() {
        let archiveloop = include_str!("../../../run/archiveloop");
        assert!(archiveloop.contains(&format!("rm -f {ARCHIVE_REQUEST} ")));
        assert!(archiveloop.contains(&format!("WWW_MEDIA_HOLD:-{}}}", MediaHold::PATH)));
    }
}
