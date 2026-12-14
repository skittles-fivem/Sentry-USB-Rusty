//! Typed readings for Sentry Mate car control (docs/car-control-pi-design.md,
//! P3.3 `carlink::read`). They cross the lease line as JSON, so every float the
//! car sends that is not finite becomes `None` (JSON has no NaN).
//!
//! These are the car's values, lightly typed; the P3.2 state keys (`locked`,
//! `doors_open`, …) are computed from them in the API (B2).

use serde::{Deserialize, Serialize};

use crate::proto::car_server::{
    ChargeState, ClimateState, ClosuresState, DriveState, LocationState, MediaState,
    SoftwareUpdateState,
};
use crate::proto::vcsec::VehicleStatus;

/// `vehicleSleepStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sleep {
    Awake,
    Asleep,
    Unknown,
}

/// `vehicleLockState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockState {
    Unlocked,
    Locked,
    InternalLocked,
    SelectiveUnlocked,
    Unknown,
}

impl LockState {
    /// P3.2 `locked`: LOCKED, INTERNAL_LOCKED → true; UNLOCKED, SELECTIVE_UNLOCKED →
    /// false; a value this build does not know → None.
    pub fn locked(self) -> Option<bool> {
        match self {
            LockState::Locked | LockState::InternalLocked => Some(true),
            LockState::Unlocked | LockState::SelectiveUnlocked => Some(false),
            LockState::Unknown => None,
        }
    }
}

/// `ClosureState_E`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosureState {
    Closed,
    Open,
    Ajar,
    Unknown,
    FailedUnlatch,
    Opening,
    Closing,
}

impl ClosureState {
    fn from_i32(v: i32) -> ClosureState {
        match v {
            0 => ClosureState::Closed,
            1 => ClosureState::Open,
            2 => ClosureState::Ajar,
            4 => ClosureState::FailedUnlatch,
            5 => ClosureState::Opening,
            6 => ClosureState::Closing,
            _ => ClosureState::Unknown,
        }
    }
    /// P3.2: CLOSED → false; OPEN, AJAR, OPENING, CLOSING → true; UNKNOWN,
    /// FAILED_UNLATCH → None (SPEC-Q79).
    pub fn open(self) -> Option<bool> {
        match self {
            ClosureState::Closed => Some(false),
            ClosureState::Open | ClosureState::Ajar | ClosureState::Opening | ClosureState::Closing => Some(true),
            ClosureState::Unknown | ClosureState::FailedUnlatch => None,
        }
    }
}

/// BCS `closureStatuses`. Doors are named as the car names them (driver /
/// passenger), not fl/fr (SPEC-Q72).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Closures {
    pub front_driver_door: ClosureState,
    pub front_passenger_door: ClosureState,
    pub rear_driver_door: ClosureState,
    pub rear_passenger_door: ClosureState,
    pub trunk: ClosureState,
    pub frunk: ClosureState,
    pub charge_port: ClosureState,
    pub tonneau: ClosureState,
}

/// One body-controller (VCSEC `VehicleStatus`) reading. Unauthenticated, never
/// wakes the car.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bcs {
    pub sleep: Sleep,
    /// `userPresence`: UNKNOWN → None.
    pub user_present: Option<bool>,
    pub lock: LockState,
    pub closures: Closures,
    pub tonneau_pct: Option<u32>,
}

impl Bcs {
    pub fn from_proto(s: &VehicleStatus) -> Bcs {
        let c = s.closure_statuses.unwrap_or_default();
        let unknown = s.closure_statuses.is_none();
        let st = |v: i32| if unknown { ClosureState::Unknown } else { ClosureState::from_i32(v) };
        Bcs {
            sleep: match s.vehicle_sleep_status {
                1 => Sleep::Awake,
                2 => Sleep::Asleep,
                _ => Sleep::Unknown,
            },
            user_present: match s.user_presence {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            },
            lock: match s.vehicle_lock_state {
                0 => LockState::Unlocked,
                1 => LockState::Locked,
                2 => LockState::InternalLocked,
                3 => LockState::SelectiveUnlocked,
                _ => LockState::Unknown,
            },
            closures: Closures {
                front_driver_door: st(c.front_driver_door),
                front_passenger_door: st(c.front_passenger_door),
                rear_driver_door: st(c.rear_driver_door),
                rear_passenger_door: st(c.rear_passenger_door),
                trunk: st(c.rear_trunk),
                frunk: st(c.front_trunk),
                charge_port: st(c.charge_port),
                tonneau: st(c.tonneau),
            },
            tonneau_pct: s.detailed_closure_status.map(|d| d.tonneau_percent_open),
        }
    }
}

/// GVD.Drive `shift_state`, not collapsed: SNA and Invalid stay apart (E.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShiftFull {
    P,
    R,
    N,
    D,
    #[serde(rename = "SNA")]
    Sna,
    Invalid,
}

impl ShiftFull {
    /// The Park gate's gear type.
    pub fn as_park(self) -> sentryusb_carlink::park::Shift {
        use sentryusb_carlink::park::Shift;
        match self {
            ShiftFull::P => Shift::P,
            ShiftFull::R => Shift::R,
            ShiftFull::N => Shift::N,
            ShiftFull::D => Shift::D,
            ShiftFull::Sna => Shift::Sna,
            ShiftFull::Invalid => Shift::Invalid,
        }
    }
}

/// One GVD.Drive reading for the Park gate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DriveSnap {
    /// None = absent.
    pub shift: Option<ShiftFull>,
    /// E.2 (v1.2): `max(|speed|, |speed_float|)` over the fields present (102,
    /// 106), unrounded (`park::drive_speed`); None only when both are absent. A
    /// NaN or infinite field reads as `f64::MAX` (moving), so the value always
    /// survives the lease's JSON.
    pub speed: Option<f64>,
}

impl DriveSnap {
    pub fn from_proto(d: &DriveState) -> DriveSnap {
        use crate::proto::car_server::drive_state::{OptionalSpeed, OptionalSpeedFloat};
        use crate::proto::car_server::shift_state::Type;
        let shift = d.shift_state.as_ref().and_then(|s| s.r#type).map(|t| match t {
            Type::P(_) => ShiftFull::P,
            Type::R(_) => ShiftFull::R,
            Type::N(_) => ShiftFull::N,
            Type::D(_) => ShiftFull::D,
            Type::Sna(_) => ShiftFull::Sna,
            Type::Invalid(_) => ShiftFull::Invalid,
        });
        let speed = sentryusb_carlink::park::drive_speed(
            d.optional_speed.map(|OptionalSpeed::Speed(v)| i64::from(v)),
            d.optional_speed_float.map(|OptionalSpeedFloat::SpeedFloat(f)| f),
        )
        .map(|s| if s.is_finite() { s } else { f64::MAX });
        DriveSnap { shift, speed }
    }
}

/// `charging_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargingState {
    Unknown,
    Disconnected,
    NoPower,
    Starting,
    Charging,
    Complete,
    Stopped,
    Calibrating,
}

impl ChargingState {
    /// P3.2 `charging`.
    pub fn charging(self) -> Option<bool> {
        match self {
            ChargingState::Starting | ChargingState::Charging => Some(true),
            ChargingState::Unknown => None,
            _ => Some(false),
        }
    }
    /// The car's own spelling (`Disconnected`, `NoPower`, …), the input of
    /// `registry::cable_check` (E.3).
    pub fn as_car_name(self) -> &'static str {
        match self {
            ChargingState::Unknown => "Unknown",
            ChargingState::Disconnected => "Disconnected",
            ChargingState::NoPower => "NoPower",
            ChargingState::Starting => "Starting",
            ChargingState::Charging => "Charging",
            ChargingState::Complete => "Complete",
            ChargingState::Stopped => "Stopped",
            ChargingState::Calibrating => "Calibrating",
        }
    }
    /// E.3: plugged in = NoPower, Starting, Charging, Complete, Stopped,
    /// Calibrating; Disconnected = not plugged; Unknown = None.
    pub fn plugged(self) -> Option<bool> {
        match self {
            ChargingState::Unknown => None,
            ChargingState::Disconnected => Some(false),
            _ => Some(true),
        }
    }
}

/// `charge_port_latch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LatchState {
    Sna,
    Disengaged,
    Engaged,
    Blocking,
}

impl LatchState {
    /// P3.2 `cable_latched`.
    pub fn latched(self) -> Option<bool> {
        match self {
            LatchState::Engaged => Some(true),
            LatchState::Disengaged => Some(false),
            LatchState::Sna | LatchState::Blocking => None,
        }
    }
}

/// `manual_precon_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreconStatus {
    Unknown,
    Idle,
    Heating,
    KeepHot,
}

/// One GVD.Charge reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChargeSnap {
    pub charging_state: Option<ChargingState>,
    pub limit_soc: Option<i32>,
    pub current_request: Option<i32>,
    pub latch: Option<LatchState>,
    pub precon_status: Option<PreconStatus>,
    /// SPEC-Q71, from `charging_state`.
    pub plugged: Option<bool>,
    /// The car's manual battery preconditioning "supported" / "allowed"
    /// flags (absent on older firmware): a `false` is a refusal before any
    /// send (`responses::manual_precon_gate`).
    #[serde(default)]
    pub precon_supported: Option<bool>,
    #[serde(default)]
    pub precon_allowed: Option<bool>,
}

impl ChargeSnap {
    pub fn from_proto(c: &ChargeState) -> ChargeSnap {
        use crate::proto::car_server::charge_port_latch_state::Type as L;
        use crate::proto::car_server::charge_state::{
            ManualPreconStatus as M, OptionalChargeCurrentRequest, OptionalChargeLimitSoc,
            OptionalManualPreconStatus, charging_state::Type as C,
        };
        let charging_state = c.charging_state.as_ref().and_then(|s| s.r#type).map(|t| match t {
            C::Unknown(_) => ChargingState::Unknown,
            C::Disconnected(_) => ChargingState::Disconnected,
            C::NoPower(_) => ChargingState::NoPower,
            C::Starting(_) => ChargingState::Starting,
            C::Charging(_) => ChargingState::Charging,
            C::Complete(_) => ChargingState::Complete,
            C::Stopped(_) => ChargingState::Stopped,
            C::Calibrating(_) => ChargingState::Calibrating,
        });
        ChargeSnap {
            charging_state,
            limit_soc: c.optional_charge_limit_soc.map(|OptionalChargeLimitSoc::ChargeLimitSoc(v)| v),
            current_request: c
                .optional_charge_current_request
                .map(|OptionalChargeCurrentRequest::ChargeCurrentRequest(v)| v),
            latch: c.charge_port_latch.and_then(|l| l.r#type).map(|t| match t {
                L::Sna(_) => LatchState::Sna,
                L::Disengaged(_) => LatchState::Disengaged,
                L::Engaged(_) => LatchState::Engaged,
                L::Blocking(_) => LatchState::Blocking,
            }),
            precon_status: c.optional_manual_precon_status.map(|OptionalManualPreconStatus::ManualPreconStatus(v)| {
                match M::try_from(v) {
                    Ok(M::Idle) => PreconStatus::Idle,
                    Ok(M::Heating) => PreconStatus::Heating,
                    Ok(M::KeepHot) => PreconStatus::KeepHot,
                    _ => PreconStatus::Unknown,
                }
            }),
            plugged: charging_state.and_then(ChargingState::plugged),
            precon_supported: c.optional_manual_precon_supported.map(
                |crate::proto::car_server::charge_state::OptionalManualPreconSupported::ManualPreconSupported(v)| v,
            ),
            precon_allowed: c.optional_manual_precon_allowed.map(
                |crate::proto::car_server::charge_state::OptionalManualPreconAllowed::ManualPreconAllowed(v)| v,
            ),
        }
    }
}

/// `defrost_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefrostState {
    Off,
    Normal,
    Max,
}

/// `climate_keeper_mode` (the car's names: `Party` is the app's Camp).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeeperState {
    Unknown,
    Off,
    On,
    Dog,
    Party,
}

/// `cabin_overheat_protection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopState {
    Off,
    On,
    FanOnly,
}

/// Seat heater levels as the car reports them (0..=3 when sane).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SeatHeaters {
    pub fl: Option<i32>,
    pub fr: Option<i32>,
    pub rl: Option<i32>,
    pub rc: Option<i32>,
    pub rr: Option<i32>,
    pub third_l: Option<i32>,
    pub third_r: Option<i32>,
}

/// One GVD.Climate reading.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClimateSnap {
    pub is_climate_on: Option<bool>,
    pub driver_temp_setting: Option<f32>,
    pub defrost: Option<DefrostState>,
    pub seat_heater: SeatHeaters,
    pub seat_fan_fl: Option<i32>,
    pub seat_fan_fr: Option<i32>,
    pub auto_seat_fl: Option<bool>,
    pub auto_seat_fr: Option<bool>,
    pub steering_wheel_heater: Option<bool>,
    pub bioweapon: Option<bool>,
    pub keeper: Option<KeeperState>,
    pub cop: Option<CopState>,
    /// `Unspecified` → None.
    pub cop_level: Option<crate::carlink::cmd::CopLevel>,
}

fn finite(f: f32) -> Option<f32> {
    f.is_finite().then_some(f)
}

impl ClimateSnap {
    pub fn from_proto(c: &ClimateState) -> ClimateSnap {
        use crate::carlink::cmd::CopLevel;
        use crate::proto::car_server::climate_state::{self as cl, CabinOverheatProtectionE as Cop, CopActivationTemp as T};
        ClimateSnap {
            is_climate_on: c.optional_is_climate_on.map(|cl::OptionalIsClimateOn::IsClimateOn(v)| v),
            driver_temp_setting: c
                .optional_driver_temp_setting
                .and_then(|cl::OptionalDriverTempSetting::DriverTempSetting(v)| finite(v)),
            defrost: c.defrost_mode.and_then(|d| d.r#type).map(|t| match t {
                cl::defrost_mode::Type::Off(_) => DefrostState::Off,
                cl::defrost_mode::Type::Normal(_) => DefrostState::Normal,
                cl::defrost_mode::Type::Max(_) => DefrostState::Max,
            }),
            seat_heater: SeatHeaters {
                fl: c.optional_seat_heater_left.map(|cl::OptionalSeatHeaterLeft::SeatHeaterLeft(v)| v),
                fr: c.optional_seat_heater_right.map(|cl::OptionalSeatHeaterRight::SeatHeaterRight(v)| v),
                rl: c.optional_seat_heater_rear_left.map(|cl::OptionalSeatHeaterRearLeft::SeatHeaterRearLeft(v)| v),
                rc: c
                    .optional_seat_heater_rear_center
                    .map(|cl::OptionalSeatHeaterRearCenter::SeatHeaterRearCenter(v)| v),
                rr: c.optional_seat_heater_rear_right.map(|cl::OptionalSeatHeaterRearRight::SeatHeaterRearRight(v)| v),
                third_l: c
                    .optional_seat_heater_third_row_left
                    .map(|cl::OptionalSeatHeaterThirdRowLeft::SeatHeaterThirdRowLeft(v)| v),
                third_r: c
                    .optional_seat_heater_third_row_right
                    .map(|cl::OptionalSeatHeaterThirdRowRight::SeatHeaterThirdRowRight(v)| v),
            },
            seat_fan_fl: c.optional_seat_fan_front_left.map(|cl::OptionalSeatFanFrontLeft::SeatFanFrontLeft(v)| v),
            seat_fan_fr: c.optional_seat_fan_front_right.map(|cl::OptionalSeatFanFrontRight::SeatFanFrontRight(v)| v),
            auto_seat_fl: c
                .optional_auto_seat_climate_left
                .map(|cl::OptionalAutoSeatClimateLeft::AutoSeatClimateLeft(v)| v),
            auto_seat_fr: c
                .optional_auto_seat_climate_right
                .map(|cl::OptionalAutoSeatClimateRight::AutoSeatClimateRight(v)| v),
            steering_wheel_heater: c
                .optional_steering_wheel_heater
                .map(|cl::OptionalSteeringWheelHeater::SteeringWheelHeater(v)| v),
            bioweapon: c.optional_bioweapon_mode_on.map(|cl::OptionalBioweaponModeOn::BioweaponModeOn(v)| v),
            keeper: c.climate_keeper_mode.and_then(|k| k.r#type).map(|t| match t {
                cl::climate_keeper_mode::Type::Unknown(_) => KeeperState::Unknown,
                cl::climate_keeper_mode::Type::Off(_) => KeeperState::Off,
                cl::climate_keeper_mode::Type::On(_) => KeeperState::On,
                cl::climate_keeper_mode::Type::Dog(_) => KeeperState::Dog,
                cl::climate_keeper_mode::Type::Party(_) => KeeperState::Party,
            }),
            cop: c
                .optional_cabin_overheat_protection
                .and_then(|cl::OptionalCabinOverheatProtection::CabinOverheatProtection(v)| match Cop::try_from(v) {
                    Ok(Cop::CabinOverheatProtectionOff) => Some(CopState::Off),
                    Ok(Cop::CabinOverheatProtectionOn) => Some(CopState::On),
                    Ok(Cop::CabinOverheatProtectionFanOnly) => Some(CopState::FanOnly),
                    Err(_) => None,
                }),
            cop_level: c
                .optional_cop_activation_temperature
                .and_then(|cl::OptionalCopActivationTemperature::CopActivationTemperature(v)| match T::try_from(v) {
                    Ok(T::Low) => Some(CopLevel::Low),
                    Ok(T::Medium) => Some(CopLevel::Medium),
                    Ok(T::High) => Some(CopLevel::High),
                    _ => None,
                }),
        }
    }
}

/// `sentry_mode_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SentryState {
    Off,
    Idle,
    Armed,
    Aware,
    Panic,
    Quiet,
}

/// One GVD.Closures reading (the fields P3.2 uses).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClosuresSnap {
    pub window_driver_front: Option<bool>,
    pub window_passenger_front: Option<bool>,
    pub window_driver_rear: Option<bool>,
    pub window_passenger_rear: Option<bool>,
    pub sun_roof_percent_open: Option<i32>,
    pub sentry: Option<SentryState>,
    pub valet_mode: Option<bool>,
    pub speed_limit_active: Option<bool>,
    pub speed_limit_mph: Option<f32>,
    pub remote_start: Option<bool>,
}

impl ClosuresSnap {
    pub fn from_proto(c: &ClosuresState) -> ClosuresSnap {
        use crate::proto::car_server::closures_state::{self as cl, sentry_mode_state::Type as S};
        use crate::proto::car_server::speed_limit_mode::{OptionalActive, OptionalCurrentLimitMph};
        ClosuresSnap {
            window_driver_front: c
                .optional_window_open_driver_front
                .map(|cl::OptionalWindowOpenDriverFront::WindowOpenDriverFront(v)| v),
            window_passenger_front: c
                .optional_window_open_passenger_front
                .map(|cl::OptionalWindowOpenPassengerFront::WindowOpenPassengerFront(v)| v),
            window_driver_rear: c
                .optional_window_open_driver_rear
                .map(|cl::OptionalWindowOpenDriverRear::WindowOpenDriverRear(v)| v),
            window_passenger_rear: c
                .optional_window_open_passenger_rear
                .map(|cl::OptionalWindowOpenPassengerRear::WindowOpenPassengerRear(v)| v),
            sun_roof_percent_open: c
                .optional_sun_roof_percent_open
                .map(|cl::OptionalSunRoofPercentOpen::SunRoofPercentOpen(v)| v),
            sentry: c.sentry_mode_state.and_then(|s| s.r#type).map(|t| match t {
                S::Off(_) => SentryState::Off,
                S::Idle(_) => SentryState::Idle,
                S::Armed(_) => SentryState::Armed,
                S::Aware(_) => SentryState::Aware,
                S::Panic(_) => SentryState::Panic,
                S::Quiet(_) => SentryState::Quiet,
            }),
            valet_mode: c.optional_valet_mode.map(|cl::OptionalValetMode::ValetMode(v)| v),
            speed_limit_active: c
                .speed_limit_mode
                .and_then(|m| m.optional_active)
                .map(|OptionalActive::Active(v)| v),
            speed_limit_mph: c
                .speed_limit_mode
                .and_then(|m| m.optional_current_limit_mph)
                .and_then(|OptionalCurrentLimitMph::CurrentLimitMph(v)| finite(v)),
            remote_start: c.optional_remote_start.map(|cl::OptionalRemoteStart::RemoteStart(v)| v),
        }
    }
}

/// One GVD.Location reading.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LocationSnap {
    pub lat: Option<f32>,
    pub lon: Option<f32>,
}

impl LocationSnap {
    pub fn from_proto(l: &LocationState) -> LocationSnap {
        use crate::proto::car_server::location_state::{OptionalLatitude, OptionalLongitude};
        LocationSnap {
            lat: l.optional_latitude.and_then(|OptionalLatitude::Latitude(v)| finite(v)),
            lon: l.optional_longitude.and_then(|OptionalLongitude::Longitude(v)| finite(v)),
        }
    }
}

/// One GVD.Media reading.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MediaSnap {
    pub volume: Option<f32>,
}

impl MediaSnap {
    pub fn from_proto(m: &MediaState) -> MediaSnap {
        use crate::proto::car_server::media_state::OptionalAudioVolume;
        MediaSnap { volume: m.optional_audio_volume.and_then(|OptionalAudioVolume::AudioVolume(v)| finite(v)) }
    }
}

/// Software update `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwStatus {
    Unknown,
    Installing,
    Scheduled,
    Available,
    DownloadingWifiWait,
    Downloading,
}

/// One GVD.SoftwareUpdate reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwUpdateSnap {
    pub status: Option<SwStatus>,
}

impl SwUpdateSnap {
    pub fn from_proto(s: &SoftwareUpdateState) -> SwUpdateSnap {
        use crate::proto::car_server::software_update_state::software_update_status::Type as T;
        SwUpdateSnap {
            status: s.status.and_then(|s| s.r#type).map(|t| match t {
                T::Unknown(_) => SwStatus::Unknown,
                T::Installing(_) => SwStatus::Installing,
                T::Scheduled(_) => SwStatus::Scheduled,
                T::Available(_) => SwStatus::Available,
                T::DownloadingWifiWait(_) => SwStatus::DownloadingWifiWait,
                T::Downloading(_) => SwStatus::Downloading,
            }),
        }
    }
}

/// One key on the car's whitelist (VCSEC `WhitelistEntryInfo`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhitelistEntry {
    /// The raw public key (65 bytes for P-256), lowercase hex on the line; empty
    /// when the car did not send it.
    #[serde(with = "hex_bytes")]
    pub pub65: Vec<u8>,
    /// `Keys.Role` (2 = OWNER, 4 = FM).
    pub role: i32,
    pub slot: u32,
}

impl WhitelistEntry {
    /// ROLE_OWNER or ROLE_FM (SPEC-Q75).
    pub fn is_owner_or_fm(&self) -> bool {
        use crate::proto::keys::Role;
        self.role == Role::Owner as i32 || self.role == Role::Fm as i32
    }

    /// A role known not to be an owner key: DRIVER, VEHICLE_MONITOR,
    /// CHARGING_MANAGER or GUEST (SPEC-Q93). NONE (also what a missing
    /// `keyRole` decodes as), SERVICE, OWNER, FM and any number this build
    /// does not know are not.
    pub fn is_removable_role(&self) -> bool {
        use crate::proto::keys::Role;
        [Role::Driver, Role::VehicleMonitor, Role::ChargingManager, Role::Guest].iter().any(|r| self.role == *r as i32)
    }
}

mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(b: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(b))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        hex::decode(s).map_err(serde::de::Error::custom)
    }
}

/// Which GVD sub-state a `read` op asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadWhat {
    Drive,
    Charge,
    Climate,
    Closures,
    Location,
    Media,
    SwUpdate,
    /// The car's charge schedule list (GVD charge schedule state, P4.5).
    ChargeSched,
    /// The car's precondition schedule list (P4.5).
    PrecondSched,
}

/// One GVD reading, tagged by sub-state: `{"drive":{…}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Snap {
    Drive(DriveSnap),
    Charge(ChargeSnap),
    Climate(ClimateSnap),
    Closures(ClosuresSnap),
    Location(LocationSnap),
    Media(MediaSnap),
    SwUpdate(SwUpdateSnap),
    /// Every charge schedule the car lists (hidden ones included), raw.
    ChargeSched(Vec<crate::schedules::ChargeScheduleJson>),
    PrecondSched(Vec<crate::schedules::PreconditionScheduleJson>),
}

impl Snap {
    pub fn what(&self) -> ReadWhat {
        match self {
            Snap::Drive(_) => ReadWhat::Drive,
            Snap::Charge(_) => ReadWhat::Charge,
            Snap::Climate(_) => ReadWhat::Climate,
            Snap::Closures(_) => ReadWhat::Closures,
            Snap::Location(_) => ReadWhat::Location,
            Snap::Media(_) => ReadWhat::Media,
            Snap::SwUpdate(_) => ReadWhat::SwUpdate,
            Snap::ChargeSched(_) => ReadWhat::ChargeSched,
            Snap::PrecondSched(_) => ReadWhat::PrecondSched,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::car_server::{self as cs, Void};
    use crate::proto::vcsec;

    #[test]
    fn bcs_maps_every_field() {
        let s = VehicleStatus {
            closure_statuses: Some(vcsec::ClosureStatuses {
                front_driver_door: 1,
                front_passenger_door: 0,
                rear_driver_door: 2,
                rear_passenger_door: 3,
                rear_trunk: 5,
                front_trunk: 6,
                charge_port: 4,
                tonneau: 0,
            }),
            vehicle_lock_state: 2,
            vehicle_sleep_status: 2,
            user_presence: 1,
            detailed_closure_status: Some(vcsec::DetailedClosureStatus { tonneau_percent_open: 40 }),
        };
        let b = Bcs::from_proto(&s);
        assert_eq!(b.sleep, Sleep::Asleep);
        assert_eq!(b.user_present, Some(false));
        assert_eq!(b.lock.locked(), Some(true));
        assert_eq!(b.closures.front_driver_door.open(), Some(true));
        assert_eq!(b.closures.front_passenger_door.open(), Some(false));
        assert_eq!(b.closures.rear_driver_door.open(), Some(true)); // ajar
        assert_eq!(b.closures.rear_passenger_door.open(), None); // unknown
        assert_eq!(b.closures.trunk.open(), Some(true)); // opening
        assert_eq!(b.closures.frunk.open(), Some(true)); // closing
        assert_eq!(b.closures.charge_port.open(), None); // failed unlatch
        assert_eq!(b.tonneau_pct, Some(40));
        let empty = Bcs::from_proto(&VehicleStatus::default());
        assert_eq!(empty.sleep, Sleep::Unknown);
        assert_eq!(empty.user_present, None);
        assert_eq!(empty.closures.trunk, ClosureState::Unknown, "absent closures are unknown, not closed");
        assert_eq!(empty.lock, LockState::Unlocked);
        assert_eq!(LockState::SelectiveUnlocked.locked(), Some(false));
        let j = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<Bcs>(&j).unwrap(), b);
    }

    #[test]
    fn drive_speed_never_reads_zero_when_moving() {
        use cs::drive_state::{OptionalSpeed, OptionalSpeedFloat};
        let mut d = DriveState::default();
        assert_eq!(DriveSnap::from_proto(&d), DriveSnap { shift: None, speed: None });
        d.shift_state = Some(cs::ShiftState { r#type: Some(cs::shift_state::Type::Sna(Void {})) });
        d.optional_speed_float = Some(OptionalSpeedFloat::SpeedFloat(0.25));
        assert_eq!(DriveSnap::from_proto(&d), DriveSnap { shift: Some(ShiftFull::Sna), speed: Some(0.25) });
        d.optional_speed_float = Some(OptionalSpeedFloat::SpeedFloat(-2.5));
        assert_eq!(DriveSnap::from_proto(&d).speed, Some(2.5));
        d.optional_speed_float = Some(OptionalSpeedFloat::SpeedFloat(0.0));
        assert_eq!(DriveSnap::from_proto(&d).speed, Some(0.0));
        d.optional_speed_float = Some(OptionalSpeedFloat::SpeedFloat(f32::NAN));
        assert_eq!(DriveSnap::from_proto(&d).speed, Some(f64::MAX));
        // v1.2 (E.2): the larger of the two fields, so `speed 0` with
        // `speed_float 0.4` is moving.
        d.optional_speed = Some(OptionalSpeed::Speed(0));
        d.optional_speed_float = Some(OptionalSpeedFloat::SpeedFloat(0.5));
        assert_eq!(DriveSnap::from_proto(&d).speed, Some(0.5));
        d.optional_speed = Some(OptionalSpeed::Speed(7));
        assert_eq!(DriveSnap::from_proto(&d).speed, Some(7.0));
        d.optional_speed_float = Some(OptionalSpeedFloat::SpeedFloat(f32::INFINITY));
        assert_eq!(DriveSnap::from_proto(&d).speed, Some(f64::MAX));
        let j = serde_json::to_string(&DriveSnap::from_proto(&d)).unwrap();
        assert_eq!(serde_json::from_str::<DriveSnap>(&j).unwrap().speed, Some(f64::MAX));
        d.shift_state = Some(cs::ShiftState { r#type: None });
        assert_eq!(DriveSnap::from_proto(&d).shift, None);
        d.shift_state = Some(cs::ShiftState { r#type: Some(cs::shift_state::Type::Invalid(Void {})) });
        assert_eq!(DriveSnap::from_proto(&d).shift, Some(ShiftFull::Invalid));
        assert_eq!(ShiftFull::Sna.as_park(), sentryusb_carlink::park::Shift::Sna);
        assert_eq!(serde_json::to_string(&ShiftFull::Sna).unwrap(), r#""SNA""#);
    }

    #[test]
    fn charge_plugged_and_latch() {
        use cs::charge_state::{ChargingState as Cs, charging_state::Type as T};
        let mut c = ChargeState::default();
        assert_eq!(ChargeSnap::from_proto(&c).plugged, None);
        for (t, plugged) in [
            (T::Disconnected(Void {}), Some(false)),
            (T::NoPower(Void {}), Some(true)),
            (T::Charging(Void {}), Some(true)),
            (T::Complete(Void {}), Some(true)),
            (T::Unknown(Void {}), None),
        ] {
            c.charging_state = Some(Cs { r#type: Some(t) });
            assert_eq!(ChargeSnap::from_proto(&c).plugged, plugged, "{t:?}");
        }
        c.charge_port_latch = Some(cs::ChargePortLatchState { r#type: Some(cs::charge_port_latch_state::Type::Engaged(Void {})) });
        assert_eq!(ChargeSnap::from_proto(&c).latch.and_then(LatchState::latched), Some(true));
        assert_eq!(ChargingState::Starting.charging(), Some(true));
        // E.3 cable check on the car's spelling.
        assert_eq!(sentryusb_carlink::registry::cable_check("charge-port-open", Some(ChargingState::Disconnected.as_car_name())), None);
        for st in [ChargingState::NoPower, ChargingState::Charging, ChargingState::Complete, ChargingState::Unknown] {
            assert_eq!(sentryusb_carlink::registry::cable_check("charge-port-open", Some(st.as_car_name())), Some("precondition"));
        }
        assert_eq!(sentryusb_carlink::registry::cable_check("charge-cable-unlatch", Some(ChargingState::Stopped.as_car_name())), None);
        assert_eq!(ChargingState::Stopped.charging(), Some(false));
    }

    #[test]
    fn non_finite_floats_never_reach_json() {
        let l = LocationState {
            optional_latitude: Some(cs::location_state::OptionalLatitude::Latitude(f32::INFINITY)),
            optional_longitude: Some(cs::location_state::OptionalLongitude::Longitude(-105.0)),
            ..Default::default()
        };
        let s = LocationSnap::from_proto(&l);
        assert_eq!(s, LocationSnap { lat: None, lon: Some(-105.0) });
        let m = MediaState {
            optional_audio_volume: Some(cs::media_state::OptionalAudioVolume::AudioVolume(f32::NAN)),
            ..Default::default()
        };
        assert_eq!(MediaSnap::from_proto(&m).volume, None);
        for snap in [Snap::Location(s), Snap::Media(MediaSnap::from_proto(&m))] {
            let j = serde_json::to_string(&snap).unwrap();
            assert_eq!(serde_json::from_str::<Snap>(&j).unwrap(), snap);
        }
        assert_eq!(
            serde_json::to_string(&Snap::SwUpdate(SwUpdateSnap { status: Some(SwStatus::DownloadingWifiWait) })).unwrap(),
            r#"{"sw_update":{"status":"downloading_wifi_wait"}}"#
        );
    }

    #[test]
    fn whitelist_roles() {
        let e = WhitelistEntry { pub65: vec![4; 65], role: 2, slot: 0 };
        assert!(e.is_owner_or_fm());
        assert!(WhitelistEntry { role: 4, ..e.clone() }.is_owner_or_fm());
        assert!(!WhitelistEntry { role: 3, ..e.clone() }.is_owner_or_fm());
        // SPEC-Q93: an allow list, never "not owner".
        for (role, ok) in [(0, false), (1, false), (2, false), (3, true), (4, false), (5, true), (6, true), (7, false), (8, true), (9, false), (-1, false)] {
            assert_eq!(WhitelistEntry { role, ..e.clone() }.is_removable_role(), ok, "role {role}");
        }
        let j = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<WhitelistEntry>(&j).unwrap(), e);
    }
}
