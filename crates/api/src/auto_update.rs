//! Automatic stable updates admitted only by a successful archive cycle.
use anyhow::{Context, Result, ensure};
use axum::{extract::{State, ConnectInfo, Query}, http::StatusCode, Json};
use serde::Deserialize;
use std::{net::SocketAddr, path::{Path, PathBuf}, time::Duration};
use crate::{router::AppState, update_attempt::{self, Attempt, StartCounter}};

#[path = "auto_update_install.rs"]
mod install;
/// Raspberry Pi OS packages, after the same archives.
#[path = "auto_update_packages.rs"]
mod packages;
pub(crate) use packages::for_page as packages_for_page;

#[derive(Clone, Deserialize)]
pub(crate) struct Cycle {
    cycle_id: String,
    boot_id: String,
    eligible: bool,
    newly_archived_files: u64,
}

fn read_cycle() -> Result<Cycle> {
    Ok(serde_json::from_slice(&std::fs::read("/tmp/sentryusb-auto-update-cycle.json")?)?)
}
fn prefs(state: &AppState) -> Result<serde_json::Map<String, serde_json::Value>> {
    crate::preferences::load_prefs_checked(&state.drives.store)
}
fn enabled(state: &AppState) -> Result<bool> {
    Ok(prefs(state)?.get("auto_install_stable_updates").and_then(|v| v.as_str()) == Some("enabled"))
}
fn valid_cycle(c: &Cycle) -> bool {
    let control = sentryusb_drives::archive_control::ArchiveControl::default();
    crate::update::read_boot_id().as_deref() == Some(c.boot_id.as_str()) &&
        control.active_cycle().as_deref() == Some(c.cycle_id.as_str()) && !control.cycle_cancelled(&c.cycle_id)
}

/// A live Park response admits an update on a paired vehicle, and a live
/// driving gear always refuses it. Some cars report no gear while parked and
/// off: when the query fails or names no gear, a car that is plugged in
/// counts as parked. `plugged_in` is asked only then.
/// The future is deliberately not polled for unpaired installations.
async fn final_drive_check(
    paired: bool,
    query: impl std::future::Future<Output = Result<String>>,
    plugged_in: impl FnOnce() -> bool,
) -> Result<()> {
    if !paired {
        return Ok(());
    }
    let gear = query.await;
    match gear.as_deref().map(str::trim) {
        Ok("P") => return Ok(()),
        Ok("D" | "R" | "N") => {}
        _ if plugged_in() => {
            tracing::info!("[auto-update] The car reported no gear; it is plugged in, so it counts as parked");
            return Ok(());
        }
        _ => {}
    }
    gear.context("Could not confirm vehicle is parked; skipping update until next archive")?;
    anyhow::bail!("Vehicle is not confirmed in Park; skipping update until next archive")
}

/// How old the recorded charging state may be to stand in for a gear the
/// car did not report.
const PLUGGED_IN_MAX_AGE_SECS: i64 = 300;

/// The telemetry daemon's last charging reading says a cable is connected,
/// the reading is at most PLUGGED_IN_MAX_AGE_SECS old (the file's age plus
/// the reading's own), and the same file reports no driving gear.
fn gate_says_plugged_in(gate: &str, now: i64) -> bool {
    gate_says_plugged_in_within(gate, now, PLUGGED_IN_MAX_AGE_SECS)
}

/// `gate_says_plugged_in` with the caller's own limit on the reading's age.
/// Winter preconditioning accepts an older reading than the update gate:
/// it only acts while the car is parked and charging-capable, and a car
/// that was unplugged would have woken and rewritten the file.
pub(crate) fn gate_says_plugged_in_within(gate: &str, now: i64, max_age_secs: i64) -> bool {
    let value = |key: &str| gate.lines().find_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='));
    let number = |key: &str| value(key).and_then(|v| v.parse::<i64>().ok());
    let connected = matches!(value("charging_state"),
        Some("NoPower" | "Starting" | "Charging" | "Complete" | "Stopped" | "Calibrating"));
    let age = number("updated")
        .and_then(|updated| now.checked_sub(updated))
        .zip(number("charging_state_age_s"))
        .and_then(|(file_age, reading_age)| file_age.checked_add(reading_age));
    connected
        && value("charging_state_stale") != Some("true")
        && age.is_some_and(|seconds| (0..=max_age_secs).contains(&seconds))
        && !gate_says_driving(gate)
}

/// Where the telemetry daemon writes its latest gate readings.
pub(crate) const GATE_PATH: &str = "/mutable/sentryusb-ble-gate.txt";

fn plugged_in_now() -> bool {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .ok().and_then(|d| i64::try_from(d.as_secs()).ok());
    match (std::fs::read_to_string(GATE_PATH), now) {
        (Ok(gate), Some(now)) => gate_says_plugged_in(&gate, now),
        _ => false,
    }
}

fn sentry_keep_awake(config: &sentryusb_config::SetupConfig) -> bool {
    let set = |key: &str| config.get(key).is_some_and(|v| !v.trim().is_empty());
    matches!(config.get("SENTRY_CASE").map(String::as_str), Some("1" | "2")) &&
        (set("TESLAFI_API_TOKEN") || set("TESSIE_API_TOKEN") || set("KEEP_AWAKE_WEBHOOK_URL") ||
         (set("TESLA_BLE_VIN") && config.get("BLE_KEEP_AWAKE_ENABLED").is_some_and(|v| matches!(v.as_str(), "yes" | "true" | "1"))))
}

async fn final_sentry_check(paired: bool, sentry_keep_awake: bool, query: impl std::future::Future<Output = Result<String>>) -> Result<()> {
    if paired && !sentry_keep_awake {
        let state = query.await.context("Could not confirm Sentry Mode is off; skipping update until next archive")?;
        ensure!(state.trim() == "Off", "Sentry Mode is not confirmed off; skipping update until next archive");
    }
    Ok(())
}

/// The car's body controller (VCSEC) says it's asleep. Asked without waking
/// the car; any other answer, or none, is "not known to be asleep".
async fn car_asleep<F, Fut>(asleep: &F) -> bool
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    matches!(asleep().await, Ok(state) if state.trim() == "Asleep")
}

/// A Sentry or gear query that got no answer stands for "Off" / "P" when the
/// car is asleep: Sentry Mode keeps a car awake and so does driving, so a
/// sleeping car is parked with Sentry off. A real answer ("On", "D", ...)
/// is never replaced.
async fn or_if_asleep<F, Fut>(
    query: impl std::future::Future<Output = Result<String>>,
    asleep: &F,
    asleep_answer: &str,
) -> Result<String>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    match query.await {
        Ok(state) => Ok(state),
        Err(e) if car_asleep(asleep).await => {
            tracing::info!("[auto-update] the car didn't answer ({e:#}) but it's asleep, so it's parked with Sentry Mode off");
            Ok(asleep_answer.to_string())
        }
        Err(e) => Err(e),
    }
}

/// Whether the car allows an install right now: Sentry Mode off (unless the
/// keep-awake uses it) and parked. Asked once before anything is downloaded
/// or announced, so a car that is not ready costs nothing and says nothing,
/// and again inside `final_install_gate`, which is the check that counts.
/// A sleeping car (asked of the body controller first, without waking it)
/// is parked with Sentry Mode off; its infotainment can't answer the Sentry
/// and gear queries, which used to time out after 60 s every time.
async fn car_is_ready<F, Fut>(
    paired: bool, sentry_keep_awake: bool,
    sentry: impl std::future::Future<Output = Result<String>>,
    gear: impl std::future::Future<Output = Result<String>>,
    asleep: &F,
    plugged_in: impl FnOnce() -> bool,
) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    if paired && car_asleep(asleep).await {
        tracing::info!("[auto-update] the car is asleep, so it's parked with Sentry Mode off");
        return Ok(());
    }
    final_sentry_check(paired, sentry_keep_awake, or_if_asleep(sentry, asleep, "Off")).await?;
    // Gear follows the Sentry query; reachability follows both BLE requests.
    final_drive_check(paired, or_if_asleep(gear, asleep, "P"), plugged_in).await
}

// Each check is its own future so tests can drive them one by one.
#[allow(clippy::too_many_arguments)]
async fn final_install_gate<F, Fut>(
    paired: bool, sentry_keep_awake: bool,
    stop_keep_awake: impl std::future::Future<Output = Result<()>>,
    sentry: impl std::future::Future<Output = Result<String>>,
    gear: impl std::future::Future<Output = Result<String>>,
    asleep: F,
    plugged_in: impl FnOnce() -> bool,
    archive: impl std::future::Future<Output = Result<()>>,
) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    // A successful reboot never returns to archiveloop's awake_stop. Perform
    // its normal teardown now, while no installed files have been replaced.
    stop_keep_awake.await?;
    // With the keep-awake stopped the car often goes to sleep; car_is_ready
    // asks the body controller first, so a sleeping car still installs.
    car_is_ready(paired, sentry_keep_awake, sentry, gear, &asleep, plugged_in).await?;
    archive.await
}

fn checked_awake_stop_script(marker: &Path) -> String {
    format!(r#"{}
export AUTO_UPDATE_STOP_FAILURE={}
function log {{
  case "$*" in
    *[Ff]ail*|*[Ee]rror*|*timed\ out*) touch "$AUTO_UPDATE_STOP_FAILURE" || exit 1 ;;
  esac
  printf '%s: %s\n' "$(date)" "$*" >> "${{LOG_FILE:-/mutable/archiveloop.log}}" 2>/dev/null || true
}}
export -f log
/root/bin/awake_stop
result=$?
[ "$result" = 0 ] && [ ! -e "$AUTO_UPDATE_STOP_FAILURE" ]
"#, crate::drives_handler::AWAKE_PREAMBLE, crate::drives_handler::shell_quote(&marker.to_string_lossy()))
}

pub(crate) async fn recheck(state: &AppState, c: &Cycle) -> Result<()> {
    ensure!(enabled(state)?, "Archive cycle no longer eligible for automatic update");
    still_eligible(state, c).await
}

/// What every automatic install needs of the archive cycle it follows, and
/// of the rest of the Pi.
async fn still_eligible(state: &AppState, c: &Cycle) -> Result<()> {
    ensure!(valid_cycle(c) && c.eligible && c.newly_archived_files > 0,
        "Archive cycle no longer eligible for automatic update");
    ensure!(!Path::new(&format!("/tmp/archive-stage-failed-{}", c.cycle_id)).exists(), "Archive stage failed");
    ensure!(!state.drives.processor.is_running() && !state.drives.importing.load(std::sync::atomic::Ordering::SeqCst), "Drive work is active");
    let (config, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path())?;
    ensure!(!config.get("TRAVEL_MODE_ENABLED").is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true"|"yes"|"1"|"on")), "Travel Mode active");
    if Path::new("/root/.ble/paired").try_exists()? && let Ok(gate) = std::fs::read_to_string("/mutable/sentryusb-ble-gate.txt") {
        ensure!(!gate_says_driving(&gate), "Vehicle is not parked");
    }
    let cloud = state.cloud.uploader.status().await;
    ensure!(cloud.credentials_load_error.is_none(), "Cloud credentials could not be checked");
    ensure!(!cloud.paired || cloud.pending_route_count == 0, "Cloud upload is incomplete");
    if cloud.paired {
        ensure!(!cloud.mutable_sync.running && !cloud.mutable_sync.home_pending &&
            cloud.mutable_sync.failed_stages.is_empty(), "Cloud synchronization is incomplete");
        let pending = cloud.mutable_sync.pending_edits.as_ref().context("Cloud pending changes could not be checked")?;
        ensure!(pending.drive_tags == 0 && pending.charging == 0 && pending.rates == 0, "Cloud changes remain pending");
        ensure!(cloud.last_upload_error.is_none(), "Cloud reported an upload error");
    }
    sentryusb_shell::run_with_timeout(Duration::from_secs(15), "bash", &["-c",
        ARCHIVE_REACHABILITY_PROBE])
        .await.context("Archive is no longer reachable")?;
    ensure!(valid_cycle(c), "Archive cancelled during reachability check");
    Ok(())
}

/// Whether the car is known to be out of Park.
pub(crate) fn car_is_driving() -> bool {
    std::fs::read_to_string(GATE_PATH).is_ok_and(|gate| gate_says_driving(&gate))
}

/// The gate file reports a driving gear. The daemon holds the last gear a
/// drive poll read, so one it has marked stale (no drive poll for 10 min)
/// is no evidence the car is moving.
fn gate_says_driving(gate: &str) -> bool {
    let line = |l: &str| gate.lines().any(|g| g.trim() == l);
    ["Drive", "Reverse", "Neutral", "D", "R", "N"]
        .iter()
        .any(|gear| line(&format!("shift_state={gear}")))
        && !line("shift_state_stale=true")
}

pub(crate) const ARCHIVE_REACHABILITY_PROBE: &str = "source /root/bin/envsetup.sh && if [ -z \"${ARCHIVE_SERVER:-}\" ]; then if [ -n \"${RSYNC_SERVER:-}\" ]; then ARCHIVE_SERVER=$RSYNC_SERVER; elif [ -n \"${RCLONE_DRIVE:-}\" ]; then ARCHIVE_SERVER=8.8.8.8; fi; fi; test -n \"${ARCHIVE_SERVER:-}\" && /root/bin/archive-is-reachable.sh \"$ARCHIVE_SERVER\"";

async fn latest_stable(current: &str) -> Result<Option<String>> {
    let v: serde_json::Value = crate::http_client().get(format!(
        "https://api.github.com/repos/{}/releases/latest", crate::update::update_repo()))
        .header("User-Agent", "sentryusb-auto-update").timeout(Duration::from_secs(15))
        .send().await?.error_for_status()?.json().await?;
    let tag = v.get("tag_name").and_then(|v| v.as_str()).context("Release has no tag")?;
    let draft = v.get("draft").and_then(|v| v.as_bool()).context("Release draft flag missing")?;
    let pre = v.get("prerelease").and_then(|v| v.as_bool()).context("Release prerelease flag missing")?;
    // A fork's test build (`3.28.10-test.N`) and a developer build
    // (`2026.49.5d`) are both recognised installed versions.
    ensure!(crate::update::parse_semver(current).is_some() || installed_version(current).is_some(), "Unrecognized version format");
    // A non-semver latest release (a fork's old `1.22`) is never a target.
    if numeric_version(tag).is_none() {
        tracing::info!("auto-update: latest release tag {tag:?} is not vX.Y.Z; skipping");
        return Ok(None);
    }
    Ok(stable_target_is_newer(current, tag, draft, pre).then(|| tag.to_owned()))
}

/// The available release a push may name: a stable one first.
fn release_to_announce(reply: &serde_json::Value, prereleases: bool) -> Option<&serde_json::Value> {
    if reply["stable"]["available"] == true { return Some(&reply["stable"]); }
    (prereleases && reply["prerelease"]["available"] == true).then(|| &reply["prerelease"])
}

/// The last version announced as available, one line. On the card, as `/tmp`
/// is empty after every power cut; the archive loop uses it too
/// (`legacy_available_update_notification`).
fn announced_path() -> std::path::PathBuf {
    Path::new(sentryusb_config::mutable_dir()).join("sentryusb-update-announced")
}

/// Also remembered in memory, for a card that can't be written.
static ANNOUNCED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn already_announced(path: &Path, tag: &str) -> bool {
    ANNOUNCED.lock().is_ok_and(|a| a.as_deref() == Some(tag))
        || std::fs::read_to_string(path).is_ok_and(|a| a.trim() == tag)
}

fn remember_announced(path: &Path, tag: &str) {
    if let Ok(mut a) = ANNOUNCED.lock() { *a = Some(tag.to_string()); }
    if let Err(e) = std::fs::write(path, format!("{tag}\n")) {
        tracing::warn!("[auto-update] Could not note that {tag} was announced; it is announced again after a restart: {e}");
    }
}

async fn available_notification(state: &AppState) -> Result<()> {
    let settings = prefs(state)?;
    if settings.get("auto_update_check").and_then(|v| v.as_str()) == Some("disabled") { return Ok(()); }
    let (_, Json(v)) = crate::update::check_for_update(State(state.clone()), Query(Default::default())).await;
    // A custom source's releases are test builds, whatever the channel says.
    let prereleases = settings.get("update_channel").and_then(|v| v.as_str()) == Some("prerelease")
        || !crate::update::update_repo().eq_ignore_ascii_case(crate::update::OFFICIAL_UPDATE_REPO);
    let Some(release) = release_to_announce(&v, prereleases) else { return Ok(()); };
    let Some(tag) = release["version"].as_str().filter(|v| numeric_version(v).is_some()) else { return Ok(()); };
    let marker = announced_path();
    if already_announced(&marker, tag) { return Ok(()); }
    let text = format!("Update available: {tag}. Open Settings to install.");
    if let Some(out) = crate::notifications::dispatch_and_record("SentryUSB:", &text, Some("update"), Some("info"), None, Some(&text)).await {
        if out.announced() { remember_announced(&marker, tag); }
    }
    Ok(())
}

/// Local shell handoff. No HTTP caller can supply its own success evidence.
pub async fn after_archive(State(state): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>) -> (StatusCode, Json<serde_json::Value>) {
    if !peer.ip().to_canonical().is_loopback() { return crate::json_error(StatusCode::FORBIDDEN, "Local archive coordinator only"); }
    // Own the task even if the HTTP connection goes away during installation.
    let run = async move {
        // Its own update first; the packages take an archive without one.
        match coordinate(&state).await? {
            Some(cycle) => packages::after_archive(&state, &cycle).await,
            None => Ok(()),
        }
    };
    match tokio::spawn(run).await {
        Ok(Ok(())) => crate::json_ok(),
        Ok(Err(e)) => after_archive_error(&e),
        Err(_) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, "Update task interrupted"),
    }
}

/// The archive loop writes this answer to its log on the card.
fn after_archive_error(e: &anyhow::Error) -> (StatusCode, Json<serde_json::Value>) {
    crate::json_error(StatusCode::CONFLICT, &crate::update_log::without_private_data(&format!("{e:#}")))
}

/// Sentry USB's own update. Returns the cycle when the operating system
/// packages may use it: it is eligible, and no own update waits or was tried.
async fn coordinate(state: &AppState) -> Result<Option<Cycle>> {
    ensure!(STARTUP_READY.load(std::sync::atomic::Ordering::SeqCst), "Startup update verification is not finished");
    let c = read_cycle()?;
    ensure!(valid_cycle(&c), "Archive cycle ended or cancelled");
    let _guard = crate::update::acquire_update().await?;
    if !claim_cycle(Path::new("/tmp"), &c.cycle_id)? { return Ok(None); }
    if !enabled(state)? || !c.eligible || c.newly_archived_files == 0 {
        available_notification(state).await?;
        let open = update_attempt::load(&update_attempt::current_path())?.is_some_and(|a| !a.terminal());
        return Ok(packages_may_follow(&c, open).then_some(c));
    }
    if recheck(state, &c).await.is_err() {
        available_notification(state).await?;
        return Ok(None);
    }
    let recorded_version = crate::update::read_current_version();
    let previous = update_attempt::load(&update_attempt::current_path())?;
    if let Some(previous) = &previous {
        ensure!(previous.terminal(), "An interrupted update requires startup recovery before retry");
    }
    let current = comparison_version(&recorded_version, previous.as_ref()).to_owned();
    let mut attempt = Attempt::new(&c.boot_id, &c.cycle_id, &current, "");
    attempt.follow(previous.as_ref(), &recorded_version);
    let paired = Path::new("/root/.ble/paired").try_exists()?;
    let (config, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path())?;
    let mut car_not_ready = false;
    let result = async {
        let Some(target) = latest_stable(&current).await? else { return Ok(()); };
        // A car with Sentry Mode on, or not confirmed parked, used to get
        // the release downloaded, "Installing now" sent and then a failure,
        // after every archive. It is now left alone until an archive finds
        // it ready; the owner is told once that an update is available.
        if let Err(reason) = car_is_ready(paired, sentry_keep_awake(&config),
            ble("sentry-state"), ble("drive-state"), &ble_asleep, plugged_in_now).await {
            tracing::info!("[auto-update] {target} waits for a later archive: {reason:#}");
            car_not_ready = true;
            return Ok(());
        }
        attempt.target = target;
        attempt.follow(previous.as_ref(), &recorded_version);
        tracing::info!("[auto-update] Updating from {current} to {}", attempt.target);
        update_attempt::save(&update_attempt::current_path(), &attempt)?;
        let staged = tokio::select! {
            staged = install::stage(&state.hub, &attempt) => staged?,
            stopped = monitor_cycle(state, &c) => { stopped?; unreachable!() },
        };
        recheck(state, &c).await?;
        let _work = sentryusb_drives::archive_control::UpdateWorkGuard::try_acquire().context("Background work is still active")?;
        update_attempt::save(&update_attempt::directory().join(format!("{}.start.json", attempt.id)), &attempt)?;
        deliver_pending().await;
        // Query the car after downloads and provider delivery, never use a
        // cached Park sample as authorization. Recheck reachability afterward
        // too: the car may leave while a slow BLE query is completing.
        final_install_gate(paired, sentry_keep_awake(&config), stop_keep_awake(&c), ble("sentry-state"), ble("drive-state"), ble_asleep, plugged_in_now, recheck(state, &c)).await?;
        let _cycle_lock = lock_cycle(&c).await?;
        install::commit(&staged, &mut attempt, &update_attempt::current_path()).await?;
        // No automatic replay after power loss; only the restart is missing
        // now, and the next start must still run the migration. So there is
        // no `?` from here to the restart.
        let staged_as = attempt.clone();
        update_attempt::installed(&update_attempt::current_path(), &mut attempt, install::arm_shutdown_receipt(&staged_as)).await;
        // Root read-only again and on the card before the restart.
        let _ = tokio::task::spawn_blocking(move || drop(staged)).await;
        crate::update_log::status(&state.hub, serde_json::json!({"status":"restarting"}));
        // Keep admission closed until shutdown; if reboot never happens, say
        // so instead of leaving an everlasting in-progress state. A slow
        // shutdown must not end the attempt: the receipt helper and startup
        // verification both require "awaiting_reboot".
        Err(crate::update_restart::restart(update_attempt::expect_no_receipt(&update_attempt::current_path(), &attempt)).await)
    }.await;
    if let Err(e) = result {
        tracing::error!("[auto-update] {e:#}");
        if attempt.phase == "awaiting_reboot" {
            attempt.restart_unconfirmed = true;
            attempt.detail = sentryusb_notify::safe_provider_error(&e, &[]);
            let saved = update_attempt::save(&update_attempt::current_path(), &attempt);
            crate::update_log::status(&state.hub, serde_json::json!({"status":"error", "error":crate::update_restart::NOT_RESTARTED}));
            crate::update_restart::notify_not_restarted().await;
            saved?;
            return Err(e);
        }
        if attempt.phase == "preparing" {
            let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
            if let Err(cleanup) = install::cleanup_uninstalled(Path::new("/opt/sentryusb"), &attempt.id) {
                tracing::warn!("Could not remove incomplete update staging: {cleanup:#}");
            }
            for component in ["sentryusb-tesla-telemetry", "sentryusb-ble-action"] {
                let _ = std::fs::remove_file(format!("/root/bin/.{component}-{}", attempt.id));
            }
        }
        attempt.phase = "failed".into();
        attempt.detail = sentryusb_notify::safe_provider_error(&e, &[]);
        update_attempt::save(&update_attempt::current_path(), &attempt)?;
        queue_outcome(&attempt)?;
        deliver_pending().await;
        return Err(e);
    }
    let up_to_date = attempt.target.is_empty() && !car_not_ready;
    if attempt.target.is_empty() || car_not_ready { available_notification(state).await?; }
    Ok(up_to_date.then_some(c))
}

/// With Sentry USB's own automatic updates off (or the cycle not eligible):
/// whether the packages may use the cycle. `open` is an own update that was
/// installed or cut off and still needs its restart.
fn packages_may_follow(c: &Cycle, open: bool) -> bool {
    c.eligible && c.newly_archived_files > 0 && !open
}

async fn ble(action: &'static str) -> Result<String> {
    sentryusb_shell::run_with_timeout(Duration::from_secs(65), "/root/bin/sentryusb-ble-action", &[action]).await
}

/// Body controller only: answers without waking the car.
async fn ble_asleep() -> Result<String> {
    sentryusb_shell::run_with_timeout(Duration::from_secs(30), "/root/bin/sentryusb-ble-action", &["sleep-state"]).await
}

/// The archive's own keep-awake teardown, for a restart it will not live to do.
async fn stop_keep_awake(c: &Cycle) -> Result<()> {
    let script = checked_awake_stop_script(Path::new(&format!("/tmp/archive-stage-failed-{}", c.cycle_id)));
    sentryusb_shell::run_with_timeout(Duration::from_secs(120), "bash", &["-c", &script])
        .await.context("Could not finish archive keep-awake cleanup")?;
    Ok(())
}

/// No cancellation is accepted, and the cycle does not end, while this is held.
async fn lock_cycle(c: &Cycle) -> Result<sentryusb_drives::archive_mount_lock::ArchiveMountGuard> {
    let lock = tokio::task::spawn_blocking(|| sentryusb_drives::archive_mount_lock::acquire_path(
        Path::new("/tmp/archive-cycle.lock"), Duration::from_secs(5))).await??;
    ensure!(valid_cycle(c), "Archive cancellation accepted before installation");
    Ok(lock)
}

fn comparison_version<'a>(recorded: &'a str, previous: Option<&'a Attempt>) -> &'a str {
    // A version file can advance before reboot/migration. An unsuccessful
    // attempt has not established that version as a completed installation.
    // Once it was tried often enough, only a newer release is taken.
    match previous {
        Some(a) if !a.succeeded() && a.target == recorded && !a.stopped_trying(recorded) => &a.source,
        _ => recorded,
    }
}

fn claim_cycle(directory: &Path, id: &str) -> Result<bool> {
    ensure!(id.len() <= 128 && !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-')), "Invalid cycle ID");
    match std::fs::OpenOptions::new().write(true).create_new(true).open(directory.join(format!("sentryusb-auto-update-attempted-{id}"))) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.into()),
    }
}

async fn monitor_cycle(state: &AppState, c: &Cycle) -> Result<()> {
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        recheck(state, c).await?;
    }
}

/// One notice per outcome. That automatic updates have stopped trying is a
/// notice of its own: the attempt may have been reported interrupted before,
/// and may still be finished later.
fn outcome_id(a: &Attempt) -> String {
    if a.stopped_trying(&a.target) { format!("{}-stopped", a.id) } else { a.id.clone() }
}
fn outcome_path(a: &Attempt) -> PathBuf { update_attempt::directory().join(format!("{}.outcome.json", outcome_id(a))) }
fn queue_outcome(a: &Attempt) -> Result<()> {
    let p = outcome_path(a);
    if update_attempt::load(&p)?.is_none() { update_attempt::save(&p, a)?; }
    Ok(())
}

static STARTUP_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// What the startup migration of the installed `version` may do; see
/// [`update_attempt::startup_plan`].
pub fn startup_plan(version: &str, migrated: bool) -> update_attempt::StartupPlan {
    let Some(boot) = crate::update::read_boot_id() else {
        tracing::warn!("Boot ID unavailable; the startup migration waits for the next start");
        return update_attempt::StartupPlan::Skip;
    };
    update_attempt::startup_plan(&update_attempt::current_path(), &StartCounter::system(), &boot,
        || install::sha256(Path::new("/proc/self/exe")), version, migrated)
}

/// Removes what earlier automatic installs left in `root`: the copies of the
/// files they replaced, which nothing needs once the installed version works
/// or the owner has installed another. The folder of an open record stays.
fn remove_old_staging(root: &Path, record: &Path) {
    let open = match update_attempt::load(record) {
        Ok(record) => record.filter(|a| !a.terminal()).map(|a| a.id),
        Err(e) => { tracing::warn!("Old update staging is kept, as the update record cannot be read: {e:#}"); return; }
    };
    let old = install::old_staging(root, open.as_deref());
    if old.is_empty() { return; }
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
    for id in old {
        match install::cleanup_uninstalled(root, &id) {
            Ok(()) => tracing::info!("Removed the update staging of {id}"),
            Err(e) => tracing::warn!("Could not remove the update staging of {id}: {e:#}"),
        }
    }
}

/// The owner installed a version, which supersedes the automatic attempts.
pub(crate) async fn superseded_by_manual_install(root: &Path, record: &Path, counter: &StartCounter) -> Result<()> {
    let (root, record, counter) = (root.to_owned(), record.to_owned(), counter.clone());
    tokio::task::spawn_blocking(move || {
        update_attempt::clear_after_manual_repair(&record, &counter)?;
        remove_old_staging(&root, &record);
        Ok(())
    }).await?
}

/// Records how this start went; see [`update_attempt::record_start`].
fn settle_start(
    root: &Path, record: &Path, counter: &StartCounter, version: &str, migration_ok: bool,
    boot: Option<&str>, running_new: impl FnOnce(&Attempt) -> bool,
) -> Result<[Option<Attempt>; 2]> {
    let settled = update_attempt::record_start(record, counter, version, migration_ok, boot, running_new)?;
    if migration_ok { remove_old_staging(root, record); }
    Ok(settled)
}

pub async fn recover_after_startup(migration_ok: bool) {
    let result = (|| -> Result<()> {
        let boot = crate::update::read_boot_id();
        let [record, given_up] = settle_start(Path::new("/opt/sentryusb"), &update_attempt::current_path(), &StartCounter::system(),
            &crate::update::read_current_version(), migration_ok, boot.as_deref(),
            |a| !a.binary_sha256.is_empty() && install::sha256(Path::new("/proc/self/exe")).ok().as_deref() == Some(a.binary_sha256.as_str()))?;
        record.iter().chain(&given_up).try_for_each(queue_outcome)
    })();
    if let Err(e) = result { tracing::error!("Auto-update recovery: {e:#}"); }
    STARTUP_READY.store(true, std::sync::atomic::Ordering::SeqCst);
    loop {
        deliver_pending().await;
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

static DELIVERY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
fn start_notice_is_current(notice: &Attempt, current: Option<&Attempt>) -> bool {
    current.is_some_and(|a| a.id == notice.id && !a.terminal())
}
async fn deliver_pending() {
    let _guard = DELIVERY_LOCK.lock().await;
    if !crate::notification_center::is_type_enabled(Some("update")) { return; }
    let Ok(entries) = std::fs::read_dir(update_attempt::directory()) else { return; };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        let is_start = name.ends_with(".start.json");
        if !is_start && !name.ends_with(".outcome.json") { continue; }
        let Ok(Some(mut a)) = update_attempt::load(&p) else { continue; };
        if is_start {
            let Ok(current) = update_attempt::load(&update_attempt::current_path()) else { continue; };
            if !start_notice_is_current(&a, current.as_ref()) {
                let _ = std::fs::remove_file(&p);
                continue;
            }
        }
        let summary = if is_start { format!("Update {} available. Installing now.", a.target) } else { a.summary() };
        let config = sentryusb_notify::NotifyConfig::from_config();
        let delivered: Vec<_> = a.delivered.iter().cloned().collect();
        let results = sentryusb_notify::send_to_selected(&config, &sentryusb_notify::NotifyRequest {
            title: "SentryUSB:", message: &summary, type_hint: Some(if is_start || a.succeeded() { "info" } else { "error" }), notification_type: Some("update"), archive_total_count: None,
        }, &delivered).await;
        let mut errors = std::collections::HashMap::new();
        for (provider, result) in results {
            match result { Ok(()) => { a.delivered.insert(provider); }, Err(e) => { errors.insert(provider, e.to_string()); } }
        }
        let mut statuses: std::collections::HashMap<String, String> = a.delivered.iter().map(|p| (p.clone(), "ok".into())).collect();
        statuses.extend(errors.keys().map(|p| (p.clone(), "error".into())));
        let event = crate::notification_center::NotificationEvent {
            id: if is_start { format!("{}-start", a.id) } else { outcome_id(&a) }, timestamp: a.timestamp, event_type: "update".into(), title: "SentryUSB:".into(),
            message: format!("{summary}\n{}", a.detail), summary: Some(summary),
            providers: statuses.keys().cloned().collect(), results: statuses, provider_errors: errors,
        };
        if !a.history_recorded || !event.provider_errors.is_empty() || a.delivered.len() != delivered.len() {
            a.history_recorded = crate::notification_center::record_update_event(event).is_ok();
            if let Err(e) = update_attempt::save(&p, &a) { tracing::error!("Update notification receipt: {e:#}"); }
        }
    }
}

fn numeric_version(value: &str) -> Option<[u64; 3]> {
    let parts: Vec<_> = value.trim().strip_prefix('v').unwrap_or(value.trim()).split('.').collect();
    if parts.len() != 3 { return None; }
    let mut version = [0; 3];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) { return None; }
        version[i] = part.parse().ok()?;
    }
    Some(version)
}

/// The installed version's numbers, and whether it is a developer build of
/// them (`2026.49.5d`, installed from a file).
fn installed_version(value: &str) -> Option<([u64; 3], bool)> {
    if let Some(version) = numeric_version(value) { return Some((version, false)); }
    let developer = crate::update::is_developer_build(value).then(|| value.trim().strip_suffix('d')).flatten()?;
    numeric_version(developer).map(|version| (version, true))
}

/// Only a plain `X.Y.Z` stable release is ever a target. The installed
/// version may be a prerelease, such as a fork's `X.Y.Z-test.N` test build:
/// semver ranks the official `X.Y.Z` above it, so the device returns to
/// official in one update once the source is official again. A developer
/// build (`2026.49.5d`) is replaced by the official release of its own
/// number or newer.
fn stable_target_is_newer(installed: &str, candidate: &str, draft: bool, prerelease: bool) -> bool {
    if draft || prerelease { return false; }
    let Some(target) = numeric_version(candidate) else { return false };
    if let Some((current, true)) = installed_version(installed) {
        return target >= current;
    }
    crate::update::compare_versions(candidate, installed) == Some(std::cmp::Ordering::Greater)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_test_build_is_announced_only_where_test_builds_are_wanted() {
        use super::release_to_announce;
        let reply = serde_json::json!({
            "stable": {"available": false, "version": "v3.27.0"},
            "prerelease": {"available": true, "version": "v3.28.10-test.71"},
        });
        assert_eq!(release_to_announce(&reply, true).unwrap()["version"], "v3.28.10-test.71");
        assert!(release_to_announce(&reply, false).is_none());
        let both = serde_json::json!({
            "stable": {"available": true, "version": "v4.0.0"},
            "prerelease": {"available": true, "version": "v3.28.10-test.71"},
        });
        assert_eq!(release_to_announce(&both, true).unwrap()["version"], "v4.0.0");
        assert!(release_to_announce(&serde_json::json!({}), true).is_none());
    }

    #[test]
    fn only_a_current_driving_gear_blocks_the_update() {
        use super::gate_says_driving;
        assert!(gate_says_driving("shift_state=Drive\nshift_state_age_s=30\nupdated=1\n"));
        assert!(gate_says_driving("shift_state=R\nupdated=1\n"));
        assert!(!gate_says_driving("shift_state=Park\nshift_state_age_s=30\nupdated=1\n"));
        assert!(!gate_says_driving("shift_state=absent\nupdated=1\n"));
        assert!(!gate_says_driving(
            "shift_state=Drive\nshift_state_age_s=900\nshift_state_stale=true\nupdated=1\n"
        ));
    }

    use super::*;
    #[test]
    fn packages_follow_only_an_eligible_archive_without_an_open_update() {
        let cycle = |eligible, newly_archived_files| Cycle { cycle_id: "1:a".into(), boot_id: "b".into(), eligible, newly_archived_files };
        assert!(packages_may_follow(&cycle(true, 3), false));
        assert!(!packages_may_follow(&cycle(true, 3), true), "an own update still needs its restart");
        assert!(!packages_may_follow(&cycle(false, 3), false));
        assert!(!packages_may_follow(&cycle(true, 0), false));
        // An own update that is on offer, tried or failed ends the cycle.
        let source = include_str!("auto_update.rs");
        let own = &source[source.find("async fn coordinate(").unwrap()..source.find("fn packages_may_follow(").unwrap()];
        assert!(own.contains("let up_to_date = attempt.target.is_empty() && !car_not_ready;"));
        assert_eq!(own.matches("then_some(c)").count(), 2);
    }
    #[test]
    fn the_archive_loop_gets_no_private_data_to_log() {
        let e = anyhow::anyhow!("connected peer=AA:BB:CC:DD:EE:FF\nbeacon S0123456789abcdefC, vin=1FA\u{2026}0001").context("The car is not parked");
        let (code, Json(body)) = after_archive_error(&e);
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(body["error"], "The car is not parked: connected peer=[address]\nbeacon [car], vin=[hidden]");
    }
    /// Three installs of a version whose patches fail, then a failed check:
    /// the record names none of their folders any more.
    #[tokio::test]
    async fn staging_of_failed_installs_goes_once_the_version_works_or_the_owner_installs_one() {
        let d = tempfile::tempdir().unwrap();
        let (opt, record) = (d.path().join("opt"), d.path().join("updates/attempt.json"));
        let counter = StartCounter::new(d.path().join("count-1"), d.path().join("count-2"));
        let folder = |id: &str| opt.join(format!("stage-{id}"));
        let leave = || for id in ["auto-update-1700000000000-7", "auto-update-1700000000001-8"] {
            std::fs::create_dir_all(folder(id).join("run")).unwrap();
            std::fs::write(folder(id).join("run/archiveloop"), "copy").unwrap();
        };
        std::fs::create_dir_all(opt.join("stage-mine")).unwrap();
        let left = || std::fs::read_dir(&opt).unwrap().count() - 1;
        let mut a = Attempt::new("boot-1", "cycle", "v2.0.0", "");
        (a.phase, a.stopped) = ("failed".into(), "v2.0.0".into());
        update_attempt::save(&record, &a).unwrap();
        leave();
        let start = |ok: bool| settle_start(&opt, &record, &counter, "v2.0.0", ok, Some("boot-2"), |_| true).unwrap();
        start(false);
        assert_eq!(left(), 2, "its steps are not done yet");
        start(true);
        assert_eq!(left(), 0);
        // Left by a version before this one: gone at any start that is fine.
        leave();
        start(true);
        assert_eq!(left(), 0);
        // An open record keeps its folder, an unreadable one keeps all.
        leave();
        a.id = "auto-update-1700000000001-8".into();
        a.phase = "awaiting_reboot".into();
        update_attempt::save(&record, &a).unwrap();
        remove_old_staging(&opt, &record);
        assert!(left() == 1 && folder(&a.id).join("run/archiveloop").exists());
        leave();
        std::fs::write(&record, "damaged").unwrap();
        remove_old_staging(&opt, &record);
        assert_eq!(left(), 2);
        superseded_by_manual_install(&opt, &record, &counter).await.unwrap();
        assert!(left() == 0 && !record.exists() && opt.join("stage-mine").exists());
    }
    #[test]
    fn pending_install_notice_expires_when_attempt_finishes_or_is_superseded() {
        let mut a = Attempt::new("boot", "cycle", "v1.0.0", "v2.0.0");
        assert!(start_notice_is_current(&a, Some(&a)));
        assert!(!start_notice_is_current(&a, None));
        let mut newer = a.clone(); newer.id.push_str("-next");
        assert!(!start_notice_is_current(&a, Some(&newer)));
        for phase in ["verified", "failed", "interrupted"] {
            a.phase = phase.into();
            assert!(!start_notice_is_current(&a, Some(&a)), "{phase}");
        }
    }
    #[test]
    fn successful_exit_cannot_hide_keep_awake_teardown_failure() {
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("failure");
        for (message, expected) in [("Tesla BLE: Sentry Mode disabled", true), ("Tesla BLE: Failed to disable Sentry Mode", false), ("Tessie: API returned failure", false)] {
            let _ = std::fs::remove_file(&marker);
            let script = checked_awake_stop_script(&marker)
                .replace(crate::drives_handler::AWAKE_PREAMBLE, "")
                .replace("/root/bin/awake_stop", &format!("bash -c {}", crate::drives_handler::shell_quote(&format!("log {}; exit 0", crate::drives_handler::shell_quote(message)))));
            let status = std::process::Command::new("bash").args(["-c", &script])
                .env("LOG_FILE", d.path().join("log")).status().unwrap();
            assert_eq!(status.success(), expected, "{message}");
        }
    }
    #[tokio::test]
    async fn final_gate_stops_keep_awake_before_live_checks_and_aborts_on_each_failure() {
        use std::{cell::RefCell, rc::Rc};
        for fail_at in ["none", "stop", "sentry", "gear", "archive"] {
            let calls = Rc::new(RefCell::new(Vec::new()));
            let result = final_install_gate(true, false,
                async { calls.borrow_mut().push("stop"); ensure!(fail_at != "stop", "stop failed"); Ok(()) },
                async { calls.borrow_mut().push("sentry"); Ok(if fail_at == "sentry" { "On" } else { "Off" }.into()) },
                async { calls.borrow_mut().push("gear"); Ok(if fail_at == "gear" { "D" } else { "P" }.into()) },
                || async { calls.borrow_mut().push("asleep?"); Ok("Awake".to_string()) },
                // Plugged in, which never overrides the driving gear above.
                || true,
                async { calls.borrow_mut().push("archive"); ensure!(fail_at != "archive", "archive lost"); Ok(()) },
            ).await;
            assert_eq!(result.is_ok(), fail_at == "none");
            let expected = match fail_at { "stop" => 1, "sentry" => 3, "gear" => 4, _ => 5 };
            assert_eq!(&*calls.borrow(), &["stop", "asleep?", "sentry", "gear", "archive"][..expected]);
        }
        final_install_gate(false, false, async { Ok(()) }, async { panic!("unpaired Sentry query") },
            async { panic!("unpaired gear query") }, || async { panic!("unpaired sleep query") },
            || panic!("unpaired charging check"), async { Ok(()) }).await.unwrap();
    }

    #[tokio::test]
    async fn a_sleeping_car_is_parked_with_sentry_off() {
        // The reported case: keep-awake stopped, the car went to sleep, and
        // the Sentry query timed out every time. Asleep now installs, without
        // asking infotainment at all.
        final_install_gate(true, false, async { Ok(()) },
            async { panic!("must not ask a sleeping car's infotainment") },
            async { panic!("must not ask a sleeping car's infotainment") },
            || async { Ok("Asleep\n".to_string()) }, || false, async { Ok(()) }).await.unwrap();
    }

    #[tokio::test]
    async fn a_car_that_falls_asleep_during_the_checks_still_installs() {
        use std::cell::Cell;
        let asks = Cell::new(0);
        // Awake at first; the Sentry query then times out because it fell asleep.
        final_install_gate(true, false, async { Ok(()) },
            async { anyhow::bail!("command failed (exit 3): daemon did not respond within 60s") },
            async { anyhow::bail!("UNREACHABLE: car reported no gear (may be asleep)") },
            || { asks.set(asks.get() + 1); let n = asks.get(); async move { Ok(if n == 1 { "Awake" } else { "Asleep" }.to_string()) } },
            || false, async { Ok(()) }).await.unwrap();
        assert_eq!(asks.get(), 3);
    }

    #[tokio::test]
    async fn real_answers_and_unknown_sleep_still_block_the_update() {
        // Sentry On or a driving gear is never overridden, asleep, plugged in or not.
        for (sentry, gear) in [("On", "P"), ("Off", "D"), ("Off", "R")] {
            let r = final_install_gate(true, false, async { Ok(()) },
                async move { Ok(sentry.to_string()) }, async move { Ok(gear.to_string()) },
                || async { Ok("Awake".to_string()) }, || true, async { Ok(()) }).await;
            assert!(r.is_err(), "{sentry}/{gear} must block");
        }
        // No Sentry answer and the car not known to be asleep: skip, as before.
        for sleep in [Ok("Awake".to_string()), Err(anyhow::anyhow!("UNREACHABLE")), Ok(String::new())] {
            let sleep = std::cell::RefCell::new(Some(sleep));
            let r = final_install_gate(true, false, async { Ok(()) },
                async { anyhow::bail!("daemon did not respond within 60s") },
                async { Ok("P".to_string()) },
                || { let s = sleep.borrow_mut().take().unwrap_or_else(|| Ok("Awake".into())); async move { s } },
                || true, async { Ok(()) }).await;
            assert!(r.is_err());
        }
    }

    #[tokio::test]
    async fn a_plugged_in_awake_car_without_a_gear_still_installs() {
        // Upstream's rule, kept with the sleep check: Sentry confirmed off,
        // no gear reported, not asleep, but plugged in: counts as parked.
        final_install_gate(true, false, async { Ok(()) },
            async { Ok("Off".to_string()) },
            async { anyhow::bail!("UNREACHABLE: car reported no gear (may be asleep)") },
            || async { Ok("Awake".to_string()) }, || true, async { Ok(()) }).await.unwrap();
    }
    #[tokio::test]
    async fn final_ble_check_requires_live_park_when_paired() {
        for state in ["P", "P\n", "D", "R", "N", "", "Unknown", "Park\nD"] {
            let result = final_drive_check(true, async { Ok(state.to_owned()) }, || false).await;
            assert_eq!(result.is_ok(), state.trim() == "P", "state {state:?}");
        }
        let unreachable = final_drive_check(true, async { anyhow::bail!("BLE unavailable") }, || false).await;
        assert!(format!("{:#}", unreachable.unwrap_err()).starts_with("Could not confirm vehicle is parked"));
    }

    #[tokio::test]
    async fn a_plugged_in_car_counts_as_parked_only_when_no_gear_is_reported() {
        // No gear (some cars report none while parked and off): plugged in is enough.
        for state in ["", "Unknown", "Park\nD"] {
            final_drive_check(true, async { Ok(state.to_owned()) }, || true).await.unwrap();
        }
        final_drive_check(true, async { anyhow::bail!("car reported no gear (may be asleep)") }, || true).await.unwrap();
        // A driving gear refuses the update whatever the charging state says.
        for state in ["D", "R", "N", "D\n"] {
            let refused = final_drive_check(true, async { Ok(state.to_owned()) }, || panic!("a real gear needs no charging check")).await;
            assert!(refused.is_err(), "state {state:?}");
        }
        // Park needs no second opinion.
        final_drive_check(true, async { Ok("P".to_owned()) }, || panic!("Park needs no charging check")).await.unwrap();
    }

    #[test]
    fn plugged_in_needs_a_recent_connected_reading_and_no_driving_gear() {
        let gate = |charging: &str, age: i64, extra: &str|
            format!("sentry_mode=Off\ncharging_state={charging}\ncharging_state_age_s={age}\n{extra}shift_state=absent\nupdated=1000\n");
        for state in ["NoPower", "Starting", "Charging", "Complete", "Stopped", "Calibrating"] {
            assert!(gate_says_plugged_in(&gate(state, 30, ""), 1010), "{state}");
        }
        for state in ["Disconnected", "Unknown", "unknown", ""] {
            assert!(!gate_says_plugged_in(&gate(state, 30, ""), 1010), "{state}");
        }
        // The reading's age is the file's age plus its own.
        assert!(gate_says_plugged_in(&gate("Charging", 200, ""), 1100));
        assert!(!gate_says_plugged_in(&gate("Charging", 200, ""), 1101));
        assert!(!gate_says_plugged_in(&gate("Charging", 700, "charging_state_stale=true\n"), 1000));
        // A clock that went backwards, or a file with no age or timestamp, proves nothing.
        assert!(!gate_says_plugged_in(&gate("Charging", 30, ""), 900));
        assert!(!gate_says_plugged_in("charging_state=Charging\nupdated=1000\n", 1010));
        assert!(!gate_says_plugged_in("charging_state=Charging\ncharging_state_age_s=30\n", 1010));
        // A current driving gear in the same file wins.
        assert!(!gate_says_plugged_in(
            "charging_state=Complete\ncharging_state_age_s=30\nshift_state=Drive\nshift_state_age_s=5\nupdated=1000\n", 1010));
        // The caller's own age limit.
        assert!(gate_says_plugged_in_within(&gate("Charging", 200, ""), 1600, 900));
        assert!(!gate_says_plugged_in_within(&gate("Charging", 200, ""), 1701, 900));
    }

    #[tokio::test]
    async fn the_early_car_check_refuses_sentry_mode_and_an_unconfirmed_park() {
        let ok = |value: &'static str| async move { Ok(value.to_owned()) };
        let awake = || async { Ok("Awake".to_string()) };
        car_is_ready(true, false, ok("Off"), ok("P"), &awake, || false).await.unwrap();
        // Sentry Mode on: refused before the gear is asked for.
        let refused = car_is_ready(true, false, ok("On"), async { panic!("gear is not asked once Sentry refuses") }, &awake, || false).await;
        assert!(format!("{:#}", refused.unwrap_err()).contains("Sentry Mode"));
        // The keep-awake that uses Sentry Mode does not ask for it.
        car_is_ready(true, true, async { panic!("Sentry is not asked") }, ok("P"), &awake, || false).await.unwrap();
        let refused = car_is_ready(true, false, ok("Off"), async { anyhow::bail!("BLE unavailable") }, &awake, || false).await;
        assert!(format!("{:#}", refused.unwrap_err()).starts_with("Could not confirm vehicle is parked"));
        // A sleeping car is ready without asking its infotainment.
        car_is_ready(true, false, async { panic!("not asked") }, async { panic!("not asked") },
            &|| async { Ok("Asleep".to_string()) }, || panic!("not asked")).await.unwrap();
        // An unpaired install has no car to ask.
        car_is_ready(false, false, async { panic!("not asked") }, async { panic!("not asked") }, &awake, || panic!("not asked")).await.unwrap();
    }

    #[tokio::test]
    async fn unpaired_install_does_not_attempt_a_ble_query() {
        final_drive_check(false, async { panic!("must not query an unpaired car") }, || panic!("must not check charging")).await.unwrap();
    }
    #[tokio::test]
    async fn sentry_requires_off_except_for_configured_sentry_keep_awake() {
        for state in ["Off", "Off\n", "On", "Unknown", ""] {
            assert_eq!(final_sentry_check(true, false, async { Ok(state.into()) }).await.is_ok(), state.trim() == "Off");
        }
        assert!(final_sentry_check(true, false, async { anyhow::bail!("query failed") }).await.is_err());
        final_sentry_check(false, false, async { panic!("unpaired") }).await.unwrap();
        final_sentry_check(true, true, async { panic!("Sentry keep-awake exception") }).await.unwrap();
        let mut config = sentryusb_config::SetupConfig::new();
        config.insert("SENTRY_CASE".into(), "1".into());
        assert!(!sentry_keep_awake(&config), "mode without a provider is insufficient");
        config.insert("TESLA_BLE_VIN".into(), "test-vin".into());
        assert!(!sentry_keep_awake(&config), "disabled BLE keep-awake is insufficient");
        config.insert("BLE_KEEP_AWAKE_ENABLED".into(), "yes".into());
        assert!(sentry_keep_awake(&config));
        config.insert("SENTRY_CASE".into(), "2".into());
        assert!(sentry_keep_awake(&config));
        config.insert("SENTRY_CASE".into(), "3".into());
        assert!(!sentry_keep_awake(&config), "nudge mode cannot bypass Sentry check");
        for provider in ["TESLAFI_API_TOKEN", "TESSIE_API_TOKEN", "KEEP_AWAKE_WEBHOOK_URL"] {
            let mut config = sentryusb_config::SetupConfig::new();
            config.insert("SENTRY_CASE".into(), "1".into());
            config.insert(provider.into(), "fixture".into());
            assert!(sentry_keep_awake(&config));
        }
    }
    #[test]
    fn reachability_uses_archive_loop_targets_for_smb_rsync_and_rclone() {
        let script = ARCHIVE_REACHABILITY_PROBE.replace("source /root/bin/envsetup.sh", ":")
            .replace("/root/bin/archive-is-reachable.sh", "printf '%s'");
        for (server, rsync, rclone, expected) in [
            ("nas", "", "", "nas"), ("", "rsync-host", "", "rsync-host"),
            ("", "", "remote", "8.8.8.8"), ("", "", "", ""),
        ] {
            let output = std::process::Command::new("bash").args(["-c", &script])
                .env("ARCHIVE_SERVER", server).env("RSYNC_SERVER", rsync).env("RCLONE_DRIVE", rclone)
                .output().unwrap();
            assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
            assert_eq!(output.status.success(), !expected.is_empty());
        }
    }
    #[test]
    fn stable_policy_uses_numeric_version_and_github_flags() {
        for (current, candidate, draft, pre, expected) in [
            ("v3.10.22", "v4.0.0", false, false, true),
            ("v3.10.22", "v3.9.9", false, false, false),
            ("v3.10.22", "v3.10.22", false, false, false),
            ("v3.10.22", "v4.0.0", false, true, false),
            ("v3.10.22", "v4.0.0", true, false, false),
            ("dev", "v4.0.0", false, false, false),
            ("v3.10.22", "v4.0.0.1", false, false, false),
            ("v3.10.22", "v4.0.0-beta", false, false, false),
            // A test build moves to the official release it previews, never back.
            ("v4.98.1-test.2", "v4.98.1", false, false, true),
            ("v4.98.1-test.2", "v4.98.0", false, false, false),
            ("v4.98.1", "v4.98.1-test.3", false, false, false),
            ("v4.98.1-test.2", "v4.98.1-test.3", false, true, false),
            // A fork's old non-semver release is never installed.
            ("v3.28.9", "1.22", false, false, false),
            ("v3.28.9", "latest", false, false, false),
            ("v3.28.9", "", false, false, false),
        ] {
            assert_eq!(stable_target_is_newer(current, candidate, draft, pre), expected,
                "{current} -> {candidate}, draft={draft}, prerelease={pre}");
        }
    }
    #[test]
    fn a_developer_build_is_replaced_by_the_stable_release_of_its_number_or_a_later_one() {
        for (current, candidate, expected) in [
            ("2026.49.5d", "v2026.49.5", true),
            ("v2026.49.5d", "v2026.49.5", true),
            ("2026.49.5d", "v2026.49.6", true),
            ("2026.49.5d", "v2026.50.0", true),
            ("2026.49.5d", "v2026.49.4", false),
            ("2026.49.5d", "v2026.49.5d", false),
            ("2026.49.5dd", "v2026.50.0", false),
        ] {
            assert_eq!(stable_target_is_newer(current, candidate, false, false), expected, "{current} -> {candidate}");
        }
        // Still only a published stable release.
        assert!(!stable_target_is_newer("2026.49.5d", "v2026.49.5", false, true));
        assert!(!stable_target_is_newer("2026.49.5d", "v2026.49.5", true, false));
        // The check itself accepts a developer build as the installed version.
        assert_eq!(installed_version("2026.49.5d\n"), Some(([2026, 49, 5], true)));
        assert_eq!(installed_version("v2026.49.5"), Some(([2026, 49, 5], false)));
        assert_eq!(installed_version("v2026.49.5-beta.1"), None);
    }
    #[test]
    fn next_cycle_can_retry_immediately_but_the_same_cycle_cannot() {
        let d = tempfile::tempdir().unwrap();
        assert!(claim_cycle(d.path(), "123:first").unwrap());
        assert!(!claim_cycle(d.path(), "123:first").unwrap());
        assert!(claim_cycle(d.path(), "123:next").unwrap());
        assert!(claim_cycle(d.path(), "../outside").is_err());
    }
    #[test]
    fn failed_install_version_marker_does_not_suppress_next_archive_retry() {
        let mut a = Attempt::new("old", "cycle", "v3.10.22", "v4.0.0");
        a.phase = "failed".into();
        assert_eq!(comparison_version("v4.0.0", Some(&a)), "v3.10.22");
        assert!(stable_target_is_newer(comparison_version("v4.0.0", Some(&a)), "v4.0.0", false, false));
        a.phase = "verified".into();
        assert_eq!(comparison_version("v4.0.0", Some(&a)), "v4.0.0");
        assert!(!stable_target_is_newer(comparison_version("v4.0.0", Some(&a)), "v4.0.0", false, false));
    }
    #[test]
    fn an_update_finished_after_an_interruption_is_not_installed_again() {
        let mut a = Attempt::new("old", "cycle", "v3.10.22", "v4.0.0");
        a.phase = "awaiting_reboot".into();
        a.settle("new", true, "v4.0.0", true);
        assert_eq!(a.phase, "interrupted");
        assert_eq!(comparison_version("v4.0.0", Some(&a)), "v4.0.0");
    }
    #[test]
    fn a_release_that_was_given_up_is_replaced_only_by_a_newer_one_and_told_once() {
        // It brought the Pi down at every start.
        let mut down = Attempt::new("old", "cycle", "v3.10.22", "v4.0.0");
        down.phase = "awaiting_reboot".into();
        assert!(down.settle("boot-1", true, "v4.0.0", false));
        let interrupted = outcome_path(&down);
        assert_eq!(comparison_version("v4.0.0", Some(&down)), "v3.10.22", "one bad start is still repaired");
        down.cut_off_starts = 6; // as the plan of the last start records
        assert!(down.settle("", true, "v4.0.0", false));
        // It was installed three times and its patches failed every time.
        let mut failing = Attempt::new("old", "cycle", "v3.10.22", "v4.0.0");
        failing.phase = "failed".into();
        failing.installs = 2;
        assert_eq!(comparison_version("v4.0.0", Some(&failing)), "v3.10.22");
        failing.installs = 3;
        for a in [&down, &failing] {
            let installed = comparison_version("v4.0.0", Some(a));
            assert!(!stable_target_is_newer(installed, "v4.0.0", false, false));
            assert!(stable_target_is_newer(installed, "v4.0.1", false, false));
        }
        // A notice of its own, though the interruption was reported before,
        // and the same one at each later start.
        let stopped = outcome_path(&down);
        assert_ne!(stopped, interrupted);
        assert!(!down.settle("", true, "v4.0.0", false));
        assert_eq!(outcome_path(&down), stopped);
        // The record of a later attempt reports that attempt.
        let mut next = Attempt::new("boot-9", "cycle", "v4.0.0", "v4.0.1");
        next.follow(Some(&down), "v4.0.0");
        next.phase = "failed".into();
        assert!(outcome_path(&next).to_string_lossy().ends_with(&format!("{}.outcome.json", next.id)));
        assert_eq!(comparison_version("v4.0.0", Some(&next)), "v4.0.0");
    }

    #[test]
    fn an_update_is_announced_once_and_a_newer_one_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("announced");
        assert!(!already_announced(&path, "v2099.1.1"));
        remember_announced(&path, "v2099.1.1");
        // After a power cut only the file is left.
        *ANNOUNCED.lock().unwrap() = None;
        assert!(already_announced(&path, "v2099.1.1"));
        assert!(!already_announced(&path, "v2099.1.2"));
        // A card that can't be written: remembered until the restart.
        remember_announced(&dir.path().join("no/such/folder"), "v2099.1.3");
        assert!(already_announced(&path, "v2099.1.3"));
    }
}
