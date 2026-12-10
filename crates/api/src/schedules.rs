//! The Schedules page: the Tesla app's charge and precondition schedules,
//! read and changed through the Pi's BLE key (`sentryusb-ble-action`).
//!
//! GET    /api/schedules?wake=1             list (wake=1 wakes a sleeping car)
//! POST   /api/schedules/charge             add, or replace by id
//! DELETE /api/schedules/charge/{id}
//! POST   /api/schedules/precondition       add, or replace by id
//! DELETE /api/schedules/precondition/{id}
//!
//! Like the climate controls, every route needs a healthy authenticated BLE
//! link. Changes wake the car first (see `actions::wakes_car_first`).

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use sentryusb_tesla_ble::schedules::{ChargeScheduleJson, PreconditionScheduleJson, ScheduleSnapshot};

use crate::router::AppState;

const BLE_ACTION: &str = "/root/bin/sentryusb-ble-action";

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// The same BLE health gate as the climate and charge-limit controls.
pub(crate) async fn ble_ready(state: &AppState) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let now = now_secs();
    let store = state.drives.store.clone();
    let ok = tokio::task::spawn_blocking(move || {
        store.with_read_conn(|conn| -> rusqlite::Result<bool> { Ok(crate::ble::wake_controls_health_is_ok(conn, now)) })
    })
    .await;
    match ok {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(crate::json_error(
            StatusCode::CONFLICT,
            "schedules need a healthy, paired BLE connection to the car",
        )),
        Ok(Err(e)) => Err(crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("BLE health read failed: {e}"))),
        Err(e) => Err(crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("BLE health task failed: {e}"))),
    }
}

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    wake: Option<String>,
}

/// A failed read of a car that is asleep: the page offers "Wake and load".
fn looks_asleep(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("asleep") || m.contains("unreachable") || m.contains("timed out") || m.contains("did not respond")
}

/// GET /api/schedules
pub async fn list(State(state): State<AppState>, Query(q): Query<ListQuery>) -> (StatusCode, Json<serde_json::Value>) {
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    let wake = matches!(q.wake.as_deref(), Some("1" | "true"));
    let verb = if wake { "schedules-wake" } else { "schedules" };
    match sentryusb_shell::run_with_timeout(Duration::from_secs(if wake { 80 } else { 45 }), BLE_ACTION, &[verb]).await {
        Ok(out) => match serde_json::from_str::<ScheduleSnapshot>(out.trim()) {
            Ok(snapshot) => (StatusCode::OK, Json(serde_json::json!(snapshot))),
            Err(e) => crate::json_error(StatusCode::BAD_GATEWAY, &format!("the car's schedule reply was unreadable: {e}")),
        },
        Err(e) => {
            let message = format!("{e:#}");
            let asleep = !wake && looks_asleep(&message);
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": if asleep { "The car didn't answer. It may be asleep.".to_string() } else { format!("reading schedules failed: {message}") },
                    "asleep": asleep,
                })),
            )
        }
    }
}

/// Send one change to the car.
async fn send(verb: String) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    match sentryusb_shell::run_with_timeout(Duration::from_secs(45), BLE_ACTION, &[verb.as_str()]).await {
        Ok(_) => Ok(()),
        Err(e) => Err(crate::json_error(StatusCode::BAD_GATEWAY, &format!("the car refused or didn't answer: {e:#}"))),
    }
}

/// A new schedule gets the current time as its id, as tesla-control does.
fn assign_id(id: &mut u64) {
    if *id == 0 {
        *id = now_secs().max(1) as u64;
    }
}

/// POST /api/schedules/charge
pub async fn save_charge(State(state): State<AppState>, Json(mut s): Json<ChargeScheduleJson>) -> (StatusCode, Json<serde_json::Value>) {
    assign_id(&mut s.id);
    if let Err(e) = s.validate() {
        return crate::json_error(StatusCode::BAD_REQUEST, &format!("{e}"));
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    let json = match serde_json::to_string(&s) {
        Ok(j) => j,
        Err(e) => return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e}")),
    };
    match send(format!("charge-schedule-add:{json}")).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true, "id": s.id }))),
        Err(e) => e,
    }
}

/// POST /api/schedules/precondition
pub async fn save_precondition(
    State(state): State<AppState>,
    Json(mut s): Json<PreconditionScheduleJson>,
) -> (StatusCode, Json<serde_json::Value>) {
    assign_id(&mut s.id);
    if let Err(e) = s.validate() {
        return crate::json_error(StatusCode::BAD_REQUEST, &format!("{e}"));
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    let json = match serde_json::to_string(&s) {
        Ok(j) => j,
        Err(e) => return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e}")),
    };
    match send(format!("precondition-schedule-add:{json}")).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true, "id": s.id }))),
        Err(e) => e,
    }
}

async fn remove(state: AppState, kind: &str, id: u64) -> (StatusCode, Json<serde_json::Value>) {
    if id == 0 {
        return crate::json_error(StatusCode::BAD_REQUEST, "schedule id must be a positive whole number");
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    match send(format!("{kind}-schedule-remove:{id}")).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true }))),
        Err(e) => e,
    }
}

/// DELETE /api/schedules/charge/{id}
pub async fn delete_charge(State(state): State<AppState>, Path(id): Path<u64>) -> (StatusCode, Json<serde_json::Value>) {
    remove(state, "charge", id).await
}

/// DELETE /api/schedules/precondition/{id}
pub async fn delete_precondition(State(state): State<AppState>, Path(id): Path<u64>) -> (StatusCode, Json<serde_json::Value>) {
    remove(state, "precondition", id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asleep_failures_are_recognised() {
        assert!(looks_asleep("command failed (exit 3): UNREACHABLE: car reported no gear"));
        assert!(looks_asleep("command timed out after 45s"));
        assert!(looks_asleep("daemon did not respond within 60s"));
        assert!(!looks_asleep("command failed (exit 2): TESLA_BLE_VIN not set"));
    }

    #[test]
    fn new_schedules_get_a_time_id_and_edits_keep_theirs() {
        let mut id = 0;
        assign_id(&mut id);
        assert!(id > 1_700_000_000);
        let mut id = 42;
        assign_id(&mut id);
        assert_eq!(id, 42);
    }
}
