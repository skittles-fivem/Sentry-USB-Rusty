//! Inner payload bytes for car commands (keep-awake, Home Assistant, the
//! web UI). All are signed messages (same AES-GCM pipeline as state
//! queries):
//!
//! * `wake_vehicle` → VEHICLE_SECURITY, RKE_ACTION_WAKE_VEHICLE (30).
//!   Works even when the main computer is asleep.
//! * `set_sentry_mode` → INFOTAINMENT. Keep-awake holds Sentry Mode on
//!   with it for SENTRY_CASE=1/2 (see `tesla_telemetry::keep_awake`).
//! * `charge_port_open/close` → INFOTAINMENT, ChargePortDoor{Open,Close}.
//!   Explicit user commands only (Home Assistant, the charging page):
//!   keep-awake never sends them, since a close shuts the port on someone
//!   about to plug in.
//! * `set_climate` / `set_climate_temp` → INFOTAINMENT, HvacAutoAction /
//!   HvacTemperatureAdjustmentAction.

use anyhow::{Result, bail};
use prost::Message;

use crate::proto::car_server::{
    Action, ChargePortDoorClose, ChargePortDoorOpen, ChargingSetLimitAction,
    ChargingStartStopAction, HvacAutoAction, HvacSetPreconditioningMaxAction,
    HvacTemperatureAdjustmentAction, ManualPreconditioningAction, RemoveChargeScheduleAction,
    RemovePreconditionScheduleAction,
    SetChargingAmpsAction,
    SetKeepAccessoryPowerModeAction,
    VehicleAction, VehicleControlSetSentryModeAction, Void, action, charging_start_stop_action,
    hvac_temperature_adjustment_action, manual_preconditioning_action, vehicle_action,
};
use crate::proto::vcsec::{UnsignedMessage, unsigned_message};
use crate::proto::universal_message::Domain;

/// One keep-awake command with the domain it ships to and the
/// pre-encoded inner payload bytes.
pub struct ActionPayload {
    pub domain: Domain,
    pub inner: Vec<u8>,
}

/// Wake the car. Routes through VEHICLE_SECURITY domain because the
/// VCSEC controller is awake even when the main computer is asleep —
/// this is the same path `tesla-control wake` uses.
pub fn wake_vehicle() -> ActionPayload {
    const RKE_ACTION_WAKE_VEHICLE: i32 = 30;
    let inner = UnsignedMessage {
        sub_message: Some(unsigned_message::SubMessage::RkeAction(
            RKE_ACTION_WAKE_VEHICLE,
        )),
    }
    .encode_to_vec();
    ActionPayload {
        domain: Domain::VehicleSecurity,
        inner,
    }
}

/// Turn Sentry Mode on or off via INFOTAINMENT. Lives under the
/// `vehicleControlSetSentryModeAction` oneof variant in
/// `car_server.VehicleAction`.
pub fn set_sentry_mode(on: bool) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(
                vehicle_action::VehicleActionMsg::VehicleControlSetSentryModeAction(
                    VehicleControlSetSentryModeAction { on },
                ),
            ),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

/// Open the charge port. INFOTAINMENT domain.
pub fn charge_port_open() -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(
                vehicle_action::VehicleActionMsg::ChargePortDoorOpen(
                    ChargePortDoorOpen {},
                ),
            ),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

/// Close the charge port. INFOTAINMENT domain.
pub fn charge_port_close() -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(
                vehicle_action::VehicleActionMsg::ChargePortDoorClose(
                    ChargePortDoorClose {},
                ),
            ),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

/// Turn "Keep Accessory Power" on or off via INFOTAINMENT — the same toggle the
/// Tesla app exposes on the Charging screen. Mirrors [`set_sentry_mode`]; lives
/// under the `setKeepAccessoryPowerModeAction` oneof variant in
/// `car_server.VehicleAction` (field 138).
pub fn set_keep_accessory_power(on: bool) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(
                vehicle_action::VehicleActionMsg::SetKeepAccessoryPowerModeAction(
                    SetKeepAccessoryPowerModeAction {
                        keep_accessory_power_mode: on,
                    },
                ),
            ),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

fn charging_start_stop(
    charging_action: charging_start_stop_action::ChargingAction,
) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(
                vehicle_action::VehicleActionMsg::ChargingStartStopAction(
                    ChargingStartStopAction {
                        charging_action: Some(charging_action),
                    },
                ),
            ),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

/// Start charging through the infotainment controller.
pub fn start_charging() -> ActionPayload {
    charging_start_stop(charging_start_stop_action::ChargingAction::Start(Void {}))
}

/// Stop charging through the infotainment controller.
pub fn stop_charging() -> ActionPayload {
    charging_start_stop(charging_start_stop_action::ChargingAction::Stop(Void {}))
}

/// Set the requested charging current in amps.
pub fn set_charging_amps(charging_amps: i32) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(vehicle_action::VehicleActionMsg::SetChargingAmpsAction(
                SetChargingAmpsAction { charging_amps },
            )),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

/// Set the target battery charge limit in percent.
pub fn set_charge_limit(percent: i32) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(vehicle_action::VehicleActionMsg::ChargingSetLimitAction(
                ChargingSetLimitAction { percent },
            )),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

/// Turn cabin climate on or off. `manual_override` stays false so the car
/// treats it like the Tesla app's climate button.
pub fn set_climate(power_on: bool) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(vehicle_action::VehicleActionMsg::HvacAutoAction(
                HvacAutoAction {
                    power_on,
                    manual_override: false,
                },
            )),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

/// Set the driver and passenger setpoints to the same temperature. `level`
/// is TEMP_MAX as in the official SDK's `ChangeClimateTemp`.
pub fn set_climate_temp(celsius: f32) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(
                vehicle_action::VehicleActionMsg::HvacTemperatureAdjustmentAction(
                    HvacTemperatureAdjustmentAction {
                        driver_temp_celsius: celsius,
                        passenger_temp_celsius: celsius,
                        level: Some(hvac_temperature_adjustment_action::Temperature {
                            r#type: Some(
                                hvac_temperature_adjustment_action::temperature::Type::TempMax(
                                    Void {},
                                ),
                            ),
                        }),
                        ..Default::default()
                    },
                ),
            ),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

fn vehicle_action(msg: vehicle_action::VehicleActionMsg) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(msg),
        })),
    };
    ActionPayload {
        domain: Domain::Infotainment,
        inner: action.encode_to_vec(),
    }
}

/// Add a charge schedule, or replace the one with the same id (an edit).
pub fn add_charge_schedule(schedule: &crate::schedules::ChargeScheduleJson) -> ActionPayload {
    vehicle_action(vehicle_action::VehicleActionMsg::AddChargeScheduleAction(schedule.to_proto()))
}

/// Remove the charge schedule with this id.
pub fn remove_charge_schedule(id: u64) -> ActionPayload {
    vehicle_action(vehicle_action::VehicleActionMsg::RemoveChargeScheduleAction(
        RemoveChargeScheduleAction { id },
    ))
}

/// Add a precondition schedule, or replace the one with the same id.
pub fn add_precondition_schedule(schedule: &crate::schedules::PreconditionScheduleJson) -> ActionPayload {
    vehicle_action(vehicle_action::VehicleActionMsg::AddPreconditionScheduleAction(schedule.to_proto()))
}

/// Remove the precondition schedule with this id.
pub fn remove_precondition_schedule(id: u64) -> ActionPayload {
    vehicle_action(vehicle_action::VehicleActionMsg::RemovePreconditionScheduleAction(
        RemovePreconditionScheduleAction { id },
    ))
}

/// Max preconditioning ("Defrost" in the app): full heat to cabin and
/// battery.
pub fn set_preconditioning_max(on: bool) -> ActionPayload {
    vehicle_action(vehicle_action::VehicleActionMsg::HvacSetPreconditioningMaxAction(
        HvacSetPreconditioningMaxAction { on, manual_override: false, manual_override_mode: Vec::new() },
    ))
}

/// Manual battery preconditioning: the car heats the battery itself,
/// without running the cabin climate (car software 2026.44 and newer;
/// `VehicleAction` field 731429, from @teslemetry/tesla-protocol 6.3.2).
/// The car can refuse it (low battery, DC charger connected, navigating to
/// a Supercharger, not supported); the refusal comes back as the
/// response's `ActionStatus` reason, see `responses::action_refusal`.
pub fn manual_preconditioning(start: bool) -> ActionPayload {
    use manual_preconditioning_action::Action as M;
    let action = if start { M::Start(Void {}) } else { M::Stop(Void {}) };
    vehicle_action(vehicle_action::VehicleActionMsg::ManualPreconditioningAction(
        ManualPreconditioningAction { action: Some(action) },
    ))
}

/// Parse a climate setpoint: 15.0–28.0 °C with at most one decimal place.
fn parse_climate_celsius(raw: &str) -> Result<f32> {
    let decimals = raw.split_once('.').map_or(0, |(_, frac)| frac.len());
    let celsius: f32 = raw
        .parse()
        .ok()
        .filter(|c: &f32| c.is_finite() && decimals <= 1)
        .ok_or_else(|| anyhow::anyhow!("climate temperature must be a number with at most one decimal"))?;
    if !(15.0..=28.0).contains(&celsius) {
        bail!("climate temperature must be between 15.0 and 28.0 °C");
    }
    Ok(celsius)
}

/// Commands that should reach a sleeping car: the sender wakes it first
/// (see `PersistentSession::send_action_waking`). `sentry-on` is one: when
/// keep-awake turns Sentry Mode on (or back on) the car may already have
/// fallen asleep. `sentry-off` is not (a sleeping car has Sentry off
/// already), nor are `wake`, the charge port or Keep Accessory Power.
/// Every verb's reply is checked either way (`command::send_checked`).
pub fn wakes_car_first(verb: &str) -> bool {
    matches!(
        verb,
        "sentry-on"
            | "charge-start"
            | "charge-stop"
            | "climate-on"
            | "climate-off"
            | "precondition-max-on"
            | "precondition-max-off"
            | "manual-precondition-start"
            | "manual-precondition-stop"
    ) || verb.starts_with("charge-schedule-")
        || verb.starts_with("precondition-schedule-")
        || verb.starts_with("set-charging-amps:")
        || verb.starts_with("set-charge-limit:")
        || verb.starts_with("climate-set-temp:")
}

/// Translate the CLI/IPC wire verb into a typed action. Parameterized
/// values use a single colon-delimited argument so the daemon's one-line
/// socket protocol remains unchanged.
pub fn parse_verb(verb: &str) -> Result<ActionPayload> {
    match verb {
        "wake" => Ok(wake_vehicle()),
        "sentry-on" => Ok(set_sentry_mode(true)),
        "sentry-off" => Ok(set_sentry_mode(false)),
        "charge-port-open" => Ok(charge_port_open()),
        "charge-port-close" => Ok(charge_port_close()),
        "keep-accessory-on" => Ok(set_keep_accessory_power(true)),
        "keep-accessory-off" => Ok(set_keep_accessory_power(false)),
        "charge-start" => Ok(start_charging()),
        "charge-stop" => Ok(stop_charging()),
        "climate-on" => Ok(set_climate(true)),
        "climate-off" => Ok(set_climate(false)),
        "precondition-max-on" => Ok(set_preconditioning_max(true)),
        "precondition-max-off" => Ok(set_preconditioning_max(false)),
        "manual-precondition-start" => Ok(manual_preconditioning(true)),
        "manual-precondition-stop" => Ok(manual_preconditioning(false)),
        other => {
            use crate::schedules;
            if let Some(raw) = other.strip_prefix("charge-schedule-add:") {
                return Ok(add_charge_schedule(&schedules::parse_charge_schedule(raw)?));
            }
            if let Some(raw) = other.strip_prefix("charge-schedule-remove:") {
                return Ok(remove_charge_schedule(schedules::parse_schedule_id(raw)?));
            }
            if let Some(raw) = other.strip_prefix("precondition-schedule-add:") {
                return Ok(add_precondition_schedule(&schedules::parse_precondition_schedule(raw)?));
            }
            if let Some(raw) = other.strip_prefix("precondition-schedule-remove:") {
                return Ok(remove_precondition_schedule(schedules::parse_schedule_id(raw)?));
            }
            if let Some(raw) = other.strip_prefix("set-charging-amps:") {
                let amps: i32 = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("charging amps must be a whole number"))?;
                if !(1..=80).contains(&amps) {
                    bail!("charging amps must be between 1 and 80");
                }
                return Ok(set_charging_amps(amps));
            }
            if let Some(raw) = other.strip_prefix("set-charge-limit:") {
                let percent: i32 = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("charge limit must be a whole number"))?;
                if !(50..=100).contains(&percent) {
                    bail!("charge limit must be between 50 and 100");
                }
                return Ok(set_charge_limit(percent));
            }
            if let Some(raw) = other.strip_prefix("climate-set-temp:") {
                return Ok(set_climate_temp(parse_climate_celsius(raw)?));
            }
            bail!("unknown BLE action verb '{other}'")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::car_server::{charging_start_stop_action, vehicle_action};

    fn decode_vehicle_action(payload: ActionPayload) -> vehicle_action::VehicleActionMsg {
        assert_eq!(payload.domain, Domain::Infotainment);
        let action = Action::decode(payload.inner.as_slice()).unwrap();
        let action::ActionMsg::VehicleAction(vehicle) = action.action_msg.unwrap();
        vehicle.vehicle_action_msg.unwrap()
    }

    #[test]
    fn wake_payload_is_vcsec_rke_30() {
        let p = wake_vehicle();
        assert_eq!(p.domain, Domain::VehicleSecurity);
        // VCSEC UnsignedMessage { RKEAction = 30 } encodes as:
        //   tag for field 2 varint (0x10), value 30 (0x1e) = "10 1e"
        assert_eq!(hex::encode(&p.inner), "101e");
    }

    #[test]
    fn sentry_mode_on_routes_to_infotainment() {
        let p = set_sentry_mode(true);
        assert_eq!(p.domain, Domain::Infotainment);
        // Action { VehicleAction { vehicleControlSetSentryModeAction { on=true } } }
        //   Action.vehicleAction (field 2, length-delimited)
        //     VehicleAction.vehicleControlSetSentryModeAction (field 30)
        //       SentryModeAction.on (field 1, varint, true)
        // We don't pin exact bytes (proto encoding can vary by lib
        // version on field-tag widths); just sanity-check non-empty.
        assert!(!p.inner.is_empty());
    }

    #[test]
    fn sentry_mode_off_differs_from_on() {
        // The two states must produce distinct payloads or the car
        // would arm/disarm the wrong way.
        assert_ne!(set_sentry_mode(true).inner, set_sentry_mode(false).inner);
    }

    #[test]
    fn charge_port_open_close_are_distinct() {
        assert_ne!(charge_port_open().inner, charge_port_close().inner);
    }

    #[test]
    fn charging_start_and_stop_encode_exact_proto_variants() {
        let vehicle_action::VehicleActionMsg::ChargingStartStopAction(start) =
            decode_vehicle_action(start_charging())
        else {
            panic!("expected ChargingStartStopAction");
        };
        assert!(matches!(
            start.charging_action,
            Some(charging_start_stop_action::ChargingAction::Start(_))
        ));

        let vehicle_action::VehicleActionMsg::ChargingStartStopAction(stop) =
            decode_vehicle_action(stop_charging())
        else {
            panic!("expected ChargingStartStopAction");
        };
        assert!(matches!(
            stop.charging_action,
            Some(charging_start_stop_action::ChargingAction::Stop(_))
        ));
    }

    #[test]
    fn charging_settings_encode_requested_values() {
        let vehicle_action::VehicleActionMsg::SetChargingAmpsAction(amps) =
            decode_vehicle_action(set_charging_amps(32))
        else {
            panic!("expected SetChargingAmpsAction");
        };
        assert_eq!(amps.charging_amps, 32);

        let vehicle_action::VehicleActionMsg::ChargingSetLimitAction(limit) =
            decode_vehicle_action(set_charge_limit(80))
        else {
            panic!("expected ChargingSetLimitAction");
        };
        assert_eq!(limit.percent, 80);
    }

    #[test]
    fn parameterized_action_verbs_validate_bounds() {
        assert!(parse_verb("charge-start").is_ok());
        assert!(parse_verb("charge-stop").is_ok());
        assert!(parse_verb("set-charging-amps:32").is_ok());
        assert!(parse_verb("set-charge-limit:80").is_ok());
        assert!(parse_verb("set-charging-amps:0").is_err());
        assert!(parse_verb("set-charging-amps:81").is_err());
        assert!(parse_verb("set-charge-limit:49").is_err());
        assert!(parse_verb("set-charge-limit:101").is_err());
        assert!(parse_verb("set-charging-amps:not-a-number").is_err());
    }

    #[test]
    fn climate_power_encodes_auto_action_without_override() {
        let vehicle_action::VehicleActionMsg::HvacAutoAction(on) =
            decode_vehicle_action(parse_verb("climate-on").unwrap())
        else {
            panic!("expected HvacAutoAction");
        };
        assert!(on.power_on);
        assert!(!on.manual_override);

        let vehicle_action::VehicleActionMsg::HvacAutoAction(off) =
            decode_vehicle_action(parse_verb("climate-off").unwrap())
        else {
            panic!("expected HvacAutoAction");
        };
        assert!(!off.power_on);
        assert!(!off.manual_override);
    }

    #[test]
    fn climate_temp_sets_both_front_zones() {
        let vehicle_action::VehicleActionMsg::HvacTemperatureAdjustmentAction(temp) =
            decode_vehicle_action(parse_verb("climate-set-temp:21.5").unwrap())
        else {
            panic!("expected HvacTemperatureAdjustmentAction");
        };
        assert_eq!(temp.driver_temp_celsius, 21.5);
        assert_eq!(temp.passenger_temp_celsius, 21.5);
        assert!(matches!(
            temp.level.and_then(|l| l.r#type),
            Some(hvac_temperature_adjustment_action::temperature::Type::TempMax(_))
        ));
    }

    #[test]
    fn climate_temp_verb_validates_range_and_precision() {
        assert!(parse_verb("climate-set-temp:15").is_ok());
        assert!(parse_verb("climate-set-temp:28.0").is_ok());
        assert!(parse_verb("climate-set-temp:14.9").is_err());
        assert!(parse_verb("climate-set-temp:28.1").is_err());
        assert!(parse_verb("climate-set-temp:21.25").is_err());
        assert!(parse_verb("climate-set-temp:2.15e1").is_err());
        assert!(parse_verb("climate-set-temp:NaN").is_err());
        assert!(parse_verb("climate-set-temp:").is_err());
    }

    #[test]
    fn schedule_and_preconditioning_verbs_encode_their_actions() {
        use crate::proto::car_server::vehicle_action::VehicleActionMsg as M;
        let json = r#"{"id":1765000000,"name":"Home","daysOfWeek":127,"startEnabled":true,"startTime":1380,"enabled":true,"latitude":40.5,"longitude":-105.1}"#;
        match decode_vehicle_action(parse_verb(&format!("charge-schedule-add:{json}")).unwrap()) {
            M::AddChargeScheduleAction(s) => {
                assert_eq!((s.id, s.days_of_week, s.start_time, s.enabled), (1_765_000_000, 127, 1380, true));
                assert!(!s.end_enabled);
            }
            other => panic!("unexpected {other:?}"),
        }
        match decode_vehicle_action(parse_verb("charge-schedule-remove:42").unwrap()) {
            M::RemoveChargeScheduleAction(r) => assert_eq!(r.id, 42),
            other => panic!("unexpected {other:?}"),
        }
        let json = r#"{"id":7,"daysOfWeek":62,"preconditionTime":450,"enabled":true,"latitude":40.5,"longitude":-105.1}"#;
        match decode_vehicle_action(parse_verb(&format!("precondition-schedule-add:{json}")).unwrap()) {
            M::AddPreconditionScheduleAction(s) => assert_eq!((s.id, s.precondition_time), (7, 450)),
            other => panic!("unexpected {other:?}"),
        }
        match decode_vehicle_action(parse_verb("precondition-schedule-remove:7").unwrap()) {
            M::RemovePreconditionScheduleAction(r) => assert_eq!(r.id, 7),
            other => panic!("unexpected {other:?}"),
        }
        for (verb, on) in [("precondition-max-on", true), ("precondition-max-off", false)] {
            match decode_vehicle_action(parse_verb(verb).unwrap()) {
                M::HvacSetPreconditioningMaxAction(a) => assert_eq!((a.on, a.manual_override), (on, false)),
                other => panic!("unexpected {other:?}"),
            }
        }
        // Bad schedules never reach the car.
        assert!(parse_verb("charge-schedule-add:{}").is_err());
        assert!(parse_verb("charge-schedule-remove:0").is_err());
        assert!(parse_verb("precondition-schedule-add:nope").is_err());
        for verb in ["charge-schedule-remove:1", "precondition-schedule-add:{}", "precondition-max-on"] {
            assert!(wakes_car_first(verb), "{verb}");
        }
    }

    #[test]
    fn manual_preconditioning_encodes_field_731429() {
        // Action.vehicleAction (field 2, LEN) wraps VehicleAction, whose
        // manualPreconditioningAction is field 731429, LEN: key
        // (731429 << 3) | 2 = 5851434 = varint aa 92 e5 02. Inside it,
        // start is field 1 (0a 00) and stop field 2 (12 00), each an
        // empty Void.
        assert_eq!(hex::encode(manual_preconditioning(true).inner), "1207aa92e502020a00");
        assert_eq!(hex::encode(manual_preconditioning(false).inner), "1207aa92e502021200");
        use manual_preconditioning_action::Action as M;
        for (verb, start) in [("manual-precondition-start", true), ("manual-precondition-stop", false)] {
            match decode_vehicle_action(parse_verb(verb).unwrap()) {
                vehicle_action::VehicleActionMsg::ManualPreconditioningAction(a) => {
                    assert_eq!(matches!(a.action, Some(M::Start(_))), start, "{verb}");
                    assert_eq!(matches!(a.action, Some(M::Stop(_))), !start, "{verb}");
                }
                other => panic!("unexpected {other:?}"),
            }
            // Both reach a sleeping car: stopping must work too.
            assert!(wakes_car_first(verb), "{verb}");
        }
    }

    #[test]
    fn only_user_commands_wake_the_car_first() {
        assert!(wakes_car_first("set-charge-limit:80"));
        assert!(wakes_car_first("climate-on"));
        assert!(wakes_car_first("climate-set-temp:21"));
        assert!(!wakes_car_first("wake"));
        assert!(wakes_car_first("sentry-on"));
        assert!(!wakes_car_first("sentry-off"));
        assert!(!wakes_car_first("charge-port-close"));
        assert!(!wakes_car_first("keep-accessory-on"));
    }
}
