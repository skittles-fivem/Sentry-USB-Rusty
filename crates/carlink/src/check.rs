//! The I.3 envelope checks, in exactly the I.3 order, as one function over the
//! raw envelope bytes, the store and the Pi's clock.
//!
//! The caller signs and publishes what [`check`] decides: for a [`Outcome::Refuse`]
//! it first appends the `car_code`/`locked` entry when `locked_slot` is set
//! (B.5), then reserves the `cmd` entry's `n` ([`crate::log::CmdLog::next_n`]),
//! signs the final with that `log_n`, caches it with its entry
//! ([`Store::put_final`]), appends the entry and publishes; for an
//! [`Outcome::Accept`] it caches and publishes `accepted` (within 2 s) and runs
//! the command. At start, before any other append, it runs
//! [`Store::repair_log`]. Everything [`check`] must persist before a signed
//! outcome (`last_seq` and the `received` entry; then car-code use, caps and
//! `idem`) is written and fsynced before it returns; when a write fails,
//! nothing changes in memory either, so a redelivery is checked afresh.

use crate::caps::buckets;
use crate::carcode::{self, CcOutcome};
use crate::encoding::{self, Ulid};
use crate::envelope::{self, EnvelopeError, Topic};
use crate::json::Value;
use crate::payload::{Req, ReqError, ResStatus};
use crate::registry::{Lookup, Resolved, Row, lookup};
use crate::state::{IdState, StateError, Store};

/// I.3/D.3 clock skew allowance.
pub const SKEW_MS: u64 = 5000;

/// The Pi's clock at receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub now_ms: u64,
    /// D.4: `NTPSynchronized=yes` since boot.
    pub synced: bool,
}

/// Runtime state the store does not hold.
#[derive(Clone, Copy)]
pub struct Local<'a> {
    /// The serial executor is running a car command (I.5).
    pub busy: bool,
    /// The schedule-store queue for Pi-only edits is full (depth 8).
    pub sched_queue_full: bool,
    /// Rows this build supports (the status `verbs` list). A closure, so a
    /// build can make a row depend on the paired car (piece 3: `auto-secure`
    /// only on a Model X, SPEC-Q77).
    pub supported: &'a dyn Fn(&Row) -> bool,
}

impl std::fmt::Debug for Local<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Local").field("busy", &self.busy).field("sched_queue_full", &self.sched_queue_full).finish_non_exhaustive()
    }
}

/// Why an envelope was dropped silently (for the local, rate-limited log and
/// the `dropped` log entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason {
    NotPaired,
    Envelope(EnvelopeError),
    WrongCar,
    WrongVin,
    /// A missing or invalid `v`, `car`, `vin_h`, `id` or `seq` (SPEC-Q22).
    Unanswerable,
    /// `seq ≤ last_seq` and the id is not cached.
    OldSeq,
    /// The id was received in this process and has no stored result yet.
    InProgress,
}

impl DropReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            DropReason::NotPaired => "not_paired",
            DropReason::Envelope(EnvelopeError::TooLarge(_)) => "too_large",
            DropReason::Envelope(EnvelopeError::BadSignature) => "bad_signature",
            DropReason::Envelope(EnvelopeError::KidMismatch) => "kid",
            DropReason::Envelope(EnvelopeError::TopicMismatch | EnvelopeError::UnknownTopic) => "topic",
            DropReason::Envelope(EnvelopeError::PayloadJson(_) | EnvelopeError::PayloadVersion) => "payload",
            DropReason::Envelope(_) => "outer",
            DropReason::WrongCar => "wrong_car",
            DropReason::WrongVin => "wrong_vin",
            DropReason::Unanswerable => "unanswerable",
            DropReason::OldSeq => "old_seq",
            DropReason::InProgress => "in_progress",
        }
    }
}

/// What the log entry of a refusal needs (D.8 `cmd`). Only well-formed
/// values are kept, so the entry always fits (SPEC-Q28).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub id: Ulid,
    pub seq: u64,
    /// The signed verb when it is a known name (registry, BLOCK or reserved).
    pub verb: Option<String>,
    /// The signed actor when it matches the D.2 format.
    pub actor: Option<String>,
    /// The slot whose car code was checked (only once the car-code step ran).
    pub cc_slot: Option<String>,
}

/// The signed verb, kept for the log only when it is a known name.
fn log_verb(v: &str) -> Option<String> {
    (v.len() <= 32 && !matches!(lookup(v), Lookup::Unknown)).then(|| v.to_string())
}

/// The signed actor, kept for the log only when well-formed.
fn log_actor(a: &str) -> Option<String> {
    encoding::is_actor(a).then(|| a.to_string())
}

/// An envelope that passed every I.3 check.
#[derive(Debug, Clone)]
pub struct Accepted {
    pub req: Req,
    pub resolved: Resolved,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    /// No reply.
    Drop(DropReason),
    /// Re-publish these cached signed bytes verbatim (D.5). Nothing else.
    // SPEC-Q39: only the latest cached result (D.5), not both (I.3 "result(s)").
    Cached { id: Ulid, envelope: Vec<u8> },
    /// D.3: an id received before a restart with no final: sign and send
    /// `failed`/`internal`, msg [`RESTART_MSG`] (then cache it, with its `cmd`
    /// entry from `head`).
    RestartAnswer { head: Head },
    /// A signed final as the only result (no `accepted`). `locked_slot`: this
    /// refusal's failure locked that car-code slot (B.5: log `car_code`/`locked`).
    Refuse { head: Head, status: ResStatus, code: String, locked_slot: Option<String> },
    Accept(Box<Accepted>),
}

pub const RESTART_MSG: &str = "Pi restarted during the command; it may have happened";

/// The verbs that run while the master switch is off.
// SPEC-Q23: ping, cancel and log-sync are exempt; rotate-key is not.
const MASTER_EXEMPT: &[&str] = &["ping", "cancel", "log-sync"];
/// I.5: run immediately, never `busy`.
const BUSY_EXEMPT: &[&str] = &["cancel", "ping", "log-sync"];
/// Never refused `rate_limited` (still counted): the G.5 kill path.
// SPEC-Q27: refusing `cancel` could only leave the car acting.
const CAP_EXEMPT: &[&str] = &["cancel"];

fn str_field(o: &crate::json::Obj, k: &str) -> Option<String> {
    o.get_opt(k).and_then(Value::as_str).map(str::to_string)
}

/// Run the I.3 checks on one envelope received on `…/<car>/req`.
///
/// Returns `Err` only when the store could not be written; then nothing may be
/// published for this envelope.
pub fn check(bytes: &[u8], store: &mut Store, clock: Clock, local: &Local<'_>) -> Result<Outcome, StateError> {
    let now = clock.now_ms;
    let Some(pairing) = store.pairing().cloned() else { return Ok(Outcome::Drop(DropReason::NotPaired)) };
    let sm_kid = pairing.sm_kid();

    // 1. Size, outer, t, kid, verify_strict; then inner strict parse and v == 1.
    let opened = match envelope::open(bytes, Topic::Req, &sm_kid, &pairing.sm_pub) {
        Ok(o) => o,
        Err(e) => return Ok(Outcome::Drop(DropReason::Envelope(e))),
    };
    let body = &opened.body;

    // 2. car and vin_h match (anything failing so far: silent drop).
    if body.get_opt("car").and_then(Value::as_str) != Some(pairing.car.as_str()) {
        return Ok(Outcome::Drop(DropReason::WrongCar));
    }
    if body.get_opt("vin_h").and_then(Value::as_str) != Some(pairing.vin_h.as_str()) {
        return Ok(Outcome::Drop(DropReason::WrongVin));
    }
    // SPEC-Q22: no answerable id/seq → drop; any other malformed field → bad_args below.
    let (req, malformed) = match Req::from_obj(body) {
        Ok(r) => (Some(r), None),
        Err(ReqError::Drop(_)) => return Ok(Outcome::Drop(DropReason::Unanswerable)),
        Err(ReqError::BadArgs { id, seq, .. }) => (None, Some((id, seq))),
    };
    let (id, seq) = match (&req, malformed) {
        (Some(r), _) => (r.id, r.seq),
        (None, Some(x)) => x,
        (None, None) => return Ok(Outcome::Drop(DropReason::Unanswerable)),
    };

    // 3. id in cache.
    match store.id_state(&id) {
        Some(IdState::Final | IdState::Accepted) => {
            return Ok(match store.cached_latest(&id)? {
                Some(envelope) => Outcome::Cached { id, envelope },
                None => Outcome::Drop(DropReason::InProgress),
            });
        }
        Some(IdState::Orphaned) => {
            let e = store.id_entry(&id);
            let head = Head {
                id,
                seq: e.map_or(seq, |e| e.seq),
                verb: e.and_then(|e| e.verb.clone()),
                actor: e.and_then(|e| e.actor.clone()),
                cc_slot: None,
            };
            return Ok(Outcome::RestartAnswer { head });
        }
        // SPEC-Q30: received in this process, nothing stored yet: drop (the result follows).
        Some(IdState::Received) => return Ok(Outcome::Drop(DropReason::InProgress)),
        None => {}
    }

    // 4. seq ≤ last_seq: drop. Otherwise persist last_seq + received in one fsynced write.
    if seq <= store.last_seq(&sm_kid) {
        return Ok(Outcome::Drop(DropReason::OldSeq));
    }
    let verb = str_field(body, "verb").and_then(|v| log_verb(&v));
    let actor = str_field(body, "actor").and_then(|a| log_actor(&a));
    store.record_received(&sm_kid, id, seq, now, verb.clone(), actor.clone())?;

    // 5. From here every outcome is signed.
    let mut head = Head { id, seq, verb, actor, cc_slot: None };
    let refuse =
        |head: Head, code: &str| Outcome::Refuse { head, status: ResStatus::Refused, code: code.to_string(), locked_slot: None };
    let Some(req) = req else { return Ok(refuse(head, "bad_args")) };

    if !clock.synced {
        return Ok(refuse(head, "clock_unsynced"));
    }
    if req.issued_ms > now.saturating_add(SKEW_MS) {
        return Ok(refuse(head, "clock_skew"));
    }
    if now > req.exec_deadline_ms {
        return Ok(Outcome::Refuse { head, status: ResStatus::Expired, code: "expired".into(), locked_slot: None });
    }
    let row = match lookup(&req.verb) {
        Lookup::Blocked => return Ok(refuse(head, "blocked_verb")),
        Lookup::Reserved | Lookup::Unknown | Lookup::Internal(_) => return Ok(refuse(head, "unknown_verb")),
        Lookup::Row(r) if !(local.supported)(r) => return Ok(refuse(head, "unknown_verb")),
        Lookup::Row(r) => r,
    };
    let span = req.exec_deadline_ms.saturating_sub(req.issued_ms);
    if span == 0 || span > u64::from(row.window_s) * 1000 {
        return Ok(refuse(head, "bad_args"));
    }
    // actor / idem / cc formats, then args (unknown keys refused). A mistyped
    // field among them was kept for this step (SPEC-Q22).
    if req.late_error.is_some() || !encoding::is_actor(&req.actor) {
        return Ok(refuse(head, "bad_args"));
    }
    // SPEC-Q25: idem present for u-/sched- actors, absent for sys.
    match (&req.idem, req.actor == "sys") {
        (Some(i), false) if encoding::is_idem(i) => {}
        (None, true) => {}
        _ => return Ok(refuse(head, "bad_args")),
    }
    if let Some(cc) = &req.cc
        && (!encoding::is_cc_slot(&cc.slot) || !encoding::is_cc_code(&cc.code))
    {
        return Ok(refuse(head, "bad_args"));
    }
    let resolved = match row.resolve(&req.args) {
        Ok(r) => r,
        Err(_) => return Ok(refuse(head, "bad_args")),
    };
    // tier: below → tier_too_low, above → bad_args.
    let want = u64::from(resolved.tier);
    if req.tier < want {
        return Ok(refuse(head, "tier_too_low"));
    }
    if req.tier > want {
        return Ok(refuse(head, "bad_args"));
    }
    if req.cc.is_some() && req.tier < 2 {
        return Ok(refuse(head, "bad_args"));
    }
    let settings = store.settings().clone();
    if !settings.master_on && !MASTER_EXEMPT.contains(&row.verb) {
        return Ok(refuse(head, "control_off"));
    }
    if !settings.allows(resolved.group) {
        return Ok(refuse(head, "group_off"));
    }
    // Car code (tier 2 only). The step is used once verified, even if a later check refuses.
    if req.tier == 2 {
        match &req.cc {
            Some(cc) => {
                head.cc_slot = Some(cc.slot.clone());
                let slot = store.carcodes().slot(&cc.slot).cloned();
                let mut usage = store.slot_use(&cc.slot);
                let (out, newly_locked) = carcode::verify(slot.as_ref(), &mut usage, &cc.code, now);
                if slot.is_some() {
                    store.save_slot_use(&cc.slot, usage)?;
                }
                if let Some(code) = out.code() {
                    let locked_slot = newly_locked.then(|| cc.slot.clone());
                    return Ok(Outcome::Refuse { head, status: ResStatus::Refused, code: code.into(), locked_slot });
                }
                debug_assert!(matches!(out, CcOutcome::Ok { .. }));
            }
            None if store.carcodes().required => return Ok(refuse(head, "car_code_needed")),
            None => {}
        }
    }
    let bs = buckets(&resolved);
    if !CAP_EXEMPT.contains(&row.verb) && store.caps().full(&bs, now, settings.opening_per_h).is_some() {
        return Ok(refuse(head, "rate_limited"));
    }
    if let Some(i) = &req.idem
        && let Some(first) = store.idem_dup(i, &id, now)
    {
        return Ok(refuse(head, &format!("duplicate_of:{first}")));
    }
    let busy = if resolved.pi_only { local.sched_queue_full } else { local.busy && !BUSY_EXEMPT.contains(&row.verb) };
    if busy {
        return Ok(refuse(head, "busy"));
    }

    // Passed every check: count the caps, record idem (SPEC-Q24), persist.
    store.record_accept(&bs, req.idem.as_deref(), id, now)?;
    Ok(Outcome::Accept(Box::new(Accepted { req, resolved })))
}

#[cfg(test)]
mod tests;
