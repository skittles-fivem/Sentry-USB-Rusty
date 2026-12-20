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
//! outcome (`last_seq` and the `received` entry; then car-code use, the
//! I.4 counters and `idem`) is written and fsynced before it returns; when a
//! write fails, nothing changes in memory either, so a redelivery is checked
//! afresh. (`ping`, `cancel` and `log-sync` use no counter and have no `idem`:
//! for them the `received` entry is all there is to write.)

use crate::caps::{Limits, buckets};
use crate::carcode::{self, CcOutcome, CcRule};
use crate::encoding::{self, Ulid};
use crate::envelope::{self, EnvelopeError, Topic};
use crate::json::Value;
use crate::keys::PublicKey;
use crate::payload::{Req, ResStatus};
use crate::registry::{Group, Lookup, Resolved, Row, lookup};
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
    /// `false` while the BLE key's VIN differs from the paired car (C7): every
    /// command but the switch-exempt system verbs is refused `control_off`.
    pub control_on: bool,
    /// Rows this build supports (the status `verbs` list). A closure, so a
    /// build can make a row depend on the paired car (piece 3: `auto-secure`
    /// only on a Model X, SPEC-Q77).
    pub supported: &'a dyn Fn(&Row) -> bool,
    /// Groups that count as off whatever the owner's switches say (piece 4:
    /// `schedules` while the Pi cannot name its zone, P4.6).
    pub groups_off: &'a [Group],
}

impl std::fmt::Debug for Local<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Local").field("busy", &self.busy).field("sched_queue_full", &self.sched_queue_full).finish_non_exhaustive()
    }
}

/// Why an envelope was dropped silently (for the local, rate-limited log and
/// the `dropped` log entry). The words are the `check` words of `checks.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason {
    NotPaired,
    Envelope(EnvelopeError),
    WrongCar,
    WrongVin,
    /// `id` missing or not a ULID.
    BadId,
    /// `seq` missing or not 1..=2^53−1.
    BadSeq,
    /// `seq ≤ last_seq` and the id is not cached.
    OldSeq,
    /// The id was received in this process and has no stored result yet.
    InProgress,
}

impl DropReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            DropReason::NotPaired => "not_paired",
            DropReason::Envelope(e) => e.code(),
            DropReason::WrongCar => "wrong_car",
            DropReason::WrongVin => "wrong_vin_h",
            DropReason::BadId => "bad_id",
            DropReason::BadSeq => "bad_seq",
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

/// System verbs that pass the master switch and never wait for the executor
/// (I.3 step 16, I.5, I.7): none touches the car or changes trust.
// SPEC-Q23: rotate-key is not among them. v1.3.6: `log-push-now` is treated
// like `log-sync` in every rule.
pub const SWITCH_EXEMPT: [&str; 4] = ["ping", "cancel", "log-sync", "log-push-now"];

/// The group check of I.3: `system` always; `basic` when any group other than
/// `schedules` is allowed; any other group when listed.
pub fn group_allowed(allow: &[Group], g: Group) -> bool {
    match g {
        Group::System => true,
        Group::Basic => allow.iter().any(|a| !matches!(a, Group::Schedules | Group::Basic | Group::System | Group::Internal)),
        Group::Internal => false,
        g => allow.contains(&g),
    }
}

/// I.3 step 14a, the actor binding: `ping`, `cancel`, `log-sync` and
/// `log-push-now` need `sys`,
/// and `sys` is refused with every other verb; `rotate-key` needs a `u-` actor;
/// a `sched-` actor is refused with a system verb, an S verb, or a tier-2
/// command (J.10).
pub fn actor_fits(row: &Row, tier: u8, actor: &str) -> bool {
    if SWITCH_EXEMPT.contains(&row.verb) {
        return actor == "sys";
    }
    if actor == "sys" {
        return false;
    }
    if row.verb == "rotate-key" {
        return actor.starts_with("u-");
    }
    !(actor.starts_with("sched-") && (row.group == Group::System || row.s_verb() || tier == 2))
}

/// What the id cache holds for an id (D.5, I.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cached {
    /// Not in the cache: go on to the seq check.
    No,
    /// Received in this process, no signed result yet: silent drop.
    InProgress,
    /// A signed result (`accepted` or a final) is cached: re-publish the latest.
    Republish,
    /// Received before this restart with no final: the D.3 restart answer.
    Orphaned,
}

/// The Pi's state the checks read (everything but the stateful lookups).
pub struct View<'a> {
    pub sm_kid: &'a str,
    pub sm_pub: &'a PublicKey,
    pub car: &'a str,
    pub vin_h: &'a str,
    pub last_seq: u64,
    pub clock: Clock,
    /// "Accept commands from Sentry Mate", already `false` while the BLE key's
    /// VIN differs from the paired car (C7).
    pub control_on: bool,
    /// "Require a car code for risky commands".
    pub car_code_switch: bool,
    /// The Pi's allowed groups (I.7 switches).
    pub allow: &'a [Group],
    /// Rows this build supports (the status `verbs` list).
    pub supported: &'a dyn Fn(&Row) -> bool,
}

/// The Pi's stateful answers, asked only when their check is reached, in the
/// I.3 order. The writes (`received`, `car_code`) are persisted and fsynced
/// before they return; on `Err` nothing may be published.
pub trait Lookups {
    type Error;
    fn id_cache(&self, id: &Ulid) -> Cached;
    /// Persist `last_seq = seq` and the `received` entry (one write).
    fn received(&mut self, id: Ulid, seq: u64, verb: Option<String>, actor: Option<String>) -> Result<(), Self::Error>;
    /// Check and update a car-code slot (B.5): the outcome and whether this
    /// failure locked the slot.
    fn car_code(&mut self, slot: &str, code: &str, now_ms: u64) -> Result<(CcOutcome, bool), Self::Error>;
    /// The owner's I.4 limits allow this command (nothing counted here).
    fn caps_ok(&self, r: &Resolved, now_ms: u64) -> bool;
    /// The earlier id with the same `idem` whose record still blocks.
    fn idem_earlier(&self, idem: &str, id: &Ulid, now_ms: u64) -> Option<String>;
    /// The serial executor is running a car command.
    fn executor_busy(&self) -> bool;
    /// The schedule-store queue (depth 8) is full.
    fn store_queue_full(&self) -> bool;
}

/// The I.3 decision before the caller's own steps (fetching a cached result,
/// filling an orphan's head, counting on accept).
#[derive(Debug, Clone)]
pub enum Decision {
    Drop(DropReason),
    Republish(Ulid),
    /// `seq` is the envelope's (the caller prefers the stored entry's).
    Restarted { id: Ulid, seq: u64 },
    Refuse { head: Head, status: ResStatus, code: String, locked_slot: Option<String> },
    Accept { req: Req, resolved: Resolved },
}

fn str_field(o: &crate::json::Obj, k: &str) -> Option<String> {
    o.get_opt(k).and_then(Value::as_str).map(str::to_string)
}

/// I.3 as one pure function over the view and the lookups, in the I.3 order.
/// Every field is read at its own step, so a missing `issued_ms` is
/// `clock_unsynced` while the clock is unsynced (v1.2).
pub fn decide<L: Lookups>(v: &View<'_>, l: &mut L, bytes: &[u8]) -> Result<Decision, L::Error> {
    let now = v.clock.now_ms;
    // 1. Size, outer, t, kid, verify_strict; then inner strict parse and v == 1.
    let opened = match envelope::open(bytes, Topic::Req, v.sm_kid, v.sm_pub) {
        Ok(o) => o,
        Err(e) => return Ok(Decision::Drop(DropReason::Envelope(e))),
    };
    let m = &opened.body;
    // 2. car, vin_h, id, seq (anything failing so far: silent drop).
    if m.get_opt("car").and_then(Value::as_str) != Some(v.car) {
        return Ok(Decision::Drop(DropReason::WrongCar));
    }
    if m.get_opt("vin_h").and_then(Value::as_str) != Some(v.vin_h) {
        return Ok(Decision::Drop(DropReason::WrongVin));
    }
    let Some(id) = m.get_opt("id").and_then(Value::as_str).and_then(|i| Ulid::parse(i).ok()) else {
        return Ok(Decision::Drop(DropReason::BadId));
    };
    let Some(seq) = m.get_opt("seq").and_then(Value::as_u64).filter(|s| (1..=crate::json::MAX_SAFE as u64).contains(s))
    else {
        return Ok(Decision::Drop(DropReason::BadSeq));
    };
    // 3. The id cache.
    match l.id_cache(&id) {
        Cached::InProgress => return Ok(Decision::Drop(DropReason::InProgress)),
        Cached::Republish => return Ok(Decision::Republish(id)),
        Cached::Orphaned => return Ok(Decision::Restarted { id, seq }),
        Cached::No => {}
    }
    // 4. seq ≤ last_seq: drop. Otherwise persist last_seq + received.
    if seq <= v.last_seq {
        return Ok(Decision::Drop(DropReason::OldSeq));
    }
    let verb_log = str_field(m, "verb").and_then(|x| log_verb(&x));
    let actor_log = str_field(m, "actor").and_then(|a| log_actor(&a));
    l.received(id, seq, verb_log.clone(), actor_log.clone())?;

    // 5. From here every outcome is signed.
    let mut head = Head { id, seq, verb: verb_log, actor: actor_log, cc_slot: None };
    let refuse = |head: Head, code: &str| Decision::Refuse {
        head,
        status: ResStatus::Refused,
        code: code.to_string(),
        locked_slot: None,
    };
    if !v.clock.synced {
        return Ok(refuse(head, "clock_unsynced"));
    }
    let Some(issued) = m.get_opt("issued_ms").and_then(Value::as_u64) else { return Ok(refuse(head, "bad_args")) };
    if issued > now.saturating_add(SKEW_MS) {
        return Ok(refuse(head, "clock_skew"));
    }
    let Some(deadline) = m.get_opt("exec_deadline_ms").and_then(Value::as_u64) else {
        return Ok(refuse(head, "bad_args"));
    };
    if now > deadline {
        return Ok(Decision::Refuse { head, status: ResStatus::Expired, code: "expired".into(), locked_slot: None });
    }
    let Some(verb) = m.get_opt("verb").and_then(Value::as_str) else { return Ok(refuse(head, "bad_args")) };
    let row = match lookup(verb) {
        Lookup::Blocked => return Ok(refuse(head, "blocked_verb")),
        Lookup::Reserved | Lookup::Unknown | Lookup::Internal(_) => return Ok(refuse(head, "unknown_verb")),
        Lookup::Row(r) if !(v.supported)(r) => return Ok(refuse(head, "unknown_verb")),
        Lookup::Row(r) => r,
    };
    if deadline <= issued || deadline - issued > u64::from(row.window_s) * 1000 {
        return Ok(refuse(head, "bad_args"));
    }
    let Some(actor) = m.get_opt("actor").and_then(Value::as_str).filter(|a| encoding::is_actor(a)) else {
        return Ok(refuse(head, "bad_args"));
    };
    // SPEC-Q25: idem present for u-/sched- actors, absent for sys.
    let idem = match (actor == "sys", m.get_opt("idem")) {
        (true, None) => None,
        (false, Some(x)) => match x.as_str().filter(|i| encoding::is_idem(i)) {
            Some(i) => Some(i),
            None => return Ok(refuse(head, "bad_args")),
        },
        _ => return Ok(refuse(head, "bad_args")),
    };
    let Some(args) = m.get_opt("args").and_then(Value::as_obj) else { return Ok(refuse(head, "bad_args")) };
    let resolved = match row.resolve(args) {
        Ok(r) => r,
        Err(_) => return Ok(refuse(head, "bad_args")),
    };
    // tier: below → tier_too_low; above, out of 0..=2 or missing → bad_args.
    let need = i64::from(resolved.tier);
    match m.get_opt("tier").and_then(Value::as_int) {
        Some(t) if (0..=2).contains(&t) && t == need => {}
        Some(t) if (0..=2).contains(&t) && t < need => return Ok(refuse(head, "tier_too_low")),
        _ => return Ok(refuse(head, "bad_args")),
    }
    // 14a. The actor fits the verb.
    if !actor_fits(row, resolved.tier, actor) {
        return Ok(refuse(head, "bad_args"));
    }
    // 15. `cc`: a malformed one is bad_args and counts nowhere.
    let cc = match m.get_opt("cc") {
        None => None,
        Some(x) => match crate::schema::read_cc(x) {
            Some(c) => Some(c),
            None => return Ok(refuse(head, "bad_args")),
        },
    };
    let rule = carcode::cc_rule(resolved.tier, cc.is_some(), v.car_code_switch);
    if rule == CcRule::BadArgs {
        return Ok(refuse(head, "bad_args"));
    }
    // 16. Master switch, then groups.
    if !v.control_on && !SWITCH_EXEMPT.contains(&row.verb) {
        return Ok(refuse(head, "control_off"));
    }
    if !group_allowed(v.allow, resolved.group) {
        return Ok(refuse(head, "group_off"));
    }
    // 17. The car code (the step is used once verified, even if a later check refuses).
    match (rule, cc) {
        (CcRule::Verify, Some((slot, code))) => {
            head.cc_slot = Some(slot.to_string());
            let (out, newly_locked) = l.car_code(slot, code, now)?;
            if let Some(code) = out.code() {
                let locked_slot = newly_locked.then(|| slot.to_string());
                return Ok(Decision::Refuse { head, status: ResStatus::Refused, code: code.into(), locked_slot });
            }
        }
        (CcRule::Needed, _) => return Ok(refuse(head, "car_code_needed")),
        _ => {}
    }
    // 19. The owner's I.4 limits (never for an exempt command).
    if resolved.limited() && !l.caps_ok(&resolved, now) {
        return Ok(refuse(head, "rate_limited"));
    }
    if let Some(i) = idem
        && let Some(first) = l.idem_earlier(i, &id, now)
    {
        return Ok(refuse(head, &format!("duplicate_of:{first}")));
    }
    let busy = if resolved.pi_only {
        l.store_queue_full()
    } else {
        !SWITCH_EXEMPT.contains(&row.verb) && l.executor_busy()
    };
    if busy {
        return Ok(refuse(head, "busy"));
    }
    match Req::from_obj(m) {
        Ok(req) if req.late_error.is_none() => Ok(Decision::Accept { req, resolved }),
        // Every field was checked above; a body the typed reader still refuses is bad_args.
        _ => Ok(refuse(head, "bad_args")),
    }
}

/// [`Lookups`] on the Pi's store.
struct StoreLookups<'s, 'l> {
    store: &'s mut Store,
    local: &'s Local<'l>,
    sm_kid: String,
    limits: Limits,
    local_now_ms: u64,
}

impl Lookups for StoreLookups<'_, '_> {
    type Error = StateError;
    fn id_cache(&self, id: &Ulid) -> Cached {
        match self.store.id_state(id) {
            Some(IdState::Final | IdState::Accepted) => Cached::Republish,
            Some(IdState::Orphaned) => Cached::Orphaned,
            // SPEC-Q30: received in this process, nothing stored yet: drop (the result follows).
            Some(IdState::Received) => Cached::InProgress,
            None => Cached::No,
        }
    }
    fn received(&mut self, id: Ulid, seq: u64, verb: Option<String>, actor: Option<String>) -> Result<(), StateError> {
        let now = self.local_now();
        self.store.record_received(&self.sm_kid, id, seq, now, verb, actor)
    }
    fn car_code(&mut self, slot: &str, code: &str, now_ms: u64) -> Result<(CcOutcome, bool), StateError> {
        let s = self.store.carcodes().slot(slot).cloned();
        let mut usage = self.store.slot_use(slot);
        let r = carcode::verify(s.as_ref(), &mut usage, code, now_ms);
        if s.is_some() {
            self.store.save_slot_use(slot, usage)?;
        }
        Ok(r)
    }
    fn caps_ok(&self, r: &Resolved, now_ms: u64) -> bool {
        self.store.caps().full(&buckets(r), now_ms, &self.limits).is_none()
    }
    fn idem_earlier(&self, idem: &str, id: &Ulid, now_ms: u64) -> Option<String> {
        self.store.idem_dup(idem, id, now_ms).map(|u| u.to_string())
    }
    fn executor_busy(&self) -> bool {
        self.local.busy
    }
    fn store_queue_full(&self) -> bool {
        self.local.sched_queue_full
    }
}

impl StoreLookups<'_, '_> {
    fn local_now(&self) -> u64 {
        self.local_now_ms
    }
}

/// Run the I.3 checks on one envelope received on `…/<car>/req`.
///
/// Returns `Err` only when the store could not be written; then nothing may be
/// published for this envelope.
pub fn check(bytes: &[u8], store: &mut Store, clock: Clock, local: &Local<'_>) -> Result<Outcome, StateError> {
    let Some(pairing) = store.pairing().cloned() else { return Ok(Outcome::Drop(DropReason::NotPaired)) };
    let sm_kid = pairing.sm_kid();
    let settings = store.settings().clone();
    let allow: Vec<Group> = settings.groups.iter().copied().filter(|g| !local.groups_off.contains(g)).collect();
    let view = View {
        sm_kid: &sm_kid,
        sm_pub: &pairing.sm_pub,
        car: &pairing.car,
        vin_h: &pairing.vin_h,
        last_seq: store.last_seq(&sm_kid),
        clock,
        control_on: settings.master_on && local.control_on,
        car_code_switch: store.carcodes().required,
        allow: &allow,
        supported: local.supported,
    };
    let mut l = StoreLookups { store, local, sm_kid: sm_kid.clone(), limits: settings.limits, local_now_ms: clock.now_ms };
    let d = decide(&view, &mut l, bytes)?;
    let store = l.store;
    Ok(match d {
        Decision::Drop(r) => Outcome::Drop(r),
        Decision::Republish(id) => match store.cached_latest(&id)? {
            Some(envelope) => Outcome::Cached { id, envelope },
            None => Outcome::Drop(DropReason::InProgress),
        },
        Decision::Restarted { id, seq } => {
            let e = store.id_entry(&id);
            Outcome::RestartAnswer {
                head: Head {
                    id,
                    seq: e.map_or(seq, |e| e.seq),
                    verb: e.and_then(|e| e.verb.clone()),
                    actor: e.and_then(|e| e.actor.clone()),
                    cc_slot: None,
                },
            }
        }
        Decision::Refuse { head, status, code, locked_slot } => Outcome::Refuse { head, status, code, locked_slot },
        Decision::Accept { req, resolved } => {
            // Passed every check: count it unless exempt (I.4), record idem (SPEC-Q24), persist.
            store.record_accept(&buckets(&resolved), req.idem.as_deref(), req.id, clock.now_ms)?;
            Outcome::Accept(Box::new(Accepted { req, resolved }))
        }
    })
}

#[cfg(test)]
mod tests;
