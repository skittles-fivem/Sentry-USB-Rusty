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

/// The car's refusal of a command on any domain, if its reply says so.
/// Infotainment replies are `car_server.Response` ([`action_refusal`]);
/// VCSEC replies (wake, RKE) are `FromVCSECMessage`, whose `CommandStatus`
/// is ERROR with a signed-message or whitelist detail when refused. WAIT,
/// OK, an empty reply or another VCSEC sub-message is not a refusal (as in
/// tesla-control). Never decode one domain's reply as the other's: a
/// protobuf decode of the wrong message can "succeed".
pub fn check_action_reply(
    domain: crate::proto::universal_message::Domain,
    payload: &[u8],
) -> Option<String> {
    use crate::proto::universal_message::Domain;
    match domain {
        Domain::VehicleSecurity => vcsec_refusal(payload),
        _ => action_refusal(payload),
    }
}

fn vcsec_refusal(payload: &[u8]) -> Option<String> {
    use crate::proto::vcsec::{
        FromVcsecMessage, OperationStatusE, command_status, from_vcsec_message,
    };
    let msg = FromVcsecMessage::decode(payload).ok()?;
    let Some(from_vcsec_message::SubMessage::CommandStatus(status)) = msg.sub_message else {
        return None;
    };
    if status.operation_status != OperationStatusE::OperationstatusError as i32 {
        return None;
    }
    let detail = match status.sub_message {
        Some(command_status::SubMessage::SignedMessageStatus(s)) => {
            crate::proto::vcsec::SignedMessageInformationE::try_from(s.signed_message_information)
                .map(|e| e.as_str_name().to_ascii_lowercase())
                .unwrap_or_else(|_| format!("signed message status {}", s.signed_message_information))
        }
        Some(command_status::SubMessage::WhitelistOperationStatus(w)) => {
            format!("whitelist operation status {}", w.whitelist_operation_information)
        }
        None => "no reason given".to_string(),
    };
    Some(format!("vehicle security: {detail}"))
}

/// Why a manual battery preconditioning start can't go ahead, from the
/// car's own `ChargeState` flags (fields 731429/731430, numbers from
/// @teslemetry/tesla-protocol 6.3.2, not yet confirmed on a car). Absent
/// flags (older firmware, or unknown) are not a refusal: the start is sent
/// and the car's reply decides.
pub fn manual_precon_gate(charge: &ChargeState) -> std::result::Result<(), String> {
    use crate::proto::car_server::charge_state::{
        OptionalManualPreconAllowed, OptionalManualPreconSupported,
    };
    if let Some(OptionalManualPreconSupported::ManualPreconSupported(false)) =
        charge.optional_manual_precon_supported
    {
        return Err("car does not support manual battery preconditioning".into());
    }
    if let Some(OptionalManualPreconAllowed::ManualPreconAllowed(false)) =
        charge.optional_manual_precon_allowed
    {
        return Err("car does not allow manual battery preconditioning right now".into());
    }
    Ok(())
}

/// The car's manual battery preconditioning status as a token: `Idle`,
/// `Heating` or `KeepHot`. Absent or Unknown is `None`.
pub fn manual_precon_status_token(charge: &ChargeState) -> Option<&'static str> {
    use crate::proto::car_server::charge_state::{ManualPreconStatus, OptionalManualPreconStatus};
    let Some(OptionalManualPreconStatus::ManualPreconStatus(raw)) =
        charge.optional_manual_precon_status
    else {
        return None;
    };
    match ManualPreconStatus::try_from(raw).ok()? {
        ManualPreconStatus::Idle => Some("Idle"),
        ManualPreconStatus::Heating => Some("Heating"),
        ManualPreconStatus::KeepHot => Some("KeepHot"),
        ManualPreconStatus::Unknown => None,
    }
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

    #[test]
    fn vcsec_replies_are_checked_as_vcsec() {
        use crate::proto::universal_message::Domain;
        use crate::proto::vcsec::{
            CommandStatus, FromVcsecMessage, OperationStatusE, SignedMessageStatus,
            command_status, from_vcsec_message,
        };
        let status = |op: OperationStatusE| {
            FromVcsecMessage {
                sub_message: Some(from_vcsec_message::SubMessage::CommandStatus(CommandStatus {
                    operation_status: op as i32,
                    sub_message: Some(command_status::SubMessage::SignedMessageStatus(
                        SignedMessageStatus { counter: 1, signed_message_information: 2 },
                    )),
                })),
            }
            .encode_to_vec()
        };
        let refused = check_action_reply(Domain::VehicleSecurity, &status(OperationStatusE::OperationstatusError));
        assert!(refused.as_deref().unwrap().contains("not_on_whitelist"), "{refused:?}");
        assert_eq!(check_action_reply(Domain::VehicleSecurity, &status(OperationStatusE::OperationstatusOk)), None);
        assert_eq!(check_action_reply(Domain::VehicleSecurity, &status(OperationStatusE::OperationstatusWait)), None);
        assert_eq!(check_action_reply(Domain::VehicleSecurity, &[]), None);
        // Infotainment replies still go through action_refusal.
        assert_eq!(
            check_action_reply(Domain::Infotainment, &reply(1, Some("user_present"))).as_deref(),
            Some("user_present")
        );
    }

    #[test]
    fn manual_precon_gate_blocks_only_on_an_explicit_false() {
        use crate::proto::car_server::charge_state::{
            ManualPreconStatus, OptionalManualPreconAllowed as A,
            OptionalManualPreconStatus as S, OptionalManualPreconSupported as Sup,
        };
        let mut c = ChargeState::default();
        // Fields absent (older firmware): proceed, the reply decides.
        assert_eq!(manual_precon_gate(&c), Ok(()));
        assert_eq!(manual_precon_status_token(&c), None);

        c.optional_manual_precon_supported = Some(Sup::ManualPreconSupported(false));
        assert_eq!(
            manual_precon_gate(&c),
            Err("car does not support manual battery preconditioning".into())
        );
        c.optional_manual_precon_supported = Some(Sup::ManualPreconSupported(true));
        c.optional_manual_precon_allowed = Some(A::ManualPreconAllowed(false));
        assert_eq!(
            manual_precon_gate(&c),
            Err("car does not allow manual battery preconditioning right now".into())
        );
        c.optional_manual_precon_allowed = Some(A::ManualPreconAllowed(true));
        assert_eq!(manual_precon_gate(&c), Ok(()));
        // Supported but `allowed` absent: proceed.
        c.optional_manual_precon_allowed = None;
        assert_eq!(manual_precon_gate(&c), Ok(()));

        for (raw, tok) in [
            (ManualPreconStatus::Idle, Some("Idle")),
            (ManualPreconStatus::Heating, Some("Heating")),
            (ManualPreconStatus::KeepHot, Some("KeepHot")),
            (ManualPreconStatus::Unknown, None),
        ] {
            c.optional_manual_precon_status = Some(S::ManualPreconStatus(raw as i32));
            assert_eq!(manual_precon_status_token(&c), tok);
        }
    }
}
