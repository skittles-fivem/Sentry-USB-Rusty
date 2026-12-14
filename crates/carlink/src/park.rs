//! E.2, the Park gate on the Pi (authoritative), as a pure decision over the
//! reads the executor supplies. The executor runs it after any wake and right
//! before every BLE action send (and before every retry).

use crate::payload::How;
use crate::registry::{Resolved, Wake};

/// How old a gate read may be when the action is sent (E.2 "finished ≤ 2 s
/// before each BLE action send").
pub const FRESH_MS: u64 = 2000;

/// A finished BCS read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BcsRead {
    pub finished_ms: u64,
    /// `vehicleSleepStatus = ASLEEP`.
    pub asleep: bool,
    /// `None` when BCS did not report it.
    pub user_present: Option<bool>,
    /// `None` when BCS did not report it.
    pub locked: Option<bool>,
}

/// GVD.Drive `shift_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shift {
    P,
    R,
    N,
    D,
    Sna,
    Invalid,
}

impl Shift {
    pub fn as_str(self) -> &'static str {
        match self {
            Shift::P => "P",
            Shift::R => "R",
            Shift::N => "N",
            Shift::D => "D",
            Shift::Sna => "SNA",
            Shift::Invalid => "Invalid",
        }
    }
    pub fn parse(s: &str) -> Option<Shift> {
        [Shift::P, Shift::R, Shift::N, Shift::D, Shift::Sna, Shift::Invalid]
            .into_iter()
            .find(|x| x.as_str() == s)
    }
}

/// A finished GVD.Drive read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriveRead {
    pub started_ms: u64,
    pub finished_ms: u64,
    /// `None` = absent, or a value the Pi does not know (treated like `SNA`).
    pub shift: Option<Shift>,
    /// The speed the gate reads (E.2, v1.2): `max(|speed|, |speed_float|)` over
    /// the GVD.Drive fields present (102, 106), unrounded; `None` only when both
    /// are absent. Only exactly 0 is standing still; NaN or infinity is moving.
    pub speed: Option<f64>,
}

/// The E.2 speed from the two GVD.Drive fields: the larger magnitude of those
/// present, never a rounded value (so `speed 0` with `speed_float 0.4` moves).
pub fn drive_speed(speed: Option<i64>, speed_float: Option<f32>) -> Option<f64> {
    let a = speed.map(|s| (s as f64).abs());
    let b = speed_float.map(|f| f64::from(f).abs());
    match (a, b) {
        (None, None) => None,
        // NaN wins (it is "moving"): f64::max would drop it.
        (Some(x), Some(y)) if x.is_nan() || y.is_nan() => Some(f64::NAN),
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, y) => x.or(y),
    }
}

/// One read attempt: not made yet, failed, or done.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Read<T> {
    NotRead,
    Failed,
    Ok(T),
}

/// What the gate sees at one send.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GateInput {
    /// When `accepted` was sent (the GVD read must start after it), on the
    /// monotonic clock like every time here.
    pub accepted_ms: u64,
    /// When the BLE action send would happen.
    pub send_ms: u64,
    pub bcs: Read<BcsRead>,
    pub drive: Read<DriveRead>,
}

/// Which read the executor must make (again) before asking the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedRead {
    Bcs,
    Drive,
}

/// The gate's refusal codes (D.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkRefusal {
    NotInPark,
    GearUnknown,
    /// A media verb while the car sleeps, or `remote-start` not locked with
    /// nobody in the car.
    Precondition,
}

impl ParkRefusal {
    pub fn code(self) -> &'static str {
        match self {
            ParkRefusal::NotInPark => "not_in_park",
            ParkRefusal::GearUnknown => "gear_unknown",
            ParkRefusal::Precondition => "precondition",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Exempt verb (E.2 "Which verbs").
    Exempt,
    /// Step 1: the car is asleep, so parked; the verb stays VCSEC-only.
    PassAsleep,
    /// Step 2: in P, or SNA/Invalid/absent standing still with nobody in it.
    Pass,
    Refuse(ParkRefusal),
    /// A read is missing or too old for this send: read, then ask again.
    Need(NeedRead),
}

impl Gate {
    /// The vector word (`park.json`).
    pub fn word(self) -> &'static str {
        match self {
            Gate::Exempt => "exempt",
            Gate::PassAsleep => "pass_asleep",
            Gate::Pass => "pass",
            Gate::Refuse(r) => r.code(),
            Gate::Need(NeedRead::Bcs) => "need_bcs",
            Gate::Need(NeedRead::Drive) => "need_drive",
        }
    }
}

/// The BCS values the gate decides on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bcs {
    pub asleep: bool,
    pub user_present: Option<bool>,
    pub locked: Option<bool>,
}

/// The GVD.Drive values the gate decides on.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Drive {
    pub shift: Option<Shift>,
    pub speed: Option<f64>,
}

impl From<BcsRead> for Bcs {
    fn from(b: BcsRead) -> Bcs {
        Bcs { asleep: b.asleep, user_present: b.user_present, locked: b.locked }
    }
}

impl From<DriveRead> for Drive {
    fn from(d: DriveRead) -> Drive {
        Drive { shift: d.shift, speed: d.speed }
    }
}

/// A read's value, or `None` when it was not taken or failed.
fn value<T: Copy, U: From<T>>(r: Read<T>) -> Option<U> {
    match r {
        Read::Ok(v) => Some(U::from(v)),
        Read::NotRead | Read::Failed => None,
    }
}

/// Whether step 1 ends the gate (a sleeping car and a verb that never wakes):
/// no GVD.Drive read is taken.
fn ends_at_step_1(verb: &Resolved, bcs: &Bcs) -> bool {
    bcs.asleep && matches!(verb.wake, Wake::None | Wake::NoneAlreadyIfAsleep | Wake::NoneRefusedIfAsleep)
}

/// The E.2 decision on the values of the reads (`park.json` `park`), with no
/// freshness: `None` is a read not taken or failed (both refuse
/// `gear_unknown`, E.2 step 3). Never answers [`Gate::Need`].
///
/// - exempt verbs (`wake`, system verbs, Pi-only cases) pass with no read;
/// - a media verb (`none_refused_if_asleep`) on a sleeping car: `precondition`;
/// - a sleeping car and a verb that never wakes: pass at step 1 (`sentry-off`
///   included: its "already" answer is the executor's);
/// - else GVD.Drive: P passes, R/N/D refuse `not_in_park`, anything else only
///   standing still (speed absent or exactly 0) with `user_present = false`;
/// - `remote-start` then also needs `locked = true` and `user_present = false`.
pub fn decide(verb: &Resolved, bcs: Option<Bcs>, drive: Option<Drive>) -> Gate {
    if verb.park_exempt() {
        return Gate::Exempt;
    }
    let Some(bcs) = bcs else { return Gate::Refuse(ParkRefusal::GearUnknown) };
    if bcs.asleep && verb.wake == Wake::NoneRefusedIfAsleep {
        return Gate::Refuse(ParkRefusal::Precondition);
    }
    let passed = if ends_at_step_1(verb, &bcs) {
        Gate::PassAsleep
    } else {
        let Some(d) = drive else { return Gate::Refuse(ParkRefusal::GearUnknown) };
        match d.shift {
            Some(Shift::P) => Gate::Pass,
            Some(Shift::R | Shift::N | Shift::D) => return Gate::Refuse(ParkRefusal::NotInPark),
            Some(Shift::Sna | Shift::Invalid) | None => {
                // SPEC-Q37: an unreported `user_present` is not `false`.
                if d.speed.is_none_or(|s| s == 0.0) && bcs.user_present == Some(false) {
                    Gate::Pass
                } else {
                    return Gate::Refuse(ParkRefusal::GearUnknown);
                }
            }
        }
    };
    if verb.row.verb == "remote-start" && !remote_start_ok(&bcs) {
        return Gate::Refuse(ParkRefusal::Precondition);
    }
    passed
}

/// E.2 "Freshness at send" (`park.json` `fresh`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fresh {
    Fresh,
    NeedBcs,
    NeedDrive,
}

impl Fresh {
    pub fn word(self) -> &'static str {
        match self {
            Fresh::Fresh => "ok",
            Fresh::NeedBcs => "need_bcs",
            Fresh::NeedDrive => "need_drive",
        }
    }
}

/// The freshness rule of E.2, every time on the Pi's monotonic clock: each read
/// used finished at most 2000 ms before the send (exactly 2000 passes), and the
/// GVD.Drive read started strictly after `accepted_ms`. `drive` is
/// `(started, finished)`, `None` when the gate needs no GVD.Drive read.
pub fn reads_fresh(accepted_ms: u64, send_ms: u64, bcs_finished_ms: u64, drive: Option<(u64, u64)>) -> Fresh {
    let fresh = |finished: u64| finished.saturating_add(FRESH_MS) >= send_ms;
    if !fresh(bcs_finished_ms) {
        return Fresh::NeedBcs;
    }
    match drive {
        Some((started, finished)) if started <= accepted_ms || !fresh(finished) => Fresh::NeedDrive,
        _ => Fresh::Fresh,
    }
}

/// The E.2 gate for one send of `verb`: [`reads_fresh`] on the reads it needs
/// (a read not taken or stale is [`Gate::Need`]), then [`decide`].
pub fn gate(verb: &Resolved, inp: &GateInput) -> Gate {
    if verb.park_exempt() {
        return Gate::Exempt;
    }
    let bcs = match inp.bcs {
        Read::NotRead => return Gate::Need(NeedRead::Bcs),
        Read::Failed => None,
        Read::Ok(b) => {
            if reads_fresh(inp.accepted_ms, inp.send_ms, b.finished_ms, None) != Fresh::Fresh {
                return Gate::Need(NeedRead::Bcs);
            }
            Some(Bcs::from(b))
        }
    };
    let needs_drive = bcs.is_some_and(|b| !ends_at_step_1(verb, &b));
    if needs_drive {
        match inp.drive {
            Read::NotRead => return Gate::Need(NeedRead::Drive),
            Read::Ok(d) => {
                let finished = inp.bcs_finished().unwrap_or(inp.send_ms);
                if reads_fresh(inp.accepted_ms, inp.send_ms, finished, Some((d.started_ms, d.finished_ms)))
                    != Fresh::Fresh
                {
                    return Gate::Need(NeedRead::Drive);
                }
            }
            Read::Failed => {}
        }
    }
    decide(verb, bcs, value::<DriveRead, Drive>(inp.drive))
}

impl GateInput {
    fn bcs_finished(&self) -> Option<u64> {
        match self.bcs {
            Read::Ok(b) => Some(b.finished_ms),
            _ => None,
        }
    }
}

/// E.2: `remote-start` also needs BCS `locked = true` and `user_present =
/// false`, else `precondition`.
pub fn remote_start_ok(bcs: &Bcs) -> bool {
    bcs.locked == Some(true) && bcs.user_present == Some(false)
}

/// What a stop of heating the Pi itself started does (E.2 "stop rule", v1.3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeatStop {
    /// Send the stop.
    Send,
    /// Send nothing; the heating is recorded as no longer the Pi's own.
    Release,
    /// The gear could not be read: send nothing, keep the heating on record and
    /// try the stop again in 60 s.
    Retry,
    /// The gear still can't be read past the 2-hour cap: send nothing, and the
    /// heating ends as an error (the owner has to check the car).
    GiveUp,
    /// BCS says asleep (Q105): a sleeping car is not heating, so nothing is
    /// sent, the car is not woken, and the heating is recorded as ended.
    Nothing,
}

impl HeatStop {
    pub fn word(self) -> &'static str {
        match self {
            HeatStop::Send => "send",
            HeatStop::Release => "release",
            HeatStop::Retry => "retry",
            HeatStop::GiveUp => "give_up",
            HeatStop::Nothing => "nothing",
        }
    }
}

/// E.2's stop rule for heating the Pi started (warm-up, battery heat), on reads
/// taken for this stop (the stop itself is not gated). A positive BCS ASLEEP
/// read is always `Nothing` (Q105), for every method, whatever an older drive
/// read says. Otherwise `manual` (battery preconditioning only) is always
/// stopped, and `climate` and `max` (cabin climate, defrost) are stopped only
/// when GVD.Drive shows `P`; a good read of anything else (R/N/D, SNA, Invalid,
/// absent) releases them with nothing sent. A failed or missing GVD.Drive read
/// says nothing about the car (v1.3.4): `Retry`, or `GiveUp` once the heating is
/// past its 2-hour cap (`past_cap`, from its real start). A failed or missing BCS
/// read never counts as asleep.
pub fn heat_stop(how: How, bcs: Option<Bcs>, drive: Option<Drive>, past_cap: bool) -> HeatStop {
    if bcs.is_some_and(|b| b.asleep) {
        return HeatStop::Nothing;
    }
    if how == How::Manual {
        return HeatStop::Send;
    }
    match drive {
        Some(d) if d.shift == Some(Shift::P) => HeatStop::Send,
        Some(_) => HeatStop::Release,
        None if past_cap => HeatStop::GiveUp,
        None => HeatStop::Retry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{ParseOptions, parse_object};
    use crate::registry::{Lookup, lookup};

    fn verb(v: &str, args: &str) -> Resolved {
        let Lookup::Row(r) = lookup(v) else { panic!("{v}") };
        r.resolve(&parse_object(args.as_bytes(), &ParseOptions::PAYLOAD).unwrap()).unwrap()
    }

    fn bcs(asleep: bool, up: Option<bool>) -> Read<BcsRead> {
        Read::Ok(BcsRead { finished_ms: 10_000, asleep, user_present: up, locked: Some(true) })
    }

    fn drive(shift: Option<Shift>, speed: Option<f64>) -> Read<DriveRead> {
        Read::Ok(DriveRead { started_ms: 9_500, finished_ms: 9_900, shift, speed })
    }

    fn inp(b: Read<BcsRead>, d: Read<DriveRead>) -> GateInput {
        GateInput { accepted_ms: 9_000, send_ms: 11_000, bcs: b, drive: d }
    }

    #[test]
    fn cases() {
        let lock = verb("lock", "{}");
        let climate = verb("climate-on", "{}");
        assert_eq!(gate(&lock, &inp(bcs(true, None), Read::NotRead)), Gate::PassAsleep);
        assert_eq!(gate(&climate, &inp(bcs(true, None), Read::NotRead)), Gate::Need(NeedRead::Drive));
        assert_eq!(gate(&lock, &inp(bcs(false, Some(true)), drive(Some(Shift::P), Some(5.0)))), Gate::Pass);
        assert_eq!(
            gate(&lock, &inp(bcs(false, Some(false)), drive(Some(Shift::D), Some(0.0)))),
            Gate::Refuse(ParkRefusal::NotInPark)
        );
        assert_eq!(gate(&lock, &inp(bcs(false, Some(false)), drive(Some(Shift::Sna), Some(0.0)))), Gate::Pass);
        assert_eq!(gate(&lock, &inp(bcs(false, Some(false)), drive(None, None))), Gate::Pass);
        assert_eq!(
            gate(&lock, &inp(bcs(false, Some(false)), drive(Some(Shift::Sna), Some(0.4)))),
            Gate::Refuse(ParkRefusal::GearUnknown)
        );
        assert_eq!(
            gate(&lock, &inp(bcs(false, Some(false)), drive(Some(Shift::Sna), Some(f64::NAN)))),
            Gate::Refuse(ParkRefusal::GearUnknown)
        );
        assert_eq!(
            gate(&lock, &inp(bcs(false, Some(true)), drive(Some(Shift::Invalid), None))),
            Gate::Refuse(ParkRefusal::GearUnknown)
        );
        assert_eq!(gate(&lock, &inp(bcs(false, None), drive(None, Some(0.0)))), Gate::Refuse(ParkRefusal::GearUnknown));
        assert_eq!(gate(&lock, &inp(bcs(false, Some(false)), Read::Failed)), Gate::Refuse(ParkRefusal::GearUnknown));
        assert_eq!(gate(&lock, &inp(Read::Failed, drive(Some(Shift::P), None))), Gate::Refuse(ParkRefusal::GearUnknown));
        assert_eq!(gate(&lock, &inp(Read::NotRead, drive(Some(Shift::P), None))), Gate::Need(NeedRead::Bcs));
        // A stale BCS read (more than 2 s before the send).
        let mut i = inp(bcs(false, Some(false)), drive(Some(Shift::P), None));
        i.send_ms = 12_001;
        assert_eq!(gate(&lock, &i), Gate::Need(NeedRead::Bcs));
        // A GVD read that started before `accepted`.
        let mut i = inp(bcs(false, Some(false)), drive(Some(Shift::P), None));
        i.accepted_ms = 9_500;
        assert_eq!(gate(&lock, &i), Gate::Need(NeedRead::Drive));
        // Exempt: wake, system, Pi-only.
        assert_eq!(gate(&verb("wake", "{}"), &inp(Read::Failed, Read::Failed)), Gate::Exempt);
        assert_eq!(gate(&verb("ping", "{}"), &inp(Read::Failed, Read::Failed)), Gate::Exempt);
        let w = r#"{"base_version":0,"on":true,"mode":"range","low_dc":-50,"high_dc":50,"target_dc":156,"how":"manual","start":240,"end":420,"days":127}"#;
        let moving = drive(Some(Shift::D), Some(80.0));
        assert_eq!(gate(&verb("warmup-set", w), &inp(bcs(false, Some(true)), moving)), Gate::Exempt);
        assert_eq!(
            gate(&verb("warmup-test-start", "{}"), &inp(bcs(false, Some(true)), moving)),
            Gate::Refuse(ParkRefusal::NotInPark)
        );
        // Media while asleep; sentry-off while asleep.
        assert_eq!(gate(&verb("media-next", "{}"), &inp(bcs(true, None), Read::NotRead)), Gate::Refuse(ParkRefusal::Precondition));
        assert_eq!(gate(&verb("sentry-off", "{}"), &inp(bcs(true, None), Read::NotRead)), Gate::PassAsleep);
    }

    #[test]
    fn remote_start_precondition() {
        let b = Bcs { asleep: false, user_present: Some(false), locked: Some(true) };
        assert!(remote_start_ok(&b));
        assert!(!remote_start_ok(&Bcs { locked: Some(false), ..b }));
        assert!(!remote_start_ok(&Bcs { user_present: None, ..b }));
        let rs = verb("remote-start", "{}");
        let unlocked = Read::Ok(BcsRead { finished_ms: 10_000, asleep: false, user_present: Some(false), locked: None });
        assert_eq!(gate(&rs, &inp(unlocked, drive(Some(Shift::P), None))), Gate::Refuse(ParkRefusal::Precondition));
    }

    #[test]
    fn speed_is_the_larger_field() {
        assert_eq!(drive_speed(None, None), None);
        assert_eq!(drive_speed(Some(0), Some(0.4)), Some(f64::from(0.4f32)));
        assert_eq!(drive_speed(Some(-3), Some(0.5)), Some(3.0));
        assert_eq!(drive_speed(None, Some(-0.0)), Some(0.0));
        assert!(drive_speed(Some(0), Some(f32::NAN)).is_some_and(f64::is_nan));
    }

    #[test]
    fn heat_stops() {
        let p = Some(Drive { shift: Some(Shift::P), speed: None });
        let d = Some(Drive { shift: Some(Shift::D), speed: Some(30.0) });
        let awake = Some(Bcs::default());
        let asleep = Some(Bcs { asleep: true, ..Bcs::default() });
        for past_cap in [false, true] {
            assert_eq!(heat_stop(How::Manual, None, None, past_cap), HeatStop::Send);
            assert_eq!(heat_stop(How::Climate, awake, p, past_cap), HeatStop::Send);
            assert_eq!(heat_stop(How::Max, awake, d, past_cap), HeatStop::Release);
            assert_eq!(heat_stop(How::Max, asleep, None, past_cap), HeatStop::Nothing);
            assert_eq!(heat_stop(How::Manual, asleep, p, past_cap), HeatStop::Nothing);
            assert_eq!(heat_stop(How::Climate, None, p, past_cap), HeatStop::Send);
        }
        for how in [How::Climate, How::Max] {
            assert_eq!(heat_stop(how, awake, None, false), HeatStop::Retry);
            assert_eq!(heat_stop(how, None, None, true), HeatStop::GiveUp);
        }
    }
}
