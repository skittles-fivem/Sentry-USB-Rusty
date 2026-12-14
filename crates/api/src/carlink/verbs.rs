//! The P3.2 verb map, pure: which typed command a verb sends, where its
//! `before`/`after` come from, the state that makes it `already`, and the
//! reads it needs first. Nothing here touches the car.

use sentryusb_carlink::encoding;
use sentryusb_carlink::json::{Obj, Value};
use sentryusb_carlink::registry::{Resolved, Row};
use sentryusb_tesla_ble::carlink::cmd::{
    AddableRole, CarCmd, ClosureMove, ClosurePart, CopLevel, FrontSeat, HeatSeat, KeeperMode, KeyForm, Pin4, Pub65,
    SunroofMove, VehicleName, WindowMove,
};
use sentryusb_tesla_ble::carlink::read::{
    Bcs, ChargeSnap, ClimateSnap, ClosuresSnap, CopState, DefrostState, KeeperState, MediaSnap, PreconStatus,
    SentryState, Sleep, Snap, SwStatus, SwUpdateSnap,
};
use sentryusb_tesla_ble::carlink::read::ReadWhat;

/// Car verbs this build does not run (refused `unknown_verb`, not in the
/// status `verbs`). `key-add` and `key-temporary` have their command and the
/// key-card flow (E.3), but stay off until the flow is verified on a car (E.3
/// notes: Phase 4, behind their own car flags; `key-temporary` stays unbuilt if
/// the car does not take an impermanent add through the tap flow). When they
/// are built, v1.3 (Q104) applies: no answer frame decides the result, only the
/// whitelist does; WAIT, OK and ERROR all lead to polling, and `car_refused` is
/// never their final.
pub(crate) const UNSUPPORTED_THIS_BUILD: &[&str] = &["key-add", "key-temporary"];

/// What the Pi knows about the paired car.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CarFacts {
    pub model_x: bool,
    /// The only car with a powered tonneau.
    pub cybertruck: bool,
}

impl CarFacts {
    /// SPEC-Q77: the VIN's 4th character is the model (`X` = Model X, `C` =
    /// Cybertruck).
    pub(crate) fn from_vin(vin: Option<&str>) -> CarFacts {
        let model = vin.and_then(|v| v.trim().as_bytes().get(3).map(u8::to_ascii_uppercase));
        CarFacts { model_x: model == Some(b'X'), cybertruck: model == Some(b'C') }
    }
}

/// The rows this build answers: the system verbs, every car verb with a
/// typed command (P3.2), and the six S verbs (piece 4: the schedule store,
/// the car-item builders and the tracked warm-up test).
pub(crate) fn supported_this_build(row: &Row, car: &CarFacts) -> bool {
    if row.internal {
        return false;
    }
    if row.is_system() {
        return true;
    }
    !UNSUPPORTED_THIS_BUILD.contains(&row.verb) && (row.verb != "auto-secure" || car.model_x) // SPEC-Q77
}

/// Where `before`/`after` come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Src {
    Bcs,
    Gvd(ReadWhat),
    /// State keys no BLE read carries: always `null` (SPEC-Q79).
    Unreadable,
}

/// A read the command needs before the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pre {
    None,
    /// GVD.Charge, then `registry::cable_check` (E.3): `charge-port-open` only
    /// on `Disconnected`, `charge-cable-unlatch` only on a plugged-in state.
    Cable,
    /// GVD location for `homelink`.
    Location,
    /// The car's key list (E.3 `key-remove`).
    KeyRemove,
}

/// What the executor does after the send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Confirm {
    /// The car's answer to the send is the outcome.
    Reply,
    /// E.3 `key-add`/`key-temporary`: the car waits for a key-card tap; the
    /// whitelist is read every 5 s until the deadline.
    Whitelist,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CmdPlan {
    Ready(CarCmd),
    /// `homelink`: lat/lon from the location pre-read.
    Homelink,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VerbPlan {
    pub cmd: CmdPlan,
    /// None: the verb has no state keys (`{}`).
    pub src: Option<Src>,
    /// The P3.2 target column: `done`/`ok` becomes `already` when `before`
    /// has every one of these values.
    pub target: Obj,
    pub pre: Pre,
}

fn s<'a>(args: &'a Obj, k: &str) -> Result<&'a str, String> {
    args.get_opt(k).and_then(Value::as_str).ok_or_else(|| format!("args.{k}"))
}
fn i(args: &Obj, k: &str) -> Result<i64, String> {
    args.get_opt(k).and_then(Value::as_int).ok_or_else(|| format!("args.{k}"))
}
fn b(args: &Obj, k: &str) -> Result<bool, String> {
    args.get_opt(k).and_then(Value::as_bool).ok_or_else(|| format!("args.{k}"))
}
fn u8_(args: &Obj, k: &str) -> Result<u8, String> {
    u8::try_from(i(args, k)?).map_err(|_| format!("args.{k}"))
}
fn pin(args: &Obj) -> Result<Pin4, String> {
    Pin4::new(s(args, "pin")?).map_err(|e| e.to_string())
}
fn pub65(args: &Obj) -> Result<Pub65, String> {
    let raw = encoding::b64url_decode(s(args, "pub")?).map_err(|_| "args.pub")?;
    Pub65::new(&raw).map_err(|e| e.to_string())
}
fn role_form(args: &Obj) -> Result<(AddableRole, KeyForm), String> {
    let role = AddableRole::parse(s(args, "role")?).ok_or("args.role")?;
    let form = KeyForm::parse(s(args, "form")?).ok_or("args.form")?;
    Ok((role, form))
}

/// The resend class's command-level cross-check: the executor follows
/// `Resolved::resend`; a command whose own class says `once` is never treated
/// as `safe` (whichever is stricter wins).
pub(crate) fn once(r: &Resolved, cmd: &CarCmd) -> bool {
    r.resend == sentryusb_carlink::registry::Resend::Once
        || cmd.repeat() == sentryusb_tesla_ble::carlink::cmd::Repeat::Once
}

/// How a planned verb is confirmed.
pub(crate) fn confirm(cmd: &CarCmd) -> Confirm {
    if cmd.tap_request().is_some() { Confirm::Whitelist } else { Confirm::Reply }
}

fn t(pairs: &[(&str, Value)]) -> Obj {
    let mut o = Obj::new();
    for (k, v) in pairs {
        o.push(k, v.clone());
    }
    o
}

/// The plan for a verb the I.3 checks accepted (args already valid).
pub(crate) fn plan(r: &Resolved, args: &Obj) -> Result<VerbPlan, String> {
    use CarCmd as C;
    use Value::{Bool, Int, Str};
    let verb = r.row.verb;
    let g = |w| Some(Src::Gvd(w));
    let (cmd, src, target, pre) = match verb {
        "wake" => (C::Wake, Some(Src::Bcs), t(&[("asleep", Bool(false))]), Pre::None),
        "lock" => (C::Lock, Some(Src::Bcs), t(&[("locked", Bool(true))]), Pre::None),
        "unlock" => (C::Unlock, Some(Src::Bcs), t(&[("locked", Bool(false))]), Pre::None),
        "auto-secure" => (C::AutoSecure, Some(Src::Bcs), t(&[("locked", Bool(true)), ("doors_open", Int(0))]), Pre::None),
        "remote-start" => (C::RemoteDrive, g(ReadWhat::Closures), Obj::new(), Pre::None),
        "frunk-open" => {
            (C::Closure { part: ClosurePart::Frunk, mv: ClosureMove::Open }, Some(Src::Bcs), t(&[("frunk_open", Bool(true))]), Pre::None)
        }
        "trunk-open" => {
            (C::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Open }, Some(Src::Bcs), t(&[("trunk_open", Bool(true))]), Pre::None)
        }
        "trunk-close" => {
            (C::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Close }, Some(Src::Bcs), t(&[("trunk_open", Bool(false))]), Pre::None)
        }
        "trunk-stop" => (C::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Stop }, Some(Src::Bcs), Obj::new(), Pre::None),
        // E.3 `door-open`/`door-close`: OPEN or CLOSE only, the door named by
        // the car's driver/passenger side. No D.6 target (`doors_open` is the
        // whole mask): `already` comes only from the car.
        "door-open" | "door-close" => {
            let part = ClosurePart::door(s(args, "door")?).ok_or("args.door")?;
            let mv = if verb == "door-open" { ClosureMove::Open } else { ClosureMove::Close };
            (C::Closure { part, mv }, Some(Src::Bcs), Obj::new(), Pre::None)
        }
        "tonneau" => {
            let (mv, target) = match s(args, "action")? {
                "open" => (ClosureMove::Open, t(&[("tonneau_open", Bool(true))])),
                "close" => (ClosureMove::Close, t(&[("tonneau_open", Bool(false))])),
                "stop" => (ClosureMove::Stop, Obj::new()),
                a => return Err(format!("tonneau action {a}")),
            };
            (C::Closure { part: ClosurePart::Tonneau, mv }, Some(Src::Bcs), target, Pre::None)
        }
        // E.3, SPEC answer Q71: the same car message releases a plugged-in
        // cable, so it needs a GVD.Charge read showing `Disconnected` first.
        "charge-port-open" => (C::ChargePortOpen, Some(Src::Bcs), t(&[("charge_port_open", Bool(true))]), Pre::Cable),
        "charge-port-close" => (C::ChargePortClose, Some(Src::Bcs), t(&[("charge_port_open", Bool(false))]), Pre::None),
        // E.3: no dedicated message; the charge port open action releases a
        // latched cable, sent only when the car reports a cable plugged in.
        "charge-cable-unlatch" => (C::ChargePortOpen, g(ReadWhat::Charge), t(&[("cable_latched", Bool(false))]), Pre::Cable),
        "charge-start" => (C::ChargeStart, g(ReadWhat::Charge), t(&[("charging", Bool(true))]), Pre::None),
        "charge-stop" => (C::ChargeStop, g(ReadWhat::Charge), t(&[("charging", Bool(false))]), Pre::None),
        "set-charge-limit" => {
            let pct = u8_(args, "pct")?;
            (C::SetChargeLimit { pct }, g(ReadWhat::Charge), t(&[("limit_pct", Int(pct.into()))]), Pre::None)
        }
        "set-charging-amps" => {
            let amps = u8_(args, "amps")?;
            (C::SetChargingAmps { amps }, g(ReadWhat::Charge), t(&[("amps", Int(amps.into()))]), Pre::None)
        }
        "climate-on" => (C::Climate { on: true }, g(ReadWhat::Climate), t(&[("hvac_on", Bool(true))]), Pre::None),
        "climate-off" => (C::Climate { on: false }, g(ReadWhat::Climate), t(&[("hvac_on", Bool(false))]), Pre::None),
        "climate-set-temp" => {
            let d = i(args, "driver_dc")?;
            let p = args.get_opt("passenger_dc").and_then(Value::as_int).unwrap_or(d);
            let cmd = C::ClimateTemp {
                driver_dc: u16::try_from(d).map_err(|_| "args.driver_dc")?,
                passenger_dc: u16::try_from(p).map_err(|_| "args.passenger_dc")?,
            };
            (cmd, g(ReadWhat::Climate), t(&[("set_dc", Int(d))]), Pre::None)
        }
        "defrost-max" => {
            let on = b(args, "on")?;
            (C::DefrostMax { on }, g(ReadWhat::Climate), t(&[("defrost_on", Bool(on))]), Pre::None)
        }
        "battery-precondition" => {
            let on = b(args, "on")?;
            (C::BatteryPrecondition { on }, g(ReadWhat::Charge), t(&[("precond_on", Bool(on))]), Pre::None)
        }
        "seat-heater" => {
            let seat = HeatSeat::parse(s(args, "seat")?).ok_or("args.seat")?;
            let level = u8_(args, "level")?;
            (C::SeatHeater { seat, level }, g(ReadWhat::Climate), t(&[("seat_level", Int(level.into()))]), Pre::None)
        }
        "seat-cooler" => {
            let seat = FrontSeat::parse(s(args, "seat")?).ok_or("args.seat")?;
            let level = u8_(args, "level")?;
            (C::SeatCooler { seat, level }, g(ReadWhat::Climate), t(&[("seat_cool", Int(level.into()))]), Pre::None)
        }
        "auto-seat-climate" => {
            let seat = FrontSeat::parse(s(args, "seat")?).ok_or("args.seat")?;
            let on = b(args, "on")?;
            (C::AutoSeatClimate { seat, on }, g(ReadWhat::Climate), t(&[("auto_seat", Bool(on))]), Pre::None)
        }
        "steering-heater" => {
            let on = b(args, "on")?;
            (C::SteeringHeater { on }, g(ReadWhat::Climate), t(&[("wheel_heat", Bool(on))]), Pre::None)
        }
        "climate-keeper" => {
            let m = s(args, "mode")?;
            let mode = KeeperMode::parse(m).ok_or("args.mode")?;
            (C::ClimateKeeper { mode }, g(ReadWhat::Climate), t(&[("keeper", Str(m.into()))]), Pre::None)
        }
        "bioweapon-mode" => {
            let on = b(args, "on")?;
            (C::Bioweapon { on }, g(ReadWhat::Climate), t(&[("bioweapon", Bool(on))]), Pre::None)
        }
        "cabin-overheat" => {
            let (on, fan_only) = (b(args, "on")?, b(args, "fan_only")?);
            let cop = match (on, fan_only) {
                (false, _) => "off",
                (true, true) => "fan_only",
                (true, false) => "on",
            };
            (C::CabinOverheat { on, fan_only }, g(ReadWhat::Climate), t(&[("cop", Str(cop.into()))]), Pre::None)
        }
        "cop-temp" => {
            let level = CopLevel::parse(s(args, "level")?).ok_or("args.level")?;
            (C::CopTemp { level }, g(ReadWhat::Climate), t(&[("cop_level", Str(level.as_str().into()))]), Pre::None)
        }
        "windows-vent" => (C::Windows { mv: WindowMove::Vent }, g(ReadWhat::Closures), Obj::new(), Pre::None),
        "windows-close" => (C::Windows { mv: WindowMove::Close }, g(ReadWhat::Closures), t(&[("windows_open", Bool(false))]), Pre::None),
        "sunroof" => {
            let (mv, target) = match s(args, "action")? {
                "vent" => (SunroofMove::Vent, Obj::new()),
                "open" => (SunroofMove::Open, Obj::new()),
                "close" => (SunroofMove::Close, t(&[("sunroof_pct", Int(0))])),
                a => return Err(format!("sunroof action {a}")),
            };
            (C::Sunroof { mv }, g(ReadWhat::Closures), target, Pre::None)
        }
        "sentry-on" => (C::Sentry { on: true }, g(ReadWhat::Closures), t(&[("sentry_on", Bool(true))]), Pre::None),
        "sentry-off" => (C::Sentry { on: false }, g(ReadWhat::Closures), t(&[("sentry_on", Bool(false))]), Pre::None),
        "honk" => (C::Honk, None, Obj::new(), Pre::None),
        "flash" => (C::Flash, None, Obj::new(), Pre::None),
        "homelink" => return Ok(VerbPlan { cmd: CmdPlan::Homelink, src: None, target: Obj::new(), pre: Pre::Location }),
        "media-toggle" => (C::MediaToggle, None, Obj::new(), Pre::None),
        "media-next" => (C::MediaNext, None, Obj::new(), Pre::None),
        "media-prev" => (C::MediaPrev, None, Obj::new(), Pre::None),
        "media-fav-next" => (C::MediaFavNext, None, Obj::new(), Pre::None),
        "media-fav-prev" => (C::MediaFavPrev, None, Obj::new(), Pre::None),
        "volume" => match args.get_opt("abs_x10").and_then(Value::as_int) {
            Some(x) => {
                let x10 = u8::try_from(x).map_err(|_| "args.abs_x10")?;
                (C::VolumeAbs { x10 }, g(ReadWhat::Media), t(&[("volume", Int(x))]), Pre::None)
            }
            None => {
                let delta = i8::try_from(i(args, "delta")?).map_err(|_| "args.delta")?;
                (C::VolumeDelta { delta }, g(ReadWhat::Media), Obj::new(), Pre::None)
            }
        },
        "guest-mode" => (C::GuestMode { on: b(args, "on")? }, Some(Src::Unreadable), Obj::new(), Pre::None),
        "keep-accessory" => (C::KeepAccessory { on: b(args, "on")? }, Some(Src::Unreadable), Obj::new(), Pre::None),
        "low-power-mode" => (C::LowPower { on: b(args, "on")? }, Some(Src::Unreadable), Obj::new(), Pre::None),
        "speed-limit-set" => {
            let mph = u8_(args, "mph")?;
            (C::SpeedLimitSet { mph }, g(ReadWhat::Closures), t(&[("limit_mph", Int(mph.into()))]), Pre::None)
        }
        "speed-limit-activate" => {
            (C::SpeedLimit { activate: true, pin: pin(args)? }, g(ReadWhat::Closures), t(&[("limit_on", Bool(true))]), Pre::None)
        }
        "speed-limit-deactivate" => {
            (C::SpeedLimit { activate: false, pin: pin(args)? }, g(ReadWhat::Closures), t(&[("limit_on", Bool(false))]), Pre::None)
        }
        "speed-limit-clear-pin" => (C::SpeedLimitClearPin { pin: pin(args)? }, None, Obj::new(), Pre::None),
        "valet-mode" => {
            let on = b(args, "on")?;
            let p = if args.get_opt("pin").is_some() { Some(pin(args)?) } else { None };
            (C::Valet { on, pin: p }, g(ReadWhat::Closures), t(&[("valet_on", Bool(on))]), Pre::None)
        }
        "valet-reset-pin" => (C::ValetResetPin, None, Obj::new(), Pre::None),
        "pin-to-drive" => {
            (C::PinToDrive { on: b(args, "on")?, pin: pin(args)? }, Some(Src::Unreadable), Obj::new(), Pre::None)
        }
        "pin-to-drive-reset" => (C::PinToDriveReset, Some(Src::Unreadable), Obj::new(), Pre::None),
        "sw-update-schedule" => {
            let offset_s = u32::try_from(i(args, "offset_s")?).map_err(|_| "args.offset_s")?;
            (C::SwUpdateSchedule { offset_s }, g(ReadWhat::SwUpdate), Obj::new(), Pre::None)
        }
        "sw-update-cancel" => (C::SwUpdateCancel, g(ReadWhat::SwUpdate), Obj::new(), Pre::None),
        "set-vehicle-name" => (C::SetVehicleName { name: VehicleName(s(args, "name")?.to_string()) }, None, Obj::new(), Pre::None),
        "key-remove" => (C::KeyRemove { pub65: pub65(args)? }, None, Obj::new(), Pre::KeyRemove),
        "key-add" => {
            let (role, form) = role_form(args)?;
            (C::KeyAdd { pub65: pub65(args)?, role, form }, None, Obj::new(), Pre::None)
        }
        "key-temporary" => {
            let (role, form) = role_form(args)?;
            let seconds = u32::try_from(i(args, "seconds")?).map_err(|_| "args.seconds")?;
            (C::KeyTemporary { pub65: pub65(args)?, role, form, seconds }, None, Obj::new(), Pre::None)
        }
        v => return Err(format!("{v} has no command in this build")),
    };
    // The row's state keys decide whether there is a src at all.
    let src = if r.row.state_keys.is_empty() { None } else { src };
    Ok(VerbPlan { cmd: CmdPlan::Ready(cmd), src, target, pre })
}

/// One reading a state is computed from.
pub(crate) enum Reading<'a> {
    Bcs(&'a Bcs),
    Snap(&'a Snap),
    /// The read failed or was not made: every key is `null`.
    None,
}

fn ob(v: Option<bool>) -> Value {
    v.map_or(Value::Null, Value::Bool)
}
fn oi(v: Option<i64>) -> Value {
    v.map_or(Value::Null, Value::Int)
}
fn os(v: Option<&str>) -> Value {
    v.map_or(Value::Null, |s| Value::Str(s.into()))
}

/// round(x × 10) when finite and within 0..=max.
fn tenths(x: Option<f32>, max: i64) -> Option<i64> {
    let v = (f64::from(x?) * 10.0).round();
    (v.is_finite() && v >= 0.0 && v <= max as f64).then_some(v as i64)
}

fn bcs_value(k: &str, b: &Bcs) -> Value {
    let c = &b.closures;
    match k {
        "asleep" => match b.sleep {
            Sleep::Asleep => Value::Bool(true),
            Sleep::Awake => Value::Bool(false),
            Sleep::Unknown => Value::Null,
        },
        "locked" => ob(b.lock.locked()),
        "frunk_open" => ob(c.frunk.open()),
        "trunk_open" => ob(c.trunk.open()),
        "tonneau_open" => ob(c.tonneau.open()),
        "charge_port_open" => ob(c.charge_port.open()),
        // Bits as D.7: 0 driver front, 1 passenger front, 2 driver rear, 3
        // passenger rear (E.3 door names); null when any door is unknown.
        "doors_open" => {
            let doors = [c.front_driver_door, c.front_passenger_door, c.rear_driver_door, c.rear_passenger_door];
            let mut m = 0i64;
            for (bit, d) in doors.iter().enumerate() {
                match d.open() {
                    None => return Value::Null,
                    Some(true) => m |= 1 << bit,
                    Some(false) => {}
                }
            }
            Value::Int(m)
        }
        _ => Value::Null,
    }
}

fn charge_value(k: &str, c: &ChargeSnap) -> Value {
    match k {
        "cable_latched" => ob(c.latch.and_then(|l| l.latched())),
        "charging" => ob(c.charging_state.and_then(|s| s.charging())),
        "limit_pct" => oi(c.limit_soc.map(i64::from)),
        "amps" => oi(c.current_request.map(i64::from)),
        "precond_on" => ob(match c.precon_status {
            Some(PreconStatus::Heating | PreconStatus::KeepHot) => Some(true),
            Some(PreconStatus::Idle) => Some(false),
            _ => None,
        }),
        _ => Value::Null,
    }
}

fn level(v: Option<i32>) -> Value {
    oi(v.filter(|l| (0..=3).contains(l)).map(i64::from))
}

fn climate_value(k: &str, c: &ClimateSnap, args: &Obj) -> Value {
    let seat = args.get_opt("seat").and_then(Value::as_str).unwrap_or("");
    match k {
        "hvac_on" => ob(c.is_climate_on),
        "bioweapon" => ob(c.bioweapon),
        "wheel_heat" => ob(c.steering_wheel_heater),
        "set_dc" => oi(tenths(c.driver_temp_setting, i64::MAX)),
        // SPEC-Q79: Normal is not Max.
        "defrost_on" => ob(c.defrost.map(|d| d == DefrostState::Max)),
        "seat_level" => level(match seat {
            "fl" => c.seat_heater.fl,
            "fr" => c.seat_heater.fr,
            "rl" => c.seat_heater.rl,
            "rc" => c.seat_heater.rc,
            "rr" => c.seat_heater.rr,
            "3l" => c.seat_heater.third_l,
            "3r" => c.seat_heater.third_r,
            _ => None,
        }),
        "seat_cool" => level(match seat {
            "fl" => c.seat_fan_fl,
            "fr" => c.seat_fan_fr,
            _ => None,
        }),
        "auto_seat" => ob(match seat {
            "fl" => c.auto_seat_fl,
            "fr" => c.auto_seat_fr,
            _ => None,
        }),
        // SPEC-Q79: the car's Party is the app's camp.
        "keeper" => os(c.keeper.and_then(|m| match m {
            KeeperState::Off => Some("off"),
            KeeperState::On => Some("keep"),
            KeeperState::Dog => Some("dog"),
            KeeperState::Party => Some("camp"),
            KeeperState::Unknown => None,
        })),
        "cop" => os(c.cop.map(|x| match x {
            CopState::Off => "off",
            CopState::On => "on",
            CopState::FanOnly => "fan_only",
        })),
        "cop_level" => os(c.cop_level.map(CopLevel::as_str)),
        _ => Value::Null,
    }
}

fn closures_value(k: &str, c: &ClosuresSnap) -> Value {
    match k {
        "drive_enabled" => ob(c.remote_start),
        "windows_open" => {
            let w = [c.window_driver_front, c.window_passenger_front, c.window_driver_rear, c.window_passenger_rear];
            if w.contains(&Some(true)) {
                Value::Bool(true)
            } else if w.iter().all(|x| *x == Some(false)) {
                Value::Bool(false)
            } else {
                Value::Null
            }
        }
        "sunroof_pct" => oi(c.sun_roof_percent_open.map(|p| i64::from(p.clamp(0, 100)))),
        "sentry_on" => ob(c.sentry.map(|s| s != SentryState::Off)),
        "valet_on" => ob(c.valet_mode),
        "limit_on" => ob(c.speed_limit_active),
        "limit_mph" => oi(c
            .speed_limit_mph
            .map(|m| f64::from(m).round())
            .filter(|m| m.is_finite() && (0.0..=200.0).contains(m))
            .map(|m| m as i64)),
        _ => Value::Null,
    }
}

fn media_value(k: &str, m: &MediaSnap) -> Value {
    match k {
        "volume" => oi(tenths(m.volume, 200)),
        _ => Value::Null,
    }
}

fn sw_value(k: &str, s: &SwUpdateSnap) -> Value {
    match k {
        // E.3 "State key values" (v1.3, Q102): `none` only when the read
        // worked and carries no update status; the car's `Unknown` is null.
        "update_state" => os(match s.status {
            None => Some("none"),
            Some(SwStatus::Installing) => Some("installing"),
            Some(SwStatus::Scheduled) => Some("scheduled"),
            Some(SwStatus::Available) => Some("available"),
            Some(SwStatus::DownloadingWifiWait) => Some("wifi_wait"),
            Some(SwStatus::Downloading) => Some("downloading"),
            Some(SwStatus::Unknown) => None,
        }),
        _ => Value::Null,
    }
}

/// The P3.2 value table: `keys` (the row's state keys) from one reading.
pub(crate) fn state(keys: &[&str], reading: &Reading<'_>, args: &Obj) -> Obj {
    let mut o = Obj::new();
    for k in keys {
        let v = match reading {
            Reading::None => Value::Null,
            Reading::Bcs(b) => bcs_value(k, b),
            Reading::Snap(Snap::Charge(c)) => charge_value(k, c),
            Reading::Snap(Snap::Climate(c)) => climate_value(k, c, args),
            Reading::Snap(Snap::Closures(c)) => closures_value(k, c),
            Reading::Snap(Snap::Media(m)) => media_value(k, m),
            Reading::Snap(Snap::SwUpdate(s)) => sw_value(k, s),
            Reading::Snap(_) => Value::Null,
        };
        o.push(k, v);
    }
    o
}

/// The `vehicle.state` keys each reading gives (the seat keys need a seat and
/// are not part of it). Their values are [`state`]'s.
pub(crate) const BCS_KEYS: &[&str] = &["locked", "doors_open", "frunk_open", "trunk_open", "charge_port_open", "tonneau_open"];
pub(crate) fn status_keys(s: &Snap) -> &'static [&'static str] {
    match s {
        Snap::Charge(_) => &["cable_latched", "charging", "limit_pct", "amps", "precond_on"],
        Snap::Climate(_) => &["hvac_on", "defrost_on", "wheel_heat", "bioweapon", "set_dc", "keeper", "cop", "cop_level"],
        Snap::Closures(_) => {
            &["windows_open", "sunroof_pct", "sentry_on", "valet_on", "limit_on", "limit_mph", "drive_enabled"]
        }
        Snap::Media(_) => &["volume"],
        Snap::SwUpdate(_) => &["update_state"],
        _ => &[],
    }
}

/// D.6 "before was the target": every target key present, non-null and equal.
pub(crate) fn at_target(before: &Obj, target: &Obj) -> bool {
    !target.is_empty() && target.iter().all(|(k, v)| before.get_opt(k) == Some(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentryusb_carlink::registry;

    #[test]
    fn every_supported_verb_has_a_command_and_the_rest_are_refused() {
        let x = CarFacts { model_x: true, ..Default::default() };
        let not_x = CarFacts::default();
        for row in registry::wire_verbs() {
            let sup = supported_this_build(row, &x);
            if row.is_system() {
                assert!(sup);
                continue;
            }
            let expect = !UNSUPPORTED_THIS_BUILD.contains(&row.verb);
            assert_eq!(sup, expect, "{}", row.verb);
            // The S verbs are run by the schedule store and `exec`'s S path,
            // not by `plan` (piece 4).
            if sup && row.verb != "homelink" && !row.s_verb() {
                // A sample of args per verb is planned in exec tests; here the
                // no-arg rows must plan with `{}`.
                if row.check_args(&Obj::new()).is_ok() {
                    let r = row.resolve(&Obj::new()).unwrap();
                    plan(&r, &Obj::new()).unwrap_or_else(|e| panic!("{}: {e}", row.verb));
                }
            }
        }
        let auto = registry::rows().iter().find(|r| r.verb == "auto-secure").unwrap();
        assert!(supported_this_build(auto, &x));
        assert!(!supported_this_build(auto, &not_x));
        assert!(CarFacts::from_vin(Some("5YJXCAE20LF000001")).model_x);
        assert!(!CarFacts::from_vin(Some("5YJ3E1EA4JF000001")).model_x);
        assert!(!CarFacts::from_vin(None).model_x);
        assert!(CarFacts::from_vin(Some(" 5yjxcae20lf000001 ")).model_x, "trimmed and upper-cased (E.3)");
        assert_eq!(CarFacts::from_vin(Some("7G2CEHED0RA000001")), CarFacts { model_x: false, cybertruck: true });
        assert!(!CarFacts::from_vin(Some("5YJXCAE20LF000001")).cybertruck, "a C further on is not the model");
    }

    #[test]
    fn target_needs_every_key() {
        let mut before = Obj::new();
        before.push("locked", Value::Bool(true));
        before.push("doors_open", Value::Null);
        let mut tg = Obj::new();
        tg.push("locked", Value::Bool(true));
        assert!(at_target(&before, &tg));
        tg.push("doors_open", Value::Int(0));
        assert!(!at_target(&before, &tg), "a null is not the target");
        assert!(!at_target(&before, &Obj::new()), "no target, never already");
    }
}
