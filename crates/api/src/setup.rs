//! Setup wizard configuration API.
//!
//! STARTED and FINISHED markers let setup resume completed phases after a
//! required reboot. A final successful phase replaces STARTED with FINISHED.

use std::sync::atomic::{AtomicBool, Ordering};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use tracing::info;

use sentryusb_setup::erase_check::{self, Erasure};

use crate::router::AppState;

static SETUP_RUNNING: AtomicBool = AtomicBool::new(false);

/// For background jobs that must stay out of setup's way: `(finished,
/// running)`. Running is a run started from the web UI, or one started
/// elsewhere (CLI, first boot, continuing after its own restart) that
/// hasn't finished, as `get_setup_status` reports it.
pub(crate) fn background_view() -> std::io::Result<(bool, bool)> {
    let finished = setup_finished_checked()?;
    let running = SETUP_RUNNING.load(Ordering::Relaxed) || (!finished && is_setup_started());
    Ok((finished, running))
}

const SETUP_FINISHED_PATHS: &[&str] = &[
    "/sentryusb/SENTRYUSB_SETUP_FINISHED",
    "/boot/firmware/SENTRYUSB_SETUP_FINISHED",
    "/boot/SENTRYUSB_SETUP_FINISHED",
];

const SETUP_STARTED_PATHS: &[&str] = &[
    "/sentryusb/SENTRYUSB_SETUP_STARTED",
    "/boot/firmware/SENTRYUSB_SETUP_STARTED",
    "/boot/SENTRYUSB_SETUP_STARTED",
];

/// Left by "Apply at next restart": the saved config is applied by a setup
/// run when the Pi next starts. On /mutable, so leaving it needs no writable
/// root.
const APPLY_ON_RESTART_MARKER: &str = "/mutable/sentryusb-apply-on-restart";

/// A run left for this start is being checked, before it counts as running.
static STARTING_AT_BOOT: AtomicBool = AtomicBool::new(false);

pub(crate) fn starting_at_boot() -> bool {
    STARTING_AT_BOOT.load(Ordering::SeqCst)
}

struct StartingAtBoot;

impl Drop for StartingAtBoot {
    fn drop(&mut self) {
        STARTING_AT_BOOT.store(false, Ordering::SeqCst);
    }
}

pub(crate) fn apply_on_restart_pending() -> bool {
    std::path::Path::new(APPLY_ON_RESTART_MARKER).exists()
}

/// Whether a setup run left for this restart should start now. A run is
/// started only once its marker is gone: a marker that cannot be removed
/// would otherwise start a run, and a restart, on every boot.
fn should_apply_on_restart(finished: bool, marker_removed: bool) -> bool {
    finished && marker_removed
}

fn is_setup_finished() -> bool {
    SETUP_FINISHED_PATHS.iter().any(|p| std::path::Path::new(p).exists())
}

/// An unreadable completion marker must not enable a new-install privacy default.
pub(crate) fn setup_finished_checked() -> std::io::Result<bool> {
    for path in SETUP_FINISHED_PATHS {
        if std::path::Path::new(path).try_exists()? { return Ok(true); }
    }
    Ok(false)
}

fn is_setup_started() -> bool {
    SETUP_STARTED_PATHS.iter().any(|p| std::path::Path::new(p).exists())
}

/// Persistent failure state for page reloads and auto-resume decisions.
use sentryusb_setup::runner::SETUP_ERROR_MARKER;

#[derive(Debug, Clone, PartialEq)]
struct SetupFailure {
    /// "config" = user must fix settings (don't auto-retry);
    /// "transient" = network/apt/disk hiccup (safe to auto-retry on boot).
    kind: &'static str,
    message: String,
}

impl SetupFailure {
    /// Classify an `anyhow` error from the setup runner. Config-validation
    /// failures surface as a downcastable `sentryusb_setup::ConfigError`.
    fn from_error(err: &anyhow::Error) -> Self {
        let kind = if err.downcast_ref::<sentryusb_setup::ConfigError>().is_some() {
            "config"
        } else {
            "transient"
        };
        SetupFailure { kind, message: format!("{err:#}") }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "kind": self.kind, "message": self.message })
    }

    fn parse(s: &str) -> Option<SetupFailure> {
        let v: serde_json::Value = serde_json::from_str(s).ok()?;
        // Unknown kinds remain retryable.
        let kind = if v.get("kind").and_then(|k| k.as_str()) == Some("config") {
            "config"
        } else {
            "transient"
        };
        let message = v
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        Some(SetupFailure { kind, message })
    }
}

/// The last run since the server started failed. With a finished setup that
/// is a run refused before it changed anything (its data drive is missing).
static LAST_RUN_FAILED: AtomicBool = AtomicBool::new(false);

/// Whether a recorded failure still applies. An active retry supersedes it,
/// and so does a finished setup, unless the failure is this boot's: releases
/// before the runner cleared the marker could leave one behind after a good
/// run.
fn failure_applies(running: bool, finished: bool, failed_this_boot: bool) -> bool {
    !running && (!finished || failed_this_boot)
}

/// Resume interrupted or transient failures, but wait for user correction of
/// configuration failures.
fn should_auto_resume(started: bool, finished: bool, failure: Option<&SetupFailure>) -> bool {
    started && !finished && failure.map_or(true, |f| f.kind != "config")
}

fn read_setup_failure() -> Option<SetupFailure> {
    SetupFailure::parse(&std::fs::read_to_string(SETUP_ERROR_MARKER).ok()?)
}

fn write_setup_failure(f: &SetupFailure) {
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
    let _ = std::fs::write(SETUP_ERROR_MARKER, f.to_json().to_string());
}

/// Best effort only: the boot partition is usually read-only here. The setup
/// runner clears the marker again once it has made the partition writable.
fn clear_setup_failure() {
    let _ = std::fs::remove_file(SETUP_ERROR_MARKER);
}

/// The erasures the owner confirmed for the run in progress, so that it can
/// go on by itself after its restarts, and only with those.
const SETUP_CONFIRMED_ERASURES: &str = "/sentryusb/SENTRYUSB_SETUP_CONFIRMED";

/// `None` for a run started by an earlier release, or outside the web app.
fn confirmed_erasures(file: &str) -> Option<Vec<String>> {
    Some(std::fs::read_to_string(file).ok()?.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
}

/// What a run of the saved config would erase that `confirmed` leaves out.
async fn unconfirmed_erasures(confirmed: &[String]) -> anyhow::Result<Vec<Erasure>> {
    let found = erase_check::saved_config_erasures().await?;
    Ok(erase_check::unconfirmed(&found, confirmed).into_iter().cloned().collect())
}

/// Start a run by itself after a restart, unless it would erase something
/// nobody agreed to: the settings can have changed since it was asked for.
/// `pending`: a run left for this restart. Refused, it stays pending, so that
/// Settings goes on saying that the changes are not applied.
fn spawn_setup_at_boot(hub: sentryusb_ws::Hub, confirmed: Vec<String>, pending: bool) {
    STARTING_AT_BOOT.store(true, Ordering::SeqCst);
    tokio::spawn(async move {
        let _starting = StartingAtBoot;
        let problem = match unconfirmed_erasures(&confirmed).await {
            Ok(left) if left.is_empty() => return spawn_setup(hub, confirmed),
            Ok(left) => {
                let what: Vec<String> = left.iter().map(|e| format!("{}: {}", e.label, e.reason)).collect();
                format!("Setup was not started, and nothing was changed: it would erase data. {} Apply the settings again to confirm it.",
                    what.join(" "))
            }
            Err(e) => format!("Setup was not started: the settings could not be read ({e})."),
        };
        tracing::warn!("[setup] {problem}");
        sentryusb_setup::readonly::ensure_boot_rw().await;
        write_setup_failure(&SetupFailure { kind: "config", message: problem });
        if pending && let Err(e) = std::fs::write(APPLY_ON_RESTART_MARKER, "") {
            tracing::warn!("[setup] Could not keep the pending restart: {e}");
        }
        LAST_RUN_FAILED.store(true, Ordering::SeqCst);
    });
}

fn erasures_json(erasures: &[Erasure]) -> serde_json::Value {
    erasures.iter().map(|e| serde_json::json!({
        "id": e.id, "key": e.key, "label": e.label, "reason": e.reason, "keep": e.keep,
    })).collect()
}

/// The answer to a run that would erase something unconfirmed; `None` when
/// it may start.
async fn refuse_unconfirmed(confirmed: &[String]) -> Option<(StatusCode, Json<serde_json::Value>)> {
    match unconfirmed_erasures(confirmed).await {
        Ok(left) if left.is_empty() => None,
        Ok(left) => Some((StatusCode::CONFLICT, Json(serde_json::json!({
            "error": "This would erase a drive. Confirm it in Settings first.",
            "erases": erasures_json(&left),
        })))),
        Err(e) => Some(crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Failed to read config: {e}"))),
    }
}

/// Call at server startup to resume an interrupted setup after reboot.
pub fn auto_resume_setup(hub: sentryusb_ws::Hub) {
    let finished = is_setup_finished();
    let failure = if failure_applies(false, finished, false) { read_setup_failure() } else { None };
    if should_auto_resume(is_setup_started(), finished, failure.as_ref()) {
        info!("[setup] Detected interrupted setup (STARTED marker present, no FINISHED). Auto-resuming...");
        match confirmed_erasures(SETUP_CONFIRMED_ERASURES) {
            Some(confirmed) => spawn_setup_at_boot(hub, confirmed, false),
            None => spawn_setup(hub, Vec::new()),
        }
    } else if apply_on_restart_pending()
        && should_apply_on_restart(finished, std::fs::remove_file(APPLY_ON_RESTART_MARKER).is_ok())
    {
        info!("[setup] Applying the settings saved for this restart...");
        spawn_setup_at_boot(hub, Vec::new(), true);
    } else if let Some(f) = failure.filter(|f| f.kind == "config") {
        // Leave configuration failures visible for an explicit retry.
        info!(
            "[setup] Last setup failed on a configuration error ({}). Not auto-resuming; awaiting user fix + retry.",
            f.message
        );
    }
}

/// GET /api/setup/status. Never kept by the browser: it says which boot answers.
pub async fn get_setup_status() -> impl axum::response::IntoResponse {
    ([(axum::http::header::CACHE_CONTROL, "no-store")], setup_status().await)
}

async fn setup_status() -> (StatusCode, Json<serde_json::Value>) {
    let running = SETUP_RUNNING.load(Ordering::Relaxed);
    let finished = match setup_finished_checked() {
        Ok(finished) => finished,
        Err(error) => {
            tracing::warn!("[setup] completion status could not be read: {error}");
            return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR,
                "Setup status could not be read. Try again.");
        }
    };

    let failure = if failure_applies(running, finished, LAST_RUN_FAILED.load(Ordering::SeqCst)) { read_setup_failure() } else { None };

    // A recorded failure makes STARTED terminal until the next retry.
    let effective_running = running || (!finished && is_setup_started() && failure.is_none());

    let mut body = serde_json::json!({
        "setup_finished": finished,
        "setup_running": effective_running,
        "apply_on_restart": !effective_running && apply_on_restart_pending(),
    });
    // Lets the wizard tell that the final reboot has happened even when it
    // never saw the Pi go offline (a fast reboot can hide behind a request
    // that waits instead of failing).
    if let Some(boot_id) = crate::update::read_boot_id() {
        body["boot_id"] = boot_id.into();
    }
    if let Some(f) = failure {
        body["error"] = f.to_json();
    }

    (StatusCode::OK, Json(body))
}

/// GET /api/setup/config
pub async fn get_setup_config(State(_s): State<AppState>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let config_path = sentryusb_config::find_config_path();
    match sentryusb_config::parse_file(config_path) {
        Ok((active, commented)) => {
            let mut merged = serde_json::Map::new();
            for (k, v) in &commented {
                merged.insert(k.clone(), serde_json::json!({
                    "value": v,
                    "active": false,
                }));
            }
            for (k, v) in &active {
                merged.insert(k.clone(), serde_json::json!({
                    "value": v,
                    "active": true,
                }));
            }
            // Configuration changes only through explicit PUT requests.
            (
                StatusCode::OK,
                [(axum::http::header::CACHE_CONTROL, "private, max-age=30")],
                Json(serde_json::Value::Object(merged)),
            )
                .into_response()
        }
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Failed to read config: {}", e)).into_response(),
    }
}

/// PUT /api/setup/config
pub async fn save_setup_config(
    State(s): State<AppState>,
    Json(body): Json<std::collections::HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    // Archive reachability probes consume ARCHIVE_SERVER; derive it for rsync
    // without overwriting an explicit value.
    let body = mirror_archive_server(body);

    let hostname = hostname_to_apply(&body, is_setup_finished());
    let config_path = sentryusb_config::find_config_path();
    let written = tokio::task::spawn_blocking(move || {
        let mut body = body;
        if let Ok((current, _)) = sentryusb_config::parse_file(config_path) {
            crate::usb_store::keep_store_identity(&mut body, &current);
        }
        let _change = sentryusb_setup::disk_images::lock_filesystem_change()?;
        let recorded = record_filesystem_change(config_path, &body)?;
        let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
        let written = sentryusb_config::write_file(config_path, &body);
        let mut followups = Vec::new();
        match &written {
            Ok(()) => {
                apply_kernel_settings(&body);
                followups = apply_wifi_preference(&body);
            }
            Err(_) => recorded.into_iter().for_each(|r| r.undo()),
        }
        written.map(|()| followups)
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("config write task failed: {e}")));
    match written {
        Ok(followups) => {
            for command in followups {
                let args: Vec<&str> = command[1..].iter().map(String::as_str).collect();
                let _ = sentryusb_shell::run_with_timeout(std::time::Duration::from_secs(10), &command[0], &args).await;
            }
            // HOME_ASSISTANT_ENABLED applies as soon as it is saved.
            crate::integration::reload_setting(&s.auth);
            match apply_saved_hostname(hostname).await {
                None => crate::json_ok(),
                Some(e) => (StatusCode::OK, Json(serde_json::json!({ "success": true, "hostname_error": e }))),
            }
        }
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Failed to write config: {}", e)),
    }
}

fn record_filesystem_change(
    config_path: &str,
    body: &std::collections::HashMap<String, String>,
) -> anyhow::Result<Option<sentryusb_setup::disk_images::FilesystemChangeRecord>> {
    let Ok((active, _)) = sentryusb_config::parse_file(config_path) else {
        return Ok(None);
    };
    sentryusb_setup::disk_images::record_filesystem_change(
        active.get("USE_EXFAT").map(String::as_str),
        body.get("USE_EXFAT").map(String::as_str),
        is_setup_finished(),
    )
    .map_err(|e| anyhow::anyhow!("could not record the USE_EXFAT change: {e}"))
}

/// The hostname a config save should apply at once: the saved name. None
/// when no name is saved (a Pi renamed by hand keeps its name until a setup
/// run), while the first setup is still to run (it sets the name itself),
/// and for a name that is not a valid one, which is left for the user to
/// correct.
fn hostname_to_apply(body: &std::collections::HashMap<String, String>, setup_finished: bool) -> Option<String> {
    if !setup_finished {
        return None;
    }
    let name = body.get("SENTRYUSB_HOSTNAME").map(|v| v.trim()).filter(|v| !v.is_empty())?;
    sentryusb_setup::system::is_valid_hostname(name).then(|| name.to_string())
}

/// The hostname applies as soon as it is saved: the Pi answers at the new
/// `<name>.local` without a restart. Nothing happens when it already has
/// the name. Returns why the Pi could not take it.
async fn apply_saved_hostname(hostname: Option<String>) -> Option<String> {
    let hostname = hostname?;
    if std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim() == hostname {
        return None;
    }
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
    match sentryusb_setup::system::apply_hostname(&hostname).await {
        Ok(true) => info!("[setup] Hostname is now {hostname}"),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!("[setup] Could not apply hostname {hostname}: {e:#}");
            return Some(format!("{e:#}"));
        }
    }
    None
}

/// Derive an rsync reachability host when ARCHIVE_SERVER is empty.
/// Rclone remotes are not hostnames and must not be mirrored.
/// Idempotent: a non-empty incoming ARCHIVE_SERVER wins.
fn mirror_archive_server(
    mut body: std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, String> {
    let system = body
        .get("ARCHIVE_SYSTEM")
        .map(|s| s.as_str())
        .unwrap_or("");
    let already_set = body
        .get("ARCHIVE_SERVER")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if already_set {
        return body;
    }
    if system != "rsync" {
        return body;
    }
    if let Some(v) = body.get("RSYNC_SERVER").cloned() {
        if !v.trim().is_empty() {
            body.insert("ARCHIVE_SERVER".to_string(), v);
        }
    }
    body
}

/// Shared logic: spawn the setup task in the background. `confirmed` is kept
/// for the restarts within the run.
fn spawn_setup(hub: sentryusb_ws::Hub, confirmed: Vec<String>) {
    if SETUP_RUNNING.swap(true, Ordering::SeqCst) {
        info!("[setup] Setup already running, skipping duplicate spawn");
        return;
    }
    if crate::usb_store::preparing() {
        SETUP_RUNNING.store(false, Ordering::SeqCst);
        info!("[setup] Not starting: a USB drive is being prepared");
        return;
    }

    tokio::spawn(async move {
        // Setup writes everywhere; a settings save finishing meanwhile must
        // not make root read-only under it. Held through the failure record
        // and its log line below, released when this task ends.
        let rw = sentryusb_config::rootfs::WritableRoot::acquire();
        if !rw.is_held() {
            SETUP_RUNNING.store(false, Ordering::SeqCst);
            tracing::error!("[setup] Not starting: the filesystem could not be made writable safely");
            hub.broadcast("setup", &serde_json::json!({
                "status": "error",
                "error": "The filesystem could not be made writable. Restart the Pi and try again.",
                "kind": "transient",
            }));
            return;
        }
        // The files below are on the boot partition, usually read-only.
        sentryusb_setup::readonly::ensure_boot_rw().await;
        // A new attempt supersedes the prior failure, and is the run that
        // was left for the next restart.
        LAST_RUN_FAILED.store(false, Ordering::SeqCst);
        clear_setup_failure();
        let _ = std::fs::remove_file(APPLY_ON_RESTART_MARKER);
        // Older ones must not stay behind when these can't be written.
        if let Err(e) = std::fs::write(SETUP_CONFIRMED_ERASURES, confirmed.join("\n")) {
            tracing::warn!("[setup] Could not keep what was confirmed: {e}");
            let _ = std::fs::remove_file(SETUP_CONFIRMED_ERASURES);
        }
        hub.broadcast("setup_status", &serde_json::json!({"status": "running"}));
        info!("[setup] Starting native Rust setup");

        let hub_progress = hub.clone();
        let hub_phase = hub.clone();
        let emitter = sentryusb_setup::runner::make_emitter(
            move |msg: &str| {
                hub_progress.broadcast("setup_progress", &serde_json::json!({"message": msg}));
            },
            move |id: &str, label: &str| {
                hub_phase.broadcast("setup_phase", &serde_json::json!({"id": id, "label": label}));
            },
        );

        let result = sentryusb_setup::runner::run_full_setup(emitter).await;

        // Persist the failure class (page reloads, auto-resume) before the
        // run reads as over.
        if let Err(e) = &result {
            write_setup_failure(&SetupFailure::from_error(e));
            LAST_RUN_FAILED.store(true, Ordering::SeqCst);
        }
        SETUP_RUNNING.store(false, Ordering::SeqCst);

        match result {
            Ok(()) => {
                hub.broadcast("setup", &serde_json::json!({"status": "complete"}));
            }
            Err(e) => {
                tracing::error!("[setup] Failed: {:#}", e);
                let failure = SetupFailure::from_error(&e);
                // Surface the terminal error in the wizard log as well as journalctl.
                let line = format!("ERROR: setup failed: {:#}", e);
                let stamped = format!(
                    "{} : {}",
                    tokio::process::Command::new("date")
                        .output()
                        .await
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_else(|_| "???".to_string()),
                    line,
                );
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open("/sentryusb/sentryusb-setup.log")
                {
                    use std::io::Write;
                    let _ = writeln!(f, "{}", stamped);
                }
                hub.broadcast("setup_progress", &serde_json::json!({"message": stamped}));
                hub.broadcast(
                    "setup",
                    &serde_json::json!({
                        "status": "error",
                        "error": e.to_string(),
                        "kind": failure.kind,
                    }),
                );
            }
        }
    });
}

const SETUP_PHASES_FILE: &str = "/sentryusb/setup-phases.jsonl";

/// GET /api/setup/phases — returns the list of phases that have already been
/// announced during the current (possibly multi-reboot) setup run. The web UI
/// fetches this on mount and on WebSocket reconnect so it can reconstruct the
/// phase list that was built up before the tab connected.
pub async fn get_setup_phases(
    State(_s): State<AppState>,
) -> (StatusCode, Json<serde_json::Value>) {
    let phases = dedup_phases(&std::fs::read_to_string(SETUP_PHASES_FILE).unwrap_or_default());
    (StatusCode::OK, Json(serde_json::json!({ "phases": phases })))
}

/// Deduplicate the append-only, cross-reboot phase ledger by phase ID.
fn dedup_phases(ledger: &str) -> Vec<serde_json::Value> {
    let mut seen = std::collections::HashSet::new();
    ledger
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|p| {
            match p.get("id").and_then(|v| v.as_str()) {
                Some(id) => seen.insert(id.to_string()),
                None => true,
            }
        })
        .collect()
}

/// What a run may erase: the ids of the `erases` the owner was shown.
#[derive(serde::Deserialize, Default)]
struct RunRequest {
    #[serde(default)]
    confirm_erase: Vec<String>,
}

/// POST /api/setup/run
///
/// Body, optional: `{"confirm_erase": [ids]}`. A run that would erase or
/// recreate anything else answers 409 with the list, and does not start.
pub async fn run_setup(State(s): State<AppState>, body: axum::body::Bytes) -> (StatusCode, Json<serde_json::Value>) {
    let request = if body.is_empty() { RunRequest::default() } else {
        match serde_json::from_slice::<RunRequest>(&body) {
            Ok(request) => request,
            Err(_) => return crate::json_error(StatusCode::BAD_REQUEST, "Invalid request"),
        }
    };
    if SETUP_RUNNING.load(Ordering::SeqCst) {
        return crate::json_error(StatusCode::CONFLICT, "Setup is already running");
    }
    if crate::usb_store::preparing() {
        return crate::json_error(StatusCode::CONFLICT, "A USB drive is being prepared. Try again when it is done.");
    }

    if let Some(refused) = refuse_unconfirmed(&request.confirm_erase).await {
        return refused;
    }

    spawn_setup(s.hub.clone(), request.confirm_erase);

    (StatusCode::OK, Json(serde_json::json!({"status": "started"})))
}

/// POST /api/setup/run-on-restart: the saved config is applied by a setup
/// run the next time the Pi starts, instead of now.
pub async fn run_on_restart() -> (StatusCode, Json<serde_json::Value>) {
    if SETUP_RUNNING.load(Ordering::SeqCst) {
        return crate::json_error(StatusCode::CONFLICT, "Setup is already running");
    }
    if !is_setup_finished() {
        return crate::json_error(StatusCode::CONFLICT, "Finish the first setup before leaving changes for a restart");
    }
    // Erasing is confirmed right before it happens, never left for later.
    if let Some(refused) = refuse_unconfirmed(&[]).await {
        return refused;
    }
    match std::fs::write(APPLY_ON_RESTART_MARKER, "") {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"status": "pending"}))),
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not save the pending restart: {e}")),
    }
}

/// The two kernel settings the archive loop sets when it starts, applied as
/// soon as they are saved. Same rule as archiveloop's set_sys_param: an
/// unset value gets the default, and "default" leaves the kernel's own.
fn kernel_setting_writes(body: &std::collections::HashMap<String, String>) -> Vec<(&'static str, String)> {
    const SETTINGS: &[(&str, &str, &str)] = &[
        ("DIRTY_BACKGROUND_BYTES", "/proc/sys/vm/dirty_background_bytes", "65536"),
        ("CPU_GOVERNOR", "/sys/devices/system/cpu/cpufreq/policy0/scaling_governor", "conservative"),
    ];
    SETTINGS
        .iter()
        .filter_map(|(key, path, default)| {
            let value = body.get(*key).map(|v| v.trim()).filter(|v| !v.is_empty()).unwrap_or(default);
            // One plain word only: this goes into a kernel file as it is.
            let plain = value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            (value != "default" && plain).then(|| (*path, value.to_string()))
        })
        .collect()
}

/// Preferred Wi-Fi adapter: writes or removes the NetworkManager connection
/// default (sentryusb_setup::wifi_preference). Called with root writable.
/// Returns the commands to run afterwards (see [`wifi_preference_followups`]).
fn apply_wifi_preference(body: &std::collections::HashMap<String, String>) -> Vec<Vec<String>> {
    use sentryusb_setup::wifi_preference as pref;
    let standby = std::fs::read_to_string(pref::STATE_FILE).ok().and_then(|t| pref::standby_in_state(&t));
    apply_wifi_preference_at(
        body,
        std::path::Path::new(pref::NM_CONF),
        std::path::Path::new(pref::SYSCTL_CONF),
        &pref::adapters(),
        standby,
    )
}

pub(crate) fn apply_wifi_preference_at(
    body: &std::collections::HashMap<String, String>,
    nm_conf: &std::path::Path,
    sysctl_conf: &std::path::Path,
    adapters: &[sentryusb_setup::wifi_preference::Adapter],
    standby: Option<String>,
) -> Vec<Vec<String>> {
    use sentryusb_setup::wifi_preference as pref;
    let wanted = pref::Preference::parse(body.get(pref::SETTING).map(String::as_str));
    let changed = match pref::apply_nm_conf_at(nm_conf, wanted, adapters) {
        Ok(changed) => {
            if changed {
                info!("Preferred Wi-Fi adapter: {} (NetworkManager connection default updated)", wanted.as_str());
            }
            changed
        }
        Err(e) => {
            tracing::warn!("Preferred Wi-Fi adapter: could not update {}: {e}", nm_conf.display());
            false
        }
    };
    let sysctl_changed = match pref::apply_sysctl_at(sysctl_conf, wanted) {
        Ok(changed) => changed,
        Err(e) => {
            tracing::warn!("Preferred Wi-Fi adapter: could not update {}: {e}", sysctl_conf.display());
            false
        }
    };
    let mut out = wifi_preference_followups(changed, wanted, standby);
    out.extend(wifi_sysctl_followups(sysctl_changed, wanted, sysctl_conf));
    out
}

/// After the sysctl drop-in changed: load it now ("Both" turned on), or put
/// the keys back to the kernel defaults and let the system's own sysctl
/// files apply again (turned off). archiveloop sets the same keys at
/// runtime too, so this only makes the change take effect at once.
pub(crate) fn wifi_sysctl_followups(
    changed: bool,
    wanted: sentryusb_setup::wifi_preference::Preference,
    sysctl_conf: &std::path::Path,
) -> Vec<Vec<String>> {
    use sentryusb_setup::wifi_preference as pref;
    if !changed {
        return Vec::new();
    }
    if wanted.is_live() {
        return vec![vec!["sysctl".into(), "-q".into(), "-p".into(), sysctl_conf.display().to_string()]];
    }
    let mut reset = vec!["sysctl".to_string(), "-q".into(), "-w".into()];
    reset.extend(pref::SYSCTL_KEYS.iter().map(|(key, _, default)| format!("{key}={default}")));
    vec![reset, ["sysctl", "-q", "--system"].map(String::from).to_vec()]
}

/// After a save: NetworkManager reloads a changed connection default (it
/// applies from the next activation; archiveloop does the switching), and
/// Automatic or "Both" (no standby there) lets a backup archiveloop held on
/// standby connect by itself again at once, even while archiveloop is not
/// running to undo it.
pub(crate) fn wifi_preference_followups(
    nm_changed: bool,
    wanted: sentryusb_setup::wifi_preference::Preference,
    standby: Option<String>,
) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    if nm_changed {
        out.push(["nmcli", "general", "reload", "conf"].map(String::from).to_vec());
    }
    if wanted == sentryusb_setup::wifi_preference::Preference::Auto || wanted.is_live() {
        if let Some(iface) = standby {
            out.push(vec!["nmcli".into(), "device".into(), "set".into(), iface, "autoconnect".into(), "yes".into()]);
        }
    }
    out
}

/// At startup: the NetworkManager connection default matches the saved
/// setting even when sentryusb.conf was edited by hand, restored, or written
/// by setup (otherwise only a save from the web UI writes it). The root file
/// system is made writable only when the file must change.
pub async fn reconcile_wifi_preference() {
    use sentryusb_setup::wifi_preference as pref;
    let changed = tokio::task::spawn_blocking(|| {
        let wanted = pref::current();
        let adapters = pref::adapters();
        let path = std::path::Path::new(pref::NM_CONF);
        let sysctl = std::path::Path::new(pref::SYSCTL_CONF);
        let nm_ok = pref::nm_conf_current(path, wanted, &adapters);
        let sysctl_ok = pref::sysctl_current(sysctl, wanted);
        if nm_ok && sysctl_ok {
            return false;
        }
        let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
        if !sysctl_ok {
            // archiveloop applies the keys at runtime itself; the file
            // keeps them across reboots.
            match pref::apply_sysctl_at(sysctl, wanted) {
                Ok(_) => info!("Preferred Wi-Fi adapter: {} (sysctl drop-in brought in line with sentryusb.conf)", wanted.as_str()),
                Err(e) => tracing::warn!("Preferred Wi-Fi adapter: could not update {}: {e}", pref::SYSCTL_CONF),
            }
        }
        if nm_ok {
            return false;
        }
        match pref::apply_nm_conf_at(path, wanted, &adapters) {
            Ok(changed) => {
                if changed {
                    info!("Preferred Wi-Fi adapter: {} (NetworkManager connection default brought in line with sentryusb.conf)", wanted.as_str());
                }
                changed
            }
            Err(e) => {
                tracing::warn!("Preferred Wi-Fi adapter: could not update {}: {e}", pref::NM_CONF);
                false
            }
        }
    })
    .await
    .unwrap_or(false);
    if changed {
        let _ = sentryusb_shell::run_with_timeout(std::time::Duration::from_secs(10), "nmcli", &["general", "reload", "conf"]).await;
    }
}

fn apply_kernel_settings(body: &std::collections::HashMap<String, String>) {
    for (path, value) in kernel_setting_writes(body) {
        // Best effort, as in the archive loop: not every board has the file.
        let _ = std::fs::write(path, format!("{value}\n"));
    }
}

// NFS and CIFS probes require their userspace helpers. Install them
// idempotently and broadcast progress during the same request.
async fn ensure_mount_helper(
    hub: &sentryusb_ws::Hub,
    pkg: &str,
    helper_path: &str,
) -> Result<(), String> {
    if std::path::Path::new(helper_path).exists() {
        return Ok(());
    }
    hub.broadcast(
        "archive_test_status",
        &serde_json::json!({ "stage": "installing", "package": pkg }),
    );
    // apt writes under /usr and /var on the root filesystem; read-only again
    // when this returns.
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
    // Wait for concurrent setup package work; bound the shell beyond apt's lock wait.
    sentryusb_shell::run_with_timeout(
        std::time::Duration::from_secs(240),
        "apt-get",
        &[
            "-o", "DPkg::Lock::Timeout=180",
            "install", "-y", "--no-install-recommends", pkg,
        ],
    )
    .await
    .map(|_| ())
    .map_err(|e| format!("{} helper missing and apt-get install failed: {}", pkg, e))
}

/// POST /api/setup/test-archive
///
/// Body: JSON map with keys matching sentryusb.conf entries:
/// `ARCHIVE_SYSTEM` (cifs|rsync|rclone|nfs), plus protocol-specific fields
/// (for nfs that includes the optional `NFS_VERSION`, 3 or 4.1).
/// Performs a mount or connection probe rather than only a ping.
pub async fn test_archive(
    State(s): State<AppState>,
    Json(params): Json<std::collections::HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let system = params
        .get("ARCHIVE_SYSTEM")
        .map(|s| s.as_str())
        .unwrap_or("");
    if system.is_empty() || system == "none" {
        return crate::json_error(StatusCode::BAD_REQUEST, "No archive system specified");
    }

    let timeout = std::time::Duration::from_secs(15);
    let tmp_dir = "/tmp/sentryusb-archive-test";

    // The words of the tool behind a plain message; the UI keeps them under "Details".
    let mut detail: Option<String> = None;
    let test_result: Result<(), String> = match system {
        "cifs" => {
            let server = params.get("ARCHIVE_SERVER").cloned().unwrap_or_default();
            let share = params.get("SHARE_NAME").cloned().unwrap_or_default();
            let user = params.get("SHARE_USER").cloned().unwrap_or_default();
            let pass = params.get("SHARE_PASSWORD").cloned().unwrap_or_default();
            let domain = params.get("SHARE_DOMAIN").cloned().unwrap_or_default();
            let cifs_ver = params.get("CIFS_VERSION").cloned().unwrap_or_default();
            // Slash-only normalizes to empty; reject so the probe matches Apply.
            if server.is_empty()
                || sentryusb_setup::archive::normalize_cifs_share(&share).is_empty()
                || user.is_empty()
                || pass.is_empty()
            {
                return crate::json_error(StatusCode::BAD_REQUEST, "Missing required CIFS fields");
            }
            if let Err(e) = ensure_mount_helper(&s.hub, "cifs-utils", "/sbin/mount.cifs").await {
                return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &e);
            }
            s.hub.broadcast(
                "archive_test_status",
                &serde_json::json!({ "stage": "testing" }),
            );
            let _ = std::fs::create_dir_all(tmp_dir);
            let mut opts = format!("username={},password={},iocharset=utf8", user, pass);
            if !domain.is_empty() {
                opts.push_str(&format!(",domain={}", domain));
            }
            if !cifs_ver.is_empty() {
                opts.push_str(&format!(",vers={}", cifs_ver));
            }
            if sentryusb_config::cifs_noserverino_enabled(&params) {
                opts.push_str(",noserverino");
            }
            let looks_like_path = sentryusb_setup::archive::cifs_share_looks_like_path(&share);
            // Normalize so the probe mounts the same UNC configure_cifs_mount writes.
            let share = sentryusb_setup::archive::normalize_cifs_share(&share);
            let src = format!("//{}/{}", server, share);
            let res = sentryusb_shell::run_with_timeout(
                timeout, "mount", &["-t", "cifs", &src, tmp_dir, "-o", &opts],
            ).await;
            let mut writable = Ok(());
            if res.is_ok() {
                writable = write_test_in_mount(tmp_dir, &src).await;
                let _ = sentryusb_shell::run_with_timeout(
                    std::time::Duration::from_secs(5), "umount", &[tmp_dir],
                ).await;
            }
            let _ = std::fs::remove_dir(tmp_dir);
            res.map(|_| ()).map_err(|e| {
                let raw = e.to_string();
                let plain = smb_mount_error(&raw);
                if plain.is_some() {
                    let raw = raw.split_once("stderr: ").map_or(raw.as_str(), |(_, after)| after);
                    detail = Some(raw.trim().replace(&pass, "[password]"));
                }
                let message = plain.map_or(raw, str::to_string);
                if looks_like_path {
                    format!("Share Name looks like a path; enter just the SMB share name, e.g. TeslaCam. {message}")
                } else {
                    message
                }
            }).and(writable)
        }
        "rsync" => {
            let server = params.get("RSYNC_SERVER").cloned().unwrap_or_default();
            let user = params.get("RSYNC_USER").cloned().unwrap_or_default();
            let path = params.get("RSYNC_PATH").cloned().unwrap_or_default();
            if server.is_empty() || user.is_empty() || path.is_empty() {
                return crate::json_error(StatusCode::BAD_REQUEST, "Missing required rsync fields");
            }
            // Probe the configured port, not an implicit port 22.
            let port = match sentryusb_config::validate_rsync_ssh_port(&params) {
                Ok(p) => sentryusb_shell::SshPort::new(p),
                Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &e),
            };
            let target = format!("{}@{}", user, server);
            let mut args: Vec<&str> = vec![
                "-o", "ConnectTimeout=10",
                "-o", "StrictHostKeyChecking=no",
                "-o", "BatchMode=yes",
            ];
            args.extend(port.ssh_args());
            args.extend_from_slice(&[&target, "echo", "ok"]);
            match sentryusb_shell::run_with_timeout(timeout, "ssh", &args).await {
                Ok(_) => write_test_rsync(&target, &path, &port).await,
                Err(e) => Err(e.to_string()),
            }
        }
        "rclone" => {
            let drive = params.get("RCLONE_DRIVE").cloned().unwrap_or_default();
            let rpath = params.get("RCLONE_PATH").cloned().unwrap_or_default();
            if drive.is_empty() || rpath.is_empty() {
                return crate::json_error(StatusCode::BAD_REQUEST, "Missing required rclone fields");
            }
            let target = format!("{}:{}", drive, rpath);
            // Probe the same explicit rclone config used by archive jobs.
            let res = sentryusb_shell::run_with_timeout(
                timeout,
                "rclone",
                &["--config", "/root/.config/rclone/rclone.conf", "lsd", &target],
            ).await;
            match res {
                Ok(_) => write_test_rclone(&target).await,
                Err(e) => Err(e.to_string()),
            }
        }
        "nfs" => {
            let server = params.get("ARCHIVE_SERVER").cloned().unwrap_or_default();
            let export = params.get("SHARE_NAME").cloned().unwrap_or_default();
            if server.is_empty() || export.is_empty() {
                return crate::json_error(StatusCode::BAD_REQUEST, "Missing required NFS fields");
            }
            // Probe with the version Apply will write to fstab.
            let version = match sentryusb_config::validate_nfs_version(&params) {
                Ok(version) => version,
                Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &e),
            };
            if let Err(e) = ensure_mount_helper(&s.hub, "nfs-common", MOUNT_NFS).await {
                return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &e);
            }
            s.hub.broadcast(
                "archive_test_status",
                &serde_json::json!({ "stage": "testing" }),
            );
            let _ = std::fs::create_dir_all(tmp_dir);
            let src = format!("{}:{}", server, export);
            // Bound failures with a soft mount over TCP.
            let opts = version.probe_options();
            let res = sentryusb_shell::run_with_timeout(
                timeout, "mount", &["-t", "nfs", &src, tmp_dir, "-o", opts],
            ).await;
            let mut writable = Ok(());
            if res.is_ok() {
                writable = write_test_in_mount(tmp_dir, &src).await;
                let _ = sentryusb_shell::run_with_timeout(
                    std::time::Duration::from_secs(5), "umount", &[tmp_dir],
                ).await;
            }
            let _ = std::fs::remove_dir(tmp_dir);
            res.map(|_| ()).map_err(|e| e.to_string()).and(writable)
        }
        other => {
            return crate::json_error(
                StatusCode::BAD_REQUEST,
                &format!("Unknown archive system: {}", other),
            );
        }
    };

    match test_result {
        Ok(()) => {
            info!("[setup] Archive test succeeded for {}", system);
            (StatusCode::OK, Json(serde_json::json!({"success": true})))
        }
        Err(mut err_msg) => {
            // Remove the shell helper's stderr prefix for display.
            if let Some(idx) = err_msg.find("stderr: ") {
                err_msg = err_msg[idx + "stderr: ".len()..].to_string();
            }
            tracing::warn!("[setup] Archive test failed for {}: {} {}", system, err_msg, detail.as_deref().unwrap_or(""));
            let mut reply = serde_json::json!({
                "success": false,
                "error": err_msg.trim(),
            });
            if let Some(detail) = detail {
                reply["detail"] = detail.into();
            }
            (StatusCode::OK, Json(reply))
        }
    }
}

/// The likely cause of a failed SMB mount in plain words, from the number in
/// `mount error(13): Permission denied` or a mount that never answered.
fn smb_mount_error(raw: &str) -> Option<&'static str> {
    if raw.contains("command timed out") {
        return Some("The NAS does not answer at this address. Is it on and on the same network?");
    }
    if raw.contains("could not resolve address") {
        return Some("No device with this name was found. Check the server, or enter its IP address.");
    }
    let code: u32 = raw.split_once("mount error(")?.1.split_once(')')?.0.trim().parse().ok()?;
    Some(match code {
        13 => "The NAS refused this user name or password, or this user may not use the share.",
        2 | 6 => "The NAS seems to have no share with this name.",
        // No route, refused, timed out, unreachable.
        101 | 110 | 111 | 113 => "The NAS does not answer at this address. Is it on and on the same network?",
        // Not supported, host is down (what an SMB1-only server gives).
        95 | 112 => "The NAS probably does not accept this SMB version. See Advanced, SMB version.",
        _ => return None,
    })
}

const WRITE_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// A small file of our own to send to the archive and delete there again: a
/// server that answers may still have a wrong folder or a read-only share.
struct WriteTest {
    dir: std::path::PathBuf,
    name: String,
}

impl WriteTest {
    fn new() -> Result<Self, String> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let name = format!(".sentryusb-write-test-{nanos}");
        let dir = std::env::temp_dir().join(&name[1..]);
        std::fs::create_dir(&dir)
            .and_then(|()| std::fs::write(dir.join(&name), "SentryUSB write test. Safe to delete.\n"))
            .map_err(|e| format!("Could not make the test file: {e}"))?;
        Ok(WriteTest { dir, name })
    }

    fn file(&self) -> String {
        self.dir.join(&self.name).to_string_lossy().into_owned()
    }
}

impl Drop for WriteTest {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn cannot_write(place: &str, e: &anyhow::Error) -> String {
    // The caller cuts everything before this mark; the lead must stay.
    let detail = e.to_string().replace("stderr: ", "");
    format!("Connected, but can't write to {place}: {}", detail.trim())
}

async fn write_test_in_mount(dir: &str, place: &str) -> Result<(), String> {
    let test = WriteTest::new()?;
    let dest = format!("{dir}/{}", test.name);
    let written = sentryusb_shell::run_with_timeout(WRITE_TEST_TIMEOUT, "cp", &["--no-preserve=all", &test.file(), &dest]).await;
    // Also after a failure: an empty file may have been made.
    let removed = sentryusb_shell::run_with_timeout(WRITE_TEST_TIMEOUT, "rm", &["-f", &dest]).await;
    written.map_err(|e| cannot_write(place, &e))?;
    if let Err(e) = removed {
        tracing::warn!("[setup] The write test's file {} could not be removed: {e}", test.name);
    }
    Ok(())
}

/// Sends the file as the archive sends clips (rsync makes the last folder).
async fn write_test_rsync(target: &str, path: &str, port: &sentryusb_shell::SshPort) -> Result<(), String> {
    let test = WriteTest::new()?;
    let mut ssh = vec!["-o", "ConnectTimeout=10", "-o", "StrictHostKeyChecking=no", "-o", "BatchMode=yes"];
    ssh.extend(port.ssh_args());
    let shell = format!("ssh {}", ssh.join(" "));
    let source = format!("{}/", test.dir.display());
    let dest = format!("{target}:{path}");
    sentryusb_shell::run_with_timeout(
        WRITE_TEST_TIMEOUT, "rsync", &["-r", "--no-perms", "--omit-dir-times", "--timeout=20", "-e", &shell, &source, &dest],
    )
    .await
    .map_err(|e| cannot_write(path, &e))?;
    let remove = format!("rm -f {}", remote_path(&format!("{}/{}", path.trim_end_matches('/'), test.name)));
    ssh.extend_from_slice(&[target, &remove]);
    if let Err(e) = sentryusb_shell::run_with_timeout(WRITE_TEST_TIMEOUT, "ssh", &ssh).await {
        tracing::warn!("[setup] The write test's file {} could not be removed: {e}", test.name);
    }
    Ok(())
}

/// `path` as one word for the server's shell; a leading `~/` still means home.
fn remote_path(path: &str) -> String {
    let quote = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
    match path.strip_prefix("~/") {
        Some(rest) => format!("~/{}", quote(rest)),
        None => quote(path),
    }
}

async fn write_test_rclone(target: &str) -> Result<(), String> {
    const CONFIG: &str = "/root/.config/rclone/rclone.conf";
    let test = WriteTest::new()?;
    let dest = format!("{}/{}", target.trim_end_matches('/'), test.name);
    sentryusb_shell::run_with_timeout(
        WRITE_TEST_TIMEOUT, "rclone", &["--config", CONFIG, "--retries", "1", "copyto", &test.file(), &dest],
    )
    .await
    .map_err(|e| cannot_write(target, &e))?;
    if let Err(e) = sentryusb_shell::run_with_timeout(WRITE_TEST_TIMEOUT, "rclone", &["--config", CONFIG, "deletefile", &dest]).await {
        tracing::warn!("[setup] The write test's file {} could not be removed: {e}", test.name);
    }
    Ok(())
}

/// The NFS mount helper from `nfs-common`.
const MOUNT_NFS: &str = "/sbin/mount.nfs";

/// Lists a server's NFS version 3 shares; ships in `nfs-common` too.
const SHOWMOUNT: &str = "/usr/sbin/showmount";

/// One share a NAS offers, and whether its client list covers this Pi.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
struct FoundShare {
    path: String,
    clients: String,
    /// `None` when the list names hosts that cannot be judged from here.
    allowed: Option<bool>,
}

/// Check a server address before it reaches a command line. Returns the bare
/// host: `[...]` around an IPv6 address is accepted and removed.
fn validate_share_server(raw: &str) -> Result<&str, &'static str> {
    let server = raw.trim();
    if server.is_empty() {
        return Err("Enter the NFS server address first");
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']');
    if server.len() > 253 || server.starts_with('-') || !server.chars().all(allowed) {
        return Err("The NFS server address can only contain letters, numbers, dots, dashes, underscores and colons");
    }
    let host = match server.strip_prefix('[') {
        Some(rest) => rest.strip_suffix(']').unwrap_or(""),
        None => server,
    };
    if host.is_empty() || host.starts_with('-') || host.contains(['[', ']']) {
        return Err("The NFS server address is not valid");
    }
    Ok(host)
}

/// Parse `showmount -e --no-headers` output. Each line is a share path, then
/// whitespace, then a comma-separated client list. Paths can contain spaces
/// and client lists cannot, so the split is on the last whitespace run.
fn parse_share_list(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            // Share paths are absolute; anything else is a header or noise.
            if !line.starts_with('/') {
                return None;
            }
            Some(match line.rsplit_once(char::is_whitespace) {
                Some((path, clients)) => (path.trim_end().to_string(), clients.to_string()),
                None => (line.to_string(), String::new()),
            })
        })
        .collect()
}

/// Whether one `network/prefix` or `network/netmask` entry contains `ip`.
/// `None` when the entry is not a network range.
fn network_contains(entry: &str, ip: std::net::IpAddr) -> Option<bool> {
    use std::net::IpAddr;
    let (network, mask) = entry.split_once('/')?;
    let network: IpAddr = network.parse().ok()?;
    match (network.to_canonical(), ip.to_canonical()) {
        (IpAddr::V4(network), IpAddr::V4(ip)) => {
            let bits = match mask.parse::<u32>() {
                Ok(0) => 0,
                Ok(prefix) if prefix <= 32 => u32::MAX << (32 - prefix),
                Ok(_) => return None,
                Err(_) => u32::from(mask.parse::<std::net::Ipv4Addr>().ok()?),
            };
            Some(u32::from(network) & bits == u32::from(ip) & bits)
        }
        (IpAddr::V6(network), IpAddr::V6(ip)) => {
            let bits = match mask.parse::<u32>().ok()? {
                0 => 0,
                prefix if prefix <= 128 => u128::MAX << (128 - prefix),
                _ => return None,
            };
            Some(u128::from(network) & bits == u128::from(ip) & bits)
        }
        // A range in the other address family cannot contain this address.
        _ => Some(false),
    }
}

/// Whether a share's client list covers this Pi: `Some(true)` for its exact
/// address, `*`, `(everyone)` or a range containing it; `Some(false)` when
/// every entry is an address or range that leaves it out; `None` when that
/// cannot be told (hostnames, netgroups, or the Pi's address is unknown).
fn clients_allow(clients: &str, pi: Option<std::net::IpAddr>) -> Option<bool> {
    let mut unknown = false;
    let mut judged = false;
    for entry in clients.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        if entry == "*" || entry == "(everyone)" {
            return Some(true);
        }
        let covers = match pi {
            None => None,
            Some(pi) => match entry.parse::<std::net::IpAddr>() {
                Ok(ip) => Some(ip.to_canonical() == pi.to_canonical()),
                Err(_) => network_contains(entry, pi),
            },
        };
        match covers {
            Some(true) => return Some(true),
            Some(false) => judged = true,
            None => unknown = true,
        }
    }
    if unknown || !judged { None } else { Some(false) }
}

/// Judge every share against this Pi's address, then order them: shares the
/// Pi can use first, then undecided ones, and deeper paths before their
/// parents so the most specific folder leads.
fn rank_shares(shares: Vec<(String, String)>, pi: Option<std::net::IpAddr>) -> Vec<FoundShare> {
    let mut found: Vec<FoundShare> = shares
        .into_iter()
        .map(|(path, clients)| {
            let allowed = clients_allow(&clients, pi);
            FoundShare { path, clients, allowed }
        })
        .collect();
    let depth = |path: &str| path.split('/').filter(|part| !part.is_empty()).count();
    found.sort_by(|a, b| {
        let rank = |share: &FoundShare| match share.allowed {
            Some(true) => 0,
            None => 1,
            Some(false) => 2,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| depth(&b.path).cmp(&depth(&a.path)))
            .then_with(|| a.path.cmp(&b.path))
    });
    found
}

/// The address this Pi would use to talk to `host`. Connecting a UDP socket
/// only selects a route and source address; it sends nothing.
async fn local_address_toward(host: &str) -> Option<std::net::IpAddr> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    let lookup = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::lookup_host((host, 2049)),
    )
    .await
    .ok()?
    .ok()?;
    let mut targets: Vec<SocketAddr> = lookup.collect();
    // NAS allowed lists are nearly always IPv4, so judge by that when both exist.
    targets.sort_by_key(|addr| !addr.is_ipv4());
    for target in targets {
        let any: SocketAddr = if target.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let Ok(socket) = tokio::net::UdpSocket::bind(any).await else { continue };
        if socket.connect(target).await.is_err() {
            continue;
        }
        if let Ok(local) = socket.local_addr() {
            if !local.ip().is_unspecified() {
                return Some(local.ip().to_canonical());
            }
        }
    }
    None
}

/// Error body for a share search that could not produce a list. `reason`
/// lets the wizard tell an unreachable NAS from one that shares nothing.
fn find_shares_error(
    status: StatusCode,
    reason: &str,
    message: &str,
    pi: Option<std::net::IpAddr>,
) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({
        "error": message,
        "reason": reason,
        "pi_address": pi.map(|ip| ip.to_string()),
    })))
}

/// Root-only tmpfs directory holding the version 4 listing mount point.
/// Nothing else can plant a path under it.
const V4_LISTING_PARENT: &str = "/run/sentryusb-find-shares";

/// One version 4 listing at a time, so the mount point is never shared.
static V4_LISTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `host:path` as mount.nfs expects it, with an IPv6 address in brackets.
fn nfs_mount_source(host: &str, path: &str) -> String {
    if host.contains(':') {
        format!("[{host}]:{path}")
    } else {
        format!("{host}:{path}")
    }
}

/// True when `/proc/mounts` text lists `dir` as a mount point. The field is
/// compared exactly; a longer path that merely starts with `dir` is not it.
fn mount_table_has(mounts: &str, dir: &str) -> bool {
    mounts.lines().any(|line| line.split_whitespace().nth(1) == Some(dir))
}

/// Names and is-a-directory flags of the entries directly inside `dir`.
/// Names that are not valid UTF-8 are left out: they could not be typed
/// into the path field or written to the config file.
fn top_level_entries(dir: &std::path::Path) -> std::io::Result<Vec<(String, bool)>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        // A symlink is not a share of its own, so it does not count.
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        entries.push((name, is_dir));
    }
    Ok(entries)
}

/// Share paths for the folders at the top of a version 4 root: directories
/// only, no dot-folders, each as `/<name>`, sorted.
fn v4_share_paths(entries: impl IntoIterator<Item = (String, bool)>) -> Vec<String> {
    let mut paths: Vec<String> = entries
        .into_iter()
        .filter(|(name, is_dir)| *is_dir && !name.is_empty() && !name.starts_with('.'))
        .map(|(name, _)| format!("/{name}"))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Why a version 4.1 share listing produced nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum V4ListFailure {
    /// The NAS does not offer NFS version 4.1.
    VersionRefused,
    /// The NAS answered but would not show its shares to this Pi.
    NotAllowed,
    /// The server name did not resolve.
    UnknownHost,
    /// No usable answer, including a timeout.
    Unreachable,
    /// The mount point could not be prepared or was left busy.
    Local,
}

/// Classify a failed version 4.1 mount from mount.nfs's stderr.
fn classify_v4_mount_failure(stderr: &str) -> V4ListFailure {
    let text = stderr.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if has(&["protocol not supported", "version or transport protocol is not supported"]) {
        V4ListFailure::VersionRefused
    } else if has(&["failed to resolve", "name or service not known"]) {
        V4ListFailure::UnknownHost
    } else if has(&["access denied", "permission denied", "operation not permitted", "no such file or directory"]) {
        V4ListFailure::NotAllowed
    } else {
        V4ListFailure::Unreachable
    }
}

/// The `reason` and plain-English message for a failed version 4.1 listing.
fn v4_failure_message(
    failure: V4ListFailure,
    server: &str,
    pi: Option<std::net::IpAddr>,
) -> (&'static str, String) {
    match failure {
        V4ListFailure::VersionRefused => (
            "version_unsupported",
            "Your NAS didn't accept NFS version 4.1. Turn on 4.1 in your NAS settings, or choose version 3.".to_string(),
        ),
        V4ListFailure::NotAllowed => (
            "not_allowed",
            match pi {
                Some(ip) => format!(
                    "Your NAS didn't show its shares to this Pi. Add this address to its NFS allowed list: {ip}"
                ),
                None => "Your NAS didn't show its shares to this Pi. Add this Pi's address to its NFS allowed list.".to_string(),
            },
        ),
        V4ListFailure::UnknownHost => (
            "unreachable",
            format!("Couldn't find {server} on the network. Check the server address."),
        ),
        V4ListFailure::Unreachable => (
            "unreachable",
            format!(
                "Couldn't reach the NFS service on {server}. Check the address and make sure NFS is turned on in your NAS settings."
            ),
        ),
        V4ListFailure::Local => (
            "busy",
            "This Pi couldn't get ready to look for shares. Try again in a minute, or type the share path by hand.".to_string(),
        ),
    }
}

/// Detach whatever is mounted on `dir` and remove the directory. Returns
/// false when it is still a mount point afterwards. The unmount is lazy and
/// not forced: lazy detaches even from a server that stopped answering, and
/// a forced unmount would abort requests on other mounts of the same server,
/// such as an archive in progress.
async fn release_listing_mount(dir: &str) -> bool {
    let mounted = || {
        std::fs::read_to_string("/proc/mounts")
            .map(|mounts| mount_table_has(&mounts, dir))
            .unwrap_or(false)
    };
    // The first attempt is unconditional: a mount that finished after its
    // command was given up on may not be in the table read a moment earlier.
    for attempt in 0..4 {
        if attempt > 0 {
            if !mounted() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let _ = sentryusb_shell::run_with_timeout(
            std::time::Duration::from_secs(10), "umount", &["-l", dir],
        ).await;
    }
    if mounted() {
        tracing::warn!("[setup] {} is still mounted after the share search", dir);
        return false;
    }
    // Only ever removes an empty directory; a mounted one would refuse.
    let _ = std::fs::remove_dir(dir);
    true
}

/// List the folders at the top of a server's NFS version 4.1 root.
///
/// Version 4 has one root per server and no client lists, so the root is
/// mounted read-only on a private directory, its top-level folders are read,
/// and it is unmounted again. The work runs in its own task so that a
/// browser that goes away mid-request cannot skip the unmount.
async fn list_v4_shares(server: String) -> Result<Vec<String>, V4ListFailure> {
    let task = tokio::spawn(async move {
        let _one_at_a_time = V4_LISTING.lock().await;
        let dir = format!("{V4_LISTING_PARENT}/root");
        // Clear a mount left behind if an earlier search was cut short.
        if !release_listing_mount(&dir).await {
            return Err(V4ListFailure::Local);
        }
        let made = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)
        };
        if let Err(e) = made {
            tracing::warn!("[setup] Could not create {}: {}", dir, e);
            return Err(V4ListFailure::Local);
        }

        let source = nfs_mount_source(&server, "/");
        let opts = format!("ro,{}", sentryusb_config::NfsVersion::V4_1.probe_options());
        // `timeout` signals its whole process group, so the mount.nfs helper
        // dies with `mount` instead of finishing the mount after we gave up.
        let mounted = sentryusb_shell::run_with_timeout(
            std::time::Duration::from_secs(25),
            "timeout",
            &["-k", "3", "15", "mount", "-t", "nfs", &source, &dir, "-o", &opts],
        )
        .await;

        let listed = match mounted {
            Ok(_) => {
                let root = std::path::PathBuf::from(&dir);
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    tokio::task::spawn_blocking(move || top_level_entries(&root)),
                )
                .await;
                match read {
                    Ok(Ok(Ok(entries))) => Ok(v4_share_paths(entries)),
                    other => {
                        tracing::warn!("[setup] Reading the NFS 4.1 root of {} failed: {:?}", server, other);
                        Err(V4ListFailure::Unreachable)
                    }
                }
            }
            Err(e) => {
                let stderr = match e.downcast_ref::<sentryusb_shell::CommandError>() {
                    Some(failed) => failed.stderr.clone(),
                    None => e.to_string(),
                };
                tracing::warn!("[setup] NFS 4.1 mount of {} failed: {}", source, stderr.trim());
                Err(classify_v4_mount_failure(&stderr))
            }
        };

        // Always, whatever happened above. If the mount could not be
        // detached, the next search retries before it mounts anything.
        release_listing_mount(&dir).await;
        let _ = std::fs::remove_dir(V4_LISTING_PARENT);
        listed
    });
    task.await.unwrap_or(Err(V4ListFailure::Local))
}

/// POST /api/setup/find-shares
///
/// Body: JSON map like test-archive, using `ARCHIVE_SYSTEM` (only `nfs`),
/// `ARCHIVE_SERVER` and the optional `NFS_VERSION` (3 or 4.1). Asks the
/// server which folders it shares over that version. Version 3 has a share
/// list with client lists, so each share says whether it covers this Pi;
/// version 4.1 has neither, so its root is listed and `allowed` is null.
pub async fn find_shares(
    State(s): State<AppState>,
    Json(params): Json<std::collections::HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let system = params
        .get("ARCHIVE_SYSTEM")
        .map(|s| s.as_str())
        .unwrap_or("");
    if system != "nfs" {
        return crate::json_error(StatusCode::BAD_REQUEST, "Finding shares only works for NFS");
    }
    let raw_server = params.get("ARCHIVE_SERVER").map(|s| s.as_str()).unwrap_or("");
    let server = match validate_share_server(raw_server) {
        Ok(server) => server,
        Err(msg) => return crate::json_error(StatusCode::BAD_REQUEST, msg),
    };
    let version = match sentryusb_config::validate_nfs_version(&params) {
        Ok(version) => version,
        Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &e),
    };
    let helper = match version {
        sentryusb_config::NfsVersion::V3 => SHOWMOUNT,
        sentryusb_config::NfsVersion::V4_1 => MOUNT_NFS,
    };
    if let Err(e) = ensure_mount_helper(&s.hub, "nfs-common", helper).await {
        return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &e);
    }

    let pi = local_address_toward(server).await;
    let shares = match version {
        sentryusb_config::NfsVersion::V3 => {
            let output = sentryusb_shell::run_with_timeout(
                std::time::Duration::from_secs(10),
                SHOWMOUNT,
                &["-e", "--no-headers", server],
            )
            .await;
            let output = match output {
                Ok(output) => output,
                Err(e) => {
                    let detail = e.to_string();
                    tracing::warn!("[setup] Finding NFS shares on {} failed: {}", server, detail);
                    let message = if detail.contains("Unknown host") {
                        format!("Couldn't find {server} on the network. Check the server address.")
                    } else {
                        format!(
                            "Couldn't reach the NFS service on {server}. Check the address and make sure NFS is turned on in your NAS settings."
                        )
                    };
                    return find_shares_error(StatusCode::BAD_GATEWAY, "unreachable", &message, pi);
                }
            };
            let shares = rank_shares(parse_share_list(&output), pi);
            if shares.is_empty() {
                let message = match pi {
                    Some(ip) => format!(
                        "Your NAS answered, but it isn't sharing any folders over NFS. Turn on NFS for a folder in your NAS settings and add this address to its allowed list: {ip}"
                    ),
                    None => "Your NAS answered, but it isn't sharing any folders over NFS. Turn on NFS for a folder in your NAS settings and add this Pi's address to its allowed list.".to_string(),
                };
                return find_shares_error(StatusCode::NOT_FOUND, "no_shares", &message, pi);
            }
            shares
        }
        sentryusb_config::NfsVersion::V4_1 => {
            let paths = match list_v4_shares(server.to_string()).await {
                Ok(paths) => paths,
                Err(failure) => {
                    let (reason, message) = v4_failure_message(failure, server, pi);
                    return find_shares_error(StatusCode::BAD_GATEWAY, reason, &message, pi);
                }
            };
            if paths.is_empty() {
                return find_shares_error(
                    StatusCode::NOT_FOUND,
                    "no_shares",
                    "Your NAS accepted NFS version 4.1 but showed no shared folders. Type the share path by hand, or check which folders it shares over NFS.",
                    pi,
                );
            }
            // Version 4 has no client lists, so nothing can be said about this Pi.
            paths
                .into_iter()
                .map(|path| FoundShare { path, clients: String::new(), allowed: None })
                .collect()
        }
    };

    info!("[setup] Found {} NFS {} share(s) on {}", shares.len(), version.as_str(), server);
    (StatusCode::OK, Json(serde_json::json!({
        "shares": shares,
        "pi_address": pi.map(|ip| ip.to_string()),
        "version": version.as_str(),
    })))
}

/// The backingfiles partition's size in KB on a data drive of `drive_bytes`
/// once setup has partitioned it: everything after the 2 GB /mutable
/// partition, less 1% for alignment and XFS (on the low side, so a size that
/// passes here passes setup).
fn fresh_backingfiles_kb(drive_bytes: u64) -> u64 {
    drive_bytes.saturating_sub(2_000_000_000) / 1024 / 100 * 99
}

/// POST /api/setup/preflight
///
/// Body: the proposed config. The `*_SIZE` keys (CAM_SIZE, MUSIC_SIZE, etc.)
/// are read as human-readable size strings ("40G", "4GB", "100M") and
/// `USE_EXFAT` as the filesystem the drive images should hold.
///
/// Returns whether the proposed sizes will fit on the backingfiles
/// partition with the runtime safety reserve. Used by the wizard to
/// reject Apply before any destructive action runs and direct the
/// user at the snapshot management page when they need to free
/// space.
///
/// On a fresh install where /backingfiles isn't mounted yet, returns
/// `ok: true` with `checked: false` — the actual check will run at
/// setup time and bail with the same message if sizes don't fit.
///
/// Every answer lists in `erases` what a run with these settings would erase
/// or recreate, for the owner to confirm.
pub async fn preflight(
    State(_s): State<AppState>,
    Json(body): Json<std::collections::HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let erases = erasures_json(&erase_check::erasures(&body).await);
    let (code, Json(mut answer)) = preflight_space(body).await;
    answer["erases"] = erases;
    (code, Json(answer))
}

async fn preflight_space(mut body: std::collections::HashMap<String, String>) -> (StatusCode, Json<serde_json::Value>) {
    // Removable-drive mode: setup keeps an existing SD car drive at the size
    // it has, whatever CAM_SIZE says.
    let removable = sentryusb_config::stores::removable_mode(&body);
    if removable {
        let sd_image = std::path::Path::new(sentryusb_config::stores::cam_image(sentryusb_config::stores::Store::Sd));
        if let Some(kb) = sentryusb_setup::disk_images::existing_image_kb(sd_image) {
            body.insert("CAM_SIZE".to_string(), format!("{kb}K"));
        }
    }
    const SIZE_KEYS: &[&str] = &[
        "CAM_SIZE",
        "MUSIC_SIZE",
        "LIGHTSHOW_SIZE",
        "BOOMBOX_SIZE",
    ];

    let mut requested_kb: u64 = 0;
    let mut breakdown = serde_json::Map::new();
    for key in SIZE_KEYS {
        let raw = body.get(*key).cloned().unwrap_or_default();
        let kb = sentryusb_setup::disk_images::dehumanize(&raw).unwrap_or(0);
        requested_kb = requested_kb.saturating_add(kb);
        breakdown.insert((*key).to_string(), serde_json::json!({
            "raw": raw,
            "kb": kb,
        }));
    }

    // A size setup can't read would fail setup; say so now rather than
    // counting it as 0 and letting it through.
    let sentryusb_setup::disk_images::PreflightImages { images, new_kb, existing_cam_kb } =
        match sentryusb_setup::disk_images::preflight_images(
        |key| body.get(key).cloned().unwrap_or_default(),
    ).await {
        Ok(found) => found,
        Err(e) => {
            return (StatusCode::OK, Json(serde_json::json!({
                "ok": false,
                "checked": true,
                "requested_kb": requested_kb,
                "breakdown": breakdown,
                "error": format!("{}", e),
            })));
        }
    };
    if let Some(problem) = sentryusb_setup::disk_images::oversized_image(&images) {
        return (StatusCode::OK, Json(serde_json::json!({
            "ok": false,
            "checked": true,
            "requested_kb": requested_kb,
            "breakdown": breakdown,
            "error": problem,
        })));
    }

    // Before partitioning, `/backingfiles` reports root-filesystem capacity.
    if !sentryusb_setup::partition::partitions_exist().await {
        // A large dashcam drive on a fresh data drive: check it against the
        // drive's size now, before setup wipes the drive, rather than
        // failing afterwards on the space kept for snapshots.
        let data_drive = body.get("DATA_DRIVE").map(|d| d.trim()).unwrap_or_default();
        let cam_kb = images.iter().find(|(name, _)| *name == "cam").map_or(0, |(_, kb)| *kb);
        if data_drive.starts_with("/dev/") && cam_kb >= sentryusb_setup::disk_images::LARGE_CAM_KB {
            if let Some(drive_bytes) = sentryusb_shell::run("blockdev", &["--getsize64", data_drive]).await
                .ok().and_then(|o| o.trim().parse::<u64>().ok())
            {
                let total_kb = fresh_backingfiles_kb(drive_bytes);
                if let Some(problem) = sentryusb_setup::disk_images::space_shortfall(total_kb, &images, None) {
                    return (StatusCode::OK, Json(serde_json::json!({
                        "ok": false,
                        "checked": true,
                        "requested_kb": requested_kb,
                        "breakdown": breakdown,
                        "error": problem,
                    })));
                }
            }
        }
        return (StatusCode::OK, Json(serde_json::json!({
            "ok": true,
            "checked": false,
            "reason": "backingfiles partition not created yet (fresh install)",
            "requested_kb": requested_kb,
            "breakdown": breakdown,
        })));
    }

    // Setup skips the disk-image step when every image already exists at its
    // requested size with the requested filesystem, so nothing new has to
    // fit. Asking for that much free space anyway blocked re-running setup
    // on any drive that had filled up.
    if sentryusb_setup::disk_images::images_already_match(|key| body.get(key).cloned().unwrap_or_default()).await {
        return (StatusCode::OK, Json(serde_json::json!({
            "ok": true,
            "checked": true,
            "reason": "disk images already match the requested sizes",
            "requested_kb": requested_kb,
            "breakdown": breakdown,
        })));
    }

    // A transiently unmounted partition defers validation to setup.
    let df = sentryusb_shell::run(
        "df", &["--output=size,avail", "--block-size=1K", "/backingfiles/"],
    ).await;

    let (total_kb, avail_kb) = match df {
        Ok(out) => {
            let mut total = 0u64;
            let mut avail = 0u64;
            if let Some(line) = out.lines().last() {
                let mut it = line.split_whitespace();
                if let Some(t) = it.next() {
                    total = t.parse().unwrap_or(0);
                }
                if let Some(a) = it.next() {
                    avail = a.parse().unwrap_or(0);
                }
            }
            (total, avail)
        }
        Err(_) => (0, 0),
    };

    if total_kb == 0 {
        return (StatusCode::OK, Json(serde_json::json!({
            "ok": true,
            "checked": false,
            "reason": "backingfiles partition not mounted yet (fresh install)",
            "requested_kb": requested_kb,
            "breakdown": breakdown,
        })));
    }

    // The check setup itself makes (capacity, the 2 TB cap, and for a
    // large dashcam drive the space kept free for snapshots).
    let problem = sentryusb_setup::disk_images::space_shortfall(total_kb, &images, existing_cam_kb).or_else(|| {
        // The fallback drive must leave the cleanup reserve free.
        let images_kb = images.iter().map(|(_, kb)| kb).sum();
        removable.then(|| sentryusb_setup::disk_images::store_reserve_problem("SD", total_kb, images_kb)).flatten()
    });
    if let Some(problem) = problem {
        return (StatusCode::OK, Json(serde_json::json!({
            "ok": false,
            "checked": true,
            "requested_kb": requested_kb,
            "breakdown": breakdown,
            "error": problem,
        })));
    }

    // Current free space, as setup's padding: 10% of total, capped 2-10 GB.
    // Only images setup will (re)create need new space; one that already
    // exists at its size and filesystem is kept and is already counted in
    // what's used.
    let padding = sentryusb_setup::disk_images::safety_padding_kb(total_kb);
    let usable_kb = avail_kb.saturating_sub(padding);
    if new_kb <= usable_kb {
        return (StatusCode::OK, Json(serde_json::json!({
            "ok": true,
            "checked": true,
            "requested_kb": requested_kb,
            "new_kb": new_kb,
            "available_kb": usable_kb,
            "padding_kb": padding,
            "breakdown": breakdown,
        })));
    }

    let need_kb = new_kb - usable_kb;
    let need_gb = (need_kb + 1024 * 1024 - 1) / (1024 * 1024);
    let req_gb = new_kb / 1024 / 1024;
    let avail_gb = usable_kb / 1024 / 1024;

    (StatusCode::OK, Json(serde_json::json!({
        "ok": false,
        "checked": true,
        "requested_kb": requested_kb,
        "new_kb": new_kb,
        "available_kb": usable_kb,
        "padding_kb": padding,
        "need_kb": need_kb,
        "breakdown": breakdown,
        "error": format!(
            "Disk images need {} GB but backingfiles has only {} GB free \
             (after safety reserve). Free at least {} GB by deleting \
             snapshots from the snapshot management page, then re-run setup.",
            req_gb, avail_gb, need_gb,
        ),
    })))
}

#[cfg(test)]
mod wifi_preference_tests {
    use super::*;
    use sentryusb_setup::wifi_preference::{Adapter, Preference};

    fn adapters() -> Vec<Adapter> {
        vec![
            Adapter { name: "wlan0".into(), usb: false, driver: Some("brcmfmac".into()) },
            Adapter { name: "wlan1".into(), usb: true, driver: Some("rtw89_8922au".into()) },
        ]
    }

    fn body(value: &str) -> std::collections::HashMap<String, String> {
        [("PREFERRED_WIFI_ADAPTER".to_string(), value.to_string())].into()
    }

    #[test]
    fn saving_writes_or_removes_the_connection_default_and_reloads_networkmanager() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("conf.d/sentryusb-wifi-preference.conf");
        let sysctl = dir.path().join("sysctl.d/90-sentryusb-wifi-live-backup.conf");
        let apply_wifi_preference_at = |body: &std::collections::HashMap<String, String>, conf: &std::path::Path, adapters: &[Adapter], standby: Option<String>| {
            super::apply_wifi_preference_at(body, conf, &sysctl, adapters, standby)
        };
        let reload = vec!["nmcli".to_string(), "general".into(), "reload".into(), "conf".into()];
        // USB preferred: the built-in driver's connections get the backup metric.
        assert_eq!(apply_wifi_preference_at(&body("usb"), &conf, &adapters(), None), vec![reload.clone()]);
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(text.contains("match-device=driver:brcmfmac") && text.contains("ipv4.route-metric=700"));
        // Saving again (another settings page): nothing changes, no reload.
        assert!(apply_wifi_preference_at(&body("usb"), &conf, &adapters(), None).is_empty());
        // Built-in preferred: the other Wi-Fi devices are the backup.
        assert_eq!(apply_wifi_preference_at(&body("builtin"), &conf, &adapters(), None), vec![reload.clone()]);
        assert!(std::fs::read_to_string(&conf).unwrap().contains("match-device=type:wifi,except:driver:brcmfmac"));
        // Automatic removes it, and a backup held on standby may connect again
        // at once (also while archiveloop is not running to undo it).
        assert_eq!(apply_wifi_preference_at(&body("auto"), &conf, &adapters(), Some("wlan0".into())),
            vec![reload, ["nmcli", "device", "set", "wlan0", "autoconnect", "yes"].map(String::from).to_vec()]);
        assert!(!conf.exists());
        assert!(apply_wifi_preference_at(&body(""), &conf, &adapters(), None).is_empty());
    }

    #[test]
    fn a_standby_is_released_only_for_automatic() {
        assert!(wifi_preference_followups(false, Preference::Usb, Some("wlan0".into())).is_empty());
        assert!(wifi_preference_followups(false, Preference::Builtin, Some("wlan1".into())).is_empty());
        assert_eq!(wifi_preference_followups(false, Preference::Auto, Some("wlan1".into())).len(), 1);
        // "Both" keeps the backup connected: a standby is released too.
        assert_eq!(wifi_preference_followups(false, Preference::UsbLive, Some("wlan0".into())),
            vec![["nmcli", "device", "set", "wlan0", "autoconnect", "yes"].map(String::from).to_vec()]);
    }

    #[test]
    fn both_writes_the_same_subnet_sysctls_and_turning_it_off_undoes_them() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("conf.d/sentryusb-wifi-preference.conf");
        let sysctl = dir.path().join("sysctl.d/90-sentryusb-wifi-live-backup.conf");
        let body = |v: &str| -> std::collections::HashMap<String, String> { [("PREFERRED_WIFI_ADAPTER".to_string(), v.to_string())].into() };
        let reload = vec!["nmcli".to_string(), "general".into(), "reload".into(), "conf".into()];
        let load = vec!["sysctl".to_string(), "-q".into(), "-p".into(), sysctl.display().to_string()];
        assert_eq!(apply_wifi_preference_at(&body("usb-live"), &conf, &sysctl, &adapters(), Some("wlan0".into())),
            vec![reload.clone(), ["nmcli", "device", "set", "wlan0", "autoconnect", "yes"].map(String::from).to_vec(), load]);
        let text = std::fs::read_to_string(&sysctl).unwrap();
        assert!(text.contains("net.ipv4.conf.all.arp_ignore=1\n") && text.contains("net.ipv4.conf.all.rp_filter=2\n"));
        assert!(std::fs::read_to_string(&conf).unwrap().contains("match-device=driver:brcmfmac"));
        // Saved again: nothing to do.
        assert!(apply_wifi_preference_at(&body("usb-live"), &conf, &sysctl, &adapters(), None).is_empty());
        // Back to USB with standby: the drop-in goes, the keys go back to the defaults.
        let out = apply_wifi_preference_at(&body("usb"), &conf, &sysctl, &adapters(), None);
        assert!(!sysctl.exists());
        assert_eq!(out[0], reload);
        assert_eq!(out[1][..3], ["sysctl", "-q", "-w"].map(String::from));
        assert!(out[1].contains(&"net.ipv4.conf.all.arp_ignore=0".to_string()));
        assert!(out[1].contains(&"net.ipv4.conf.all.rp_filter=0".to_string()));
        assert!(!out[1].iter().any(|kv| kv.contains(".default.")), "{:?}", out[1]);
        assert_eq!(out[2], ["sysctl", "-q", "--system"].map(String::from).to_vec());
        assert_eq!(out.len(), 3);
        // The other preferences never write it.
        for v in ["auto", "builtin", ""] {
            apply_wifi_preference_at(&body(v), &conf, &sysctl, &adapters(), None);
            assert!(!sysctl.exists());
        }
    }
}

#[cfg(test)]
mod fresh_drive_tests {
    use super::fresh_backingfiles_kb;
    use sentryusb_setup::disk_images::{dehumanize, space_shortfall};

    /// A fresh 2 TB or 1.5 TB SSD takes a 24-hour dashcam drive; a 1.2 TB
    /// one is refused before setup wipes it.
    #[test]
    fn a_fresh_data_drive_is_checked_for_a_24_hour_dashcam_drive() {
        let cam = [("cam", dehumanize("1100G").unwrap()), ("music", dehumanize("4G").unwrap())];
        assert!(space_shortfall(fresh_backingfiles_kb(2_000_398_934_016), &cam, None).is_none());
        assert!(space_shortfall(fresh_backingfiles_kb(1_500_301_910_016), &cam, None).is_none());
        let err = space_shortfall(fresh_backingfiles_kb(1_200_000_000_000), &cam, None).unwrap();
        assert!(err.contains("kept free for snapshots"), "{err}");
        assert_eq!(fresh_backingfiles_kb(1_000_000_000), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smb_mount_errors_name_what_to_check() {
        let raw = |code: u32, text: &str| format!("command failed (exit status 32): stderr: mount error({code}): {text}\nRefer to the mount.cifs(8) manual page");
        assert!(smb_mount_error(&raw(13, "Permission denied")).unwrap().contains("user name or password"));
        assert!(smb_mount_error(&raw(2, "No such file or directory")).unwrap().contains("no share"));
        assert!(smb_mount_error(&raw(113, "could not connect")).unwrap().contains("does not answer"));
        assert!(smb_mount_error(&raw(112, "Host is down")).unwrap().contains("SMB version"));
        assert!(smb_mount_error("command timed out after 15s").unwrap().contains("does not answer"));
        assert_eq!(smb_mount_error(&raw(22, "Invalid argument")), None);
        assert_eq!(smb_mount_error("something else"), None);
    }

    #[tokio::test]
    async fn the_archive_test_writes_a_file_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        write_test_in_mount(dir.path().to_str().unwrap(), "//nas/cam").await.unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let gone = dir.path().join("missing");
        let e = write_test_in_mount(gone.to_str().unwrap(), "//nas/cam").await.unwrap_err();
        assert!(e.starts_with("Connected, but can't write to //nas/cam: "), "{e}");

        assert_eq!(remote_path("/a b/it's"), r"'/a b/it'\''s'");
        assert_eq!(remote_path("~/cam"), "~/'cam'");
    }

    #[test]
    fn a_run_is_asked_for_with_the_erasures_it_was_shown() {
        let request: RunRequest = serde_json::from_str("{}").unwrap();
        assert!(request.confirm_erase.is_empty());
        let request: RunRequest = serde_json::from_str(r#"{"confirm_erase":["CAM_SIZE:1->2"]}"#).unwrap();
        assert_eq!(request.confirm_erase, ["CAM_SIZE:1->2"]);

        // Kept for the restarts within the run; an empty list is not the
        // same as none kept.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("confirmed");
        let file = file.to_str().unwrap();
        assert_eq!(confirmed_erasures(file), None);
        std::fs::write(file, "").unwrap();
        assert_eq!(confirmed_erasures(file), Some(vec![]));
        std::fs::write(file, "CAM_SIZE:1->2\ndrive:/dev/sda").unwrap();
        assert_eq!(confirmed_erasures(file).unwrap(), ["CAM_SIZE:1->2", "drive:/dev/sda"]);
    }

    #[test]
    fn finished_or_running_setup_hides_an_old_failure() {
        assert!(failure_applies(false, false, false));
        assert!(!failure_applies(true, false, false));
        assert!(!failure_applies(false, true, false));
        assert!(!failure_applies(true, true, true));
        // A run refused on a finished Pi says why.
        assert!(failure_applies(false, true, true));
    }

    #[test]
    fn classifies_config_error() {
        let e: anyhow::Error = sentryusb_setup::ConfigError("two providers".into()).into();
        assert_eq!(SetupFailure::from_error(&e).kind, "config");
    }

    #[test]
    fn classifies_transient_error() {
        let e = anyhow::anyhow!("network unreachable");
        assert_eq!(SetupFailure::from_error(&e).kind, "transient");
    }

    #[test]
    fn from_error_keeps_the_message() {
        let e: anyhow::Error = sentryusb_setup::ConfigError("SENTRY_CASE must be 1-3".into()).into();
        assert!(SetupFailure::from_error(&e).message.contains("SENTRY_CASE"));
    }

    #[test]
    fn failure_json_round_trips() {
        let f = SetupFailure { kind: "config", message: "bad \"quoted\" value".into() };
        let parsed = SetupFailure::parse(&f.to_json().to_string()).unwrap();
        assert_eq!(parsed, f);
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(SetupFailure::parse("not json at all").is_none());
    }

    #[test]
    fn dedup_phases_collapses_repeated_ids_keeping_first() {
        let ledger = concat!(
            r#"{"id":"verify","label":"Verifying configuration"}"#, "\n",
            r#"{"id":"root_shrink","label":"Shrinking root filesystem"}"#, "\n",
            r#"{"id":"root_shrink","label":"Shrinking root partition table"}"#, "\n",
            r#"{"id":"root_shrink","label":"Shrinking root partition table"}"#, "\n",
            r#"{"id":"gadget","label":"USB gadget overlay"}"#, "\n",
        );
        let phases = dedup_phases(ledger);
        assert_eq!(phases.len(), 3);
        assert_eq!(phases[0]["id"], "verify");
        assert_eq!(phases[1]["id"], "root_shrink");
        assert_eq!(phases[1]["label"], "Shrinking root filesystem");
        assert_eq!(phases[2]["id"], "gadget");
    }

    #[test]
    fn dedup_phases_skips_malformed_lines() {
        let phases = dedup_phases("not json\n{\"id\":\"a\",\"label\":\"A\"}\n");
        assert_eq!(phases.len(), 1);
        assert_eq!(phases[0]["id"], "a");
    }

    #[test]
    fn a_saved_hostname_applies_only_after_first_setup_and_only_when_valid() {
        let body = |name: Option<&str>| -> std::collections::HashMap<String, String> {
            name.map(|n| ("SENTRYUSB_HOSTNAME".to_string(), n.to_string())).into_iter().collect()
        };
        assert_eq!(hostname_to_apply(&body(Some("garage-pi")), true).as_deref(), Some("garage-pi"));
        assert_eq!(hostname_to_apply(&body(Some(" garage-pi ")), true).as_deref(), Some("garage-pi"));
        // No name saved: nothing to apply.
        assert_eq!(hostname_to_apply(&body(None), true), None);
        assert_eq!(hostname_to_apply(&body(Some("")), true), None);
        // The first setup sets the name itself.
        assert_eq!(hostname_to_apply(&body(Some("garage-pi")), false), None);
        for bad in ["my pi", "pi.local", "-pi", "pi-", "pi_1", "pi;reboot", "$(reboot)", &"a".repeat(64)] {
            assert_eq!(hostname_to_apply(&body(Some(bad)), true), None, "{bad}");
        }
    }

    #[test]
    fn a_run_left_for_the_restart_starts_once() {
        assert!(should_apply_on_restart(true, true));
        // The marker could not be removed: starting would repeat every boot.
        assert!(!should_apply_on_restart(true, false));
        // A first setup still in progress is resumed by its own marker.
        assert!(!should_apply_on_restart(false, true));
    }

    #[test]
    fn kernel_settings_follow_the_archive_loop_rule() {
        let body = |pairs: &[(&str, &str)]| -> std::collections::HashMap<String, String> {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        let governor = "/sys/devices/system/cpu/cpufreq/policy0/scaling_governor";
        let dirty = "/proc/sys/vm/dirty_background_bytes";
        // Unset: the archive loop's defaults.
        assert_eq!(kernel_setting_writes(&body(&[])),
            vec![(dirty, "65536".to_string()), (governor, "conservative".to_string())]);
        assert_eq!(kernel_setting_writes(&body(&[("CPU_GOVERNOR", "ondemand"), ("DIRTY_BACKGROUND_BYTES", " 131072 ")])),
            vec![(dirty, "131072".to_string()), (governor, "ondemand".to_string())]);
        // "default" leaves the kernel's own value; anything odd is not written.
        assert_eq!(kernel_setting_writes(&body(&[("CPU_GOVERNOR", "default"), ("DIRTY_BACKGROUND_BYTES", "1; reboot")])), vec![]);
    }

    #[test]
    fn config_failure_blocks_auto_resume() {
        let f = SetupFailure { kind: "config", message: "x".into() };
        assert!(!should_auto_resume(true, false, Some(&f)));
    }

    #[test]
    fn transient_failure_still_auto_resumes() {
        let f = SetupFailure { kind: "transient", message: "x".into() };
        assert!(should_auto_resume(true, false, Some(&f)));
    }

    #[test]
    fn mid_flow_reboot_with_no_failure_resumes() {
        assert!(should_auto_resume(true, false, None));
    }

    #[test]
    fn finished_setup_does_not_resume() {
        assert!(!should_auto_resume(true, true, None));
    }

    #[test]
    fn never_started_does_not_resume() {
        assert!(!should_auto_resume(false, false, None));
    }

    fn ip(s: &str) -> Option<std::net::IpAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn share_server_accepts_hosts_and_addresses() {
        assert_eq!(validate_share_server("192.168.1.10"), Ok("192.168.1.10"));
        assert_eq!(validate_share_server("  nas.local "), Ok("nas.local"));
        assert_eq!(validate_share_server("my_nas-2"), Ok("my_nas-2"));
        assert_eq!(validate_share_server("fd00::10"), Ok("fd00::10"));
        assert_eq!(validate_share_server("[fd00::10]"), Ok("fd00::10"));
        assert_eq!(validate_share_server(&"a".repeat(253)).map(str::len), Ok(253));
    }

    #[test]
    fn share_server_rejects_anything_a_command_could_misread() {
        for bad in [
            "", "   ", "-e", "--help", "[-e]", "nas local", "nas;reboot", "$(reboot)", "`id`",
            "nas/share", "nas|cat", "nas&", "nas\n-e", "user@nas", "nas%eth0", "näs", "[]",
            "[fd00::10", "fd00::10]", "[[fd00::10]]", "a[b]",
        ] {
            assert!(validate_share_server(bad).is_err(), "{bad:?} must be rejected");
        }
        assert!(validate_share_server(&"a".repeat(254)).is_err());
    }

    #[test]
    fn parses_the_share_list_a_unifi_nas_returned() {
        let output = "/var/nfs/shared/USB 192.168.1.39\n/var/nfs/shared     192.168.1.39\n";
        assert_eq!(
            parse_share_list(output),
            vec![
                ("/var/nfs/shared/USB".to_string(), "192.168.1.39".to_string()),
                ("/var/nfs/shared".to_string(), "192.168.1.39".to_string()),
            ]
        );
    }

    #[test]
    fn share_paths_keep_their_spaces() {
        let output = concat!(
            "/volume1/Tesla Cam Backups 192.168.1.0/24,10.0.0.5\n",
            "/volume1/My  Files         (everyone)\n",
            "/mnt/user/dashcam\t*\n",
            "/export/noclients\n",
        );
        assert_eq!(
            parse_share_list(output),
            vec![
                ("/volume1/Tesla Cam Backups".to_string(), "192.168.1.0/24,10.0.0.5".to_string()),
                ("/volume1/My  Files".to_string(), "(everyone)".to_string()),
                ("/mnt/user/dashcam".to_string(), "*".to_string()),
                ("/export/noclients".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn share_list_skips_headers_and_blank_lines() {
        assert!(parse_share_list("").is_empty());
        assert!(parse_share_list("\n   \n").is_empty());
        let output = "Export list for nas.local:\n\n/srv/cam *\r\n";
        assert_eq!(parse_share_list(output), vec![("/srv/cam".to_string(), "*".to_string())]);
    }

    #[test]
    fn open_shares_allow_any_pi() {
        assert_eq!(clients_allow("*", ip("192.168.1.39")), Some(true));
        assert_eq!(clients_allow("(everyone)", ip("192.168.1.39")), Some(true));
        // Open shares need no address to judge.
        assert_eq!(clients_allow("*", None), Some(true));
        assert_eq!(clients_allow("10.0.0.5,*", None), Some(true));
    }

    #[test]
    fn exact_addresses_decide_yes_or_no() {
        assert_eq!(clients_allow("192.168.1.39", ip("192.168.1.39")), Some(true));
        assert_eq!(clients_allow("192.168.1.40", ip("192.168.1.39")), Some(false));
        assert_eq!(clients_allow("192.168.1.40,192.168.1.39", ip("192.168.1.39")), Some(true));
        assert_eq!(clients_allow("192.168.1.40, 192.168.1.41", ip("192.168.1.39")), Some(false));
        assert_eq!(clients_allow("fd00::39", ip("fd00::39")), Some(true));
        assert_eq!(clients_allow("fd00::40", ip("192.168.1.39")), Some(false));
        assert_eq!(clients_allow("::ffff:192.168.1.39", ip("192.168.1.39")), Some(true));
    }

    #[test]
    fn ranges_decide_by_containment() {
        let pi = ip("192.168.1.39");
        assert_eq!(clients_allow("192.168.1.0/24", pi), Some(true));
        assert_eq!(clients_allow("192.168.1.0/255.255.255.0", pi), Some(true));
        assert_eq!(clients_allow("192.168.1.32/29", pi), Some(true));
        assert_eq!(clients_allow("192.168.1.40/29", pi), Some(false));
        assert_eq!(clients_allow("192.168.2.0/24", pi), Some(false));
        assert_eq!(clients_allow("192.168.2.0/255.255.255.0", pi), Some(false));
        assert_eq!(clients_allow("192.168.1.39/32", pi), Some(true));
        assert_eq!(clients_allow("0.0.0.0/0", pi), Some(true));
        assert_eq!(clients_allow("10.0.0.0/8,192.168.0.0/16", pi), Some(true));
        assert_eq!(clients_allow("fd00::/64", pi), Some(false));
        assert_eq!(clients_allow("fd00::/64", ip("fd00::39")), Some(true));
        assert_eq!(clients_allow("fd00:1::/64", ip("fd00::39")), Some(false));
        assert_eq!(clients_allow("::/0", ip("fd00::39")), Some(true));
    }

    #[test]
    fn entries_that_cannot_be_judged_are_unknown_not_no() {
        let pi = ip("192.168.1.39");
        assert_eq!(clients_allow("sentryusb.local", pi), None);
        assert_eq!(clients_allow("*.example.com", pi), None);
        assert_eq!(clients_allow("@trusted", pi), None);
        assert_eq!(clients_allow("192.168.1.0/33", pi), None);
        assert_eq!(clients_allow("192.168.1.0/abc", pi), None);
        assert_eq!(clients_allow("fd00::/129", ip("fd00::39")), None);
        assert_eq!(clients_allow("", pi), None);
        // A named host may be this Pi even though the address beside it is not.
        assert_eq!(clients_allow("192.168.1.40,sentryusb.local", pi), None);
        // A match still wins over an entry that cannot be judged.
        assert_eq!(clients_allow("sentryusb.local,192.168.1.39", pi), Some(true));
        // Without the Pi's address, addresses and ranges cannot be judged.
        assert_eq!(clients_allow("192.168.1.39", None), None);
        assert_eq!(clients_allow("192.168.1.0/24", None), None);
    }

    #[test]
    fn shares_this_pi_can_use_come_first_and_deeper_paths_lead() {
        let shares = parse_share_list(concat!(
            "/var/nfs/shared      192.168.1.39\n",
            "/var/nfs/other/deep  192.168.1.50\n",
            "/var/nfs/named       nas-client.local\n",
            "/var/nfs/shared/USB  192.168.1.39\n",
            "/var/nfs/apple       192.168.1.0/24\n",
        ));
        let ranked = rank_shares(shares, ip("192.168.1.39"));
        let order: Vec<(&str, Option<bool>)> =
            ranked.iter().map(|s| (s.path.as_str(), s.allowed)).collect();
        assert_eq!(
            order,
            vec![
                ("/var/nfs/shared/USB", Some(true)),
                ("/var/nfs/apple", Some(true)),
                ("/var/nfs/shared", Some(true)),
                ("/var/nfs/named", None),
                ("/var/nfs/other/deep", Some(false)),
            ]
        );
    }

    #[test]
    fn found_shares_serialize_to_the_wizard_shape() {
        let ranked = rank_shares(
            parse_share_list("/a 192.168.1.39\n/b host.local\n/c 10.0.0.1\n"),
            ip("192.168.1.39"),
        );
        assert_eq!(
            serde_json::to_value(&ranked).unwrap(),
            serde_json::json!([
                { "path": "/a", "clients": "192.168.1.39", "allowed": true },
                { "path": "/b", "clients": "host.local", "allowed": null },
                { "path": "/c", "clients": "10.0.0.1", "allowed": false },
            ])
        );
    }

    #[test]
    fn find_shares_error_names_its_reason_and_the_pi() {
        let (status, Json(body)) = find_shares_error(
            StatusCode::BAD_GATEWAY, "unreachable", "Couldn't reach it", ip("192.168.1.39"),
        );
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, serde_json::json!({
            "error": "Couldn't reach it", "reason": "unreachable", "pi_address": "192.168.1.39",
        }));
        let (_, Json(body)) = find_shares_error(StatusCode::NOT_FOUND, "no_shares", "Nothing", None);
        assert_eq!(body["pi_address"], serde_json::Value::Null);
    }

    #[test]
    fn nfs_mount_source_brackets_ipv6_addresses() {
        assert_eq!(nfs_mount_source("192.168.1.143", "/"), "192.168.1.143:/");
        assert_eq!(nfs_mount_source("nas.local", "/"), "nas.local:/");
        assert_eq!(nfs_mount_source("fd00::10", "/"), "[fd00::10]:/");
        // The host is what validate_share_server hands back, brackets removed.
        assert_eq!(nfs_mount_source(validate_share_server("[fd00::10]").unwrap(), "/"), "[fd00::10]:/");
    }

    #[test]
    fn mount_table_matches_the_exact_mount_point() {
        let mounts = concat!(
            "/dev/root / ext4 ro,noatime 0 0\n",
            "192.168.1.143:/ /run/sentryusb-find-shares/root nfs4 ro,relatime,vers=4.1,soft 0 0\n",
            "192.168.1.143:/USB /mnt/archive nfs4 rw,relatime,vers=4.1,sec=sys,local_lock=none 0 0\n",
            "nas:/a /mnt/archive2 nfs rw,vers=3 0 0\n",
        );
        assert!(mount_table_has(mounts, "/run/sentryusb-find-shares/root"));
        // Both kernel type names count: only the mount point is compared.
        assert!(mount_table_has(mounts, "/mnt/archive"));
        assert!(mount_table_has(mounts, "/mnt/archive2"));
        assert!(!mount_table_has(mounts, "/run/sentryusb-find-shares"));
        assert!(!mount_table_has(mounts, "/mnt/arch"));
        assert!(!mount_table_has(mounts, "192.168.1.143:/"));
        assert!(!mount_table_has("", "/mnt/archive"));
    }

    #[test]
    fn v4_share_paths_are_top_level_folders_only() {
        let entries = [
            ("USB", true),
            ("Tesla Cam", true),
            (".snapshots", true),
            ("@eaDir", true),
            ("readme.txt", false),
            (".hidden-file", false),
            ("", true),
            ("Backups", true),
        ]
        .map(|(name, is_dir)| (name.to_string(), is_dir));
        assert_eq!(v4_share_paths(entries), vec!["/@eaDir", "/Backups", "/Tesla Cam", "/USB"]);
        assert!(v4_share_paths(Vec::new()).is_empty());
        assert!(v4_share_paths([("notes.txt".to_string(), false)]).is_empty());
    }

    #[test]
    fn top_level_entries_report_folders_files_and_links() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("USB")).unwrap();
        std::fs::create_dir_all(root.path().join("Media/Deeper")).unwrap();
        std::fs::create_dir(root.path().join(".recycle")).unwrap();
        std::fs::write(root.path().join("file.txt"), "x").unwrap();
        std::os::unix::fs::symlink(root.path().join("USB"), root.path().join("link")).unwrap();
        let mut entries = top_level_entries(root.path()).unwrap();
        entries.sort();
        assert_eq!(entries, vec![
            (".recycle".to_string(), true),
            ("Media".to_string(), true),
            ("USB".to_string(), true),
            ("file.txt".to_string(), false),
            ("link".to_string(), false),
        ]);
        // Only real top-level folders become share paths.
        assert_eq!(v4_share_paths(entries), vec!["/Media", "/USB"]);
        assert!(top_level_entries(&root.path().join("missing")).is_err());
    }

    #[test]
    fn v4_mount_failures_are_told_apart() {
        use V4ListFailure::*;
        for (stderr, expected) in [
            ("mount.nfs: Protocol not supported", VersionRefused),
            ("mount.nfs: requested NFS version or transport protocol is not supported", VersionRefused),
            ("mount.nfs: access denied by server while mounting 192.168.1.143:/", NotAllowed),
            ("mount.nfs: mounting 192.168.1.143:/ failed, reason given by server: No such file or directory", NotAllowed),
            ("mount.nfs: Operation not permitted", NotAllowed),
            ("mount.nfs: Failed to resolve server nas.local: Name or service not known", UnknownHost),
            ("mount.nfs: Connection refused", Unreachable),
            ("mount.nfs: Connection timed out", Unreachable),
            ("mount.nfs: No route to host", Unreachable),
            ("command timed out after 25s", Unreachable),
            ("", Unreachable),
        ] {
            assert_eq!(classify_v4_mount_failure(stderr), expected, "{stderr}");
        }
    }

    #[test]
    fn v4_failures_have_distinct_plain_messages() {
        let pi = ip("192.168.1.39");
        let (reason, message) = v4_failure_message(V4ListFailure::VersionRefused, "nas.local", pi);
        assert_eq!(reason, "version_unsupported");
        assert_eq!(message, "Your NAS didn't accept NFS version 4.1. Turn on 4.1 in your NAS settings, or choose version 3.");
        let (reason, message) = v4_failure_message(V4ListFailure::NotAllowed, "nas.local", pi);
        assert_eq!(reason, "not_allowed");
        assert!(message.ends_with("Add this address to its NFS allowed list: 192.168.1.39"), "{message}");
        let (_, message) = v4_failure_message(V4ListFailure::NotAllowed, "nas.local", None);
        assert!(!message.contains("192.168"), "{message}");
        let (reason, message) = v4_failure_message(V4ListFailure::Unreachable, "nas.local", pi);
        assert_eq!(reason, "unreachable");
        assert!(message.starts_with("Couldn't reach the NFS service on nas.local."), "{message}");
        let (reason, message) = v4_failure_message(V4ListFailure::UnknownHost, "nas.local", pi);
        assert_eq!(reason, "unreachable");
        assert!(message.starts_with("Couldn't find nas.local on the network."), "{message}");
        let (reason, _) = v4_failure_message(V4ListFailure::Local, "nas.local", pi);
        assert_eq!(reason, "busy");
    }

    #[tokio::test]
    async fn releasing_an_unmounted_listing_directory_removes_it() {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("root");
        std::fs::create_dir(&dir).unwrap();
        // Nothing is mounted here, so the unmount attempt is a no-op.
        assert!(release_listing_mount(dir.to_str().unwrap()).await);
        assert!(!dir.exists());
        // A directory that is already gone is fine too.
        assert!(release_listing_mount(dir.to_str().unwrap()).await);
    }

    #[tokio::test]
    async fn local_address_is_found_without_a_network_round_trip() {
        // Loopback always routes; the socket is connected but never written to.
        assert_eq!(local_address_toward("127.0.0.1").await, ip("127.0.0.1"));
    }
}
