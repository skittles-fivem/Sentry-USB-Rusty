//! E.2, the Park gate on the Pi (authoritative), as a pure decision over the
//! reads the executor supplies. The executor runs it after any wake and right
//! before every BLE action send (and before every retry).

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveRead {
    pub started_ms: u64,
    pub finished_ms: u64,
    /// `None` = absent.
    pub shift: Option<Shift>,
    /// `None` = absent.
    pub speed: Option<i64>,
}

/// One read attempt: not made yet, failed, or done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read<T> {
    NotRead,
    Failed,
    Ok(T),
}

/// What the gate sees at one send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateInput {
    /// When `accepted` was sent (the GVD read must start after it).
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
}

impl ParkRefusal {
    pub fn code(self) -> &'static str {
        match self {
            ParkRefusal::NotInPark => "not_in_park",
            ParkRefusal::GearUnknown => "gear_unknown",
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

fn fresh(finished_ms: u64, send_ms: u64) -> bool {
    finished_ms <= send_ms && send_ms - finished_ms <= FRESH_MS
}

/// The E.2 gate for one send of `verb`.
pub fn gate(verb: &Resolved, inp: &GateInput) -> Gate {
    if verb.park_exempt() {
        return Gate::Exempt;
    }
    // Step 1: BCS, at most 2 s old.
    let bcs = match inp.bcs {
        Read::NotRead => return Gate::Need(NeedRead::Bcs),
        // Step 3: a failed read refuses with gear_unknown.
        Read::Failed => return Gate::Refuse(ParkRefusal::GearUnknown),
        Read::Ok(b) if !fresh(b.finished_ms, inp.send_ms) => return Gate::Need(NeedRead::Bcs),
        Read::Ok(b) => b,
    };
    // Step 1 passes only for wake = none verbs (E.2 "Order on the Pi"); any other
    // verb that still sees a sleeping car goes on to the GVD read.
    if bcs.asleep && verb.wake == Wake::None {
        return Gate::PassAsleep;
    }
    // Step 2: GVD.Drive, started after `accepted`, finished ≤ 2 s before the send.
    // SPEC-Q37: "started after" is strict (started_ms > accepted_ms).
    let d = match inp.drive {
        Read::NotRead => return Gate::Need(NeedRead::Drive),
        Read::Failed => return Gate::Refuse(ParkRefusal::GearUnknown),
        Read::Ok(d) if d.started_ms <= inp.accepted_ms || !fresh(d.finished_ms, inp.send_ms) => {
            return Gate::Need(NeedRead::Drive);
        }
        Read::Ok(d) => d,
    };
    match d.shift {
        Some(Shift::P) => Gate::Pass,
        Some(Shift::R | Shift::N | Shift::D) => Gate::Refuse(ParkRefusal::NotInPark),
        Some(Shift::Sna | Shift::Invalid) | None => {
            // SPEC-Q37: an unreported `user_present` is not `false`.
            if d.speed.is_none_or(|s| s == 0) && bcs.user_present == Some(false) {
                Gate::Pass
            } else {
                Gate::Refuse(ParkRefusal::GearUnknown)
            }
        }
    }
}

/// E.2: `remote-start` also needs BCS `locked = true` and `user_present =
/// false`, else `precondition`.
pub fn remote_start_ok(bcs: &BcsRead) -> bool {
    bcs.locked == Some(true) && bcs.user_present == Some(false)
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

    fn drive(shift: Option<Shift>, speed: Option<i64>) -> Read<DriveRead> {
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
        assert_eq!(gate(&lock, &inp(bcs(false, Some(true)), drive(Some(Shift::P), Some(5)))), Gate::Pass);
        assert_eq!(gate(&lock, &inp(bcs(false, Some(false)), drive(Some(Shift::D), Some(0)))), Gate::Refuse(ParkRefusal::NotInPark));
        assert_eq!(gate(&lock, &inp(bcs(false, Some(false)), drive(Some(Shift::Sna), Some(0)))), Gate::Pass);
        assert_eq!(gate(&lock, &inp(bcs(false, Some(false)), drive(None, None))), Gate::Pass);
        assert_eq!(gate(&lock, &inp(bcs(false, Some(false)), drive(Some(Shift::Sna), Some(3)))), Gate::Refuse(ParkRefusal::GearUnknown));
        assert_eq!(gate(&lock, &inp(bcs(false, Some(true)), drive(Some(Shift::Invalid), None))), Gate::Refuse(ParkRefusal::GearUnknown));
        assert_eq!(gate(&lock, &inp(bcs(false, None), drive(None, Some(0)))), Gate::Refuse(ParkRefusal::GearUnknown));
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
        let w = r#"{"base_version":0,"on":true,"below_dc":-50,"stop_dc":50,"how":"battery","start":240,"end":420,"days":127}"#;
        assert_eq!(gate(&verb("warmup-set", w), &inp(bcs(false, Some(true)), drive(Some(Shift::D), Some(80)))), Gate::Exempt);
        assert_eq!(
            gate(&verb("warmup-test-start", "{}"), &inp(bcs(false, Some(true)), drive(Some(Shift::D), Some(80)))),
            Gate::Refuse(ParkRefusal::NotInPark)
        );
    }

    #[test]
    fn remote_start_precondition() {
        let b = BcsRead { finished_ms: 0, asleep: false, user_present: Some(false), locked: Some(true) };
        assert!(remote_start_ok(&b));
        assert!(!remote_start_ok(&BcsRead { locked: Some(false), ..b }));
        assert!(!remote_start_ok(&BcsRead { user_present: None, ..b }));
    }
}
