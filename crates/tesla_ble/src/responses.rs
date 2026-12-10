//! Decode a successful Infotainment state-query response into the
//! typed `car_server.VehicleData` sub-messages.
//!
//! The decrypted payload from a `state climate` (etc.) query is a
//! serialized `car_server.Response` proto. `Response.response_msg`
//! is a oneof; for `GetVehicleData` queries it's always
//! `VehicleData vehicleData = 2`. `VehicleData` then has per-state
//! sub-messages (charge_state, climate_state, drive_state, ...)
//! populated according to which sub-state was requested.

use anyhow::{Context, Result, bail};
use prost::Message;

use crate::proto::car_server::{
    ChargeState, ClimateState, ClosuresState, DriveState, LocationState,
    Response, TirePressureState, VehicleData, response,
};

/// Top-level: decode any state-query response and return the inner
/// `VehicleData` if the response was an OK vehicle-data variant.
pub fn parse_vehicle_data(payload: &[u8]) -> Result<VehicleData> {
    let resp = Response::decode(payload).context("decoding car_server.Response")?;
    // ActionStatus.result is OPERATIONSTATUS_OK (0) on success.
    if let Some(status) = resp.action_status.as_ref() {
        let reason = status
            .result_reason
            .as_ref()
            .and_then(|r| r.reason.as_ref())
            .map(|r| match r {
                crate::proto::car_server::result_reason::Reason::PlainText(s) => s.clone(),
            });
        // OperationStatus_E: OK=0, ERROR=1.
        if status.result != 0 {
            bail!(
                "car returned ActionStatus error (result={}): {:?}",
                status.result,
                reason
            );
        }
    }
    match resp.response_msg {
        Some(response::ResponseMsg::VehicleData(vd)) => Ok(vd),
        Some(other) => bail!("expected VehicleData response, got {:?}", other),
        None => bail!("response has no response_msg"),
    }
}

/// The car's reason for refusing a command, if its reply says it did.
/// An infotainment command's reply is a `car_server.Response` whose
/// `ActionStatus` is ERROR with a plain-text reason (for example "low
/// battery" or "not supported"). A reply that isn't one, or says OK, is
/// not a refusal.
pub fn action_refusal(payload: &[u8]) -> Option<String> {
    let status = Response::decode(payload).ok()?.action_status?;
    if status.result == 0 {
        return None;
    }
    let reason = status
        .result_reason
        .and_then(|r| r.reason)
        .map(|r| match r {
            crate::proto::car_server::result_reason::Reason::PlainText(s) => s,
        })
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "no reason given".to_string());
    if is_already_done(&reason) {
        return None;
    }
    Some(reason)
}

/// Reasons that mean the car is already in the state asked for ("already_set",
/// "is_charging" on a charge start, "not_charging" on a charge stop,
/// "complete"). These were always reported as success before refusals were
/// checked, and treating them as failures would make an idempotent tap show
/// an error, so they still count as done.
fn is_already_done(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r.contains("already") || r == "is_charging" || r == "not_charging" || r == "complete"
}

/// Decode a `state climate` response.
pub fn parse_climate(payload: &[u8]) -> Result<ClimateState> {
    parse_vehicle_data(payload)?
        .climate_state
        .context("response missing climate_state")
}

/// Decode a `state charge` response.
pub fn parse_charge(payload: &[u8]) -> Result<ChargeState> {
    parse_vehicle_data(payload)?
        .charge_state
        .context("response missing charge_state")
}

/// Decode a `state drive` response.
pub fn parse_drive(payload: &[u8]) -> Result<DriveState> {
    parse_vehicle_data(payload)?
        .drive_state
        .context("response missing drive_state")
}

/// Map a `DriveState`'s shift-state oneof to the single-letter token
/// (`P`/`R`/`N`/`D`) that tesla-control's `state drive` JSON exposed.
/// Returns `None` when the car didn't report a concrete gear — the
/// field is absent, or an `Invalid`/`SNA` leaf (common on a
/// parked-and-dozing car on older firmware). Callers treat `None` as
/// "couldn't determine — car may be asleep", not a specific gear.
pub fn shift_state_token(drive: &DriveState) -> Option<&'static str> {
    use crate::proto::car_server::shift_state::Type;
    match drive.shift_state.as_ref()?.r#type.as_ref()? {
        Type::P(_) => Some("P"),
        Type::R(_) => Some("R"),
        Type::N(_) => Some("N"),
        Type::D(_) => Some("D"),
        // Invalid / SNA — no usable gear.
        _ => None,
    }
}

/// Decode a `state location` response.
pub fn parse_location(payload: &[u8]) -> Result<LocationState> {
    parse_vehicle_data(payload)?
        .location_state
        .context("response missing location_state")
}

/// Decode a `state tire-pressure` response.
pub fn parse_tire_pressure(payload: &[u8]) -> Result<TirePressureState> {
    parse_vehicle_data(payload)?
        .tire_pressure_state
        .context("response missing tire_pressure_state")
}

/// Decode a `state closures` response.
pub fn parse_closures(payload: &[u8]) -> Result<ClosuresState> {
    parse_vehicle_data(payload)?
        .closures_state
        .context("response missing closures_state")
}

/// Only an explicit Off reading means Sentry is disabled. Missing/unknown
/// fields must not authorize an automatic update.
pub fn sentry_mode_token(closures: &ClosuresState) -> Option<&'static str> {
    use crate::proto::car_server::closures_state::sentry_mode_state::Type;
    match closures.sentry_mode_state.as_ref()?.r#type.as_ref()? {
        Type::Off(_) => Some("Off"),
        Type::Idle(_) | Type::Armed(_) | Type::Aware(_) | Type::Panic(_) | Type::Quiet(_) => Some("On"),
    }
}

/// The body controller's sleep state as a token: `Awake` or `Asleep`
/// (VehicleSleepStatus_E: 1 = AWAKE, 2 = ASLEEP). Unknown is `None`. The
/// body controller (VCSEC) answers without waking the car.
pub fn sleep_state_token(vehicle_sleep_status: i32) -> Option<&'static str> {
    match vehicle_sleep_status {
        1 => Some("Awake"),
        2 => Some("Asleep"),
        _ => None,
    }
}

#[cfg(test)]
mod update_state_tests {
    use super::*;
    #[test]
    fn sleep_state_tokens() {
        assert_eq!(sleep_state_token(1), Some("Awake"));
        assert_eq!(sleep_state_token(2), Some("Asleep"));
        assert_eq!(sleep_state_token(0), None);
        assert_eq!(sleep_state_token(7), None);
    }
    #[test]
    fn sentry_state_never_treats_an_absent_reading_as_off() {
        use crate::proto::car_server::closures_state::{SentryModeState, sentry_mode_state::Type};
        let mut closures = ClosuresState::default();
        assert_eq!(sentry_mode_token(&closures), None);
        closures.sentry_mode_state = Some(SentryModeState::default());
        assert_eq!(sentry_mode_token(&closures), None);
        for (state, expected) in [(Type::Off(Default::default()), "Off"), (Type::Idle(Default::default()), "On"),
            (Type::Armed(Default::default()), "On"), (Type::Aware(Default::default()), "On"),
            (Type::Panic(Default::default()), "On"), (Type::Quiet(Default::default()), "On")] {
            closures.sentry_mode_state = Some(SentryModeState { r#type: Some(state) });
            assert_eq!(sentry_mode_token(&closures), Some(expected));
        }
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;
    use crate::proto::car_server::{ActionStatus, ResultReason, result_reason};

    fn reply(result: i32, reason: Option<&str>) -> Vec<u8> {
        Response {
            action_status: Some(ActionStatus {
                result,
                result_reason: reason.map(|r| ResultReason {
                    reason: Some(result_reason::Reason::PlainText(r.to_string())),
                }),
            }),
            response_msg: None,
        }
        .encode_to_vec()
    }

    #[test]
    fn a_refusal_carries_the_cars_reason() {
        assert_eq!(action_refusal(&reply(1, Some("low battery\n"))).as_deref(), Some("low battery"));
        assert_eq!(action_refusal(&reply(1, None)).as_deref(), Some("no reason given"));
        assert_eq!(action_refusal(&reply(0, Some("ignored"))), None);
        for done in ["already_set", "already_started", "is_charging", "not_charging", "complete"] {
            assert_eq!(action_refusal(&reply(1, Some(done))), None, "{done}");
        }
        assert_eq!(action_refusal(&[]), None);
        assert_eq!(action_refusal(b"\xff\xff not a proto"), None);
    }
}
