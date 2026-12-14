//! Typed car commands for Sentry Mate car control (docs/car-control-pi-design.md,
//! P3.2 and P3.3).
//!
//! A [`CarCmd`] is the only thing the lease protocol (`carlink::lease`) can ask
//! the BLE session to send: it never carries protobuf bytes. Every message the
//! contract forbids has no variant here and no builder anywhere in this module:
//! `EraseUserDataAction` (VA#72), `DrivingClearSpeedLimitPinAdminAction` (VA#79),
//! `VehicleControlResetPinToDriveAdminAction` (VA#89), `removeAllImpermanentKeys`
//! (WL.16), key adds with ROLE_OWNER or ROLE_FM, and closure MOVE (1). Closures are
//! always an explicit OPEN (3), CLOSE (4) or STOP (2).
//!
//! [`CarCmd::build`] checks every value again (the E.3 ranges), so a bad value from
//! any caller is a [`BuildError`], never a frame.

use std::fmt;

use prost::Message;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::actions::{self, ActionPayload};
use crate::proto::car_server::{
    self as cs, Action, VehicleAction, Void, action, vehicle_action::VehicleActionMsg as Va,
};
use crate::proto::universal_message::Domain;
use crate::proto::vcsec::{
    self, ClosureMoveRequest, ClosureMoveTypeE, RkeActionE, UnsignedMessage, unsigned_message,
    whitelist_operation,
};

/// A value the builder will not put in a frame.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BuildError {
    #[error("{0} out of range")]
    Range(&'static str),
    #[error("pin must be exactly 4 digits")]
    Pin,
    #[error("public key must be 65 bytes, 0x04 first, on P-256")]
    Pub,
    #[error("vehicle name not allowed: {0}")]
    Name(String),
    #[error("valet mode on needs a pin")]
    ValetPin,
    #[error("the front trunk can only be opened")]
    FrunkMove,
    #[error("the Pi's own BLE key cannot be removed")]
    OwnKey,
    #[error("a door can only be opened or closed")]
    DoorMove,
    #[error("a key add is sent only as a key-card request")]
    TapOnly,
}

/// Exactly 4 ASCII digits (E.3 `pin`). Debug never shows the digits.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Pin4([u8; 4]);

impl Pin4 {
    pub fn new(s: &str) -> Result<Self, BuildError> {
        let b = s.as_bytes();
        if b.len() != 4 || !b.iter().all(u8::is_ascii_digit) {
            return Err(BuildError::Pin);
        }
        Ok(Pin4([b[0], b[1], b[2], b[3]]))
    }
    pub fn as_str(&self) -> &str {
        // Only ASCII digits are ever stored.
        std::str::from_utf8(&self.0).unwrap_or("")
    }
    fn checked(&self) -> Result<&str, BuildError> {
        Pin4::new(self.as_str()).map(|_| self.as_str())
    }
}

impl TryFrom<String> for Pin4 {
    type Error = BuildError;
    fn try_from(s: String) -> Result<Self, BuildError> {
        Pin4::new(&s)
    }
}

impl From<Pin4> for String {
    fn from(p: Pin4) -> String {
        p.as_str().to_string()
    }
}

impl fmt::Debug for Pin4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pin4(****)")
    }
}

/// An uncompressed SEC1 P-256 public key: 65 bytes, 0x04 first, on the curve.
/// Lowercase hex on the lease line. Debug shows only its length.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Pub65(Vec<u8>);

impl Pub65 {
    pub fn new(bytes: &[u8]) -> Result<Self, BuildError> {
        if bytes.len() != 65 || bytes[0] != 0x04 || p256::PublicKey::from_sec1_bytes(bytes).is_err() {
            return Err(BuildError::Pub);
        }
        Ok(Pub65(bytes.to_vec()))
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl TryFrom<String> for Pub65 {
    type Error = BuildError;
    fn try_from(s: String) -> Result<Self, BuildError> {
        let b = hex::decode(&s).map_err(|_| BuildError::Pub)?;
        if hex::encode(&b) != s {
            return Err(BuildError::Pub); // lowercase only, one spelling
        }
        Pub65::new(&b)
    }
}

impl From<Pub65> for String {
    fn from(p: Pub65) -> String {
        hex::encode(p.0)
    }
}

impl fmt::Debug for Pub65 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pub65({} bytes)", self.0.len())
    }
}

/// `set-vehicle-name`'s name. Debug never shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VehicleName(pub String);

impl fmt::Debug for VehicleName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VehicleName({} chars)", self.0.chars().count())
    }
}

/// A closure that can be moved by `ClosureMoveRequest`. The doors are named by
/// the car's own driver/passenger side (E.3 `door`, v1.2), so no left/right
/// mapping is needed; a door is only ever opened or closed (no STOP verb).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosurePart {
    Frunk,
    Trunk,
    Tonneau,
    DriverFrontDoor,
    PassengerFrontDoor,
    DriverRearDoor,
    PassengerRearDoor,
}

impl ClosurePart {
    /// The E.3 `door` arg (`driver_front`, `passenger_front`, `driver_rear`,
    /// `passenger_rear`).
    pub fn door(s: &str) -> Option<ClosurePart> {
        Some(match s {
            "driver_front" => ClosurePart::DriverFrontDoor,
            "passenger_front" => ClosurePart::PassengerFrontDoor,
            "driver_rear" => ClosurePart::DriverRearDoor,
            "passenger_rear" => ClosurePart::PassengerRearDoor,
            _ => return None,
        })
    }
    pub fn is_door(self) -> bool {
        matches!(
            self,
            ClosurePart::DriverFrontDoor
                | ClosurePart::PassengerFrontDoor
                | ClosurePart::DriverRearDoor
                | ClosurePart::PassengerRearDoor
        )
    }
}

/// OPEN (3), CLOSE (4) or STOP (2). There is no MOVE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosureMove {
    Open,
    Close,
    Stop,
}

impl ClosureMove {
    fn proto(self) -> ClosureMoveTypeE {
        match self {
            ClosureMove::Open => ClosureMoveTypeE::ClosureMoveTypeOpen,
            ClosureMove::Close => ClosureMoveTypeE::ClosureMoveTypeClose,
            ClosureMove::Stop => ClosureMoveTypeE::ClosureMoveTypeStop,
        }
    }
}

/// `seat-heater` seats (E.3 `seat`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeatSeat {
    #[serde(rename = "fl")]
    FrontLeft,
    #[serde(rename = "fr")]
    FrontRight,
    #[serde(rename = "rl")]
    RearLeft,
    #[serde(rename = "rc")]
    RearCenter,
    #[serde(rename = "rr")]
    RearRight,
    #[serde(rename = "3l")]
    ThirdLeft,
    #[serde(rename = "3r")]
    ThirdRight,
}

impl HeatSeat {
    pub const ALL: [HeatSeat; 7] = [
        HeatSeat::FrontLeft,
        HeatSeat::FrontRight,
        HeatSeat::RearLeft,
        HeatSeat::RearCenter,
        HeatSeat::RearRight,
        HeatSeat::ThirdLeft,
        HeatSeat::ThirdRight,
    ];
    /// The E.3 arg value.
    pub fn parse(s: &str) -> Option<HeatSeat> {
        Some(match s {
            "fl" => HeatSeat::FrontLeft,
            "fr" => HeatSeat::FrontRight,
            "rl" => HeatSeat::RearLeft,
            "rc" => HeatSeat::RearCenter,
            "rr" => HeatSeat::RearRight,
            "3l" => HeatSeat::ThirdLeft,
            "3r" => HeatSeat::ThirdRight,
            _ => return None,
        })
    }
}

/// `seat-cooler` / `auto-seat-climate` seats (E.3: fl, fr).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrontSeat {
    #[serde(rename = "fl")]
    FrontLeft,
    #[serde(rename = "fr")]
    FrontRight,
}

impl FrontSeat {
    pub fn parse(s: &str) -> Option<FrontSeat> {
        match s {
            "fl" => Some(FrontSeat::FrontLeft),
            "fr" => Some(FrontSeat::FrontRight),
            _ => None,
        }
    }
}

/// `climate-keeper` modes (E.3 `mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeeperMode {
    Off,
    Keep,
    Dog,
    Camp,
}

impl KeeperMode {
    pub fn parse(s: &str) -> Option<KeeperMode> {
        Some(match s {
            "off" => KeeperMode::Off,
            "keep" => KeeperMode::Keep,
            "dog" => KeeperMode::Dog,
            "camp" => KeeperMode::Camp,
            _ => return None,
        })
    }
}

/// `cop-temp` levels (E.3 `level`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopLevel {
    Low,
    Medium,
    High,
}

impl CopLevel {
    pub fn parse(s: &str) -> Option<CopLevel> {
        Some(match s {
            "low" => CopLevel::Low,
            "medium" => CopLevel::Medium,
            "high" => CopLevel::High,
            _ => return None,
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            CopLevel::Low => "low",
            CopLevel::Medium => "medium",
            CopLevel::High => "high",
        }
    }
}

/// `windows-vent` / `windows-close`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowMove {
    Vent,
    Close,
}

/// `sunroof` actions (E.3 `action`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SunroofMove {
    Vent,
    Open,
    Close,
}

/// Roles `key-add` / `key-temporary` can ask for (E.3 `role`). OWNER and FM
/// cannot be named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddableRole {
    Driver,
    ChargingManager,
    VehicleMonitor,
}

impl AddableRole {
    pub fn parse(s: &str) -> Option<AddableRole> {
        Some(match s {
            "driver" => AddableRole::Driver,
            "charging_manager" => AddableRole::ChargingManager,
            "vehicle_monitor" => AddableRole::VehicleMonitor,
            _ => return None,
        })
    }
    pub fn proto(self) -> crate::proto::keys::Role {
        use crate::proto::keys::Role;
        match self {
            AddableRole::Driver => Role::Driver,
            AddableRole::ChargingManager => Role::ChargingManager,
            AddableRole::VehicleMonitor => Role::VehicleMonitor,
        }
    }
}

/// E.3 `form`: the key's `KeyMetadata.keyFormFactor` (6, 7, 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyForm {
    IosDevice,
    AndroidDevice,
    CloudKey,
}

impl KeyForm {
    pub fn parse(s: &str) -> Option<KeyForm> {
        Some(match s {
            "ios_device" => KeyForm::IosDevice,
            "android_device" => KeyForm::AndroidDevice,
            "cloud_key" => KeyForm::CloudKey,
            _ => return None,
        })
    }
    fn proto(self) -> vcsec::KeyFormFactor {
        match self {
            KeyForm::IosDevice => vcsec::KeyFormFactor::IosDevice,
            KeyForm::AndroidDevice => vcsec::KeyFormFactor::AndroidDevice,
            KeyForm::CloudKey => vcsec::KeyFormFactor::CloudKey,
        }
    }
}

/// Whether a command may be sent again after a send with no usable answer
/// (SPEC-Q66). A send the car answered as "not run" may be retried either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    Safe,
    Once,
}

/// One car command (the P3.2 verb map). `Debug` redacts pins, names and keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "c", rename_all = "snake_case", deny_unknown_fields)]
pub enum CarCmd {
    Wake,
    Lock,
    Unlock,
    AutoSecure,
    RemoteDrive,
    Closure { part: ClosurePart, mv: ClosureMove },
    ChargePortOpen,
    ChargePortClose,
    ChargeStart,
    ChargeStop,
    SetChargeLimit { pct: u8 },
    SetChargingAmps { amps: u8 },
    Climate { on: bool },
    ClimateTemp { driver_dc: u16, passenger_dc: u16 },
    DefrostMax { on: bool },
    BatteryPrecondition { on: bool },
    SeatHeater { seat: HeatSeat, level: u8 },
    SeatCooler { seat: FrontSeat, level: u8 },
    AutoSeatClimate { seat: FrontSeat, on: bool },
    SteeringHeater { on: bool },
    ClimateKeeper { mode: KeeperMode },
    Bioweapon { on: bool },
    CabinOverheat { on: bool, fan_only: bool },
    CopTemp { level: CopLevel },
    Windows { mv: WindowMove },
    Sunroof { mv: SunroofMove },
    Sentry { on: bool },
    Honk,
    Flash,
    Homelink { lat: f32, lon: f32 },
    MediaToggle,
    MediaNext,
    MediaPrev,
    MediaFavNext,
    MediaFavPrev,
    VolumeAbs { x10: u8 },
    VolumeDelta { delta: i8 },
    GuestMode { on: bool },
    KeepAccessory { on: bool },
    LowPower { on: bool },
    SpeedLimitSet { mph: u8 },
    SpeedLimit { activate: bool, pin: Pin4 },
    SpeedLimitClearPin { pin: Pin4 },
    Valet {
        on: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin: Option<Pin4>,
    },
    ValetResetPin,
    PinToDrive { on: bool, pin: Pin4 },
    PinToDriveReset,
    SwUpdateSchedule { offset_s: u32 },
    SwUpdateCancel,
    SetVehicleName { name: VehicleName },
    KeyRemove { pub65: Pub65 },
    /// E.3 `key-add`: only the unsigned key-card request
    /// (`addKeyToWhitelistAndAddPermissions`), never a signed add.
    KeyAdd { pub65: Pub65, role: AddableRole, form: KeyForm },
    /// E.3 `key-temporary`: `addImpermanentKey` through the same key-card
    /// request (never `…AndRemoveExisting`).
    KeyTemporary { pub65: Pub65, role: AddableRole, form: KeyForm, seconds: u32 },
    /// The internal E.3 rows `charge-schedule-add`/`-remove` and
    /// `precondition-schedule-add`/`-remove` (S.3): an add with an id the car
    /// has replaces that schedule. `name` is written as given (the car's raw
    /// name when an edit kept it, S.3); `lat`/`lon` in degrees.
    ChargeScheduleAdd {
        id: u64,
        name: String,
        days: u8,
        start: Option<u16>,
        end: Option<u16>,
        one_time: bool,
        enabled: bool,
        lat: f32,
        lon: f32,
    },
    ChargeScheduleRemove { id: u64 },
    PrecondScheduleAdd {
        id: u64,
        name: String,
        days: u8,
        precondition_time: u16,
        one_time: bool,
        enabled: bool,
        lat: f32,
        lon: f32,
    },
    PrecondScheduleRemove { id: u64 },
}

/// The checks every schedule add shares (S.3, the car's own limits aside).
fn sched_common(id: u64, name: &str, days: u8, lat: f32, lon: f32) -> Result<(), BuildError> {
    range(id, 1, u64::MAX, "schedule id")?;
    range(days, 0, 127, "schedule days")?;
    if name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(BuildError::Name("schedule name".into()));
    }
    if !(lat.is_finite() && lon.is_finite() && (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)) {
        return Err(BuildError::Range("schedule location"));
    }
    Ok(())
}

/// D.3 `est_ms` of a VCSEC send.
pub const EST_MS_VCSEC: u64 = 3000;
/// D.3 `est_ms` of an infotainment send.
pub const EST_MS_INFOTAINMENT: u64 = 5000;

fn range<T: PartialOrd + Copy>(v: T, lo: T, hi: T, what: &'static str) -> Result<T, BuildError> {
    if v >= lo && v <= hi { Ok(v) } else { Err(BuildError::Range(what)) }
}

fn va(msg: Va) -> ActionPayload {
    let action = Action {
        action_msg: Some(action::ActionMsg::VehicleAction(VehicleAction {
            vehicle_action_msg: Some(msg),
        })),
    };
    ActionPayload { domain: Domain::Infotainment, inner: action.encode_to_vec() }
}

fn vcsec_unsigned(sub: unsigned_message::SubMessage) -> ActionPayload {
    ActionPayload {
        domain: Domain::VehicleSecurity,
        inner: UnsignedMessage { sub_message: Some(sub) }.encode_to_vec(),
    }
}

/// The RKE actions this module can send. RKE values not in `vcsec.proto` cannot be
/// named.
fn rke(a: RkeActionE) -> ActionPayload {
    vcsec_unsigned(unsigned_message::SubMessage::RkeAction(a as i32))
}

/// One `ClosureMoveRequest` with exactly one field set to OPEN, CLOSE or STOP.
fn closure_move(part: ClosurePart, mv: ClosureMove) -> ActionPayload {
    let m = mv.proto() as i32;
    let mut req = ClosureMoveRequest::default();
    match part {
        ClosurePart::Frunk => req.front_trunk = m,
        ClosurePart::Trunk => req.rear_trunk = m,
        ClosurePart::Tonneau => req.tonneau = m,
        ClosurePart::DriverFrontDoor => req.front_driver_door = m,
        ClosurePart::PassengerFrontDoor => req.front_passenger_door = m,
        ClosurePart::DriverRearDoor => req.rear_driver_door = m,
        ClosurePart::PassengerRearDoor => req.rear_passenger_door = m,
    }
    vcsec_unsigned(unsigned_message::SubMessage::ClosureMoveRequest(req))
}

/// Deserialize a [`CarCmd`] and refuse any key its own serialization does not
/// have. (serde's `deny_unknown_fields` does not reach the unit variants of an
/// internally tagged enum: `{"c":"lock","extra":1}` would pass.) The lease uses
/// this for `send`'s `cmd`.
pub fn cmd_from_value(v: serde_json::Value) -> Result<CarCmd, String> {
    let cmd: CarCmd = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
    let back = serde_json::to_value(&cmd).map_err(|e| e.to_string())?;
    let (Some(input), Some(output)) = (v.as_object(), back.as_object()) else {
        return Err("a command is a JSON object".into());
    };
    if let Some(k) = input.keys().find(|k| !output.contains_key(*k)) {
        return Err(format!("unknown field `{k}` for command {}", output["c"]));
    }
    Ok(cmd)
}

/// serde `deserialize_with` for [`cmd_from_value`].
pub fn deserialize_strict<'de, D: serde::Deserializer<'de>>(d: D) -> Result<CarCmd, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    cmd_from_value(v).map_err(serde::de::Error::custom)
}

impl CarCmd {
    /// The off of a heating the Pi may have started (battery, climate, Max).
    pub fn is_heat_stop(&self) -> bool {
        matches!(
            self,
            CarCmd::BatteryPrecondition { on: false } | CarCmd::Climate { on: false } | CarCmd::DefrostMax { on: false }
        )
    }

    /// VCSEC or infotainment.
    pub fn domain(&self) -> Domain {
        match self {
            CarCmd::Wake
            | CarCmd::Lock
            | CarCmd::Unlock
            | CarCmd::AutoSecure
            | CarCmd::RemoteDrive
            | CarCmd::Closure { .. }
            | CarCmd::KeyRemove { .. }
            | CarCmd::KeyAdd { .. }
            | CarCmd::KeyTemporary { .. } => Domain::VehicleSecurity,
            _ => Domain::Infotainment,
        }
    }

    /// D.3 `est_ms`: 3000 for VCSEC, 5000 for infotainment.
    pub fn est_ms(&self) -> u64 {
        if self.domain() == Domain::VehicleSecurity { EST_MS_VCSEC } else { EST_MS_INFOTAINMENT }
    }

    /// The resend class (I.5, E.3 "Resend class"), a cross-check of
    /// `registry::Resolved::resend`, which the executor uses: one-shot actions,
    /// non-idempotent setters and every powered motion are `Once`.
    pub fn repeat(&self) -> Repeat {
        match self {
            CarCmd::Closure { part: ClosurePart::Frunk, .. } | CarCmd::Closure { mv: ClosureMove::Stop, .. } => {
                Repeat::Safe
            }
            CarCmd::Closure { .. }
            | CarCmd::Windows { .. }
            | CarCmd::Sunroof { .. }
            | CarCmd::ChargePortClose
            | CarCmd::KeyAdd { .. }
            | CarCmd::KeyTemporary { .. }
            | CarCmd::AutoSecure
            | CarCmd::RemoteDrive
            | CarCmd::Honk
            | CarCmd::Flash
            | CarCmd::Homelink { .. }
            | CarCmd::MediaToggle
            | CarCmd::MediaNext
            | CarCmd::MediaPrev
            | CarCmd::MediaFavNext
            | CarCmd::MediaFavPrev
            | CarCmd::VolumeDelta { .. }
            | CarCmd::SpeedLimit { .. }
            | CarCmd::SpeedLimitClearPin { .. }
            | CarCmd::Valet { .. }
            | CarCmd::ValetResetPin
            | CarCmd::PinToDrive { .. }
            | CarCmd::PinToDriveReset
            | CarCmd::SwUpdateSchedule { .. } => Repeat::Once,
            _ => Repeat::Safe,
        }
    }

    /// Refuse a `KeyRemove` of `own_pub` (the Pi's own BLE key). Every other
    /// command passes.
    pub fn check_not_own_key(&self, own_pub: &[u8]) -> Result<(), BuildError> {
        match self {
            CarCmd::KeyRemove { pub65 } if pub65.as_bytes() == own_pub => Err(BuildError::OwnKey),
            _ => Ok(()),
        }
    }

    /// The domain and inner bytes, every value checked again.
    pub fn build(&self) -> Result<ActionPayload, BuildError> {
        use cs::hvac_seat_heater_actions::{HvacSeatHeaterAction, hvac_seat_heater_action as sh};
        Ok(match self {
            CarCmd::Wake => actions::wake_vehicle(),
            CarCmd::Lock => rke(RkeActionE::RkeActionLock),
            CarCmd::Unlock => rke(RkeActionE::RkeActionUnlock),
            CarCmd::AutoSecure => rke(RkeActionE::RkeActionAutoSecureVehicle),
            CarCmd::RemoteDrive => rke(RkeActionE::RkeActionRemoteDrive),
            CarCmd::Closure { part, mv } => {
                // E.3 has only `frunk-open`.
                if *part == ClosurePart::Frunk && *mv != ClosureMove::Open {
                    return Err(BuildError::FrunkMove);
                }
                // E.3 `door-open`/`door-close`: OPEN or CLOSE only.
                if part.is_door() && *mv == ClosureMove::Stop {
                    return Err(BuildError::DoorMove);
                }
                closure_move(*part, *mv)
            }
            CarCmd::ChargePortOpen => actions::charge_port_open(),
            CarCmd::ChargePortClose => actions::charge_port_close(),
            CarCmd::ChargeStart => actions::start_charging(),
            CarCmd::ChargeStop => actions::stop_charging(),
            CarCmd::SetChargeLimit { pct } => actions::set_charge_limit(i32::from(range(*pct, 50, 100, "pct")?)),
            CarCmd::SetChargingAmps { amps } => {
                actions::set_charging_amps(i32::from(range(*amps, 1, 80, "amps")?))
            }
            CarCmd::Climate { on } => actions::set_climate(*on),
            CarCmd::ClimateTemp { driver_dc, passenger_dc } => {
                let d = range(*driver_dc, 150, 280, "driver_dc")?;
                let p = range(*passenger_dc, 150, 280, "passenger_dc")?;
                use cs::hvac_temperature_adjustment_action::{Temperature, temperature};
                va(Va::HvacTemperatureAdjustmentAction(cs::HvacTemperatureAdjustmentAction {
                    driver_temp_celsius: f32::from(d) / 10.0,
                    passenger_temp_celsius: f32::from(p) / 10.0,
                    level: Some(Temperature { r#type: Some(temperature::Type::TempMax(Void {})) }),
                    ..Default::default()
                }))
            }
            CarCmd::DefrostMax { on } => actions::set_preconditioning_max(*on),
            // SPEC-Q78: manual battery preconditioning, not max preconditioning.
            CarCmd::BatteryPrecondition { on } => actions::manual_preconditioning(*on),
            CarCmd::SeatHeater { seat, level } => {
                let level = match range(*level, 0, 3, "level")? {
                    0 => sh::SeatHeaterLevel::SeatHeaterOff(Void {}),
                    1 => sh::SeatHeaterLevel::SeatHeaterLow(Void {}),
                    2 => sh::SeatHeaterLevel::SeatHeaterMed(Void {}),
                    _ => sh::SeatHeaterLevel::SeatHeaterHigh(Void {}),
                };
                let position = match seat {
                    HeatSeat::FrontLeft => sh::SeatPosition::CarSeatFrontLeft(Void {}),
                    HeatSeat::FrontRight => sh::SeatPosition::CarSeatFrontRight(Void {}),
                    HeatSeat::RearLeft => sh::SeatPosition::CarSeatRearLeft(Void {}),
                    HeatSeat::RearCenter => sh::SeatPosition::CarSeatRearCenter(Void {}),
                    HeatSeat::RearRight => sh::SeatPosition::CarSeatRearRight(Void {}),
                    HeatSeat::ThirdLeft => sh::SeatPosition::CarSeatThirdRowLeft(Void {}),
                    HeatSeat::ThirdRight => sh::SeatPosition::CarSeatThirdRowRight(Void {}),
                };
                va(Va::HvacSeatHeaterActions(cs::HvacSeatHeaterActions {
                    hvac_seat_heater_action: vec![HvacSeatHeaterAction {
                        seat_heater_level: Some(level),
                        seat_position: Some(position),
                    }],
                }))
            }
            CarCmd::SeatCooler { seat, level } => {
                use cs::hvac_seat_cooler_actions::{
                    HvacSeatCoolerAction, HvacSeatCoolerLevelE as L, HvacSeatCoolerPositionE as P,
                };
                let level = match range(*level, 0, 3, "level")? {
                    0 => L::HvacSeatCoolerLevelOff,
                    1 => L::HvacSeatCoolerLevelLow,
                    2 => L::HvacSeatCoolerLevelMed,
                    _ => L::HvacSeatCoolerLevelHigh,
                };
                let position = match seat {
                    FrontSeat::FrontLeft => P::HvacSeatCoolerPositionFrontLeft,
                    FrontSeat::FrontRight => P::HvacSeatCoolerPositionFrontRight,
                };
                va(Va::HvacSeatCoolerActions(cs::HvacSeatCoolerActions {
                    hvac_seat_cooler_action: vec![HvacSeatCoolerAction {
                        seat_cooler_level: level as i32,
                        seat_position: position as i32,
                    }],
                }))
            }
            CarCmd::AutoSeatClimate { seat, on } => {
                use cs::auto_seat_climate_action::{AutoSeatPositionE as P, CarSeat};
                let position = match seat {
                    FrontSeat::FrontLeft => P::AutoSeatPositionFrontLeft,
                    FrontSeat::FrontRight => P::AutoSeatPositionFrontRight,
                };
                va(Va::AutoSeatClimateAction(cs::AutoSeatClimateAction {
                    carseat: vec![CarSeat { on: *on, seat_position: position as i32 }],
                }))
            }
            CarCmd::SteeringHeater { on } => {
                va(Va::HvacSteeringWheelHeaterAction(cs::HvacSteeringWheelHeaterAction { power_on: *on }))
            }
            CarCmd::ClimateKeeper { mode } => {
                use cs::hvac_climate_keeper_action::ClimateKeeperActionE as K;
                let k = match mode {
                    KeeperMode::Off => K::ClimateKeeperActionOff,
                    KeeperMode::Keep => K::ClimateKeeperActionOn,
                    KeeperMode::Dog => K::ClimateKeeperActionDog,
                    KeeperMode::Camp => K::ClimateKeeperActionCamp,
                };
                // SPEC-Q80: manual_override is always false.
                va(Va::HvacClimateKeeperAction(cs::HvacClimateKeeperAction {
                    climate_keeper_action: k as i32,
                    manual_override: false,
                }))
            }
            CarCmd::Bioweapon { on } => va(Va::HvacBioweaponModeAction(cs::HvacBioweaponModeAction {
                on: *on,
                manual_override: false,
            })),
            CarCmd::CabinOverheat { on, fan_only } => {
                va(Va::SetCabinOverheatProtectionAction(cs::SetCabinOverheatProtectionAction {
                    on: *on,
                    fan_only: *fan_only,
                }))
            }
            CarCmd::CopTemp { level } => {
                use cs::climate_state::CopActivationTemp as T;
                let t = match level {
                    CopLevel::Low => T::Low,
                    CopLevel::Medium => T::Medium,
                    CopLevel::High => T::High,
                };
                va(Va::SetCopTempAction(cs::SetCopTempAction { cop_activation_temp: t as i32 }))
            }
            CarCmd::Windows { mv } => {
                use cs::vehicle_control_window_action::Action as W;
                let a = match mv {
                    WindowMove::Vent => W::Vent(Void {}),
                    WindowMove::Close => W::Close(Void {}),
                };
                va(Va::VehicleControlWindowAction(cs::VehicleControlWindowAction { action: Some(a) }))
            }
            CarCmd::Sunroof { mv } => {
                use cs::vehicle_control_sunroof_open_close_action::Action as S;
                let a = match mv {
                    SunroofMove::Vent => S::Vent(Void {}),
                    SunroofMove::Open => S::Open(Void {}),
                    SunroofMove::Close => S::Close(Void {}),
                };
                va(Va::VehicleControlSunroofOpenCloseAction(cs::VehicleControlSunroofOpenCloseAction {
                    sunroof_level: None,
                    action: Some(a),
                }))
            }
            CarCmd::Sentry { on } => actions::set_sentry_mode(*on),
            CarCmd::Honk => va(Va::VehicleControlHonkHornAction(cs::VehicleControlHonkHornAction {})),
            CarCmd::Flash => va(Va::VehicleControlFlashLightsAction(cs::VehicleControlFlashLightsAction {})),
            CarCmd::Homelink { lat, lon } => {
                if !lat.is_finite() || !(-90.0..=90.0).contains(lat) {
                    return Err(BuildError::Range("lat"));
                }
                if !lon.is_finite() || !(-180.0..=180.0).contains(lon) {
                    return Err(BuildError::Range("lon"));
                }
                va(Va::VehicleControlTriggerHomelinkAction(cs::VehicleControlTriggerHomelinkAction {
                    location: Some(cs::LatLong { latitude: *lat, longitude: *lon }),
                    token: String::new(),
                }))
            }
            CarCmd::MediaToggle => va(Va::MediaPlayAction(cs::MediaPlayAction {})),
            CarCmd::MediaNext => va(Va::MediaNextTrack(cs::MediaNextTrack {})),
            CarCmd::MediaPrev => va(Va::MediaPreviousTrack(cs::MediaPreviousTrack {})),
            CarCmd::MediaFavNext => va(Va::MediaNextFavorite(cs::MediaNextFavorite {})),
            CarCmd::MediaFavPrev => va(Va::MediaPreviousFavorite(cs::MediaPreviousFavorite {})),
            CarCmd::VolumeAbs { x10 } => {
                use cs::media_update_volume::MediaVolume;
                let v = range(*x10, 0, 110, "abs_x10")?;
                va(Va::MediaUpdateVolume(cs::MediaUpdateVolume {
                    media_volume: Some(MediaVolume::VolumeAbsoluteFloat(f32::from(v) / 10.0)),
                }))
            }
            CarCmd::VolumeDelta { delta } => {
                use cs::media_update_volume::MediaVolume;
                if !matches!(delta, -1 | 1) {
                    return Err(BuildError::Range("delta"));
                }
                va(Va::MediaUpdateVolume(cs::MediaUpdateVolume {
                    media_volume: Some(MediaVolume::VolumeDelta(i32::from(*delta))),
                }))
            }
            CarCmd::GuestMode { on } => va(Va::GuestModeAction(cs::vehicle_state::GuestMode {
                guest_mode_active: *on,
            })),
            CarCmd::KeepAccessory { on } => actions::set_keep_accessory_power(*on),
            CarCmd::LowPower { on } => {
                va(Va::SetLowPowerModeAction(cs::SetLowPowerModeAction { low_power_mode: *on }))
            }
            CarCmd::SpeedLimitSet { mph } => {
                let m = range(*mph, 50, 120, "mph")?;
                va(Va::DrivingSetSpeedLimitAction(cs::DrivingSetSpeedLimitAction { limit_mph: f64::from(m) }))
            }
            CarCmd::SpeedLimit { activate, pin } => va(Va::DrivingSpeedLimitAction(cs::DrivingSpeedLimitAction {
                activate: *activate,
                pin: pin.checked()?.to_string(),
            })),
            // Never VA#79 (the admin clear): it has no builder.
            CarCmd::SpeedLimitClearPin { pin } => {
                va(Va::DrivingClearSpeedLimitPinAction(cs::DrivingClearSpeedLimitPinAction {
                    pin: pin.checked()?.to_string(),
                }))
            }
            CarCmd::Valet { on, pin } => {
                let password = match (on, pin) {
                    (_, Some(p)) => p.checked()?.to_string(),
                    (true, None) => return Err(BuildError::ValetPin),
                    (false, None) => String::new(),
                };
                va(Va::VehicleControlSetValetModeAction(cs::VehicleControlSetValetModeAction { on: *on, password }))
            }
            CarCmd::ValetResetPin => {
                va(Va::VehicleControlResetValetPinAction(cs::VehicleControlResetValetPinAction {}))
            }
            CarCmd::PinToDrive { on, pin } => {
                va(Va::VehicleControlSetPinToDriveAction(cs::VehicleControlSetPinToDriveAction {
                    on: *on,
                    password: pin.checked()?.to_string(),
                }))
            }
            // Never VA#89 (the admin reset): it has no builder.
            CarCmd::PinToDriveReset => {
                va(Va::VehicleControlResetPinToDriveAction(cs::VehicleControlResetPinToDriveAction {}))
            }
            CarCmd::SwUpdateSchedule { offset_s } => {
                let s = range(*offset_s, 0, 86_400, "offset_s")?;
                va(Va::VehicleControlScheduleSoftwareUpdateAction(
                    cs::VehicleControlScheduleSoftwareUpdateAction { offset_sec: s as i32 },
                ))
            }
            CarCmd::SwUpdateCancel => va(Va::VehicleControlCancelSoftwareUpdateAction(
                cs::VehicleControlCancelSoftwareUpdateAction {},
            )),
            CarCmd::SetVehicleName { name } => {
                let checked = sentryusb_carlink::encoding::check_name(&name.0, 20)
                    .map_err(|e| BuildError::Name(e.to_string()))?;
                va(Va::SetVehicleNameAction(cs::SetVehicleNameAction { vehicle_name: checked }))
            }
            CarCmd::KeyRemove { pub65 } => {
                let key = Pub65::new(pub65.as_bytes())?;
                vcsec_unsigned(unsigned_message::SubMessage::WhitelistOperation(vcsec::WhitelistOperation {
                    sub_message: Some(whitelist_operation::SubMessage::RemovePublicKeyFromWhitelist(
                        vcsec::PublicKey { public_key_raw: key.0 },
                    )),
                    metadata_for_key: None,
                }))
            }
            CarCmd::KeyAdd { .. } | CarCmd::KeyTemporary { .. } => return Err(BuildError::TapOnly),
            CarCmd::ChargeScheduleAdd { id, name, days, start, end, one_time, enabled, lat, lon } => {
                sched_common(*id, name, *days, *lat, *lon)?;
                if start.is_none() && end.is_none() {
                    return Err(BuildError::Range("charge schedule start/end"));
                }
                for m in [start, end].into_iter().flatten() {
                    range(*m, 0, 1439, "schedule minutes")?;
                }
                actions::add_charge_schedule(&crate::schedules::ChargeScheduleJson {
                    id: *id,
                    name: name.clone(),
                    days_of_week: i32::from(*days),
                    start_enabled: start.is_some(),
                    start_time: start.map_or(0, i32::from),
                    end_enabled: end.is_some(),
                    end_time: end.map_or(0, i32::from),
                    one_time: *one_time,
                    enabled: *enabled,
                    latitude: *lat,
                    longitude: *lon,
                })
            }
            CarCmd::PrecondScheduleAdd { id, name, days, precondition_time, one_time, enabled, lat, lon } => {
                sched_common(*id, name, *days, *lat, *lon)?;
                range(*precondition_time, 0, 1439, "schedule minutes")?;
                actions::add_precondition_schedule(&crate::schedules::PreconditionScheduleJson {
                    id: *id,
                    name: name.clone(),
                    days_of_week: i32::from(*days),
                    precondition_time: i32::from(*precondition_time),
                    one_time: *one_time,
                    enabled: *enabled,
                    latitude: *lat,
                    longitude: *lon,
                })
            }
            CarCmd::ChargeScheduleRemove { id } => actions::remove_charge_schedule(range(*id, 1, u64::MAX, "schedule id")?),
            CarCmd::PrecondScheduleRemove { id } => {
                actions::remove_precondition_schedule(range(*id, 1, u64::MAX, "schedule id")?)
            }
        })
    }

    /// The key adds' unsigned key-card request (E.3, I.5): the serialized
    /// `ToVCSECMessage` with a `PRESENT_KEY` `SignedMessage` around the
    /// `UnsignedMessage`, written as one frame with no session. The car shows
    /// the request and applies it after a key-card tap. `None` for every other
    /// command (they go through [`CarCmd::build`] and the signed send).
    pub fn tap_request(&self) -> Option<Result<Vec<u8>, BuildError>> {
        let (pub65, role, form, op) = match self {
            CarCmd::KeyAdd { pub65, role, form } => (pub65, *role, *form, None),
            CarCmd::KeyTemporary { pub65, role, form, seconds } => (pub65, *role, *form, Some(*seconds)),
            _ => return None,
        };
        Some((|| {
            let key = Pub65::new(pub65.as_bytes())?;
            let change = |secs: u32| vcsec::PermissionChange {
                key: Some(vcsec::PublicKey { public_key_raw: key.0.clone() }),
                seconds_to_be_active: secs,
                key_role: role.proto() as i32,
            };
            let sub = match op {
                None => whitelist_operation::SubMessage::AddKeyToWhitelistAndAddPermissions(change(0)),
                Some(s) => whitelist_operation::SubMessage::AddImpermanentKey(change(range(s, 60, 604_800, "seconds")?)),
            };
            let unsigned = UnsignedMessage {
                sub_message: Some(unsigned_message::SubMessage::WhitelistOperation(vcsec::WhitelistOperation {
                    sub_message: Some(sub),
                    metadata_for_key: Some(vcsec::KeyMetadata { key_form_factor: form.proto() as i32 }),
                })),
            };
            Ok(vcsec::ToVcsecMessage {
                signed_message: Some(vcsec::SignedMessage {
                    protobuf_message_as_bytes: unsigned.encode_to_vec(),
                    signature_type: vcsec::SignatureType::PresentKey as i32,
                }),
            }
            .encode_to_vec())
        })())
    }

    /// The command can be sent at all: [`CarCmd::build`], or for a key add
    /// [`CarCmd::tap_request`].
    pub fn validate(&self) -> Result<(), BuildError> {
        match self.tap_request() {
            Some(r) => r.map(|_| ()),
            None => self.build().map(|_| ()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::car_server::Action;

    fn pin() -> Pin4 {
        Pin4::new("1234").unwrap()
    }

    fn a_pub() -> Pub65 {
        // The P-256 generator point: on the curve.
        let x = hex::decode("6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296").unwrap();
        let y = hex::decode("4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5").unwrap();
        let mut b = vec![0x04];
        b.extend(x);
        b.extend(y);
        Pub65::new(&b).unwrap()
    }

    /// Every variant, with every enum value it can take and in-range values.
    pub(crate) fn every_cmd() -> Vec<CarCmd> {
        let mut v = vec![
            CarCmd::Wake,
            CarCmd::Lock,
            CarCmd::Unlock,
            CarCmd::AutoSecure,
            CarCmd::RemoteDrive,
            CarCmd::Closure { part: ClosurePart::Frunk, mv: ClosureMove::Open },
            CarCmd::ChargePortOpen,
            CarCmd::ChargePortClose,
            CarCmd::ChargeStart,
            CarCmd::ChargeStop,
            CarCmd::SetChargeLimit { pct: 50 },
            CarCmd::SetChargeLimit { pct: 100 },
            CarCmd::SetChargingAmps { amps: 1 },
            CarCmd::SetChargingAmps { amps: 80 },
            CarCmd::ClimateTemp { driver_dc: 150, passenger_dc: 280 },
            CarCmd::Honk,
            CarCmd::Flash,
            CarCmd::Homelink { lat: 40.5, lon: -105.25 },
            CarCmd::MediaToggle,
            CarCmd::MediaNext,
            CarCmd::MediaPrev,
            CarCmd::MediaFavNext,
            CarCmd::MediaFavPrev,
            CarCmd::VolumeAbs { x10: 0 },
            CarCmd::VolumeAbs { x10: 110 },
            CarCmd::VolumeDelta { delta: -1 },
            CarCmd::VolumeDelta { delta: 1 },
            CarCmd::SpeedLimitSet { mph: 50 },
            CarCmd::SpeedLimitSet { mph: 120 },
            CarCmd::SpeedLimitClearPin { pin: pin() },
            CarCmd::Valet { on: false, pin: None },
            CarCmd::ValetResetPin,
            CarCmd::PinToDriveReset,
            CarCmd::SwUpdateSchedule { offset_s: 0 },
            CarCmd::SwUpdateSchedule { offset_s: 86_400 },
            CarCmd::SwUpdateCancel,
            CarCmd::SetVehicleName { name: VehicleName("Röd Bil".into()) },
            CarCmd::KeyRemove { pub65: a_pub() },
            CarCmd::ChargeScheduleAdd {
                id: 1_765_000_000,
                name: "Home".into(),
                days: 62,
                start: Some(1380),
                end: None,
                one_time: false,
                enabled: true,
                lat: 52.5,
                lon: -13.25,
            },
            CarCmd::ChargeScheduleRemove { id: 1 },
            CarCmd::PrecondScheduleAdd {
                id: 7,
                name: String::new(),
                days: 0,
                precondition_time: 420,
                one_time: true,
                enabled: false,
                lat: 0.0,
                lon: 0.0,
            },
            CarCmd::PrecondScheduleRemove { id: u64::MAX },
        ];
        for part in [ClosurePart::Trunk, ClosurePart::Tonneau] {
            for mv in [ClosureMove::Open, ClosureMove::Close, ClosureMove::Stop] {
                v.push(CarCmd::Closure { part, mv });
            }
        }
        for part in DOORS {
            for mv in [ClosureMove::Open, ClosureMove::Close] {
                v.push(CarCmd::Closure { part, mv });
            }
        }
        for on in [false, true] {
            v.extend([
                CarCmd::Climate { on },
                CarCmd::DefrostMax { on },
                CarCmd::BatteryPrecondition { on },
                CarCmd::SteeringHeater { on },
                CarCmd::Bioweapon { on },
                CarCmd::CabinOverheat { on, fan_only: false },
                CarCmd::CabinOverheat { on, fan_only: true },
                CarCmd::Sentry { on },
                CarCmd::GuestMode { on },
                CarCmd::KeepAccessory { on },
                CarCmd::LowPower { on },
                CarCmd::SpeedLimit { activate: on, pin: pin() },
                CarCmd::Valet { on, pin: Some(pin()) },
                CarCmd::PinToDrive { on, pin: pin() },
            ]);
            for seat in [FrontSeat::FrontLeft, FrontSeat::FrontRight] {
                v.push(CarCmd::AutoSeatClimate { seat, on });
            }
        }
        for level in 0..=3 {
            for seat in HeatSeat::ALL {
                v.push(CarCmd::SeatHeater { seat, level });
            }
            for seat in [FrontSeat::FrontLeft, FrontSeat::FrontRight] {
                v.push(CarCmd::SeatCooler { seat, level });
            }
        }
        for mode in [KeeperMode::Off, KeeperMode::Keep, KeeperMode::Dog, KeeperMode::Camp] {
            v.push(CarCmd::ClimateKeeper { mode });
        }
        for level in [CopLevel::Low, CopLevel::Medium, CopLevel::High] {
            v.push(CarCmd::CopTemp { level });
        }
        for mv in [WindowMove::Vent, WindowMove::Close] {
            v.push(CarCmd::Windows { mv });
        }
        for mv in [SunroofMove::Vent, SunroofMove::Open, SunroofMove::Close] {
            v.push(CarCmd::Sunroof { mv });
        }
        v
    }

    const DOORS: [ClosurePart; 4] = [
        ClosurePart::DriverFrontDoor,
        ClosurePart::PassengerFrontDoor,
        ClosurePart::DriverRearDoor,
        ClosurePart::PassengerRearDoor,
    ];

    fn key_adds() -> Vec<CarCmd> {
        let mut v = Vec::new();
        for role in [AddableRole::Driver, AddableRole::ChargingManager, AddableRole::VehicleMonitor] {
            for form in [KeyForm::IosDevice, KeyForm::AndroidDevice, KeyForm::CloudKey] {
                v.push(CarCmd::KeyAdd { pub65: a_pub(), role, form });
                v.push(CarCmd::KeyTemporary { pub65: a_pub(), role, form, seconds: 60 });
                v.push(CarCmd::KeyTemporary { pub65: a_pub(), role, form, seconds: 604_800 });
            }
        }
        v
    }

    fn info(p: &ActionPayload) -> Va {
        assert_eq!(p.domain, Domain::Infotainment);
        let a = Action::decode(p.inner.as_slice()).unwrap();
        let action::ActionMsg::VehicleAction(v) = a.action_msg.unwrap();
        v.vehicle_action_msg.unwrap()
    }

    fn vcsec_msg(p: &ActionPayload) -> unsigned_message::SubMessage {
        assert_eq!(p.domain, Domain::VehicleSecurity);
        UnsignedMessage::decode(p.inner.as_slice()).unwrap().sub_message.unwrap()
    }

    fn b(c: CarCmd) -> ActionPayload {
        c.build().unwrap()
    }

    #[test]
    fn schedule_commands_build_the_sdk_actions_and_check_their_values() {
        let add = CarCmd::ChargeScheduleAdd {
            id: 9,
            name: "Work".into(),
            days: 1,
            start: None,
            end: Some(60),
            one_time: false,
            enabled: true,
            lat: 1.5,
            lon: 2.5,
        };
        match info(&b(add.clone())) {
            Va::AddChargeScheduleAction(s) => {
                assert_eq!((s.id, s.name.as_str(), s.days_of_week, s.start_enabled, s.end_enabled, s.end_time), (9, "Work", 1, false, true, 60));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(add.domain(), Domain::Infotainment);
        assert_eq!(add.repeat(), Repeat::Safe, "an add with the same id replaces the schedule");
        match info(&b(CarCmd::PrecondScheduleRemove { id: 4 })) {
            Va::RemovePreconditionScheduleAction(r) => assert_eq!(r.id, 4),
            other => panic!("{other:?}"),
        }
        let bad = [
            CarCmd::ChargeScheduleRemove { id: 0 },
            CarCmd::ChargeScheduleAdd { id: 1, name: String::new(), days: 1, start: None, end: None, one_time: false, enabled: true, lat: 0.0, lon: 0.0 },
            CarCmd::PrecondScheduleAdd { id: 1, name: String::new(), days: 128, precondition_time: 1, one_time: false, enabled: true, lat: 0.0, lon: 0.0 },
            CarCmd::PrecondScheduleAdd { id: 1, name: String::new(), days: 1, precondition_time: 1440, one_time: false, enabled: true, lat: 0.0, lon: 0.0 },
            CarCmd::PrecondScheduleAdd { id: 1, name: "a\nb".into(), days: 1, precondition_time: 1, one_time: false, enabled: true, lat: 0.0, lon: 0.0 },
            CarCmd::PrecondScheduleAdd { id: 1, name: String::new(), days: 1, precondition_time: 1, one_time: false, enabled: true, lat: f32::NAN, lon: 0.0 },
        ];
        for c in bad {
            assert!(c.build().is_err(), "{c:?}");
        }
    }

    #[test]
    fn exact_vcsec_bytes() {
        assert_eq!(hex::encode(b(CarCmd::Lock).inner), "1001");
        // A oneof member is written even at 0.
        assert_eq!(hex::encode(b(CarCmd::Unlock).inner), "1000");
        assert_eq!(hex::encode(b(CarCmd::AutoSecure).inner), "101d");
        assert_eq!(hex::encode(b(CarCmd::RemoteDrive).inner), "1014");
        assert_eq!(hex::encode(b(CarCmd::Wake).inner), "101e");
        assert_eq!(
            hex::encode(b(CarCmd::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Open }).inner),
            "22022803"
        );
        assert_eq!(
            hex::encode(b(CarCmd::Closure { part: ClosurePart::Tonneau, mv: ClosureMove::Stop }).inner),
            "22024002"
        );
        assert_eq!(
            hex::encode(b(CarCmd::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Close }).inner),
            "22022804"
        );
        assert_eq!(
            hex::encode(b(CarCmd::Closure { part: ClosurePart::Frunk, mv: ClosureMove::Open }).inner),
            "22023003"
        );
    }

    #[test]
    fn vcsec_commands_decode_to_their_messages() {
        use unsigned_message::SubMessage as U;
        for (c, want) in [
            (CarCmd::Lock, RkeActionE::RkeActionLock),
            (CarCmd::Unlock, RkeActionE::RkeActionUnlock),
            (CarCmd::AutoSecure, RkeActionE::RkeActionAutoSecureVehicle),
            (CarCmd::RemoteDrive, RkeActionE::RkeActionRemoteDrive),
            (CarCmd::Wake, RkeActionE::RkeActionWakeVehicle),
        ] {
            assert_eq!(vcsec_msg(&b(c)), U::RkeAction(want as i32));
        }
        for part in [ClosurePart::Trunk, ClosurePart::Tonneau] {
            for (mv, n) in [(ClosureMove::Open, 3), (ClosureMove::Close, 4), (ClosureMove::Stop, 2)] {
                let U::ClosureMoveRequest(r) = vcsec_msg(&b(CarCmd::Closure { part, mv })) else { panic!() };
                let mut want = ClosureMoveRequest::default();
                match part {
                    ClosurePart::Trunk => want.rear_trunk = n,
                    _ => want.tonneau = n,
                }
                assert_eq!(r, want);
            }
        }
        let U::WhitelistOperation(w) = vcsec_msg(&b(CarCmd::KeyRemove { pub65: a_pub() })) else { panic!() };
        assert_eq!(
            w.sub_message,
            Some(whitelist_operation::SubMessage::RemovePublicKeyFromWhitelist(vcsec::PublicKey {
                public_key_raw: a_pub().as_bytes().to_vec()
            }))
        );
        assert_eq!(w.metadata_for_key, None);
    }

    #[test]
    fn infotainment_commands_decode_to_their_messages() {
        use cs::hvac_seat_heater_actions::hvac_seat_heater_action as sh;
        match info(&b(CarCmd::ClimateTemp { driver_dc: 215, passenger_dc: 190 })) {
            Va::HvacTemperatureAdjustmentAction(t) => {
                assert_eq!((t.driver_temp_celsius, t.passenger_temp_celsius), (21.5, 19.0));
                assert!(matches!(
                    t.level.and_then(|l| l.r#type),
                    Some(cs::hvac_temperature_adjustment_action::temperature::Type::TempMax(_))
                ));
                assert_eq!((t.delta_celsius, t.delta_percent, t.absolute_celsius), (0.0, 0, 0.0));
            }
            o => panic!("{o:?}"),
        }
        match info(&b(CarCmd::SeatHeater { seat: HeatSeat::RearCenter, level: 2 })) {
            Va::HvacSeatHeaterActions(a) => {
                assert_eq!(a.hvac_seat_heater_action.len(), 1);
                let x = a.hvac_seat_heater_action[0];
                assert_eq!(x.seat_heater_level, Some(sh::SeatHeaterLevel::SeatHeaterMed(Void {})));
                assert_eq!(x.seat_position, Some(sh::SeatPosition::CarSeatRearCenter(Void {})));
            }
            o => panic!("{o:?}"),
        }
        match info(&b(CarCmd::SeatHeater { seat: HeatSeat::ThirdRight, level: 0 })) {
            Va::HvacSeatHeaterActions(a) => {
                let x = a.hvac_seat_heater_action[0];
                assert_eq!(x.seat_heater_level, Some(sh::SeatHeaterLevel::SeatHeaterOff(Void {})));
                assert_eq!(x.seat_position, Some(sh::SeatPosition::CarSeatThirdRowRight(Void {})));
            }
            o => panic!("{o:?}"),
        }
        match info(&b(CarCmd::SeatCooler { seat: FrontSeat::FrontRight, level: 0 })) {
            // level 0..3 → Off(1)..High(4); fr → FrontRight(2)
            Va::HvacSeatCoolerActions(a) => {
                assert_eq!((a.hvac_seat_cooler_action[0].seat_cooler_level, a.hvac_seat_cooler_action[0].seat_position), (1, 2))
            }
            o => panic!("{o:?}"),
        }
        match info(&b(CarCmd::SeatCooler { seat: FrontSeat::FrontLeft, level: 3 })) {
            Va::HvacSeatCoolerActions(a) => {
                assert_eq!((a.hvac_seat_cooler_action[0].seat_cooler_level, a.hvac_seat_cooler_action[0].seat_position), (4, 1))
            }
            o => panic!("{o:?}"),
        }
        match info(&b(CarCmd::AutoSeatClimate { seat: FrontSeat::FrontRight, on: true })) {
            Va::AutoSeatClimateAction(a) => {
                assert_eq!(a.carseat.len(), 1);
                assert_eq!((a.carseat[0].on, a.carseat[0].seat_position), (true, 2));
            }
            o => panic!("{o:?}"),
        }
        assert_eq!(
            info(&b(CarCmd::SteeringHeater { on: true })),
            Va::HvacSteeringWheelHeaterAction(cs::HvacSteeringWheelHeaterAction { power_on: true })
        );
        for (mode, n) in [(KeeperMode::Off, 0), (KeeperMode::Keep, 1), (KeeperMode::Dog, 2), (KeeperMode::Camp, 3)] {
            assert_eq!(
                info(&b(CarCmd::ClimateKeeper { mode })),
                Va::HvacClimateKeeperAction(cs::HvacClimateKeeperAction { climate_keeper_action: n, manual_override: false })
            );
        }
        assert_eq!(
            info(&b(CarCmd::Bioweapon { on: true })),
            Va::HvacBioweaponModeAction(cs::HvacBioweaponModeAction { on: true, manual_override: false })
        );
        assert_eq!(
            info(&b(CarCmd::CabinOverheat { on: true, fan_only: true })),
            Va::SetCabinOverheatProtectionAction(cs::SetCabinOverheatProtectionAction { on: true, fan_only: true })
        );
        for (level, n) in [(CopLevel::Low, 1), (CopLevel::Medium, 2), (CopLevel::High, 3)] {
            assert_eq!(
                info(&b(CarCmd::CopTemp { level })),
                Va::SetCopTempAction(cs::SetCopTempAction { cop_activation_temp: n })
            );
        }
        {
            use cs::vehicle_control_window_action::Action as W;
            assert_eq!(
                info(&b(CarCmd::Windows { mv: WindowMove::Vent })),
                Va::VehicleControlWindowAction(cs::VehicleControlWindowAction { action: Some(W::Vent(Void {})) })
            );
            assert_eq!(
                info(&b(CarCmd::Windows { mv: WindowMove::Close })),
                Va::VehicleControlWindowAction(cs::VehicleControlWindowAction { action: Some(W::Close(Void {})) })
            );
        }
        {
            use cs::vehicle_control_sunroof_open_close_action::Action as S;
            for (mv, want) in [
                (SunroofMove::Vent, S::Vent(Void {})),
                (SunroofMove::Open, S::Open(Void {})),
                (SunroofMove::Close, S::Close(Void {})),
            ] {
                assert_eq!(
                    info(&b(CarCmd::Sunroof { mv })),
                    Va::VehicleControlSunroofOpenCloseAction(cs::VehicleControlSunroofOpenCloseAction {
                        sunroof_level: None,
                        action: Some(want)
                    })
                );
            }
        }
        assert_eq!(info(&b(CarCmd::Honk)), Va::VehicleControlHonkHornAction(Default::default()));
        assert_eq!(info(&b(CarCmd::Flash)), Va::VehicleControlFlashLightsAction(Default::default()));
        assert_eq!(
            info(&b(CarCmd::Homelink { lat: 40.5, lon: -105.25 })),
            Va::VehicleControlTriggerHomelinkAction(cs::VehicleControlTriggerHomelinkAction {
                location: Some(cs::LatLong { latitude: 40.5, longitude: -105.25 }),
                token: String::new()
            })
        );
        assert_eq!(info(&b(CarCmd::MediaToggle)), Va::MediaPlayAction(Default::default()));
        assert_eq!(info(&b(CarCmd::MediaNext)), Va::MediaNextTrack(Default::default()));
        assert_eq!(info(&b(CarCmd::MediaPrev)), Va::MediaPreviousTrack(Default::default()));
        assert_eq!(info(&b(CarCmd::MediaFavNext)), Va::MediaNextFavorite(Default::default()));
        assert_eq!(info(&b(CarCmd::MediaFavPrev)), Va::MediaPreviousFavorite(Default::default()));
        {
            use cs::media_update_volume::MediaVolume as V;
            assert_eq!(
                info(&b(CarCmd::VolumeAbs { x10: 55 })),
                Va::MediaUpdateVolume(cs::MediaUpdateVolume { media_volume: Some(V::VolumeAbsoluteFloat(5.5)) })
            );
            assert_eq!(
                info(&b(CarCmd::VolumeDelta { delta: -1 })),
                Va::MediaUpdateVolume(cs::MediaUpdateVolume { media_volume: Some(V::VolumeDelta(-1)) })
            );
        }
        assert_eq!(
            info(&b(CarCmd::GuestMode { on: true })),
            Va::GuestModeAction(cs::vehicle_state::GuestMode { guest_mode_active: true })
        );
        assert_eq!(
            info(&b(CarCmd::KeepAccessory { on: true })),
            Va::SetKeepAccessoryPowerModeAction(cs::SetKeepAccessoryPowerModeAction { keep_accessory_power_mode: true })
        );
        assert_eq!(
            info(&b(CarCmd::LowPower { on: false })),
            Va::SetLowPowerModeAction(cs::SetLowPowerModeAction { low_power_mode: false })
        );
        assert_eq!(
            info(&b(CarCmd::SpeedLimitSet { mph: 65 })),
            Va::DrivingSetSpeedLimitAction(cs::DrivingSetSpeedLimitAction { limit_mph: 65.0 })
        );
        assert_eq!(
            info(&b(CarCmd::SpeedLimit { activate: true, pin: pin() })),
            Va::DrivingSpeedLimitAction(cs::DrivingSpeedLimitAction { activate: true, pin: "1234".into() })
        );
        assert_eq!(
            info(&b(CarCmd::SpeedLimitClearPin { pin: pin() })),
            Va::DrivingClearSpeedLimitPinAction(cs::DrivingClearSpeedLimitPinAction { pin: "1234".into() })
        );
        assert_eq!(
            info(&b(CarCmd::Valet { on: true, pin: Some(pin()) })),
            Va::VehicleControlSetValetModeAction(cs::VehicleControlSetValetModeAction { on: true, password: "1234".into() })
        );
        assert_eq!(
            info(&b(CarCmd::Valet { on: false, pin: None })),
            Va::VehicleControlSetValetModeAction(cs::VehicleControlSetValetModeAction { on: false, password: String::new() })
        );
        assert_eq!(info(&b(CarCmd::ValetResetPin)), Va::VehicleControlResetValetPinAction(Default::default()));
        assert_eq!(
            info(&b(CarCmd::PinToDrive { on: true, pin: pin() })),
            Va::VehicleControlSetPinToDriveAction(cs::VehicleControlSetPinToDriveAction { on: true, password: "1234".into() })
        );
        assert_eq!(info(&b(CarCmd::PinToDriveReset)), Va::VehicleControlResetPinToDriveAction(Default::default()));
        assert_eq!(
            info(&b(CarCmd::SwUpdateSchedule { offset_s: 3600 })),
            Va::VehicleControlScheduleSoftwareUpdateAction(cs::VehicleControlScheduleSoftwareUpdateAction { offset_sec: 3600 })
        );
        assert_eq!(info(&b(CarCmd::SwUpdateCancel)), Va::VehicleControlCancelSoftwareUpdateAction(Default::default()));
        // v1.2: the name is sent exactly as received (no NFC).
        assert_eq!(
            info(&b(CarCmd::SetVehicleName { name: VehicleName("Cafe\u{301}".into()) })),
            Va::SetVehicleNameAction(cs::SetVehicleNameAction { vehicle_name: "Cafe\u{301}".into() })
        );
        assert_eq!(info(&b(CarCmd::Sentry { on: false })), Va::VehicleControlSetSentryModeAction(cs::VehicleControlSetSentryModeAction { on: false }));
        assert_eq!(info(&b(CarCmd::ChargePortOpen)), Va::ChargePortDoorOpen(Default::default()));
        assert_eq!(info(&b(CarCmd::ChargePortClose)), Va::ChargePortDoorClose(Default::default()));
        assert_eq!(
            info(&b(CarCmd::SetChargeLimit { pct: 80 })),
            Va::ChargingSetLimitAction(cs::ChargingSetLimitAction { percent: 80 })
        );
        assert_eq!(
            info(&b(CarCmd::SetChargingAmps { amps: 32 })),
            Va::SetChargingAmpsAction(cs::SetChargingAmpsAction { charging_amps: 32 })
        );
        assert_eq!(
            info(&b(CarCmd::Climate { on: true })),
            Va::HvacAutoAction(cs::HvacAutoAction { power_on: true, manual_override: false })
        );
        assert!(matches!(info(&b(CarCmd::DefrostMax { on: true })), Va::HvacSetPreconditioningMaxAction(a) if a.on && !a.manual_override));
        assert!(matches!(info(&b(CarCmd::BatteryPrecondition { on: true })), Va::ManualPreconditioningAction(_)));
        assert!(matches!(info(&b(CarCmd::ChargeStart)), Va::ChargingStartStopAction(_)));
    }

    #[test]
    fn exact_infotainment_field_numbers() {
        // Action.vehicleAction (12 len) → VehicleAction field n → leaf.
        // honk VA#27: tag (27<<3)|2 = 0xda 0x01, empty.
        assert_eq!(hex::encode(b(CarCmd::Honk).inner), "1203da0100");
        // flash VA#26: 0xd2 0x01.
        assert_eq!(hex::encode(b(CarCmd::Flash).inner), "1203d20100");
        // guest mode VA#65: (65<<3)|2 = 522 = 0x8a 0x04; GuestModeActive field 1 = true.
        assert_eq!(hex::encode(b(CarCmd::GuestMode { on: true }).inner), "12058a04020801");
        // low power VA#130: (130<<3)|2 = 1042 = 0x92 0x08.
        assert_eq!(hex::encode(b(CarCmd::LowPower { on: true }).inner), "120592080208 01".replace(' ', ""));
        // pin-to-drive reset VA#78: (78<<3)|2 = 626 = 0xf2 0x04.
        assert_eq!(hex::encode(b(CarCmd::PinToDriveReset).inner), "1203f20400");
        // speed limit clear pin VA#7: 0x3a, pin field 1 "1234".
        assert_eq!(hex::encode(b(CarCmd::SpeedLimitClearPin { pin: pin() }).inner), "12083a060a0431323334");
    }

    #[test]
    fn no_builder_emits_a_forbidden_message() {
        use unsigned_message::SubMessage as U;
        for c in every_cmd() {
            let p = c.build().unwrap_or_else(|e| panic!("{c:?}: {e}"));
            assert_eq!(p.domain, c.domain(), "{c:?}");
            match p.domain {
                Domain::VehicleSecurity => match vcsec_msg(&p) {
                    U::RkeAction(n) => assert!(matches!(n, 0 | 1 | 20 | 29 | 30), "{c:?}: RKE {n}"),
                    U::ClosureMoveRequest(r) => {
                        let all = [
                            r.front_driver_door,
                            r.front_passenger_door,
                            r.rear_driver_door,
                            r.rear_passenger_door,
                            r.rear_trunk,
                            r.front_trunk,
                            r.charge_port,
                            r.tonneau,
                        ];
                        assert!(!all.contains(&(ClosureMoveTypeE::ClosureMoveTypeMove as i32)), "{c:?}");
                        assert_eq!(all.iter().filter(|m| **m != 0).count(), 1, "{c:?}");
                        // A door is only ever opened or closed (E.3).
                        for d in &all[..4] {
                            assert!(
                                [0, ClosureMoveTypeE::ClosureMoveTypeOpen as i32, ClosureMoveTypeE::ClosureMoveTypeClose as i32]
                                    .contains(d),
                                "{c:?}"
                            );
                        }
                    }
                    U::WhitelistOperation(w) => {
                        assert!(
                            matches!(w.sub_message, Some(whitelist_operation::SubMessage::RemovePublicKeyFromWhitelist(_))),
                            "{c:?}: only key removal"
                        );
                    }
                    U::InformationRequest(_) => panic!("{c:?}"),
                },
                _ => {
                    let m = info(&p);
                    assert!(
                        !matches!(
                            m,
                            Va::EraseUserDataAction(_)
                                | Va::DrivingClearSpeedLimitPinAdminAction(_)
                                | Va::VehicleControlResetPinToDriveAdminAction(_)
                                | Va::GetVehicleData(_)
                        ),
                        "{c:?}"
                    );
                }
            }
            assert_eq!(c.est_ms(), if p.domain == Domain::VehicleSecurity { 3000 } else { 5000 });
        }
        // Roles a key could be added with never include OWNER or FM.
        use crate::proto::keys::Role;
        for r in [AddableRole::Driver, AddableRole::ChargingManager, AddableRole::VehicleMonitor] {
            assert!(!matches!(r.proto(), Role::Owner | Role::Fm | Role::Service | Role::None));
        }
        for bad in [r#""owner""#, r#""fm""#, r#""fleet_manager""#] {
            assert!(serde_json::from_str::<AddableRole>(bad).is_err());
        }
        // Key adds: never a signed frame, only the key-card request.
        for c in key_adds() {
            assert!(matches!(c.build(), Err(BuildError::TapOnly)), "{c:?}");
            assert!(c.validate().is_ok());
            assert_eq!(c.domain(), Domain::VehicleSecurity);
        }
        for c in every_cmd() {
            assert!(c.tap_request().is_none(), "{c:?}");
        }
    }

    #[test]
    fn key_adds_are_unsigned_key_card_requests() {
        use crate::proto::keys::Role;
        use crate::proto::vcsec::{KeyFormFactor, SignatureType, ToVcsecMessage};
        for c in key_adds() {
            let bytes = c.tap_request().unwrap().unwrap();
            let env = ToVcsecMessage::decode(bytes.as_slice()).unwrap();
            let signed = env.signed_message.unwrap();
            assert_eq!(signed.signature_type, SignatureType::PresentKey as i32);
            let um = UnsignedMessage::decode(signed.protobuf_message_as_bytes.as_slice()).unwrap();
            let Some(unsigned_message::SubMessage::WhitelistOperation(op)) = um.sub_message else { panic!() };
            let form = op.metadata_for_key.unwrap().key_form_factor;
            assert!([6, 7, 9].contains(&form), "{c:?}");
            let (pc, secs) = match (&c, op.sub_message.unwrap()) {
                (CarCmd::KeyAdd { form: f, .. }, whitelist_operation::SubMessage::AddKeyToWhitelistAndAddPermissions(pc)) => {
                    assert_eq!(form, f.proto() as i32);
                    (pc, 0)
                }
                (CarCmd::KeyTemporary { seconds, .. }, whitelist_operation::SubMessage::AddImpermanentKey(pc)) => {
                    (pc, *seconds)
                }
                (c, m) => panic!("{c:?}: {m:?}"),
            };
            assert_eq!(pc.seconds_to_be_active, secs);
            assert!(!matches!(Role::try_from(pc.key_role), Ok(Role::Owner | Role::Fm | Role::None | Role::Service)));
            assert_eq!(pc.key.unwrap().public_key_raw, a_pub().as_bytes());
        }
        assert_eq!(KeyFormFactor::IosDevice as i32, 6);
        for s in [59, 604_801] {
            let c = CarCmd::KeyTemporary { pub65: a_pub(), role: AddableRole::Driver, form: KeyForm::CloudKey, seconds: s };
            assert!(c.tap_request().unwrap().is_err(), "{s}");
        }
    }

    #[test]
    fn out_of_range_values_are_build_errors() {
        let bad = [
            CarCmd::SetChargeLimit { pct: 49 },
            CarCmd::SetChargeLimit { pct: 101 },
            CarCmd::SetChargingAmps { amps: 0 },
            CarCmd::SetChargingAmps { amps: 81 },
            CarCmd::ClimateTemp { driver_dc: 149, passenger_dc: 200 },
            CarCmd::ClimateTemp { driver_dc: 200, passenger_dc: 281 },
            CarCmd::SeatHeater { seat: HeatSeat::FrontLeft, level: 4 },
            CarCmd::SeatCooler { seat: FrontSeat::FrontLeft, level: 4 },
            CarCmd::VolumeAbs { x10: 111 },
            CarCmd::VolumeDelta { delta: 0 },
            CarCmd::VolumeDelta { delta: 2 },
            CarCmd::SpeedLimitSet { mph: 49 },
            CarCmd::SpeedLimitSet { mph: 121 },
            CarCmd::SwUpdateSchedule { offset_s: 86_401 },
            CarCmd::Homelink { lat: f32::NAN, lon: 0.0 },
            CarCmd::Homelink { lat: 91.0, lon: 0.0 },
            CarCmd::Homelink { lat: 0.0, lon: -181.0 },
            CarCmd::Valet { on: true, pin: None },
            CarCmd::SetVehicleName { name: VehicleName("x".repeat(21)) },
            CarCmd::SetVehicleName { name: VehicleName(String::new()) },
            CarCmd::SetVehicleName { name: VehicleName("   ".into()) },
            CarCmd::SetVehicleName { name: VehicleName("a\u{202e}b".into()) },
            CarCmd::Closure { part: ClosurePart::Frunk, mv: ClosureMove::Close },
            CarCmd::Closure { part: ClosurePart::Frunk, mv: ClosureMove::Stop },
            CarCmd::Closure { part: ClosurePart::DriverFrontDoor, mv: ClosureMove::Stop },
            CarCmd::Closure { part: ClosurePart::PassengerRearDoor, mv: ClosureMove::Stop },
        ];
        for c in bad {
            assert!(c.build().is_err(), "{c:?}");
        }
        assert!(CarCmd::SetVehicleName { name: VehicleName("x".repeat(20)) }.build().is_ok());
        assert_eq!(Pin4::new("123"), Err(BuildError::Pin));
        assert_eq!(Pin4::new("12a4"), Err(BuildError::Pin));
        assert_eq!(Pin4::new("12345"), Err(BuildError::Pin));
        assert_eq!(Pin4::new("١٢٣٤"), Err(BuildError::Pin));
        let mut off_curve = a_pub().as_bytes().to_vec();
        off_curve[64] ^= 1;
        assert_eq!(Pub65::new(&off_curve), Err(BuildError::Pub));
        assert_eq!(Pub65::new(&a_pub().as_bytes()[..64]), Err(BuildError::Pub));
        let mut compressed = a_pub().as_bytes().to_vec();
        compressed[0] = 0x03;
        assert_eq!(Pub65::new(&compressed), Err(BuildError::Pub));
    }

    #[test]
    fn key_remove_refuses_the_pis_own_key() {
        let c = CarCmd::KeyRemove { pub65: a_pub() };
        assert_eq!(c.check_not_own_key(a_pub().as_bytes()), Err(BuildError::OwnKey));
        assert_eq!(c.check_not_own_key(&[4u8; 65]), Ok(()));
        assert_eq!(CarCmd::Lock.check_not_own_key(a_pub().as_bytes()), Ok(()));
    }

    #[test]
    fn repeat_and_domain_follow_the_verb_map() {
        let once = [
            CarCmd::AutoSecure,
            CarCmd::RemoteDrive,
            CarCmd::Honk,
            CarCmd::Flash,
            CarCmd::Homelink { lat: 0.0, lon: 0.0 },
            CarCmd::MediaToggle,
            CarCmd::MediaNext,
            CarCmd::MediaPrev,
            CarCmd::MediaFavNext,
            CarCmd::MediaFavPrev,
            CarCmd::VolumeDelta { delta: 1 },
            CarCmd::SpeedLimit { activate: true, pin: pin() },
            CarCmd::SpeedLimitClearPin { pin: pin() },
            CarCmd::Valet { on: false, pin: None },
            CarCmd::ValetResetPin,
            CarCmd::PinToDrive { on: true, pin: pin() },
            CarCmd::PinToDriveReset,
            CarCmd::SwUpdateSchedule { offset_s: 0 },
        ];
        // Every powered motion is `once` (I.5, SPEC-Q66); stops and the frunk
        // latch release stay `safe`.
        let motion = |c: &CarCmd| match c {
            CarCmd::Closure { part, mv } => *part != ClosurePart::Frunk && *mv != ClosureMove::Stop,
            CarCmd::Windows { .. } | CarCmd::Sunroof { .. } | CarCmd::ChargePortClose => true,
            _ => false,
        };
        for c in every_cmd().into_iter().chain(key_adds()) {
            let want = motion(&c)
                || matches!(c, CarCmd::KeyAdd { .. } | CarCmd::KeyTemporary { .. })
                || once.iter().any(|o| std::mem::discriminant(o) == std::mem::discriminant(&c));
            assert_eq!(c.repeat() == Repeat::Once, want, "{c:?}");
        }
        assert_eq!(CarCmd::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Stop }.repeat(), Repeat::Safe);
        assert_eq!(CarCmd::Closure { part: ClosurePart::Frunk, mv: ClosureMove::Open }.repeat(), Repeat::Safe);
        assert_eq!(CarCmd::ChargePortOpen.repeat(), Repeat::Safe);
        assert_eq!(CarCmd::VolumeAbs { x10: 1 }.repeat(), Repeat::Safe);
        assert_eq!(CarCmd::KeyRemove { pub65: a_pub() }.domain(), Domain::VehicleSecurity);
        assert_eq!(CarCmd::KeyRemove { pub65: a_pub() }.est_ms(), 3000);
        assert_eq!(CarCmd::ChargePortOpen.est_ms(), 5000);
    }

    #[test]
    fn json_round_trip_and_strictness() {
        for c in every_cmd().into_iter().chain(key_adds()) {
            let j = serde_json::to_string(&c).unwrap();
            let back: CarCmd = serde_json::from_str(&j).unwrap();
            assert_eq!(back, c, "{j}");
        }
        assert_eq!(serde_json::to_string(&CarCmd::Lock).unwrap(), r#"{"c":"lock"}"#);
        assert_eq!(
            serde_json::to_string(&CarCmd::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Stop }).unwrap(),
            r#"{"c":"closure","part":"trunk","mv":"stop"}"#
        );
        for bad in [
            r#"{"c":"closure","part":"trunk","mv":"move"}"#,
            r#"{"c":"closure","part":"door","mv":"open"}"#,
            r#"{"c":"erase_user_data"}"#,
            r#"{"c":"speed_limit","activate":true,"pin":"12a4"}"#,
            r#"{"c":"key_remove","pub65":"04"}"#,
            r#"{"c":"raw","bytes":"1001"}"#,
        ] {
            assert!(serde_json::from_str::<CarCmd>(bad).is_err(), "{bad}");
        }
        for bad in [
            r#"{"c":"lock","extra":1}"#,
            r#"{"c":"honk","pin":"1234"}"#,
            r#"{"c":"valet","on":false,"pin":null}"#,
            r#"[]"#,
        ] {
            assert!(cmd_from_value(serde_json::from_str(bad).unwrap()).is_err(), "{bad}");
        }
        for c in every_cmd() {
            assert_eq!(cmd_from_value(serde_json::to_value(&c).unwrap()).unwrap(), c);
        }
        let dbg = format!("{:?}", CarCmd::SpeedLimit { activate: true, pin: pin() });
        assert!(!dbg.contains("1234"), "{dbg}");
        let dbg = format!("{:?}", CarCmd::SetVehicleName { name: VehicleName("Secret".into()) });
        assert!(!dbg.contains("Secret"), "{dbg}");
    }
}
