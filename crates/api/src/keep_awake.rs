//! Web-UI keep-awake manager.
//!
//! Supports manual and automatic modes, busy-state queuing, expiration, and
//! rearming after archiveloop stops the shared nudge.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Deserialize;
use tokio::sync::{Mutex, Notify};
use tracing::info;

use crate::router::AppState;

const POLL_INTERVAL: Duration = Duration::from_secs(30);
const AUTO_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long after Stop the web app's own heartbeats (every click or scroll in
/// "While browsing" mode) start nothing. Start, a new page or choosing the
/// mode again ends it earlier.
const STOP_HOLDS: Duration = Duration::from_secs(60 * 60);

/// The last failure awake_start or the telemetry daemon reported, and when.
static LAST_FAILURE: std::sync::Mutex<Option<(SystemTime, String)>> = std::sync::Mutex::new(None);

/// They report failures only as notifications of the type
/// `keep_awake_failure`; the status shows them too, whatever the owner's
/// notification settings.
pub(crate) fn note_failure(message: &str) {
    *LAST_FAILURE.lock().unwrap_or_else(|e| e.into_inner()) = Some((SystemTime::now(), message.to_string()));
}

/// Why awake_start could do nothing with this config (its own checks: no
/// method, no valid SENTRY_CASE, or a method that can't do case 3).
fn cannot_work(config: &sentryusb_config::SetupConfig) -> Option<&'static str> {
    let set = |key: &str| config.get(key).is_some_and(|v| !v.trim().is_empty());
    let nudges = set("TESSIE_API_TOKEN") || set("KEEP_AWAKE_WEBHOOK_URL")
        || (set("TESLA_BLE_VIN") && config.get("BLE_KEEP_AWAKE_ENABLED").is_some_and(|v| matches!(v.as_str(), "yes" | "true" | "1")));
    if !nudges && !set("TESLAFI_API_TOKEN") {
        return Some("No way to keep the car awake is set up. Choose one in Settings → Car → While archiving.");
    }
    match config.get("SENTRY_CASE").map(|v| v.trim()) {
        Some("1" | "2") => None,
        Some("3") if nudges => None,
        Some("3") => Some("TeslaFi can keep the car awake only with Sentry Mode. Change Sentry Mode in Settings → Car."),
        _ => Some("Choose what keep-awake does with Sentry Mode in Settings → Car."),
    }
}

fn check_config() -> Result<(), &'static str> {
    // An unreadable config refuses nothing: awake_start reads its own.
    match sentryusb_config::parse_file(sentryusb_config::find_config_path()) {
        Ok((config, _)) => cannot_work(&config).map_or(Ok(()), Err),
        Err(_) => Ok(()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KaState {
    Idle,
    Pending,
    Active,
}

impl KaState {
    fn as_str(&self) -> &'static str {
        match self {
            KaState::Idle => "idle",
            KaState::Pending => "pending",
            KaState::Active => "active",
        }
    }
}

struct KaInner {
    state: KaState,
    mode: String,
    expires_at: Option<SystemTime>,
    started_at: Option<SystemTime>,
    pending_duration: Duration,
    /// Generation counter — incremented on every Stop/new-Start so stale
    /// watcher/queue tasks detect they have been superseded and exit.
    epoch: Arc<AtomicU64>,
    stop_notify: Arc<Notify>,
    /// When the owner pressed Stop (see [`STOP_HOLDS`]).
    user_stopped: Option<std::time::Instant>,
}

impl KaInner {
    fn held_by_stop(&self) -> bool {
        self.state == KaState::Idle && self.user_stopped.is_some_and(|at| at.elapsed() < STOP_HOLDS)
    }
}

pub struct KeepAwakeManager {
    inner: Mutex<KaInner>,
    is_busy: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl KeepAwakeManager {
    pub fn new(is_busy: Arc<dyn Fn() -> bool + Send + Sync>) -> Arc<Self> {
        Arc::new(KeepAwakeManager {
            inner: Mutex::new(KaInner {
                state: KaState::Idle,
                mode: String::new(),
                expires_at: None,
                started_at: None,
                pending_duration: Duration::ZERO,
                epoch: Arc::new(AtomicU64::new(0)),
                stop_notify: Arc::new(Notify::new()),
                user_stopped: None,
            }),
            is_busy,
        })
    }

    /// Start or extend a keep-awake session.
    pub async fn start(self: &Arc<Self>, mode: String, duration: Duration) {
        let mut inner = self.inner.lock().await;
        inner.user_stopped = None;
        self.start_locked(&mut inner, mode, duration);
    }

    /// Makes keep-awake last at least `duration` from now: a session that is
    /// on (or queued) keeps its mode and owner and is only ever lengthened,
    /// else one in `mode` is started. True when it started one (the caller's
    /// own, to stop when done); false when it lengthened someone else's.
    pub async fn start_or_extend_to_at_least(self: &Arc<Self>, mode: String, duration: Duration) -> bool {
        let mut inner = self.inner.lock().await;
        match inner.state {
            KaState::Active => {
                let want = SystemTime::now() + duration;
                if inner.expires_at.is_none_or(|e| e < want) {
                    inner.expires_at = Some(want);
                }
                false
            }
            KaState::Pending => {
                inner.pending_duration = inner.pending_duration.max(duration);
                false
            }
            KaState::Idle => {
                self.start_locked(&mut inner, mode, duration);
                true
            }
        }
    }

    fn start_locked(self: &Arc<Self>, inner: &mut KaInner, mode: String, duration: Duration) {
        if inner.state == KaState::Active {
            inner.expires_at = Some(SystemTime::now() + duration);
            inner.mode = mode;
            return;
        }
        if inner.state == KaState::Pending {
            inner.pending_duration = duration;
            inner.mode = mode;
            return;
        }

        let new_epoch = inner.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        inner.mode = mode.clone();
        inner.pending_duration = duration;
        inner.stop_notify = Arc::new(Notify::new());

        if (self.is_busy)() {
            inner.state = KaState::Pending;
            // Register intent before the busy owner releases its nudge.
            crate::drives_handler::register_keep_awake_want("webui");
            keep_awake_log(&format!(
                "Queued (mode: {}, duration: {}s) — waiting for archive/processing to finish",
                mode,
                duration.as_secs()
            ));
            info!("[keep-awake] Queued (mode: {}) — system busy", mode);
            let me = self.clone();
            tokio::spawn(async move { me.wait_for_idle_then_start(new_epoch).await });
        } else {
            inner.state = KaState::Active;
            let now = SystemTime::now();
            inner.started_at = Some(now);
            inner.expires_at = Some(now + duration);
            let expires_unix = unix_ts(inner.expires_at.unwrap());
            keep_awake_log(&format!(
                "Started (mode: {}, duration: {}s)",
                mode,
                duration.as_secs()
            ));
            info!("[keep-awake] Started (mode: {}, duration: {}s)", mode, duration.as_secs());
            crate::drives_handler::register_keep_awake_want("webui");
            crate::drives_handler::start_keep_awake_with(
                &reason_label(&mode),
                Some(expires_unix),
            );
            let me = self.clone();
            tokio::spawn(async move { me.expiration_watcher(new_epoch).await });
        }
    }

    /// Auto-mode heartbeat: extend by AUTO_TIMEOUT, start if idle.
    ///
    /// Manual sessions retain their explicit duration; only automatic sessions
    /// are extended by heartbeats. After the owner's Stop only a `resume` one
    /// (a new page, or the mode chosen again) starts a session.
    pub async fn heartbeat(self: &Arc<Self>, resume: bool) -> KaState {
        {
            let mut inner = self.inner.lock().await;
            match inner.state {
                // Never shortened: an install may have lengthened it (see
                // `start_or_extend_to_at_least`).
                KaState::Active => {
                    if inner.mode == "auto" {
                        let want = SystemTime::now() + AUTO_TIMEOUT;
                        inner.expires_at = Some(inner.expires_at.map_or(want, |e| e.max(want)));
                    }
                    return KaState::Active;
                }
                KaState::Pending => {
                    if inner.mode == "auto" {
                        inner.pending_duration = inner.pending_duration.max(AUTO_TIMEOUT);
                    }
                    return KaState::Pending;
                }
                KaState::Idle if !resume && inner.held_by_stop() => return KaState::Idle,
                KaState::Idle => {}
            }
        }
        self.start("auto".to_string(), AUTO_TIMEOUT).await;
        let inner = self.inner.lock().await;
        inner.state
    }

    /// The owner's Stop: also holds off the web app's heartbeats.
    pub async fn stop_by_user(self: &Arc<Self>) {
        self.inner.lock().await.user_stopped = Some(std::time::Instant::now());
        self.stop().await;
    }

    /// Immediately stop / cancel keep-awake.
    pub async fn stop(self: &Arc<Self>) {
        let mut inner = self.inner.lock().await;
        let was_active = inner.state == KaState::Active;
        let was_pending = inner.state == KaState::Pending;
        inner.epoch.fetch_add(1, Ordering::SeqCst);
        inner.stop_notify.notify_waiters();
        inner.state = KaState::Idle;
        inner.expires_at = None;
        inner.started_at = None;
        drop(inner);

        if was_active || was_pending {
            crate::drives_handler::release_keep_awake_want("webui");
        }

        if was_active {
            // A busy archive or processor still owns the shared nudge.
            if (self.is_busy)() {
                keep_awake_log(
                    "Stopped by user — system still busy (archive/processor); leaving nudge to current owner",
                );
                info!("[keep-awake] Stop deferred — archive/processor still owns the nudge");
            } else {
                keep_awake_log("Stopped by user");
                info!("[keep-awake] Stopped by user");
                crate::drives_handler::stop_keep_awake_bg();
            }
        } else {
            keep_awake_log("Cancelled (was pending)");
            info!("[keep-awake] Cancelled (was pending)");
        }
    }

    pub async fn status(&self) -> serde_json::Value {
        let inner = self.inner.lock().await;
        let mut obj = serde_json::json!({
            "state": inner.state.as_str(),
            "mode": inner.mode,
            "stopped": inner.held_by_stop(),
        });
        if inner.state == KaState::Active {
            let failure = LAST_FAILURE.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((_, message)) = failure.filter(|(at, _)| inner.started_at.is_some_and(|start| *at >= start)) {
                obj["problem"] = message.into();
            }
            if let Some(exp) = inner.expires_at {
                let remaining = exp
                    .duration_since(SystemTime::now())
                    .unwrap_or(Duration::ZERO);
                obj["expires_at"] = serde_json::Value::String(rfc3339(exp));
                obj["remaining_sec"] = serde_json::Value::Number(remaining.as_secs().into());
            }
        }
        obj
    }

    async fn wait_for_idle_then_start(self: Arc<Self>, epoch: u64) {
        let notify = {
            let inner = self.inner.lock().await;
            inner.stop_notify.clone()
        };
        loop {
            tokio::select! {
                _ = notify.notified() => return,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
            {
                let inner = self.inner.lock().await;
                if inner.epoch.load(Ordering::SeqCst) != epoch || inner.state != KaState::Pending {
                    return;
                }
            }
            if (self.is_busy)() {
                continue;
            }

            let (mode, expires_at_unix) = {
                let mut inner = self.inner.lock().await;
                if inner.epoch.load(Ordering::SeqCst) != epoch || inner.state != KaState::Pending {
                    return;
                }
                inner.state = KaState::Active;
                let now = SystemTime::now();
                inner.started_at = Some(now);
                inner.expires_at = Some(now + inner.pending_duration);
                (
                    inner.mode.clone(),
                    unix_ts(inner.expires_at.unwrap()),
                )
            };
            keep_awake_log(&format!(
                "Started (mode: {}) — archive/processing finished",
                mode
            ));
            info!("[keep-awake] Started (mode: {}) — system now idle", mode);
            crate::drives_handler::start_keep_awake_with(
                &reason_label(&mode),
                Some(expires_at_unix),
            );
            let me = self.clone();
            tokio::spawn(async move { me.expiration_watcher(epoch).await });
            return;
        }
    }

    async fn expiration_watcher(self: Arc<Self>, epoch: u64) {
        let notify = {
            let inner = self.inner.lock().await;
            inner.stop_notify.clone()
        };
        let mut was_busy = (self.is_busy)();

        loop {
            tokio::select! {
                _ = notify.notified() => return,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
            let (expired, mode, expires_at) = {
                let inner = self.inner.lock().await;
                if inner.epoch.load(Ordering::SeqCst) != epoch || inner.state != KaState::Active {
                    return;
                }
                let expired = inner.expires_at.is_some_and(|e| SystemTime::now() >= e);
                (expired, inner.mode.clone(), inner.expires_at)
            };

            if expired {
                let mut inner = self.inner.lock().await;
                if inner.epoch.load(Ordering::SeqCst) == epoch && inner.state == KaState::Active {
                    inner.state = KaState::Idle;
                    inner.expires_at = None;
                    inner.started_at = None;
                    inner.epoch.fetch_add(1, Ordering::SeqCst);
                    drop(inner);

                    crate::drives_handler::release_keep_awake_want("webui");

                    // Preserve a nudge still owned by busy work.
                    if (self.is_busy)() {
                        keep_awake_log(
                            "Expired — system still busy; leaving nudge to current owner",
                        );
                        info!(
                            "[keep-awake] Expired — archive/processor still owns the nudge"
                        );
                    } else {
                        keep_awake_log("Expired, stopping keep-awake");
                        info!("[keep-awake] Expired");
                        crate::drives_handler::stop_keep_awake_bg();
                    }
                }
                return;
            }

            // Archiveloop stops the nudge on completion; rearm the active session.
            let now_busy = (self.is_busy)();
            if was_busy && !now_busy {
                keep_awake_log(&format!(
                    "Archive/processing finished — re-launching keep-awake (mode: {})",
                    mode
                ));
                info!(
                    "[keep-awake] Re-arming nudge after archive finished (mode: {})",
                    mode
                );
                crate::drives_handler::start_keep_awake_with(
                    &reason_label(&mode),
                    expires_at.map(unix_ts),
                );
            }
            was_busy = now_busy;
        }
    }
}

#[cfg(test)]
impl KeepAwakeManager {
    /// Puts the manager in `state` without starting anything on the system.
    pub(crate) async fn set_for_test(&self, state: KaState, mode: &str, left: Duration) {
        let mut inner = self.inner.lock().await;
        inner.state = state;
        inner.mode = mode.into();
        inner.expires_at = (state == KaState::Active).then(|| SystemTime::now() + left);
        inner.pending_duration = left;
    }
}

fn reason_label(mode: &str) -> String {
    match mode {
        "manual" => "Manual",
        "auto" => "Auto Keep Awake",
        _ => "Keep Awake",
    }
    .to_string()
}

fn unix_ts(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn rfc3339(t: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Utc> = t.into();
    dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn keep_awake_log(msg: &str) {
    use std::io::Write;
    const LOG_PATH: &str = "/mutable/archiveloop.log";
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(LOG_PATH)
    {
        let ts = chrono::Local::now().format("%a %e %b %H:%M:%S %Z %Y");
        let _ = writeln!(f, "{}: [keep-awake-webui] {}", ts, msg);
    }
}

#[derive(Deserialize)]
struct StartRequest {
    mode: Option<String>,
    duration_min: Option<u64>,
}

/// POST /api/keep-awake/start
pub async fn start(
    State(s): State<AppState>,
    body: String,
) -> (StatusCode, Json<serde_json::Value>) {
    let req: StartRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(_) => return crate::json_error(StatusCode::BAD_REQUEST, "invalid request body"),
    };
    if let Err(why) = check_config() {
        return crate::json_error(StatusCode::BAD_REQUEST, why);
    }
    let mode = req.mode.unwrap_or_else(|| "manual".to_string());
    let duration = Duration::from_secs(req.duration_min.unwrap_or(10) * 60).max(Duration::from_secs(1));
    s.keep_awake.start(mode, duration).await;
    (StatusCode::OK, Json(s.keep_awake.status().await))
}

#[derive(Deserialize)]
pub struct HeartbeatParams {
    #[serde(default)]
    resume: bool,
}

/// POST /api/keep-awake/heartbeat[?resume=true]
pub async fn heartbeat(
    State(s): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<HeartbeatParams>,
) -> (StatusCode, Json<serde_json::Value>) {
    if let Err(why) = check_config() {
        return crate::json_error(StatusCode::BAD_REQUEST, why);
    }
    let state = s.keep_awake.heartbeat(params.resume).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({ "state": state.as_str() })),
    )
}

/// POST /api/keep-awake/stop
pub async fn stop(State(s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    s.keep_awake.stop_by_user().await;
    crate::json_ok()
}

/// GET /api/keep-awake/status
pub async fn status(State(s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::OK, Json(s.keep_awake.status().await))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> Arc<KeepAwakeManager> {
        KeepAwakeManager::new(Arc::new(|| false))
    }

    async fn set(m: &KeepAwakeManager, state: KaState, mode: &str, left: Duration) {
        m.set_for_test(state, mode, left).await;
    }

    fn left(status: &serde_json::Value) -> u64 {
        status["remaining_sec"].as_u64().unwrap()
    }

    #[tokio::test]
    async fn a_session_nearly_over_is_lengthened_not_taken_over() {
        let m = manager();
        set(&m, KaState::Active, "manual", Duration::from_secs(3 * 60)).await;
        assert!(!m.start_or_extend_to_at_least("system-update".into(), Duration::from_secs(2 * 3600)).await);
        let st = m.status().await;
        assert_eq!((st["state"].as_str(), st["mode"].as_str()), (Some("active"), Some("manual")), "{st}");
        assert!(left(&st) >= 2 * 3600 - 5, "{st}");
    }

    #[tokio::test]
    async fn heartbeats_start_nothing_after_the_owners_stop() {
        let m = manager();
        m.stop_by_user().await;
        assert!(m.heartbeat(false).await == KaState::Idle);
        assert_eq!(m.status().await["stopped"], true);
        // A session that is on is still lengthened.
        set(&m, KaState::Active, "auto", Duration::from_secs(60)).await;
        assert!(m.heartbeat(false).await == KaState::Active);
        assert_eq!(m.status().await["stopped"], false);
        assert!(left(&m.status().await) > 300);
    }

    #[tokio::test]
    async fn a_failure_shows_in_the_session_it_happened_in() {
        let m = manager();
        set(&m, KaState::Active, "manual", Duration::from_secs(60)).await;
        m.inner.lock().await.started_at = Some(SystemTime::now() - Duration::from_secs(5));
        note_failure("Tessie: Could not keep the car awake.");
        assert_eq!(m.status().await["problem"], "Tessie: Could not keep the car awake.");
        m.inner.lock().await.started_at = Some(SystemTime::now() + Duration::from_secs(5));
        assert!(m.status().await.get("problem").is_none());
    }

    #[test]
    fn start_is_refused_when_awake_start_could_do_nothing() {
        let config = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert!(cannot_work(&config(&[("SENTRY_CASE", "1")])).is_some());
        assert!(cannot_work(&config(&[("TESSIE_API_TOKEN", "t")])).is_some());
        assert!(cannot_work(&config(&[("TESLA_BLE_VIN", "v"), ("BLE_KEEP_AWAKE_ENABLED", "no"), ("SENTRY_CASE", "1")])).is_some());
        assert!(cannot_work(&config(&[("TESLAFI_API_TOKEN", "t"), ("SENTRY_CASE", "3")])).is_some());
        assert!(cannot_work(&config(&[("TESLAFI_API_TOKEN", "t"), ("SENTRY_CASE", "2")])).is_none());
        for (key, value) in [("TESSIE_API_TOKEN", "t"), ("KEEP_AWAKE_WEBHOOK_URL", "http://x"), ("TESLA_BLE_VIN", "v")] {
            assert!(cannot_work(&config(&[(key, value), ("BLE_KEEP_AWAKE_ENABLED", "yes"), ("SENTRY_CASE", "3")])).is_none(), "{key}");
        }
    }

    #[tokio::test]
    async fn a_longer_session_is_never_shortened() {
        let m = manager();
        set(&m, KaState::Active, "manual", Duration::from_secs(5 * 3600)).await;
        assert!(!m.start_or_extend_to_at_least("system-update".into(), Duration::from_secs(2 * 3600)).await);
        assert!(left(&m.status().await) > 4 * 3600);
        // An auto heartbeat does not cut a lengthened session back to 10 min.
        set(&m, KaState::Active, "auto", Duration::from_secs(60)).await;
        assert!(!m.start_or_extend_to_at_least("system-update".into(), Duration::from_secs(2 * 3600)).await);
        assert!(m.heartbeat(false).await == KaState::Active);
        assert!(left(&m.status().await) >= 2 * 3600 - 5);
    }

    #[tokio::test]
    async fn a_queued_session_waits_at_least_as_long() {
        let m = manager();
        set(&m, KaState::Pending, "manual", Duration::from_secs(60)).await;
        assert!(!m.start_or_extend_to_at_least("system-update".into(), Duration::from_secs(2 * 3600)).await);
        let inner = m.inner.lock().await;
        assert_eq!((inner.mode.as_str(), inner.pending_duration), ("manual", Duration::from_secs(2 * 3600)));
    }
}
