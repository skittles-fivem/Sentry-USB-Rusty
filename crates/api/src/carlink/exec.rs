//! The serial executor for one car verb (design P3.4): the wake rule, the
//! E.2 Park gate on fresh reads before every send, the D.3 deadline before
//! every send, the car's answer to every send, bounded retries, and the D.6
//! result fields. One lease is held for the whole command.
//!
//! Times: the deadline is wall time (`Env::now_ms`, D.3); everything the gate
//! compares, and every `not_after`, is `CLOCK_MONOTONIC` (`Env::mono_ms`, the
//! clock the lease's `t0`/`t1` use).

use std::sync::Arc;

use sentryusb_carlink::check::Head;
use sentryusb_carlink::json::Obj;
use sentryusb_carlink::json::Value;
use sentryusb_carlink::park::{self, BcsRead, DriveRead, Gate, GateInput, NeedRead, Read};
use sentryusb_carlink::payload::{BleState, ResStatus};
use sentryusb_carlink::registry::{self, Resolved, Wake};
use sentryusb_tesla_ble::carlink::cmd::{CarCmd, EST_MS_VCSEC};
use sentryusb_tesla_ble::carlink::lease::{CarReply, ErrKind, NotSent, Op, OpReply, Reply, SendOutcome, UnknownWhy};
use sentryusb_tesla_ble::carlink::read::{Bcs, DriveSnap, ReadWhat, ShiftFull, Sleep, Snap, WhitelistEntry};

use super::env::Env;
use super::link::SentMark;
use super::port::{CarPort, Cancel, Lease, PortError};
use super::verbs::{self, CmdPlan, Confirm, Pre, Reading, Src, VerbPlan};

/// The allowance for an op to reach the session task (P3.4 step 5).
const SEND_ALLOWANCE_MS: u64 = 300;
/// The wake poll (P3.4 step 2).
const WAKE_POLL_MS: u64 = 1000;
const WAKE_MAX_MS: u64 = 20_000;
/// SPEC-Q66: at most this many action sends, retries included.
pub(crate) const MAX_SENDS: u32 = 3;
/// `NotSent(Guard)` loops before giving up.
const MAX_GUARD_LOOPS: u32 = 3;
const RETRY_WAIT_MS: u64 = 1000;
const RETRY_AFTER_WAIT_MS: u64 = 400;
/// SPEC-Q69: a drive read that fails this soon after a wake is read once more.
const WAKE_SETTLE_MS: u64 = 5000;
/// D.6 `msg` length.
const MSG_MAX: usize = 200;
const MAYBE_DONE: &str = "no usable reply from the car; it may have happened";
/// I.5, answer Q68: a cancel after a send that got no usable answer.
const CANCEL_MAYBE: &str = "cancelled after a send with no reply; it may have happened";
/// E.3 `key-add`: the whitelist poll while the car waits for a key-card tap.
const TAP_POLL_MS: u64 = 5000;
/// E.2: how often the gate looks whether `accepted` has been published yet.
const ACCEPTED_POLL_MS: u64 = 50;
const TAP_TIMEOUT: &str = "no key card tap in time; the car may still add it if the card is tapped while it shows the request";

/// One accepted car verb.
#[derive(Debug, Clone)]
pub(crate) struct Job {
    pub head: Head,
    pub resolved: Resolved,
    pub args: Obj,
    /// Wall ms the envelope was received (D.6 `took_ms`).
    pub receipt_ms: u64,
    /// D.3 `exec_deadline_ms` (wall).
    pub deadline_ms: u64,
    /// `Env::mono_ms` when `accepted` was handed to the link (the GVD read
    /// must start after it).
    pub accepted_mono: u64,
    /// Set by the link to `Env::mono_ms` when the `accepted` PUBLISH was
    /// written (E.2: GVD.Drive starts strictly after `accepted` was published).
    pub accepted_sent: Arc<SentMark>,
    /// The command's cancel flag, made by the core when it accepted the
    /// command (cancel, master off and unpair set it under the core's lock).
    pub cancel: Arc<Cancel>,
}

impl PartialEq for Job {
    fn eq(&self, o: &Job) -> bool {
        self.head == o.head && self.receipt_ms == o.receipt_ms && self.deadline_ms == o.deadline_ms && self.args == o.args
    }
}
impl Eq for Job {}

/// What the executor decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CarResult {
    pub status: ResStatus,
    pub code: String,
    pub msg: Option<String>,
    pub woke: bool,
    /// SPEC-Q65: action sends written (the `wake` verb's wake counts; an
    /// automatic wake does not).
    pub attempts: u64,
    pub before: Obj,
    pub after: Obj,
    /// A written frame may have run: answered OK, or with no usable answer
    /// (I.6 Undo: false when nothing was written or every written frame was
    /// answered "not run" or refused).
    pub may_have_run: bool,
}

/// One reading, for the status cache and the Sentry hold.
pub(crate) enum Observed<'a> {
    Bcs { bcs: &'a Bcs, at_mono: u64 },
    Drive { drive: &'a DriveSnap, at_mono: u64 },
    Hello { vcsec: bool, infotainment: bool, at_mono: u64 },
}

pub(crate) trait SideFx: Send + Sync {
    /// After the gate passed, right before the first action send. An error
    /// ends the command `failed`/`internal` with nothing sent.
    fn before_first_send(&self, job: &Job) -> Result<(), String>;
    /// Every reading any lease made.
    fn observed(&self, r: &Observed<'_>);
}

/// A side-effect sink that does nothing (tests of the executor alone).
#[cfg(test)]
pub(crate) struct NoFx;
#[cfg(test)]
impl SideFx for NoFx {
    fn before_first_send(&self, _: &Job) -> Result<(), String> {
        Ok(())
    }
    fn observed(&self, _: &Observed<'_>) {}
}

/// A timed reading.
#[derive(Debug, Clone, Copy)]
struct Timed<T> {
    v: T,
    t0: u64,
    t1: u64,
}

/// Clean a car's message for D.6: one line, at most 200 characters.
pub(crate) fn clean_msg(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).take(MSG_MAX).collect()
}

struct End {
    status: ResStatus,
    code: &'static str,
    msg: Option<String>,
}

fn end(status: ResStatus, code: &'static str, msg: Option<&str>) -> End {
    End { status, code, msg: msg.map(clean_msg) }
}

struct Exec<'a> {
    job: &'a Job,
    port: &'a dyn CarPort,
    env: &'a dyn Env,
    cancel: &'a Arc<Cancel>,
    fx: &'a dyn SideFx,
    lease: Option<Box<dyn Lease>>,
    woke: bool,
    woke_at: Option<u64>,
    attempts: u64,
    /// A send was written (the after read is owed).
    sent: bool,
    /// See [`CarResult::may_have_run`].
    ran: bool,
    hold_called: bool,
    last_bcs: Option<Timed<Bcs>>,
    before: Obj,
    /// The `wake` verb's `after`: its last poll.
    after_fixed: Option<Obj>,
    plan: Option<VerbPlan>,
}

/// Run one car verb. Never panics; every path gives a final.
pub(crate) async fn run(job: &Job, port: &dyn CarPort, env: &dyn Env, cancel: &Arc<Cancel>, fx: &dyn SideFx) -> CarResult {
    let mut x = Exec {
        job,
        port,
        env,
        cancel,
        fx,
        lease: None,
        woke: false,
        woke_at: None,
        attempts: 0,
        sent: false,
        ran: false,
        hold_called: false,
        last_bcs: None,
        before: Obj::new(),
        after_fixed: None,
        plan: None,
    };
    let e = x.go().await;
    let after = if x.sent || x.after_fixed.is_some() { x.after().await } else { Obj::new() };
    if let Some(l) = x.lease.take() {
        l.bye().await;
    }
    let mut code = e.code;
    // D.6 "before was the target" (SPEC-Q67: the send still happened).
    if e.status == ResStatus::Done && code == "ok" && x.plan.as_ref().is_some_and(|p| verbs::at_target(&x.before, &p.target)) {
        code = "already";
    }
    let keys = job.resolved.row.state_keys;
    CarResult {
        status: e.status,
        code: code.to_string(),
        msg: e.msg,
        woke: x.woke,
        attempts: x.attempts,
        before: only_keys(&x.before, keys),
        after: only_keys(&after, keys),
        may_have_run: x.ran,
    }
}

/// D.6: `before`/`after` carry only the row's state keys.
pub(crate) fn only_keys(o: &Obj, keys: &[&str]) -> Obj {
    let mut out = Obj::new();
    for (k, v) in o.iter() {
        if keys.contains(&k) {
            out.push(k, v.clone());
        }
    }
    out
}

fn bcs_read(b: &Timed<Bcs>) -> BcsRead {
    BcsRead {
        finished_ms: b.t1,
        asleep: b.v.sleep == Sleep::Asleep,
        user_present: b.v.user_present,
        locked: b.v.lock.locked(),
    }
}

fn drive_read(d: &Timed<DriveSnap>) -> DriveRead {
    DriveRead { started_ms: d.t0, finished_ms: d.t1, shift: d.v.shift.map(ShiftFull::as_park), speed: d.v.speed }
}

impl Exec<'_> {
    fn now(&self) -> u64 {
        self.env.now_ms()
    }
    fn mono(&self) -> u64 {
        self.env.mono_ms()
    }
    /// The D.3 deadline on the monotonic clock, recomputed now.
    fn deadline_mono(&self) -> u64 {
        self.mono().saturating_add(self.job.deadline_ms.saturating_sub(self.now()))
    }
    fn deadline_allows(&self, wait_ms: u64, est_ms: u64) -> bool {
        self.now().saturating_add(wait_ms).saturating_add(est_ms) <= self.job.deadline_ms
    }
    /// D.3 `est_ms` of this verb (the registry's; the command's own as a floor).
    fn est(&self, cmd: Option<&CarCmd>) -> u64 {
        let c = cmd.map_or(EST_MS_VCSEC, CarCmd::est_ms);
        self.job.resolved.est_ms().map_or(c, |r| r.max(c))
    }
    /// When `accepted` was published (monotonic): the later of the hand-off to
    /// the link and the written PUBLISH (E.2, answer Q37). Not yet published:
    /// `u64::MAX`, so no GVD.Drive read counts yet (never the hand-off time).
    fn accepted_ms(&self) -> u64 {
        self.job.accepted_sent.get().map_or(u64::MAX, |s| s.max(self.job.accepted_mono))
    }

    async fn op(&mut self, op: Op) -> Result<OpReply, PortError> {
        if self.lease.is_none() {
            self.lease = Some(self.port.lease(Arc::clone(self.cancel)).await?);
        }
        let Some(l) = self.lease.as_mut() else { return Err(PortError::Io("no lease".into())) };
        let r = l.op(op).await;
        if r.is_err() {
            // A broken lease is not used again; the next op opens a new one.
            if let Some(l) = self.lease.take() {
                l.bye().await;
            }
        }
        r
    }

    async fn read_bcs(&mut self) -> Option<Timed<Bcs>> {
        match self.op(Op::Bcs).await {
            Ok(OpReply { t0, t1, r: Reply::Bcs(b), .. }) => {
                self.fx.observed(&Observed::Bcs { bcs: &b, at_mono: t1 });
                let t = Timed { v: b, t0, t1 };
                self.last_bcs = Some(t);
                Some(t)
            }
            _ => None,
        }
    }

    /// One GVD read; `Err(kind)` when it failed.
    async fn read(&mut self, what: ReadWhat) -> Result<Timed<Snap>, Option<ErrKind>> {
        match self.op(Op::Read { what }).await {
            Ok(OpReply { t0, t1, r: Reply::Read(s), .. }) if s.what() == what => {
                if let Snap::Drive(d) = &s {
                    self.fx.observed(&Observed::Drive { drive: d, at_mono: t1 });
                }
                Ok(Timed { v: s, t0, t1 })
            }
            Ok(OpReply { r: Reply::Err { kind, .. }, .. }) => Err(Some(kind)),
            Ok(_) => Err(Some(ErrKind::Other)),
            Err(PortError::OpTimeout) => Err(Some(ErrKind::Timeout)),
            Err(_) => Err(Some(ErrKind::Connect)),
        }
    }

    async fn read_drive(&mut self) -> Read<DriveRead> {
        match self.read(ReadWhat::Drive).await {
            Ok(Timed { v: Snap::Drive(d), t0, t1 }) => Read::Ok(drive_read(&Timed { v: d, t0, t1 })),
            Ok(_) => Read::Failed,
            Err(kind) => {
                // SPEC-Q69: right after a wake the infotainment side may not answer
                // yet; read once more after 1 s when the deadline allows.
                let just_woke = self.woke_at.is_some_and(|w| self.mono().saturating_sub(w) <= WAKE_SETTLE_MS);
                let transient = matches!(kind, Some(ErrKind::Connect | ErrKind::Timeout));
                // E.2 step 3, answer Q69: only when the action still fits after it.
                let est = self.est(self.plan.as_ref().and_then(|p| match &p.cmd {
                    CmdPlan::Ready(c) => Some(c),
                    CmdPlan::Homelink => None,
                }));
                if just_woke && transient && self.deadline_allows(WAKE_POLL_MS, est) && !self.cancel.is_set() {
                    self.woke_at = None;
                    tokio::time::sleep(std::time::Duration::from_millis(WAKE_POLL_MS)).await;
                    match self.read(ReadWhat::Drive).await {
                        Ok(Timed { v: Snap::Drive(d), t0, t1 }) => Read::Ok(drive_read(&Timed { v: d, t0, t1 })),
                        _ => Read::Failed,
                    }
                } else {
                    Read::Failed
                }
            }
        }
    }

    /// The state of `src` now: BCS reuses `bcs` when given; a GVD source is
    /// read only while the last BCS said awake (a read never wakes the car,
    /// SPEC-Q84); a failed read gives nulls.
    async fn state(&mut self, src: Option<Src>, fresh_bcs: bool) -> Obj {
        let keys = self.job.resolved.row.state_keys;
        let args = self.job.args.clone();
        match src {
            None => Obj::new(),
            Some(Src::Unreadable) => verbs::state(keys, &Reading::None, &args),
            Some(Src::Bcs) => {
                let b = if fresh_bcs { self.read_bcs().await } else { self.last_bcs };
                match b {
                    Some(b) => verbs::state(keys, &Reading::Bcs(&b.v), &args),
                    None => verbs::state(keys, &Reading::None, &args),
                }
            }
            Some(Src::Gvd(what)) => {
                let awake = self.last_bcs.is_some_and(|b| b.v.sleep == Sleep::Awake);
                if !awake {
                    return verbs::state(keys, &Reading::None, &args);
                }
                match self.read(what).await {
                    Ok(t) => verbs::state(keys, &Reading::Snap(&t.v), &args),
                    Err(_) => verbs::state(keys, &Reading::None, &args),
                }
            }
        }
    }

    async fn after(&mut self) -> Obj {
        if let Some(a) = self.after_fixed.take() {
            return a;
        }
        let src = self.plan.as_ref().and_then(|p| p.src);
        if src == Some(Src::Bcs) {
            return self.state(src, true).await;
        }
        // A GVD source after a send: the car is awake unless BCS says otherwise.
        if matches!(src, Some(Src::Gvd(_))) {
            let _ = self.read_bcs().await;
        }
        self.state(src, false).await
    }

    fn pre_checks(&self) -> Option<End> {
        if self.cancel.is_set() {
            return Some(end(ResStatus::Cancelled, "cancelled", None));
        }
        if self.now() > self.job.deadline_ms {
            return Some(end(ResStatus::Expired, "expired", None));
        }
        // SPEC-Q85: the BLE health gate the Pi's other controls use.
        match self.env.car(self.now()).ble {
            BleState::NoKey => Some(end(ResStatus::Failed, "no_session", Some("the Pi has no paired BLE key"))),
            BleState::Error | BleState::AdapterOff => {
                Some(end(ResStatus::Failed, "ble_down", Some("Bluetooth on the Pi is not working")))
            }
            BleState::Connected | BleState::Connecting => None,
        }
    }

    async fn go(&mut self) -> End {
        if let Some(e) = self.pre_checks() {
            return e;
        }
        let plan = match verbs::plan(&self.job.resolved, &self.job.args) {
            Ok(p) => p,
            Err(m) => return end(ResStatus::Failed, "internal", Some(&m)),
        };
        self.plan = Some(plan.clone());
        // Step 0: the lease.
        match self.op(Op::Hello).await {
            Ok(OpReply { t1, r: Reply::Hello { vcsec, infotainment, .. }, .. }) => {
                self.fx.observed(&Observed::Hello { vcsec, infotainment, at_mono: t1 });
            }
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return end(ResStatus::Failed, "ble_down", Some(&msg)),
            Ok(_) => return end(ResStatus::Failed, "internal", Some("unexpected answer to hello")),
            Err(e) => return end(ResStatus::Failed, "ble_down", Some(&e.to_string())),
        }
        // Step 1: BCS. E.2 step 3: nothing is decided on a missing read.
        let Some(b) = self.read_bcs().await else {
            return end(ResStatus::Refused, "gear_unknown", Some("could not read the car's state"));
        };
        let wake = self.job.resolved.wake;
        if wake == Wake::IsWake {
            return self.wake_verb(b).await;
        }
        let CmdPlan::Ready(first_cmd) = plan.cmd.clone() else {
            return self.after_wake(plan, b, None).await;
        };
        self.after_wake(plan, b, Some(first_cmd)).await
    }

    /// Steps 2 to 6 for every verb but `wake`.
    async fn after_wake(&mut self, plan: VerbPlan, b: Timed<Bcs>, cmd: Option<CarCmd>) -> End {
        let est = self.est(cmd.as_ref());
        let asleep = b.v.sleep == Sleep::Asleep;
        match self.job.resolved.wake {
            // E.2: a media verb never wakes the car and is refused while it sleeps.
            Wake::NoneRefusedIfAsleep if asleep => {
                return end(ResStatus::Refused, "precondition", Some("the car is asleep"));
            }
            // E.1, E.3 `sentry-off`, answer Q34: asleep, Sentry Mode is off.
            // Nothing is sent; the hold is still written (and kept, I.6), and
            // `before`/`after` say `sentry_on:false` from the sleep state.
            Wake::NoneAlreadyIfAsleep if asleep => {
                self.hold_called = true;
                if let Err(m) = self.fx.before_first_send(self.job) {
                    return end(ResStatus::Failed, "internal", Some(&m));
                }
                let mut o = Obj::new();
                for k in self.job.resolved.row.state_keys {
                    o.push(k, Value::Bool(false));
                }
                self.before = o.clone();
                self.after_fixed = Some(o);
                return end(ResStatus::Done, "already", Some("the car is asleep, so Sentry Mode is off"));
            }
            Wake::IfAsleep if asleep => {
                if let Some(e) = self.auto_wake(est).await {
                    return e;
                }
            }
            _ => {}
        }
        // Step 3: pre-reads (reads only).
        let mut cmd = cmd;
        match plan.pre {
            Pre::None => {}
            Pre::Cable => {
                // E.3 cable check, answer Q71: fail closed on an unreadable state.
                let state = match self.read(ReadWhat::Charge).await {
                    Ok(Timed { v: Snap::Charge(c), .. }) => c.charging_state.map(|c| c.as_car_name()),
                    _ => None,
                };
                if let Some(code) = registry::cable_check(self.job.resolved.row.verb, state) {
                    let msg = match (state, self.job.resolved.row.verb) {
                        (None, _) => "the charge state could not be read",
                        (Some("Unknown"), _) => "the car does not know whether a charge cable is plugged in",
                        (_, "charge-port-open") => "a charge cable is plugged in; use Release cable",
                        _ => "no charge cable is plugged in",
                    };
                    return end(ResStatus::Refused, code, Some(msg));
                }
            }
            Pre::Location => {
                let loc = match self.read(ReadWhat::Location).await {
                    Ok(Timed { v: Snap::Location(l), .. }) => l.lat.zip(l.lon),
                    _ => None,
                };
                let Some((lat, lon)) = loc else {
                    return end(ResStatus::Refused, "precondition", Some("could not read the car's location"));
                };
                cmd = Some(CarCmd::Homelink { lat, lon });
            }
            Pre::KeyRemove => {
                if let Some(e) = self.key_remove_check(cmd.as_ref()).await {
                    return e;
                }
            }
        }
        let Some(cmd) = cmd else { return end(ResStatus::Failed, "internal", Some("no command")) };
        // Step 4: before (kept before the gate so the gate's reads are the
        // newest at the send, SPEC-Q84).
        self.before = self.state(plan.src, false).await;
        self.send_loop(&cmd).await
    }

    /// SPEC-Q75: never the Pi's own key, never an OWNER/FM key, only a key the
    /// car lists, and only when the list can be read.
    async fn key_remove_check(&mut self, cmd: Option<&CarCmd>) -> Option<End> {
        let Some(CarCmd::KeyRemove { pub65 }) = cmd else {
            return Some(end(ResStatus::Failed, "internal", Some("key-remove without a key")));
        };
        let refuse = |m: &str| Some(end(ResStatus::Refused, "precondition", Some(m)));
        match self.port.own_key() {
            Some(own) if own == pub65.as_bytes() => return refuse("this is the Pi's own key"),
            Some(_) => {}
            None => return refuse("could not read the Pi's own key"),
        }
        let list: Vec<WhitelistEntry> = match self.op(Op::Whitelist).await {
            Ok(OpReply { r: Reply::Whitelist(l), .. }) => l,
            _ => return refuse("could not read the car's key list"),
        };
        // SPEC-Q93: only a role known not to be an owner key may be removed.
        match list.iter().find(|e| e.pub65 == pub65.as_bytes()) {
            None => refuse("the car does not have this key"),
            Some(e) if e.is_owner_or_fm() => refuse("an owner key cannot be removed"),
            Some(e) if !e.is_removable_role() => refuse("the car does not report this key as a non-owner key"),
            Some(_) => None,
        }
    }

    /// The automatic wake of an `if_asleep` verb (P3.4 step 2).
    async fn auto_wake(&mut self, est_verb: u64) -> Option<End> {
        // D.3 for the wake, and SPEC-Q94: never wake the car for an action that
        // could no longer be sent in time.
        if !self.deadline_allows(0, EST_MS_VCSEC.max(est_verb)) {
            return Some(end(ResStatus::Expired, "expired", None));
        }
        if self.cancel.is_set() {
            return Some(end(ResStatus::Cancelled, "cancelled", None));
        }
        let not_after = self.deadline_mono().saturating_sub(EST_MS_VCSEC);
        let o = match self.op(Op::Wake { not_after }).await {
            Ok(OpReply { r: Reply::Send(o), .. }) => o,
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return Some(end(ResStatus::Failed, "ble_down", Some(&msg))),
            Ok(_) => return Some(end(ResStatus::Failed, "internal", Some("unexpected answer to wake"))),
            Err(e) => return Some(end(ResStatus::Failed, "ble_down", Some(&e.to_string()))),
        };
        if let Some(e) = wake_send_end(&o) {
            return Some(e);
        }
        self.woke = true;
        self.poll_awake(est_verb).await.err()
    }

    /// Poll BCS every second until AWAKE, at most 20 s and never past
    /// `deadline − est_after`.
    async fn poll_awake(&mut self, est_after: u64) -> Result<(), End> {
        let start = self.mono();
        let by_deadline = self.deadline_mono().saturating_sub(est_after);
        let bound = (start + WAKE_MAX_MS).min(by_deadline);
        loop {
            if self.cancel.is_set() {
                return Err(end(ResStatus::Cancelled, "cancelled", None));
            }
            let now = self.mono();
            if now >= bound {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(WAKE_POLL_MS.min(bound - now))).await;
            if let Some(b) = self.read_bcs().await
                && b.v.sleep == Sleep::Awake
            {
                self.woke_at = Some(self.mono());
                return Ok(());
            }
        }
        if by_deadline <= start + WAKE_MAX_MS {
            Err(end(ResStatus::Expired, "expired", None))
        } else {
            Err(end(ResStatus::Failed, "wake_failed", Some("the car did not wake up")))
        }
    }

    /// The `wake` verb (exempt from the gate).
    async fn wake_verb(&mut self, b: Timed<Bcs>) -> End {
        let keys = self.job.resolved.row.state_keys;
        self.before = verbs::state(keys, &Reading::Bcs(&b.v), &self.job.args);
        // SPEC-Q67: an awake car needs no send.
        if b.v.sleep == Sleep::Awake {
            return end(ResStatus::Done, "already", None);
        }
        // SPEC-Q88: asleep or unknown: the wake is sent (it is what was asked).
        if !self.deadline_allows(0, EST_MS_VCSEC) {
            return end(ResStatus::Expired, "expired", None);
        }
        if self.cancel.is_set() {
            return end(ResStatus::Cancelled, "cancelled", None);
        }
        let not_after = self.deadline_mono().saturating_sub(EST_MS_VCSEC);
        let o = match self.op(Op::Wake { not_after }).await {
            Ok(OpReply { r: Reply::Send(o), .. }) => o,
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return end(ResStatus::Failed, "ble_down", Some(&msg)),
            Ok(_) => return end(ResStatus::Failed, "internal", Some("unexpected answer to wake")),
            Err(e) => return end(ResStatus::Failed, "ble_down", Some(&e.to_string())),
        };
        if matches!(o, SendOutcome::Replied(_) | SendOutcome::NotExecuted(_) | SendOutcome::Unknown { .. }) {
            // The wake verb's wake is its action (SPEC-Q65); its after read is owed.
            self.attempts += 1;
            self.sent = true;
        }
        if let Some(e) = wake_send_end(&o) {
            return e;
        }
        self.woke = true;
        let r = self.poll_awake(0).await;
        self.after_fixed = Some(match self.last_bcs {
            Some(b) => verbs::state(keys, &Reading::Bcs(&b.v), &self.job.args),
            None => verbs::state(keys, &Reading::None, &self.job.args),
        });
        match r {
            Ok(()) => end(ResStatus::Done, "ok", None),
            Err(e) => e,
        }
    }

    /// Steps 5 and 6, with the retries.
    async fn send_loop(&mut self, cmd: &CarCmd) -> End {
        let est = self.est(Some(cmd));
        let resolved: Resolved = self.job.resolved;
        // I.5 resend class: `once` is never resent after a send with no
        // usable answer (every powered motion, answer Q66).
        let once = verbs::once(&resolved, cmd);
        let mut gate_bcs: Read<BcsRead> = match self.last_bcs {
            Some(b) => Read::Ok(bcs_read(&b)),
            None => Read::NotRead,
        };
        let mut gate_drive: Read<DriveRead> = Read::NotRead;
        let mut sends: u32 = 0;
        let mut guard_loops: u32 = 0;
        let mut last: (&'static str, String);
        // The code of the last written send when it got no usable answer
        // (I.5, answer Q68: a cancel after it ends `failed`, not `cancelled`).
        let mut last_unknown: Option<&'static str> = None;
        let cancelled = |u: Option<&'static str>| match u {
            Some(code) => end(ResStatus::Failed, code, Some(CANCEL_MAYBE)),
            None => end(ResStatus::Cancelled, "cancelled", None),
        };
        loop {
            // Step 5: the gate, on reads made for this send (E.2: the pure
            // decision on reads that are fresh on the monotonic clock).
            let pass = loop {
                if self.cancel.is_set() {
                    return cancelled(last_unknown);
                }
                if !self.deadline_allows(0, est) {
                    return end(ResStatus::Expired, "expired", None);
                }
                let inp = GateInput {
                    accepted_ms: self.accepted_ms(),
                    send_ms: self.mono() + SEND_ALLOWANCE_MS,
                    bcs: gate_bcs,
                    drive: gate_drive,
                };
                match park::gate(&resolved, &inp) {
                    Gate::Need(NeedRead::Bcs) => {
                        gate_bcs = self.read_bcs().await.as_ref().map_or(Read::Failed, |b| Read::Ok(bcs_read(b)));
                    }
                    // E.2, answer Q37: GVD.Drive starts strictly after
                    // `accepted` was published; until the link has written it,
                    // wait (the loop's cancel and deadline checks bound this).
                    Gate::Need(NeedRead::Drive) if self.job.accepted_sent.get().is_none() => {
                        tokio::time::sleep(std::time::Duration::from_millis(ACCEPTED_POLL_MS)).await;
                    }
                    Gate::Need(NeedRead::Drive) => gate_drive = self.read_drive().await,
                    Gate::Refuse(r) => {
                        let msg = match (r, resolved.row.verb) {
                            (park::ParkRefusal::Precondition, "remote-start") => {
                                Some("the car must be locked with nobody in it")
                            }
                            (park::ParkRefusal::Precondition, _) => Some("the car is asleep"),
                            _ => None,
                        };
                        return end(ResStatus::Refused, r.code(), msg);
                    }
                    g @ (Gate::Exempt | Gate::PassAsleep | Gate::Pass) => break g,
                }
            };
            let Read::Ok(b) = gate_bcs else { return end(ResStatus::Failed, "internal", Some("gate passed without BCS")) };
            // Step 6.
            if self.cancel.is_set() {
                return cancelled(last_unknown);
            }
            if !self.deadline_allows(0, est) {
                return end(ResStatus::Expired, "expired", None);
            }
            if !self.hold_called {
                self.hold_called = true;
                if let Err(m) = self.fx.before_first_send(self.job) {
                    return end(ResStatus::Failed, "internal", Some(&m));
                }
            }
            let gate_finished = match (pass, gate_drive) {
                (Gate::Pass, Read::Ok(d)) => b.finished_ms.min(d.finished_ms),
                _ => b.finished_ms,
            };
            let not_after = (gate_finished + park::FRESH_MS).min(self.deadline_mono().saturating_sub(est));
            sends += 1;
            let outcome = match self.op(Op::Send { cmd: cmd.clone(), not_after }).await {
                Ok(OpReply { r: Reply::Send(o), .. }) => o,
                Ok(OpReply { r: Reply::Err { kind: ErrKind::Invalid, msg }, .. }) => {
                    return end(ResStatus::Failed, "internal", Some(&msg));
                }
                Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => SendOutcome::NotSent(NotSent::Connect(msg)),
                Ok(_) => return end(ResStatus::Failed, "internal", Some("unexpected answer to send")),
                // The helper broke while the send was out: it may have been written.
                Err(PortError::OpTimeout) => SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no answer".into() },
                Err(e) => SendOutcome::Unknown { why: UnknownWhy::Transport, msg: e.to_string() },
            };
            let mut wait = RETRY_WAIT_MS;
            match outcome {
                SendOutcome::Replied(r) => {
                    self.attempts += 1;
                    self.sent = true;
                    // I.6 Undo: never cleared once an earlier try may have run.
                    self.ran |= matches!(&r, CarReply::Ok) || matches!(&r, CarReply::Already(m) if already_fits(cmd, m));
                    return match r {
                        CarReply::Ok => end(ResStatus::Done, "ok", None),
                        // SPEC-Q67, SPEC-Q95: an "already" reason counts only for the verb it
                        // fits; any other is the car's refusal. The car's words stay in `msg`.
                        CarReply::Already(m) if already_fits(cmd, &m) => end(ResStatus::Done, "already", Some(&m)),
                        CarReply::Already(m) | CarReply::Refused(m) => end(ResStatus::Refused, "car_refused", Some(&m)),
                    };
                }
                SendOutcome::WaitingForTap if verbs::confirm(cmd) == Confirm::Whitelist => {
                    self.attempts += 1;
                    self.sent = true;
                    self.ran = true;
                    return self.wait_for_tap(cmd).await;
                }
                SendOutcome::NotSent(NotSent::Guard) => {
                    // Nothing written: the reads are too old or the deadline is
                    // near. Fresh reads, not an attempt.
                    sends -= 1;
                    guard_loops += 1;
                    if guard_loops >= MAX_GUARD_LOOPS {
                        return end(ResStatus::Failed, "ble_error", Some("the car could not be reached in time"));
                    }
                    gate_bcs = Read::NotRead;
                    gate_drive = Read::NotRead;
                    continue;
                }
                // SPEC-Q68: a cancel before the frame was written.
                SendOutcome::NotSent(NotSent::Cancelled) => return cancelled(last_unknown),
                SendOutcome::NotSent(NotSent::Connect(m)) => last = ("ble_down", m),
                SendOutcome::NotSent(NotSent::Handshake(m)) => last = ("no_session", m),
                SendOutcome::NotExecuted(m) => {
                    self.attempts += 1;
                    self.sent = true;
                    last_unknown = None;
                    if m.to_ascii_lowercase().contains("wait") {
                        wait = RETRY_AFTER_WAIT_MS;
                    }
                    last = ("ble_error", m);
                }
                // A WAIT for anything but a key add is "no usable answer" (I.5).
                SendOutcome::WaitingForTap | SendOutcome::Unknown { .. } => {
                    self.attempts += 1;
                    self.sent = true;
                    self.ran = true;
                    let (code, msg) = match outcome {
                        SendOutcome::Unknown { why: UnknownWhy::Timeout, msg } => ("timeout", msg),
                        SendOutcome::Unknown { msg, .. } => ("ble_error", msg),
                        _ => ("ble_error", "the car answered WAIT and gave no final answer".to_string()),
                    };
                    // I.5: a verb that must not run twice is never resent
                    // after an ambiguous outcome.
                    if once {
                        return end(ResStatus::Failed, code, Some(MAYBE_DONE));
                    }
                    last_unknown = Some(code);
                    last = (code, msg);
                }
            }
            // Retry (SPEC-Q66, SPEC-Q89): at most MAX_SENDS sends in all.
            if sends >= MAX_SENDS {
                return end(ResStatus::Failed, last.0, Some(&last.1));
            }
            if self.cancel.is_set() {
                return cancelled(last_unknown);
            }
            if !self.deadline_allows(RETRY_WAIT_MS, est) {
                return end(ResStatus::Expired, "expired", None);
            }
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            // Back to the gate with fresh reads.
            gate_bcs = Read::NotRead;
            gate_drive = Read::NotRead;
        }
    }

    /// E.3 `key-add`/`key-temporary` after the key-card request was written:
    /// read the whitelist every 5 s until the deadline. Listed with the asked
    /// role → `done`/`ok`; with another role → `failed`/`internal`; never
    /// listed → `failed`/`timeout`.
    async fn wait_for_tap(&mut self, cmd: &CarCmd) -> End {
        let (key, role) = match cmd {
            CarCmd::KeyAdd { pub65, role, .. } | CarCmd::KeyTemporary { pub65, role, .. } => {
                (pub65.as_bytes().to_vec(), role.proto() as i32)
            }
            _ => return end(ResStatus::Failed, "internal", Some("not a key add")),
        };
        loop {
            if self.cancel.is_set() {
                return end(ResStatus::Failed, "timeout", Some("cancelled while the car waited for a key card tap; the car may still add the key"));
            }
            if !self.deadline_allows(TAP_POLL_MS, 0) {
                return end(ResStatus::Failed, "timeout", Some(TAP_TIMEOUT));
            }
            tokio::time::sleep(std::time::Duration::from_millis(TAP_POLL_MS)).await;
            if let Ok(OpReply { r: Reply::Whitelist(list), .. }) = self.op(Op::Whitelist).await
                && let Some(e) = list.iter().find(|e| e.pub65 == key)
            {
                return if e.role == role {
                    end(ResStatus::Done, "ok", None)
                } else {
                    let name = sentryusb_tesla_ble::proto::keys::Role::try_from(e.role)
                        .map_or_else(|_| format!("role {}", e.role), |r| r.as_str_name().to_string());
                    end(ResStatus::Failed, "internal", Some(&format!("the car added the key with another role: {name}")))
                };
            }
        }
    }
}

/// Whether a car's "already" reason fits `cmd` (SPEC-Q67, SPEC-Q95): any
/// reason that says "already"; `is_charging` only for a charge start and
/// `not_charging` only for a charge stop. `complete` and anything else is not.
fn already_fits(cmd: &CarCmd, reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r.contains("already")
        || (r == "is_charging" && *cmd == CarCmd::ChargeStart)
        || (r == "not_charging" && *cmd == CarCmd::ChargeStop)
}

/// What a wake send's outcome ends, if anything (P3.4 step 2).
fn wake_send_end(o: &SendOutcome) -> Option<End> {
    match o {
        SendOutcome::NotSent(NotSent::Guard) => Some(end(ResStatus::Expired, "expired", None)),
        SendOutcome::NotSent(NotSent::Cancelled) => Some(end(ResStatus::Cancelled, "cancelled", None)),
        SendOutcome::NotSent(NotSent::Connect(m)) => Some(end(ResStatus::Failed, "ble_down", Some(m))),
        SendOutcome::NotSent(NotSent::Handshake(m)) => Some(end(ResStatus::Failed, "no_session", Some(m))),
        SendOutcome::Replied(CarReply::Refused(m)) => Some(end(ResStatus::Refused, "car_refused", Some(m))),
        _ => None,
    }
}

