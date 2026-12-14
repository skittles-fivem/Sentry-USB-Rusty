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
use sentryusb_carlink::payload::{BleState, BleWhy, ResStatus};
use sentryusb_carlink::registry::{self, Resolved, Wake};
use sentryusb_tesla_ble::carlink::cmd::{CarCmd, EST_MS_VCSEC};
use sentryusb_tesla_ble::carlink::lease::{CarReply, ErrKind, NotSent, Op, OpReply, Reply, SendOutcome, UnknownWhy};
use sentryusb_tesla_ble::carlink::read::{Bcs, DriveSnap, ReadWhat, ShiftFull, Sleep, Snap, WhitelistEntry};

use sentryusb_carlink::encoding::ItemId;
use sentryusb_carlink::payload::{ItemBody, Origin, ResSched};
use sentryusb_carlink::registry::SchedArgs;
use sentryusb_carlink::sched::RawCarItem;

use super::env::Env;
use super::heat::{NOT_SAVED, Ready};
use super::link::SentMark;
use super::sched::{SchedStore, SmRefusal};
use super::warmup::{StopPlan, TestPlan, WarmupCtl};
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
    /// D.6 `sched` (the car-item S verbs).
    pub sched: Option<ResSched>,
}

/// One reading, for the status cache and the Sentry hold.
pub(crate) enum Observed<'a> {
    Bcs { bcs: &'a Bcs, at_mono: u64 },
    Drive { drive: &'a DriveSnap, at_mono: u64 },
    /// Any other infotainment reading.
    Snap { snap: &'a Snap, at_mono: u64 },
    Hello { vcsec: bool, infotainment: bool, at_mono: u64 },
}

pub(crate) trait SideFx: Send + Sync {
    /// After the gate passed, right before the first action send. An error
    /// ends the command `failed`/`internal` with nothing sent.
    fn before_first_send(&self, job: &Job) -> Result<(), String>;
    /// Every reading any lease made.
    fn observed(&self, r: &Observed<'_>);
    /// The schedule store (the car-item S verbs, P4.7). None: they fail
    /// `internal` with nothing sent.
    fn sched(&self) -> Option<&SchedStore> {
        None
    }
    /// The warm-up (the two test verbs, P4.10).
    fn warm(&self) -> Option<&dyn WarmupCtl> {
        None
    }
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

/// A not-done final after a written try that got no usable answer: it says
/// so, whatever ended the command. The status and code stay; the cause is
/// kept, cut so the whole fits D.6's length.
fn maybe_done(mut e: End) -> End {
    const TAIL: &str = "; a send got no usable reply; it may have happened";
    e.msg = Some(match e.msg {
        Some(m) if m == MAYBE_DONE || m == CANCEL_MAYBE => m,
        Some(m) if !m.is_empty() => m.chars().take(MSG_MAX - TAIL.len()).collect::<String>() + TAIL,
        _ if e.status == ResStatus::Cancelled => CANCEL_MAYBE.into(),
        _ => MAYBE_DONE.into(),
    });
    e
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
    /// A written try had no usable answer (I.5): every later end that is not
    /// `done` says "it may have happened".
    unanswered: bool,
    hold_called: bool,
    /// `warmup-test-stop`'s gate found the car asleep and nothing was sent
    /// (Q105, Q110: every recorded heating ends).
    stop_found_asleep: bool,
    /// `warmup-test-start`'s own start once it is planned: its number and
    /// method ("may be heating" is saved right before its first send).
    heat_start: Option<(u64, sentryusb_carlink::payload::How)>,
    /// The warm-up refused that start right before its frame: nothing went out.
    start_not_wanted: bool,
    last_bcs: Option<Timed<Bcs>>,
    before: Obj,
    /// The `wake` verb's `after`: its last poll.
    after_fixed: Option<Obj>,
    plan: Option<VerbPlan>,
    /// D.6 `sched` of a car-item S verb.
    sched: Option<ResSched>,
}

/// Run one car verb. Never panics; every path gives a final.
pub(crate) async fn run(job: &Job, port: &dyn CarPort, env: &dyn Env, cancel: &Arc<Cancel>, fx: &dyn SideFx) -> CarResult {
    let mut x = Exec::new(job, port, env, cancel, fx);
    let e = x.go().await;
    x.finish(e).await
}

/// Run `warmup-test-start` or `warmup-test-stop` (the caller does not hold the
/// BLE: `ble` is its lock). Everything that can take long is waited for without
/// the BLE, because what is waited for may need it: a start waits for an off on
/// its way (or that off would end the new test), a stop for a start that began
/// before it (v1.3.2), then both for the shared manual turn, like the runners,
/// which take the turn before the BLE. With the BLE it looks again; when
/// something began in between it gives both back and waits again. All of it is
/// bounded by the deadline (`expired`) and the cancel.
pub(crate) async fn run_warmup(
    job: &Job,
    port: &dyn CarPort,
    env: &dyn Env,
    cancel: &Arc<Cancel>,
    fx: &dyn SideFx,
    ble: &tokio::sync::Mutex<()>,
) -> CarResult {
    let mut x = Exec::new(job, port, env, cancel, fx);
    let (Some(start), Some(warm)) = (x.warm_verb(), fx.warm()) else {
        return x.finish(end(ResStatus::Failed, "internal", Some("the warm-up is not running"))).await;
    };
    // I.5 v1.3 (Q110): `warmup-test-*` carry `warmup_state` in `before` and
    // `after` on every final that follows `accepted`, nothing sent included.
    x.before = warm_key(warm);
    x.after_fixed = Some(warm_key(warm));
    // S.3 v1.3 (Q111): the hold of a Stop is saved first of all, whatever the
    // final (only with warm-up heating on record, a start being sent included).
    let sending = if start { warm.start_in_flight(job.head.id) } else { warm.stop_in_flight() };
    let e = x.warmup_go(start, warm, sending.seq(), ble).await;
    let r = x.finish(e).await;
    drop(sending);
    r
}

impl<'a> Exec<'a> {
    fn new(job: &'a Job, port: &'a dyn CarPort, env: &'a dyn Env, cancel: &'a Arc<Cancel>, fx: &'a dyn SideFx) -> Self {
        Exec {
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
            unanswered: false,
            hold_called: false,
            stop_found_asleep: false,
            heat_start: None,
            start_not_wanted: false,
            last_bcs: None,
            before: Obj::new(),
            after_fixed: None,
            plan: None,
            sched: None,
        }
    }

    /// The final of a run that ended with `e`.
    async fn finish(mut self, e: End) -> CarResult {
        let x = &mut self;
        let after = if x.sent || x.after_fixed.is_some() { x.after().await } else { Obj::new() };
        if let Some(l) = x.lease.take() {
            l.bye().await;
        }
        let mut code = e.code;
        // D.6 "before was the target" (SPEC-Q67: the send still happened).
        if e.status == ResStatus::Done && code == "ok" && x.plan.as_ref().is_some_and(|p| verbs::at_target(&x.before, &p.target)) {
            code = "already";
        }
        let keys = x.job.resolved.row.state_keys;
        CarResult {
            status: e.status,
            code: code.to_string(),
            msg: e.msg,
            woke: x.woke,
            attempts: x.attempts,
            before: only_keys(&x.before, keys),
            after: only_keys(&after, keys),
            may_have_run: x.ran,
            sched: x.sched.take(),
        }
    }
}

/// Wait for `what` without holding the BLE. A cancel ends the wait
/// `cancelled`, the D.3 deadline `expired`; either way nothing is sent.
/// Looks in short steps so both are seen.
async fn bounded<T>(job: &Job, env: &dyn Env, cancel: &Cancel, what: impl std::future::Future<Output = T>) -> Result<T, End> {
    const STEP_MS: u64 = 250;
    tokio::pin!(what);
    loop {
        if cancel.is_set() {
            return Err(end(ResStatus::Cancelled, "cancelled", None));
        }
        let left = job.deadline_ms.saturating_sub(env.now_ms());
        if left == 0 {
            return Err(end(ResStatus::Expired, "expired", None));
        }
        if let Ok(v) = tokio::time::timeout(std::time::Duration::from_millis(left.min(STEP_MS)), what.as_mut()).await {
            return Ok(v);
        }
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
                self.fx.observed(&match &s {
                    Snap::Drive(d) => Observed::Drive { drive: d, at_mono: t1 },
                    _ => Observed::Snap { snap: &s, at_mono: t1 },
                });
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
            // I.5 v1.3 (Q110): `warmup-test-*` report `warmup_state` from the
            // Pi's own record after the command, on every final.
            if self.warm_verb().is_some()
                && let Some(w) = self.fx.warm()
            {
                return warm_key(w);
            }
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
        let car = self.env.car(self.now());
        match car.ble {
            BleState::NoKey => Some(end(ResStatus::Failed, "no_session", Some("the Pi has no paired BLE key"))),
            BleState::Error | BleState::AdapterOff => {
                let msg = match car.ble_why {
                    Some(BleWhy::TelemetryOff) => "Bluetooth telemetry is off on the Pi",
                    Some(BleWhy::NoAnswerYet) => "the Pi has no answer from the car over Bluetooth on record yet",
                    Some(BleWhy::RepairRequired) => "the Pi must be paired with the car again",
                    Some(BleWhy::Paused) => "Bluetooth on the Pi is paused while it keeps the car awake",
                    Some(BleWhy::Reconnecting) => "the Pi is reconnecting to the car",
                    None => "Bluetooth on the Pi is not working",
                };
                Some(end(ResStatus::Failed, "ble_down", Some(msg)))
            }
            BleState::Connected | BleState::Connecting => None,
        }
    }

    /// [`run_warmup`] after the hold: the waits, then the verb with the turn
    /// and the BLE. The lease is closed before the BLE is given back.
    async fn warmup_go(&mut self, start: bool, warm: &dyn WarmupCtl, seq: u64, ble: &tokio::sync::Mutex<()>) -> End {
        const FOREVER: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
        let (job, env, cancel) = (self.job, self.env, self.cancel);
        loop {
            if warm.must_wait(seq)
                && let Err(e) = bounded(job, env, cancel, warm.wait_clear(seq, FOREVER)).await
            {
                return e;
            }
            // A Stop with no warm-up heating on record is answered from the
            // record, before the cancel, deadline and Bluetooth checks: it
            // needs no Bluetooth (S.3, E.2 "Answers before the wake").
            if !start && !warm.warmup_heating_on_record() {
                return end(ResStatus::Done, "already", None);
            }
            if let Some(e) = self.pre_checks() {
                return e;
            }
            // P4.10: the shared-manual rule. The plan (join, shared stop) and
            // the send happen under the same turn the battery-heat runner and
            // the Pi page take, in their order: the turn, then the BLE.
            let _turn = match bounded(job, env, cancel, warm.turn(FOREVER)).await {
                Ok(t) => t,
                Err(e) => return e,
            };
            let _ble = match bounded(job, env, cancel, ble.lock()).await {
                Ok(g) => g,
                Err(e) => return e,
            };
            let e = if warm.must_wait(seq) { None } else { self.warmup_test(start, warm, seq).await };
            if let Some(l) = self.lease.take() {
                l.bye().await;
            }
            if let Some(e) = e {
                return e;
            }
        }
    }

    /// `Some(start)` for `warmup-test-start` / `warmup-test-stop`.
    fn warm_verb(&self) -> Option<bool> {
        match self.job.resolved.row.verb {
            "warmup-test-start" => Some(true),
            "warmup-test-stop" => Some(false),
            _ => None,
        }
    }

    async fn go(&mut self) -> End {
        if let Some(e) = self.pre_checks() {
            return e;
        }
        if self.job.resolved.row.s_verb() {
            return self.s_verb().await;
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
        // The lease the read above left open: an op on it that breaks may have
        // been written (as in `send_tries`).
        let open = self.lease.is_some();
        let o = match self.op(Op::Wake { not_after }).await {
            Ok(OpReply { r: Reply::Send(o), .. }) => o,
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return end(ResStatus::Failed, "ble_down", Some(&msg)),
            Ok(_) => return end(ResStatus::Failed, "internal", Some("unexpected answer to wake")),
            Err(e) if open => broken_send(&e),
            Err(e) => return end(ResStatus::Failed, "ble_down", Some(&e.to_string())),
        };
        if matches!(o, SendOutcome::Replied(_) | SendOutcome::NotExecuted(_) | SendOutcome::Unknown { .. } | SendOutcome::WaitingForTap) {
            // The wake verb's wake is its action (SPEC-Q65); its after read is owed.
            self.attempts += 1;
            self.sent = true;
        }
        if let Some(e) = wake_send_end(&o) {
            return e;
        }
        // I.5: what a cancel and the other ends say after this wake: answered OK,
        // or the code of one with no usable answer.
        let unanswered = match &o {
            SendOutcome::Unknown { why: UnknownWhy::Timeout, .. } => Some("timeout"),
            SendOutcome::Unknown { .. } | SendOutcome::WaitingForTap => Some("ble_error"),
            _ => None,
        };
        let answered_ok = matches!(o, SendOutcome::Replied(_));
        self.ran = answered_ok || unanswered.is_some();
        self.woke = true;
        let r = self.poll_awake(0).await;
        self.after_fixed = Some(match self.last_bcs {
            Some(b) => verbs::state(keys, &Reading::Bcs(&b.v), &self.job.args),
            None => verbs::state(keys, &Reading::None, &self.job.args),
        });
        match (r, unanswered) {
            (Ok(()), _) => end(ResStatus::Done, "ok", None),
            (Err(e), None) if e.status == ResStatus::Cancelled && answered_ok => end(ResStatus::Done, "ok", None),
            (Err(e), Some(code)) if e.status == ResStatus::Cancelled => end(ResStatus::Failed, code, Some(CANCEL_MAYBE)),
            (Err(e), Some(_)) => maybe_done(e),
            (Err(e), None) => e,
        }
    }

    /// The E.2 gate on fresh reads, once, sending nothing (the car-item S
    /// verbs run it before their fresh read, S.3 step 2; `send_loop` runs it
    /// again before every send).
    async fn gate_only(&mut self, est: u64) -> Option<End> {
        let resolved: Resolved = self.job.resolved;
        let mut gate_bcs: Read<BcsRead> = match self.last_bcs {
            Some(b) => Read::Ok(bcs_read(&b)),
            None => Read::NotRead,
        };
        let mut gate_drive: Read<DriveRead> = Read::NotRead;
        loop {
            if self.cancel.is_set() {
                return Some(end(ResStatus::Cancelled, "cancelled", None));
            }
            if !self.deadline_allows(0, est) {
                return Some(end(ResStatus::Expired, "expired", None));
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
                Gate::Need(NeedRead::Drive) if self.job.accepted_sent.get().is_none() => {
                    tokio::time::sleep(std::time::Duration::from_millis(ACCEPTED_POLL_MS)).await;
                }
                Gate::Need(NeedRead::Drive) => gate_drive = self.read_drive().await,
                Gate::Refuse(r) => {
                    let msg = match r {
                        park::ParkRefusal::Precondition => Some("the car is asleep"),
                        _ => None,
                    };
                    return Some(end(ResStatus::Refused, r.code(), msg));
                }
                Gate::Exempt | Gate::PassAsleep | Gate::Pass => return None,
            }
        }
    }

    /// Steps 5 and 6, with the retries. Every end that is not `done` after a
    /// try with no usable answer says that it may have happened. A later try
    /// that was not run or not sent does not clear that (`unanswered`). The key-card
    /// wait has its own words.
    async fn send_loop(&mut self, cmd: &CarCmd) -> End {
        let e = self.send_tries(cmd).await;
        if self.unanswered && e.status != ResStatus::Done && verbs::confirm(cmd) != Confirm::Whitelist { maybe_done(e) } else { e }
    }

    async fn send_tries(&mut self, cmd: &CarCmd) -> End {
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
        // Only the code: `send_loop` adds the words for any earlier such try.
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
            // E.1 v1.3 (Q105, Q110): `warmup-test-stop` never wakes and sends
            // nothing to a sleeping car, which is not heating. This holds on a
            // retry too: a car that fell asleep after a failed send gets nothing.
            if pass == Gate::PassAsleep && resolved.row.verb == "warmup-test-stop" {
                self.stop_found_asleep = true;
                return end(ResStatus::Done, "already", None);
            }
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
                // A heating start: "may be heating" is saved before the frame
                // goes out, unless a cancel or an off switch came meanwhile.
                // When it cannot be saved nothing is sent either.
                if let (Some((seq, how)), Some(warm)) = (self.heat_start, self.fx.warm()) {
                    match warm.before_start(seq, how) {
                        Ready::Go => {}
                        Ready::NotWanted => {
                            self.start_not_wanted = true;
                            return end(ResStatus::Cancelled, "cancelled", None);
                        }
                        Ready::NotSaved => return end(ResStatus::Failed, "internal", Some(NOT_SAVED)),
                    }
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
                // Only `Invalid` (above) is made before anything is written; no
                // other kind belongs to a send, so it may have been written.
                Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => SendOutcome::Unknown { why: UnknownWhy::Transport, msg },
                Ok(_) => {
                    (self.ran, self.unanswered) = (true, true);
                    return end(ResStatus::Failed, "internal", Some("unexpected answer to send"));
                }
                // The helper broke while the send was out: it may have been written.
                Err(e) => broken_send(&e),
            };
            let mut wait = RETRY_WAIT_MS;
            match outcome {
                SendOutcome::Replied(r) => {
                    self.attempts += 1;
                    self.sent = true;
                    // I.6 Undo: never cleared once an earlier try may have run.
                    let took = matches!(&r, CarReply::Ok) || matches!(&r, CarReply::Already(m) if already_fits(cmd, m));
                    self.ran |= took;
                    if took && matches!(cmd, CarCmd::BatteryPrecondition { on: false }) {
                        crate::battery_heat::off_accepted();
                    }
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
                    (self.ran, self.unanswered) = (true, true);
                    let (code, msg) = match outcome {
                        SendOutcome::Unknown { why: UnknownWhy::Timeout, msg } => ("timeout", msg),
                        SendOutcome::Unknown { msg, .. } => ("ble_error", msg),
                        _ => ("ble_error", "the car answered WAIT and gave no final answer".to_string()),
                    };
                    // I.5: a verb that must not run twice is never resent
                    // after an ambiguous outcome.
                    if once {
                        // I.5 "Cancel": a cancel that came meanwhile says so.
                        let m = if self.cancel.is_set() { CANCEL_MAYBE } else { MAYBE_DONE };
                        return end(ResStatus::Failed, code, Some(m));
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

// ---------------------------------------------------------------- piece 4: the S verbs

/// The S.3 read-back must finish this long after the write.
const READ_BACK_MS: u64 = 15_000;
const NOT_KEPT: &str = "The car did not keep the change";
const NOT_READ_BACK: &str = "Sent; not read back yet";
const PLUG_IN_FIRST: &str = "Plug in the car first";
const SHARED_HEAT: &str = "Heating continues for a battery-heat schedule";
const SLEEP_UNKNOWN: &str = "could not tell whether the car is asleep";

fn refusal_end(r: &SmRefusal) -> (End, Option<ResSched>) {
    match r {
        SmRefusal::Conflict { ver, item } => {
            (end(ResStatus::Refused, "changed_on_pi", None), Some(ResSched { ver: *ver, item: *item, read_back_failed: false }))
        }
        SmRefusal::BadArgs => (end(ResStatus::Refused, "bad_args", Some("base_version is above the Pi's list version")), None),
        SmRefusal::Precondition(m) => (end(ResStatus::Refused, "precondition", Some(m)), None),
        SmRefusal::Failed(m) => (end(ResStatus::Failed, "internal", Some(m)), None),
    }
}

/// The car command that writes `raw` (an add or an edit, S.3 step 2).
pub(crate) fn write_cmd(raw: &RawCarItem) -> CarCmd {
    match raw.clone() {
        RawCarItem::Charge { id, name, days_of_week, start_enabled, start_time, end_enabled, end_time, one_time, enabled, lat, lon } => {
            CarCmd::ChargeScheduleAdd {
                id,
                name,
                days: u8::try_from(days_of_week).unwrap_or(0),
                start: start_enabled.then(|| u16::try_from(start_time).unwrap_or(u16::MAX)),
                end: end_enabled.then(|| u16::try_from(end_time).unwrap_or(u16::MAX)),
                one_time,
                enabled,
                lat,
                lon,
            }
        }
        RawCarItem::Precond { id, name, days_of_week, precondition_time, one_time, enabled, lat, lon } => CarCmd::PrecondScheduleAdd {
            id,
            name,
            days: u8::try_from(days_of_week).unwrap_or(0),
            precondition_time: u16::try_from(precondition_time).unwrap_or(u16::MAX),
            one_time,
            enabled,
            lat,
            lon,
        },
    }
}

fn read_fail_code(kind: Option<ErrKind>) -> &'static str {
    match kind {
        Some(ErrKind::Timeout) => "timeout",
        Some(ErrKind::Handshake) => "no_session",
        _ => "ble_error",
    }
}

impl Exec<'_> {
    /// The S verbs in the executor: the car-item edits (P4.7) and the two
    /// warm-up test verbs (P4.10). Pi-only edits never come here (queue).
    async fn s_verb(&mut self) -> End {
        let verb = self.job.resolved.row.verb;
        if self.warm_verb().is_some() {
            return end(ResStatus::Failed, "internal", Some("the warm-up is not running"));
        }
        let Some(store) = self.fx.sched() else {
            return end(ResStatus::Failed, "internal", Some("the schedule store is not running"));
        };
        let args = match sentryusb_carlink::registry::sched_args(verb, &self.job.args) {
            Some(Ok(a)) => a,
            _ => return end(ResStatus::Failed, "internal", Some("could not read the schedule command")),
        };
        // E.2 "Answers before the wake" (v1.3, Q112): the conflict rule and
        // the add limits ("Too many schedules") before any car contact. A
        // conflict now stays one after any read (an item that is missing or
        // newer than `base_version` can only get newer), so the car is not
        // woken for it; both are checked again after the fresh read.
        if let Err(r) = store.conflict(&args) {
            let (e, sched) = refusal_end(&r);
            self.sched = sched;
            return e;
        }
        match self.op(Op::Hello).await {
            Ok(OpReply { t1, r: Reply::Hello { vcsec, infotainment, .. }, .. }) => {
                self.fx.observed(&Observed::Hello { vcsec, infotainment, at_mono: t1 });
            }
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return end(ResStatus::Failed, "ble_down", Some(&msg)),
            Ok(_) => return end(ResStatus::Failed, "internal", Some("unexpected answer to hello")),
            Err(e) => return end(ResStatus::Failed, "ble_down", Some(&e.to_string())),
        }
        let Some(b) = self.read_bcs().await else {
            return end(ResStatus::Refused, "gear_unknown", Some("could not read the car's state"));
        };
        let est = sentryusb_tesla_ble::carlink::cmd::EST_MS_INFOTAINMENT;
        if b.v.sleep == Sleep::Asleep
            && let Some(e) = self.auto_wake(est).await
        {
            return e;
        }
        // S.3 step 2: the Park gate, then a fresh read started after `accepted`.
        if let Some(e) = self.gate_only(est).await {
            return e;
        }
        // S.3 step 1's lock, taken before the fresh read and held until the
        // read-back is recorded: no other car write (the Pi page) and no
        // unlocked read can land between this read and this write.
        let remaining = self.job.deadline_ms.saturating_sub(self.now());
        let Ok(_edit) = tokio::time::timeout(std::time::Duration::from_millis(remaining), store.edit.lock()).await else {
            return end(ResStatus::Expired, "expired", None);
        };
        let raw = match self.read_lists().await {
            Ok(r) => r,
            Err(kind) => return end(ResStatus::Failed, read_fail_code(kind), Some("could not read the car's schedules")),
        };
        // The read differs from the Pi's copy: recorded (and published) first.
        store.car_read(&raw, self.now());
        if let Err(r) = store.conflict(&args) {
            let (e, sched) = refusal_end(&r);
            self.sched = sched;
            return e;
        }
        let ver_before = store.ver();
        // The item and the command (B.1a id for an add, the raw-name rule).
        let (item, cmd, expect) = match &args {
            SchedArgs::Add { body, .. } => {
                let ids: Vec<u64> = raw.iter().map(|r| match r {
                    RawCarItem::Charge { id, .. } | RawCarItem::Precond { id, .. } => *id,
                }).collect();
                let id = sentryusb_carlink::sched::next_car_id(self.now() / 1000, &ids);
                let item = match body {
                    ItemBody::Charge { .. } => ItemId::Charge(id),
                    _ => ItemId::Precond(id),
                };
                let Some(w) = sentryusb_carlink::sched::raw_for_write(item, body, None) else {
                    return end(ResStatus::Failed, "internal", Some("not a car schedule"));
                };
                (item, write_cmd(&w), sentryusb_carlink::sched::normalise_car_item(&w).ok().map(|(_, b)| b))
            }
            SchedArgs::Edit { item, body, .. } => {
                let fresh = raw.iter().find(|r| r.item_id() == *item).map(|r| r.name().to_string());
                let Some(w) = sentryusb_carlink::sched::raw_for_write(*item, body, fresh.as_deref()) else {
                    // `lc`/`ld` (Q109): not read or written by this build; the
                    // conflict rule already refused them (not in the list).
                    return end(ResStatus::Failed, "internal", Some("this schedule cannot be written by this build"));
                };
                (*item, write_cmd(&w), sentryusb_carlink::sched::normalise_car_item(&w).ok().map(|(_, b)| b))
            }
            SchedArgs::Delete { item, .. } => {
                let cmd = match item {
                    ItemId::Charge(id) => CarCmd::ChargeScheduleRemove { id: *id },
                    ItemId::Precond(id) => CarCmd::PrecondScheduleRemove { id: *id },
                    _ => return end(ResStatus::Failed, "internal", Some("not a car schedule")),
                };
                (*item, cmd, None)
            }
            SchedArgs::WarmupSet { .. } => return end(ResStatus::Failed, "internal", Some("warmup-set is Pi-only")),
        };
        let delete = matches!(args, SchedArgs::Delete { .. });
        if !delete && expect.is_none() {
            return end(ResStatus::Failed, "internal", Some("the schedule cannot be written"));
        }
        store.begin_write();
        let e = self.send_loop(&cmd).await;
        if e.status != ResStatus::Done {
            return e;
        }
        // The read-back (not a send: it may run past the deadline, but must
        // finish within 15 s after the write).
        let back = tokio::time::timeout(std::time::Duration::from_millis(READ_BACK_MS), self.read_lists()).await;
        let now = self.now();
        let back = match back {
            Ok(Ok(r)) => r,
            _ => {
                store.set_unconfirmed(item, Origin::Sm, expect.as_ref(), now);
                self.sched = Some(ResSched { ver: ver_before, item, read_back_failed: true });
                return end(ResStatus::Done, "ok", Some(NOT_READ_BACK));
            }
        };
        let found = back.iter().filter_map(|r| sentryusb_carlink::sched::normalise_car_item(r).ok()).find(|(i, _)| *i == item).map(|(_, b)| b);
        let kept = match (&expect, &found) {
            (None, None) => true,
            (Some(want), Some(got)) => sentryusb_carlink::sched::body_equal(want, got),
            _ => false,
        };
        if !kept {
            store.car_read(&back, now);
            let e = end(ResStatus::Refused, "car_refused", Some(NOT_KEPT));
            // I.5 (v1.3.4): also when only a later try was answered.
            return if self.unanswered { maybe_done(e) } else { e };
        }
        let ver = store.car_write_read_back(&back, item, Origin::Sm, now).unwrap_or_else(|| store.ver());
        self.sched = Some(ResSched { ver, item, read_back_failed: false });
        e
    }

    /// Both schedule lists (B.1a: a new id is unique against both).
    async fn read_lists(&mut self) -> Result<Vec<RawCarItem>, Option<ErrKind>> {
        let mut out = Vec::new();
        match self.read(ReadWhat::ChargeSched).await? {
            Timed { v: Snap::ChargeSched(l), .. } => out.extend(l.iter().map(crate::schedules::raw_charge)),
            _ => return Err(Some(ErrKind::Other)),
        }
        match self.read(ReadWhat::PrecondSched).await? {
            Timed { v: Snap::PrecondSched(l), .. } => out.extend(l.iter().map(crate::schedules::raw_precond)),
            _ => return Err(Some(ErrKind::Other)),
        }
        Ok(out)
    }

    /// `warmup-test-start` / `warmup-test-stop` (S.3, P4.10, E.2 "Answers
    /// before the wake", v1.3 Q110). With heating on record (a Stop always
    /// has some by now: none was answered in `go`), BCS is read first and
    /// never wakes the car:
    /// - ASLEEP: every heating on record has ended (battery-heat runs
    ///   included). A Stop is `done`/`already` with nothing sent; a start
    ///   goes on as a new start.
    /// - a failed read: `refused`/`gear_unknown`, nothing sent, the record
    ///   kept. UNKNOWN is the same for a start; for a Stop it is not asleep.
    /// - awake: the record answers ("already", join, "Heating continues"),
    ///   else the start (plug check, gate, send) or the off (gate, send).
    ///
    /// With nothing on record a start takes the normal order: BCS (a failed
    /// read is `gear_unknown`), the wake, the plug check, the gate, the send.
    ///
    /// `None`: an off began meanwhile; the caller waits for it, then runs this
    /// again (nothing was sent).
    async fn warmup_test(&mut self, start: bool, warm: &dyn WarmupCtl, seq: u64) -> Option<End> {
        // The reads of an earlier round are too old for this one.
        self.last_bcs = None;
        // No contact with the car for a start that can't be saved. With heating
        // on record the answer may need no start: looked at below.
        let unsaved = || (start && !warm.can_save()).then(|| end(ResStatus::Failed, "internal", Some(NOT_SAVED)));
        if !warm.heating_on_record()
            && let Some(e) = unsaved()
        {
            return Some(e);
        }
        match self.op(Op::Hello).await {
            Ok(OpReply { t1, r: Reply::Hello { vcsec, infotainment, .. }, .. }) => {
                self.fx.observed(&Observed::Hello { vcsec, infotainment, at_mono: t1 });
            }
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return Some(end(ResStatus::Failed, "ble_down", Some(&msg))),
            Ok(_) => return Some(end(ResStatus::Failed, "internal", Some("unexpected answer to hello"))),
            Err(e) => return Some(end(ResStatus::Failed, "ble_down", Some(&e.to_string()))),
        }
        let on_record = if start { warm.heating_on_record() } else { warm.warmup_heating_on_record() };
        let Some(b) = self.read_bcs().await else {
            return Some(end(ResStatus::Refused, "gear_unknown", Some(SLEEP_UNKNOWN)));
        };
        match b.v.sleep {
            Sleep::Asleep => {
                // A sleeping car is not heating, whatever the record says.
                if on_record {
                    warm.asleep_ends_heating();
                }
                if !start {
                    // `none_already_if_asleep`: never woken, nothing sent.
                    return Some(end(ResStatus::Done, "already", None));
                }
                if let Some(e) = unsaved() {
                    return Some(e);
                }
                let est = sentryusb_tesla_ble::carlink::cmd::EST_MS_INFOTAINMENT;
                if let Some(e) = self.auto_wake(est).await {
                    return Some(e);
                }
            }
            // The Pi never answers "already" for heating it cannot check.
            Sleep::Unknown if start && on_record => {
                return Some(end(ResStatus::Refused, "gear_unknown", Some(SLEEP_UNKNOWN)));
            }
            Sleep::Unknown | Sleep::Awake => {}
        }
        if start { self.test_start(warm, seq).await } else { Some(self.test_stop(warm).await) }
    }

    async fn test_start(&mut self, warm: &dyn WarmupCtl, seq: u64) -> Option<End> {
        // The answers from the record come before the plug check (I.5 order).
        // The cancel flag is looked at under the lock that decides, so a kill
        // during the reads above never makes a test of what is on record.
        let how = match self.plan_start(warm, seq) {
            Ok(h) => h,
            Err(e) => return e,
        };
        if !warm.can_save() {
            return Some(end(ResStatus::Failed, "internal", Some(NOT_SAVED)));
        }
        // The plug pre-read: refused only when positively unplugged.
        let disconnected = matches!(
            self.read(ReadWhat::Charge).await,
            Ok(Timed { v: Snap::Charge(c), .. }) if c.charging_state.map(|s| s.as_car_name()) == Some("Disconnected")
        );
        if disconnected || warm.positively_unplugged() {
            return Some(end(ResStatus::Refused, "precondition", Some(PLUG_IN_FIRST)));
        }
        self.heat_start = Some((seq, how));
        let e = self.send_loop(&super::heat::command(how, true)).await;
        if self.start_not_wanted {
            // Nothing went out: a cancel, a block, or other heating went on
            // record since the plan. The plan made again says which (its own
            // "already"); one that would only start again ends here.
            (self.start_not_wanted, self.hold_called) = (false, false);
            return self.plan_start(warm, seq).map_or_else(|again| again, |_| Some(e));
        }
        if e.status == ResStatus::Done {
            warm.test_started(self.job.head.id, how, false, Some(seq));
        } else if !self.ran {
            // Over all its tries nothing ran. Otherwise (a try with no usable
            // answer, whatever a later one said) "may be heating" stays, and
            // the warm-up sends the off.
            warm.start_not_run(seq);
        }
        Some(e)
    }

    /// The method to start, or what answers without a start (`Err(None)`: an
    /// off is on its way, see [`Self::warmup_test`]).
    fn plan_start(&self, warm: &dyn WarmupCtl, seq: u64) -> Result<sentryusb_carlink::payload::How, Option<End>> {
        match warm.plan_test_start(self.job.head.id, seq, &|| self.cancel.is_set()) {
            TestPlan::Wait => Err(None),
            TestPlan::Cancelled => Err(Some(end(ResStatus::Cancelled, "cancelled", None))),
            // Q117: held automatic heating became this job's test; Q119: a
            // held-back test became this job's test started now (nothing sent).
            TestPlan::AlreadyAuto | TestPlan::AlreadyTest | TestPlan::AdoptedHeld | TestPlan::RestartedHeld => {
                Err(Some(end(ResStatus::Done, "already", None)))
            }
            TestPlan::Join => {
                warm.test_started(self.job.head.id, sentryusb_carlink::payload::How::Manual, true, Some(seq));
                Err(Some(end(ResStatus::Done, "already", None)))
            }
            TestPlan::Start(h) => Ok(h),
        }
    }

    async fn test_stop(&mut self, warm: &dyn WarmupCtl) -> End {
        let how = match warm.plan_test_stop() {
            StopPlan::NotHeating => return end(ResStatus::Done, "already", None),
            StopPlan::Shared(h) => {
                warm.stopped(h);
                return end(ResStatus::Done, "ok", Some(SHARED_HEAT));
            }
            StopPlan::Stop(h) => h,
        };
        let e = self.send_loop(&super::heat::command(how, false)).await;
        if self.stop_found_asleep {
            // The gate's own read found the car asleep (`send_loop` sends
            // nothing then): a sleeping car is not heating.
            warm.asleep_ends_heating();
        } else if e.status == ResStatus::Done {
            warm.stopped(how);
        } else if e.code == "car_refused" {
            warm.stop_refused(how);
        }
        e
    }
}

/// The `warmup_state` key of `warmup-test-*` results (I.5).
fn warm_key(w: &dyn WarmupCtl) -> Obj {
    let mut o = Obj::new();
    o.push("warmup_state", Value::Str(w.wire_state().to_string()));
    o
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

/// What a send (or the `wake` verb's wake) whose op broke the lease came to: it
/// may have been written, and nothing usable came back (I.5).
fn broken_send(e: &PortError) -> SendOutcome {
    match e {
        PortError::OpTimeout => SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no answer".into() },
        e => SendOutcome::Unknown { why: UnknownWhy::Transport, msg: e.to_string() },
    }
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

