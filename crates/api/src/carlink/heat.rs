//! The one way the Pi's own heating automation (Winter battery warm-up, battery
//! heat schedules, and the warm-up's Test now) sends a heating start or stop
//! (design P4.11). Used whether or not Sentry Mate is paired.
//!
//! - [`start`]: the E.2 gate on fresh reads before the send (BCS, then a
//!   GVD.Drive read started after the decision, both finished ≤ 2 s before the
//!   send). An unknown gear never starts heating. A sleeping car is woken only
//!   when the no-wake-loop limiter allows it (E.2, Q16).
//! - [`stop`]: not gated and never wakes: `park::heat_stop` decides on reads
//!   taken for this stop (E.2 stop rule, v1.3.4): a positive ASLEEP read sends
//!   nothing and the heating counts as ended (Q105); otherwise `manual` is
//!   always stopped, and `climate`/`max` are stopped when GVD.Drive shows Park
//!   and released (nothing sent) when it shows anything else. A gear that can't
//!   be read decides nothing: the heating stays on record and the runner tries
//!   again; past the 2-hour cap, and only after several passes that could not
//!   read it either, the heating ends as an error. A failed or UNKNOWN BCS read
//!   is not asleep.
//!
//! - a start says whether it is a first start or the 20-min re-send of heating
//!   on record ([`StartKind`]), and asks its owner right before each write
//!   whether it is still wanted ([`StartReq::before_send`]); the owner saves
//!   "may be heating" there, so a start whose answer never comes is never
//!   taken for "nothing is heating".
//! - while a storage failure has stopped the car-control service (D.3) no start
//!   is sent at all ([`block_starts`]); stops still are.
//!
//! The BLE lease is the executor's: every user holds the service's BLE mutex
//! (P3.6), so a heating send never overlaps a Sentry Mate command.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sentryusb_carlink::park::{self, BcsRead, DriveRead, Gate, GateInput, HeatStop, NeedRead, ParkRefusal, Read, Shift};
use sentryusb_carlink::payload::How;
use sentryusb_carlink::registry::{Lookup, Resolved, lookup};
use sentryusb_tesla_ble::carlink::cmd::CarCmd;
use sentryusb_tesla_ble::carlink::lease::{CarReply, ErrKind, NotSent, Op, OpReply, Reply, SendOutcome};
use sentryusb_tesla_ble::carlink::read::{ReadWhat, Sleep, Snap};

use super::env::{Env, RealEnv};
use super::port::{CarPort, Cancel, HelperPort, Lease};
use crate::winter_precondition::Outcome;

/// The allowance for an op to reach the session (as the executor's).
const SEND_ALLOWANCE_MS: u64 = 300;
/// A start waits at most this long for the BLE (the runner retries next pass).
const START_SLOT_WAIT: Duration = Duration::from_secs(5);
/// A stop (safety stops included) waits this long for the BLE.
const STOP_SLOT_WAIT: Duration = Duration::from_secs(30);
/// After a wake, BCS is polled every second for at most this long.
const WAKE_POLL_MS: u64 = 1000;
const WAKE_MAX_MS: u64 = 20_000;
/// At most one wake per key in this long (E.2, Q16).
const WAKE_EVERY_MS: u64 = 10 * 60_000;
/// Gate rounds (reads) and guarded sends before giving up for this pass.
const GATE_ROUNDS: u32 = 8;
const SENDS: u32 = 3;

/// What a heating start is for: the limiter is per key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum HeatKey {
    /// A warm-up window occurrence (the local day it started).
    Window(i32),
    BatteryHeat { id: u64, occurrence: Option<i32> },
    /// A test run (the Pi page's Test now, or `warmup-test-start`).
    Test(u64),
}

/// Which start this is, for a car found asleep (E.2, Q105, Q110).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartKind {
    /// A new start: it wakes a sleeping car when the limiter allows it.
    First,
    /// The 20-min re-send of heating on record: a sleeping car is not heating,
    /// so that heating has ended; nothing is sent and the car is not woken.
    Resend,
}

/// The owner's last word right before a start's frame goes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ready {
    /// Still wanted, and "may be heating" is on disk.
    Go,
    /// No longer wanted: nothing is sent.
    NotWanted,
    /// "May be heating" could not be saved: nothing is sent, or a restart would
    /// leave the car heating with no end rule.
    NotSaved,
}

/// Why a start was not sent ([`Ready::NotSaved`]), in an owner's words.
pub(crate) const NOT_SAVED: &str = "the Pi could not save its state (storage full or read-only)";

/// One start to send.
pub(crate) struct StartReq<'a> {
    pub how: How,
    pub key: HeatKey,
    pub kind: StartKind,
    /// Asked before the car is contacted at all: whether the owner's state can
    /// be saved now. "No" ends the start like [`Ready::NotSaved`], so a Pi whose
    /// storage is full does not read (or wake) the car at every try.
    pub can_save: &'a (dyn Fn() -> bool + Send + Sync),
    /// Asked right before each write, after the gate passed: whether the start
    /// is still wanted (no Stop since it was decided, the run it repeats still
    /// on record). It also saves "may be heating" before the frame goes out,
    /// so a power cut in that moment leaves the mark.
    pub before_send: &'a (dyn Fn() -> Ready + Send + Sync),
    /// The start's own BCS reading said ASLEEP, before any wake: every heating
    /// on record (and "may be heating") has ended.
    pub asleep: &'a (dyn Fn() + Send + Sync),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartOutcome {
    /// The start was sent: the car's answer (with the car's words on a refusal).
    Sent(Outcome, Option<String>),
    /// No longer wanted when its turn came ([`StartReq::before_send`]): nothing
    /// sent, not an error.
    NotWanted,
    /// A re-send found the car asleep: nothing sent, no wake, and every heating
    /// on record has ended.
    Asleep,
    /// A storage failure stopped the car-control service (D.3): no heating
    /// start of any kind.
    Blocked,
    /// The gate refused: R/N/D on a fresh read.
    NotInPark,
    /// The gate refused: the gear could not be known (E.2 step 3).
    GearUnknown,
    /// The car is asleep and the limiter allows no wake now.
    NoWake,
    /// The BLE is busy (a Sentry Mate command); try again next pass.
    Busy,
    /// A GVD.Charge read taken for this start positively says no cable is
    /// plugged in: heating never starts off the plug.
    Unplugged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    Sent(Outcome, Option<String>),
    /// `climate`/`max`, and a good read says the car is not in Park: nothing
    /// sent; the heating is no longer the Pi's own.
    Released,
    /// `climate`/`max`, and the gear could not be read: nothing sent, and the
    /// heating stays on record. What an owner reads, without what comes next.
    Retry(String),
    /// The same on the last try: nothing sent, and the heating ends as an
    /// error. What an owner reads.
    GaveUp(String),
    /// The car is asleep: a sleeping car is not heating (Q105).
    NothingToStop,
    /// The run it was decided for is no longer the one on record: nothing sent.
    NotWanted,
}

/// The heating verb's registry row, for the gate (E.2: these rows are gated).
fn resolved(how: How) -> Resolved {
    let (verb, args): (&str, &[u8]) = match how {
        How::Manual => ("battery-precondition", br#"{"on":true}"#),
        How::Climate => ("climate-on", b"{}"),
        How::Max => ("defrost-max", br#"{"on":true}"#),
    };
    let Lookup::Row(row) = lookup(verb) else { unreachable!("{verb} is a registry row") };
    let args = sentryusb_carlink::json::parse_object(args, &sentryusb_carlink::json::ParseOptions::PAYLOAD)
        .unwrap_or_else(|_| unreachable!("fixed args"));
    row.resolve(&args).unwrap_or_else(|_| unreachable!("fixed args resolve"))
}

pub(crate) fn command(how: How, on: bool) -> CarCmd {
    match how {
        How::Manual => CarCmd::BatteryPrecondition { on },
        How::Climate => CarCmd::Climate { on },
        How::Max => CarCmd::DefrostMax { on },
    }
}

/// The helper verb name, for the journal only: an owner reads [`Ask`]'s words.
pub(crate) fn verb_name(how: How, on: bool) -> &'static str {
    match (how, on) {
        (How::Manual, true) => "manual-precondition-start",
        (How::Manual, false) => "manual-precondition-stop",
        (How::Climate, true) => "climate-on",
        (How::Climate, false) => "climate-off",
        (How::Max, true) => "precondition-max-on",
        (How::Max, false) => "precondition-max-off",
    }
}

/// Longest message an owner sees (D.6 and S.5 `msg`).
const TEXT_MAX: usize = 200;

/// What the car is asked to do, in the words an owner reads. Every message
/// about a heating command is built here, so none names a helper verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ask {
    pub how: How,
    pub on: bool,
}

impl Ask {
    pub(crate) fn words(self) -> &'static str {
        match (self.how, self.on) {
            (How::Manual, true) => "start battery heating",
            (How::Manual, false) => "stop battery heating",
            (How::Climate, true) => "turn climate on",
            (How::Climate, false) => "turn climate off",
            (How::Max, true) => "turn Max (Defrost) on",
            (How::Max, false) => "turn Max (Defrost) off",
        }
    }

    /// What a command that did not go well ended as, without a cause.
    pub(crate) fn outcome(self, o: Outcome) -> String {
        match o {
            Outcome::Refused => format!("The car refused to {}", self.words()),
            Outcome::Unknown => format!("The car did not answer when asked to {}; it may have happened", self.words()),
            Outcome::Ok | Outcome::Failed => format!("Could not {}", self.words()),
        }
    }

    fn with_cause(self, o: Outcome, cause: &str) -> String {
        self.journal(cause);
        format!("{}: {cause}", self.outcome(o)).chars().take(TEXT_MAX).collect()
    }

    /// The car said no, with its own words.
    fn refused(self, why: &str) -> String {
        self.with_cause(Outcome::Refused, why)
    }

    /// Certainly not run.
    fn failed(self, why: &str) -> String {
        self.with_cause(Outcome::Failed, why)
    }

    /// The gear could not be read: nothing was sent.
    fn unread(self) -> String {
        self.failed("the gear could not be read")
    }

    /// The gear still could not be read past the cap: nothing was sent, and
    /// nothing more will be.
    fn gave_up(self) -> String {
        let what = match self.how {
            How::Manual => "battery heating",
            How::Climate => "climate",
            How::Max => "Max (Defrost)",
        };
        self.journal("gave up: the gear can't be read");
        format!("The Pi could not confirm that the heating stopped, so {what} may still be on. Check the car.")
    }

    /// Written (or it may have been) with no usable answer. The cause is for
    /// the journal only.
    fn unanswered(self, why: &str) -> String {
        self.journal(why);
        self.outcome(Outcome::Unknown)
    }

    fn journal(self, why: &str) {
        tracing::info!("[heat] {}: {why}", verb_name(self.how, self.on));
    }
}

// ---------------------------------------------------------------- the limiter

#[derive(Debug, Default, Clone, Copy)]
struct KeyState {
    /// A start for this key failed the gate at (mono ms).
    gate_failed_at: Option<u64>,
    last_wake: Option<u64>,
}

/// The no-wake-loop limiter (E.2, Q16), in memory: after a start for a key
/// failed the gate, no wake for that key until a reading that needed no wake
/// says P after the failure; and at most one wake per 10 min per key. Without a
/// wake, a start is still tried whenever the car is awake anyway.
#[derive(Debug, Default)]
pub(crate) struct Limiter {
    keys: HashMap<HeatKey, KeyState>,
    /// When a reading that needed no wake last said P (mono ms, 0 = never).
    last_p: u64,
}

impl Limiter {
    pub(crate) fn note_gear(&mut self, shift: Option<Shift>, at_mono: u64) {
        if shift == Some(Shift::P) {
            self.last_p = self.last_p.max(at_mono.max(1));
        }
    }

    pub(crate) fn may_wake(&self, key: HeatKey, now: u64) -> bool {
        let Some(st) = self.keys.get(&key) else { return true };
        if st.last_wake.is_some_and(|w| now.saturating_sub(w) < WAKE_EVERY_MS) {
            return false;
        }
        match st.gate_failed_at {
            Some(f) => self.last_p > f,
            None => true,
        }
    }
    fn woke(&mut self, key: HeatKey, now: u64) {
        self.keys.entry(key).or_default().last_wake = Some(now);
    }
    fn gate_failed(&mut self, key: HeatKey, now: u64) {
        self.keys.entry(key).or_default().gate_failed_at = Some(now);
    }
    fn passed(&mut self, key: HeatKey) {
        if let Some(st) = self.keys.get_mut(&key) {
            st.gate_failed_at = None;
        }
    }
}

/// A gear reading that needed no wake (Sentry Mate's `DI_gear`, the
/// telemetry gate file, a GVD read while the car was awake anyway), at
/// `at_mono` ms on the monotonic clock: a P lifts the limiter's hold.
pub(crate) fn non_waking_gear(shift: Option<Shift>, at_mono: u64) {
    lock(&global().limiter).note_gear(shift, at_mono);
}

// ---------------------------------------------------------------- the D.3 block

/// D.3: a storage failure stopped the car-control service, so no heating start
/// of any kind is sent until its state opens again.
static STARTS_BLOCKED: AtomicBool = AtomicBool::new(false);

/// Block every heating start (the automation, its re-sends, battery heat, both
/// tests), or allow them again. Stops are never blocked.
#[cfg_attr(test, allow(dead_code))] // ProdWarm; the service tests use FakeWarm
pub(crate) fn block_starts(blocked: bool) {
    if STARTS_BLOCKED.swap(blocked, Ordering::SeqCst) != blocked {
        if blocked {
            tracing::warn!("[heat] no heating is started until the car-control storage works again");
        } else {
            tracing::info!("[heat] heating may start again: the car-control storage works");
        }
    }
}

/// Whether heating starts are blocked ([`block_starts`]).
pub(crate) fn starts_blocked() -> bool {
    STARTS_BLOCKED.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------- the context

/// What a start or stop runs on: the way to the car, the clocks, the BLE
/// mutex, the limiter and the D.3 block.
pub(crate) struct Ctx<'a> {
    pub port: &'a dyn CarPort,
    pub env: &'a dyn Env,
    pub ble: &'a tokio::sync::Mutex<()>,
    pub limiter: &'a Mutex<Limiter>,
    pub blocked: &'a AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Global {
    port: HelperPort,
    env: RealEnv,
    /// Only while the car-control service is not running (`--dev`).
    fallback_ble: Arc<tokio::sync::Mutex<()>>,
    limiter: Mutex<Limiter>,
}

fn global() -> &'static Global {
    static G: OnceLock<Global> = OnceLock::new();
    G.get_or_init(|| Global {
        port: HelperPort::default(),
        env: RealEnv::new(),
        fallback_ble: Arc::new(tokio::sync::Mutex::new(())),
        limiter: Mutex::new(Limiter::default()),
    })
}

/// The service's BLE mutex when it runs, so the executor and these never hold
/// a lease at the same time.
pub(crate) fn ble() -> Arc<tokio::sync::Mutex<()>> {
    super::service().map(|s| s.ble_mutex()).unwrap_or_else(|| Arc::clone(&global().fallback_ble))
}

/// The production BLE port and clocks (the Pi page's car edits use them,
/// like the executor's commands).
pub(crate) fn prod_port_env() -> (&'static dyn CarPort, &'static dyn Env) {
    let g = global();
    (&g.port, &g.env)
}

/// The monotonic ms the limiter and [`non_waking_gear`] use in production.
pub(crate) fn mono_ms() -> u64 {
    global().env.mono_ms()
}

/// After a heating command the car accepted: a fresh telemetry reading (and
/// gate file), as the climate controls do.
#[cfg(not(test))]
async fn after_send() {
    crate::ble::invalidate_latest_sample();
    let _ = sentryusb_shell::run("systemctl", &["kill", "-s", "SIGUSR1", "sentryusb-telemetry"]).await;
}

#[cfg(test)]
async fn after_send() {}

/// The car a test of the runners drives instead of the BLE helper (its own
/// thread's only).
#[cfg(test)]
pub(crate) struct TestCar {
    pub car: super::sim::SimCar,
    pub env: Arc<super::env::FakeEnv>,
    pub ble: Arc<tokio::sync::Mutex<()>>,
    pub limiter: Mutex<Limiter>,
    pub blocked: AtomicBool,
}

#[cfg(test)]
thread_local! {
    static TEST_CAR: std::cell::Cell<Option<&'static TestCar>> = const { std::cell::Cell::new(None) };
}

/// Give this test's thread a simulated car for [`start`] and [`stop`].
#[cfg(test)]
pub(crate) fn set_test_car(car: super::sim::SimCar, env: Arc<super::env::FakeEnv>) -> &'static TestCar {
    let t: &'static TestCar = Box::leak(Box::new(TestCar {
        car,
        env,
        ble: Arc::new(tokio::sync::Mutex::new(())),
        limiter: Mutex::new(Limiter::default()),
        blocked: AtomicBool::new(false),
    }));
    TEST_CAR.with(|c| c.set(Some(t)));
    t
}

/// The production context (a test's own car, when it set one).
fn prod_ctx(ble: &tokio::sync::Mutex<()>) -> Ctx<'_> {
    #[cfg(test)]
    if let Some(t) = TEST_CAR.with(std::cell::Cell::get) {
        return Ctx { port: &t.car, env: &*t.env, ble: &t.ble, limiter: &t.limiter, blocked: &t.blocked };
    }
    let g = global();
    Ctx { port: &g.port, env: &g.env, ble, limiter: &g.limiter, blocked: &STARTS_BLOCKED }
}

/// Start heating with `how` for `key` (production context); see [`StartReq`]
/// for `kind`, `can_save` and `before_send`. After a start the car accepted, the warm-up
/// page is told (a manual start shows the car's preconditioning status from the
/// telemetry read `after_send` asks for: no extra read here).
pub(crate) async fn start(
    how: How,
    key: HeatKey,
    kind: StartKind,
    can_save: &(dyn Fn() -> bool + Send + Sync),
    before_send: &(dyn Fn() -> Ready + Send + Sync),
) -> StartOutcome {
    let ble = ble();
    let req = StartReq { how, key, kind, can_save, before_send, asleep: &|| {
        asleep_ends_all_heating();
    } };
    let r = start_with(&prod_ctx(&ble), &req).await;
    if matches!(r, StartOutcome::Sent(Outcome::Ok, _)) {
        crate::winter_precondition::note_heat_start(how == How::Manual);
        after_send().await;
    }
    r
}

/// Whose heating a stop is for: the caller records its own heating as
/// ended; a stop that finds the car asleep also ends the other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeatOwner {
    Warmup,
    BatteryHeat,
}

/// Stop heating the Pi started with `how` (production context). `last_try`: the
/// heating is past its 2-hour cap, counted from its real start, and earlier
/// passes could not read the gear either (only looked at when this one can't).
/// `wanted` is asked right before each write: the
/// run the stop was decided for is still the one on record.
pub(crate) async fn stop(how: How, owner: HeatOwner, last_try: bool, wanted: &(dyn Fn() -> bool + Send + Sync)) -> StopOutcome {
    let ble = ble();
    let r = stop_with(&prod_ctx(&ble), how, last_try, wanted).await;
    match r {
        StopOutcome::Sent(Outcome::Ok, _) => {
            if how == How::Manual {
                crate::battery_heat::off_accepted();
            }
            after_send().await;
        }
        // E.2 v1.3 (Q105, Q110): an ASLEEP reading ends every heating on
        // record, the other feature's too; the caller records its own.
        StopOutcome::NothingToStop => {
            match owner {
                HeatOwner::Warmup => crate::battery_heat::heating_ended_asleep(),
                HeatOwner::BatteryHeat => crate::winter_precondition::heating_ended_asleep(),
            };
        }
        _ => {}
    }
    r
}

/// E.2 v1.3 (Q105, Q110): a BCS reading said ASLEEP, so every heating on
/// record (the warm-up's, a test run, battery-heat runs) and every start with
/// no usable answer ("may be heating") has ended, with nothing sent and no
/// wake. Returns whether any was on record.
pub(crate) fn asleep_ends_all_heating() -> bool {
    let w = crate::winter_precondition::heating_ended_asleep();
    let b = crate::battery_heat::heating_ended_asleep();
    w || b
}

/// A body controller reading this recent says what the car does now (as in the
/// status cache).
const SEEN_ASLEEP_MS: u64 = 10 * 60_000;

/// Whether the telemetry daemon's newest reading of this car says ASLEEP. Reads
/// its small file, never the car.
pub(crate) fn car_seen_asleep() -> bool {
    let ble = ble();
    let env = prod_ctx(&ble).env;
    let Some(r) = env.readings() else { return false };
    let ours = env.vin().and_then(|v| sentryusb_carlink::keys::vin_h(&v).ok()).is_some_and(|h| h == r.vin_h);
    let now = env.mono_ms();
    ours && r.bcs.is_some_and(|b| b.s.sleep == Sleep::Asleep && now.checked_sub(b.at_mono).is_some_and(|age| age <= SEEN_ASLEEP_MS))
}

// ---------------------------------------------------------------- reads

enum ChargeRefusal {
    Unplugged,
    Car(&'static str),
}

struct Session<'a> {
    lease: Box<dyn Lease>,
    env: &'a dyn Env,
}

impl Session<'_> {
    async fn bcs(&mut self) -> Read<BcsRead> {
        match self.lease.op(Op::Bcs).await {
            Ok(OpReply { t1, r: Reply::Bcs(b), .. }) => Read::Ok(BcsRead {
                finished_ms: t1,
                asleep: b.sleep == Sleep::Asleep,
                user_present: b.user_present,
                locked: b.lock.locked(),
            }),
            _ => Read::Failed,
        }
    }

    async fn drive(&mut self) -> Read<DriveRead> {
        match self.lease.op(Op::Read { what: ReadWhat::Drive }).await {
            Ok(OpReply { t0, t1, r: Reply::Read(Snap::Drive(d)), .. }) => {
                let shift = d.shift.map(|s| s.as_park());
                Read::Ok(DriveRead { started_ms: t0, finished_ms: t1, shift, speed: d.speed })
            }
            _ => Read::Failed,
        }
    }

    /// The GVD.Charge pre-read of a start: unplugged (positively), or, for
    /// `manual`, the car's own "supported"/"allowed" flags. A failed read or
    /// absent fields are no refusal (the plug readings the runners act on
    /// came first; the car's reply decides the rest).
    async fn charge_check(&mut self, how: How) -> Result<(), ChargeRefusal> {
        match self.lease.op(Op::Read { what: ReadWhat::Charge }).await {
            Ok(OpReply { r: Reply::Read(Snap::Charge(c)), .. }) => {
                if c.plugged == Some(false) {
                    Err(ChargeRefusal::Unplugged)
                } else if how != How::Manual {
                    Ok(())
                } else if c.precon_supported == Some(false) {
                    Err(ChargeRefusal::Car("car does not support manual battery preconditioning"))
                } else if c.precon_allowed == Some(false) {
                    Err(ChargeRefusal::Car("car does not allow manual battery preconditioning right now"))
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    /// Wake, then poll BCS until awake (at most 20 s). The last BCS read.
    async fn wake(&mut self) -> Result<Read<BcsRead>, String> {
        let not_after = self.env.mono_ms() + 10_000;
        match self.lease.op(Op::Wake { not_after }).await {
            Ok(OpReply { r: Reply::Send(o), .. }) => match o {
                SendOutcome::NotSent(NotSent::Connect(m) | NotSent::Handshake(m)) => return Err(m),
                SendOutcome::NotSent(_) => return Err("the wake was not sent".into()),
                SendOutcome::Replied(CarReply::Refused(m)) => return Err(m),
                _ => {}
            },
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return Err(msg),
            Ok(_) => return Err("unexpected answer to the wake".into()),
            Err(e) => return Err(e.to_string()),
        }
        let start = self.env.mono_ms();
        loop {
            let b = self.bcs().await;
            if matches!(b, Read::Ok(r) if !r.asleep) {
                return Ok(b);
            }
            if self.env.mono_ms().saturating_sub(start) >= WAKE_MAX_MS {
                return Err("the car did not wake up".into());
            }
            tokio::time::sleep(Duration::from_millis(WAKE_POLL_MS)).await;
        }
    }

    /// One guarded send. `Err(())`: the guard stopped it (fresh reads owed).
    ///
    /// "Certainly not run" is kept apart from "may have run": `Failed` only
    /// when nothing was written or the car said it did not run it; anything
    /// else without an answer is `Unknown`. A `Reply::Err` to a send is made
    /// before anything is written when its kind is `Invalid` (the command was
    /// not built, `lease::serve_op`); no other kind belongs to a send, so it is
    /// `Unknown`, as is an op that failed or timed out (the helper may have
    /// written the frame before it ended).
    async fn send(&mut self, cmd: &CarCmd, not_after: u64, ask: Ask) -> Result<(Outcome, Option<String>), ()> {
        let o = match self.lease.op(Op::Send { cmd: cmd.clone(), not_after }).await {
            Ok(OpReply { r: Reply::Send(o), .. }) => o,
            Ok(OpReply { r: Reply::Err { kind: ErrKind::Invalid, msg }, .. }) => {
                return Ok((Outcome::Failed, Some(ask.failed(&msg))));
            }
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return Ok((Outcome::Unknown, Some(ask.unanswered(&msg)))),
            Ok(_) => return Ok((Outcome::Unknown, Some(ask.unanswered("unexpected answer")))),
            Err(e) => return Ok((Outcome::Unknown, Some(ask.unanswered(&e.to_string())))),
        };
        Ok(match o {
            SendOutcome::Replied(CarReply::Ok | CarReply::Already(_)) => (Outcome::Ok, None),
            SendOutcome::Replied(CarReply::Refused(m)) => (Outcome::Refused, Some(ask.refused(&m))),
            SendOutcome::NotSent(NotSent::Guard) => return Err(()),
            SendOutcome::NotSent(NotSent::Cancelled) => (Outcome::Failed, Some(ask.failed("cancelled"))),
            SendOutcome::NotSent(NotSent::Connect(m) | NotSent::Handshake(m)) | SendOutcome::NotExecuted(m) => {
                (Outcome::Failed, Some(ask.failed(&m)))
            }
            SendOutcome::Unknown { msg, .. } => (Outcome::Unknown, Some(ask.unanswered(&msg))),
            SendOutcome::WaitingForTap => (Outcome::Unknown, Some(ask.unanswered("unexpected answer"))),
        })
    }

    async fn bye(self) {
        self.lease.bye().await;
    }
}

async fn open<'a>(ctx: &Ctx<'a>, ask: Ask) -> Result<Session<'a>, String> {
    match ctx.port.lease(Cancel::new()).await {
        Ok(lease) => Ok(Session { lease, env: ctx.env }),
        Err(e) => Err(ask.failed(&e.to_string())),
    }
}

// ---------------------------------------------------------------- start

pub(crate) async fn start_with(ctx: &Ctx<'_>, req: &StartReq<'_>) -> StartOutcome {
    let ask = Ask { how: req.how, on: true };
    // D.3: no contact with the car at all for a start that may not go out.
    if ctx.blocked.load(Ordering::SeqCst) {
        return StartOutcome::Blocked;
    }
    if !(req.can_save)() {
        return StartOutcome::Sent(Outcome::Failed, Some(ask.failed(NOT_SAVED)));
    }
    let Ok(_slot) = tokio::time::timeout(START_SLOT_WAIT, ctx.ble.lock()).await else { return StartOutcome::Busy };
    let mut s = match open(ctx, ask).await {
        Ok(s) => s,
        Err(m) => return StartOutcome::Sent(Outcome::Failed, Some(m)),
    };
    let r = start_on(ctx, &mut s, req, ask).await;
    s.bye().await;
    r
}

async fn start_on(ctx: &Ctx<'_>, s: &mut Session<'_>, req: &StartReq<'_>, ask: Ask) -> StartOutcome {
    let (how, key) = (req.how, req.key);
    let row = resolved(how);
    let cmd = command(how, true);
    let mut bcs = s.bcs().await;
    match bcs {
        Read::Ok(b) if b.asleep => {
            // E.2 (Q105, Q110): a sleeping car is not heating, whatever the
            // record says. A re-send has nothing left to repeat.
            (req.asleep)();
            if req.kind == StartKind::Resend {
                return StartOutcome::Asleep;
            }
            let now = ctx.env.mono_ms();
            if !lock(ctx.limiter).may_wake(key, now) {
                return StartOutcome::NoWake;
            }
            lock(ctx.limiter).woke(key, now);
            match s.wake().await {
                Ok(b) => bcs = b,
                Err(m) => return StartOutcome::Sent(Outcome::Failed, Some(ask.failed(&m))),
            }
        }
        Read::Ok(_) => {}
        _ => return StartOutcome::Sent(Outcome::Failed, Some(ask.failed("the car's state could not be read"))),
    }
    // The plug (every method: heating never starts off the plug), then for
    // manual battery preconditioning the car's own flags.
    match s.charge_check(how).await {
        Ok(()) => {}
        Err(ChargeRefusal::Unplugged) => return StartOutcome::Unplugged,
        Err(ChargeRefusal::Car(why)) => return StartOutcome::Sent(Outcome::Refused, Some(ask.refused(why))),
    }
    // The decision is now: the GVD.Drive read the gate uses starts after it.
    let decided = ctx.env.mono_ms().saturating_sub(1);
    let mut drive: Read<DriveRead> = Read::NotRead;
    let mut sends = 0;
    let mut rounds = 0;
    loop {
        rounds += 1;
        if rounds > GATE_ROUNDS {
            return StartOutcome::Sent(Outcome::Failed, Some(ask.failed("the car could not be read in time")));
        }
        let inp = GateInput { accepted_ms: decided, send_ms: ctx.env.mono_ms() + SEND_ALLOWANCE_MS, bcs, drive };
        match park::gate(&row, &inp) {
            Gate::Need(NeedRead::Bcs) => {
                bcs = s.bcs().await;
                // The car fell asleep since the first read.
                if req.kind == StartKind::Resend && matches!(bcs, Read::Ok(b) if b.asleep) {
                    (req.asleep)();
                    return StartOutcome::Asleep;
                }
            }
            Gate::Need(NeedRead::Drive) => drive = s.drive().await,
            Gate::Refuse(r) => {
                lock(ctx.limiter).gate_failed(key, ctx.env.mono_ms());
                return match r {
                    ParkRefusal::NotInPark => StartOutcome::NotInPark,
                    ParkRefusal::GearUnknown | ParkRefusal::Precondition => StartOutcome::GearUnknown,
                };
            }
            Gate::Exempt | Gate::PassAsleep | Gate::Pass => {
                lock(ctx.limiter).passed(key);
                if let Read::Ok(d) = drive {
                    // A gear read while the car was awake anyway.
                    lock(ctx.limiter).note_gear(d.shift, d.finished_ms);
                }
                let finished = match (bcs, drive) {
                    (Read::Ok(b), Read::Ok(d)) => b.finished_ms.min(d.finished_ms),
                    (Read::Ok(b), _) => b.finished_ms,
                    _ => ctx.env.mono_ms(),
                };
                // Right before the write: the owner's last word, its "may be
                // heating" saved, and the D.3 block once more.
                if ctx.blocked.load(Ordering::SeqCst) {
                    return StartOutcome::Blocked;
                }
                match (req.before_send)() {
                    Ready::Go => {}
                    Ready::NotWanted => return StartOutcome::NotWanted,
                    Ready::NotSaved => return StartOutcome::Sent(Outcome::Failed, Some(ask.failed(NOT_SAVED))),
                }
                sends += 1;
                match s.send(&cmd, finished + park::FRESH_MS, ask).await {
                    Ok((o, m)) => return StartOutcome::Sent(o, m),
                    // Nothing written: the reads were too old by then. Read again.
                    Err(_) if sends < SENDS => {
                        bcs = Read::NotRead;
                        drive = Read::NotRead;
                    }
                    Err(_) => return StartOutcome::Sent(Outcome::Failed, Some(ask.failed("the car could not be reached in time"))),
                }
            }
        }
    }
}

// ---------------------------------------------------------------- stop

pub(crate) async fn stop_with(ctx: &Ctx<'_>, how: How, last_try: bool, wanted: &(dyn Fn() -> bool + Send + Sync)) -> StopOutcome {
    let ask = Ask { how, on: false };
    let Ok(_slot) = tokio::time::timeout(STOP_SLOT_WAIT, ctx.ble.lock()).await else {
        return StopOutcome::Sent(Outcome::Failed, Some(ask.failed("Bluetooth is busy")));
    };
    let mut s = match open(ctx, ask).await {
        Ok(s) => s,
        // No contact at all: a read that was not taken (E.2).
        Err(m) => {
            return match park::heat_stop(how, None, None, last_try) {
                HeatStop::Retry => StopOutcome::Retry(m),
                HeatStop::GiveUp => StopOutcome::GaveUp(ask.gave_up()),
                _ => StopOutcome::Sent(Outcome::Failed, Some(m)),
            };
        }
    };
    let r = stop_on(ctx, &mut s, ask, last_try, wanted).await;
    s.bye().await;
    r
}

async fn stop_on(ctx: &Ctx<'_>, s: &mut Session<'_>, ask: Ask, last_try: bool, wanted: &(dyn Fn() -> bool + Send + Sync)) -> StopOutcome {
    let how = ask.how;
    let cmd = command(how, false);
    for _ in 0..SENDS {
        let bcs = s.bcs().await;
        // E.2 v1.3 (Q105): a stop never wakes the car, and a sleeping car is
        // not heating: `heat_stop` answers `Nothing` without a drive read.
        if matches!(bcs, Read::Ok(b) if b.asleep) {
            return StopOutcome::NothingToStop;
        }
        let drive = if matches!(bcs, Read::Ok(_)) { s.drive().await } else { Read::Failed };
        let to = |r: Read<BcsRead>| match r {
            Read::Ok(b) => Some(park::Bcs::from(b)),
            _ => None,
        };
        let dv = match drive {
            Read::Ok(d) => {
                lock(ctx.limiter).note_gear(d.shift, d.finished_ms);
                Some(park::Drive::from(d))
            }
            _ => None,
        };
        match park::heat_stop(how, to(bcs), dv, last_try) {
            HeatStop::Nothing => return StopOutcome::NothingToStop,
            HeatStop::Release => return StopOutcome::Released,
            HeatStop::Retry => return StopOutcome::Retry(ask.unread()),
            HeatStop::GiveUp => return StopOutcome::GaveUp(ask.gave_up()),
            HeatStop::Send => {}
        }
        if !wanted() {
            return StopOutcome::NotWanted;
        }
        // E.2: the P that lets a Climate or Max off go is at most 2 s old at
        // the write, so the off never reaches a car that has driven off since.
        let not_after = match drive {
            Read::Ok(d) if how != How::Manual => d.finished_ms + park::FRESH_MS,
            _ => ctx.env.mono_ms() + park::FRESH_MS + SEND_ALLOWANCE_MS,
        };
        match s.send(&cmd, not_after, ask).await {
            Ok((o, m)) => return StopOutcome::Sent(o, m),
            Err(_) => continue,
        }
    }
    StopOutcome::Sent(Outcome::Failed, Some(ask.failed("the car could not be reached in time")))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sentryusb_carlink::park::Shift;
    use sentryusb_carlink::payload::How;
    use sentryusb_tesla_ble::carlink::cmd::CarCmd;
    use sentryusb_tesla_ble::carlink::lease::{CarReply, SendOutcome};
    use sentryusb_tesla_ble::carlink::read::{ChargingState, ShiftFull, Sleep};

    use super::*;
    use crate::carlink::env::FakeEnv;
    use crate::carlink::sim::SimCar;
    use crate::carlink::tests::T0;

    struct T {
        env: Arc<FakeEnv>,
        car: SimCar,
        ble: tokio::sync::Mutex<()>,
        limiter: Mutex<Limiter>,
        blocked: AtomicBool,
    }

    fn t() -> T {
        let env = Arc::new(FakeEnv::new(T0));
        env.follow_tokio();
        let car = SimCar::new(env.clone());
        T { env, car, ble: tokio::sync::Mutex::new(()), limiter: Mutex::new(Limiter::default()), blocked: AtomicBool::new(false) }
    }

    impl T {
        fn ctx(&self) -> Ctx<'_> {
            Ctx { port: &self.car, env: &*self.env, ble: &self.ble, limiter: &self.limiter, blocked: &self.blocked }
        }
        async fn start(&self, how: How, key: HeatKey) -> StartOutcome {
            self.start_kind(how, key, StartKind::First, &|| true, &|| {}).await
        }
        async fn start_kind(
            &self,
            how: How,
            key: HeatKey,
            kind: StartKind,
            before_send: &(dyn Fn() -> bool + Send + Sync),
            asleep: &(dyn Fn() + Send + Sync),
        ) -> StartOutcome {
            let before_send = || if before_send() { Ready::Go } else { Ready::NotWanted };
            start_with(&self.ctx(), &StartReq { how, key, kind, can_save: &|| true, before_send: &before_send, asleep }).await
        }
        async fn stop(&self, how: How) -> StopOutcome {
            self.stop_last(how, false).await
        }
        async fn stop_last(&self, how: How, last_try: bool) -> StopOutcome {
            stop_with(&self.ctx(), how, last_try, &|| true).await
        }
        fn sent(&self) -> Vec<CarCmd> {
            self.car.sends().into_iter().filter_map(|e| e.cmd).collect()
        }
        fn wakes(&self) -> usize {
            self.car.events().iter().filter(|e| e.op == "wake").count()
        }
    }

    const W: HeatKey = HeatKey::Window(740_000);

    #[tokio::test(start_paused = true)]
    async fn every_automation_start_is_park_gated_and_unknown_gear_never_starts() {
        for how in [How::Manual, How::Climate, How::Max] {
            let t = t();
            assert_eq!(t.start(how, W).await, StartOutcome::Sent(Outcome::Ok, None));
            assert_eq!(t.sent(), vec![command(how, true)]);
            // The gate's reads: BCS, then a GVD.Drive read, both fresh at the send.
            crate::carlink::sim::assert_fresh_reads(&t.car);
        }
        for (shift, want) in [
            (Some(ShiftFull::D), StartOutcome::NotInPark),
            (Some(ShiftFull::R), StartOutcome::NotInPark),
            (Some(ShiftFull::N), StartOutcome::NotInPark),
            (None, StartOutcome::GearUnknown),
            (Some(ShiftFull::Sna), StartOutcome::GearUnknown),
        ] {
            let t = t();
            // Someone in the car: SNA/absent never passes.
            t.car.set(|s| {
                s.shift = shift;
                s.user_present = Some(true);
            });
            assert_eq!(t.start(How::Manual, W).await, want, "{shift:?}");
            assert!(t.sent().is_empty());
        }
        // A failed drive read is an unknown gear.
        let t = t();
        t.car.set(|s| s.drive_fail = 5);
        assert_eq!(t.start(How::Climate, W).await, StartOutcome::GearUnknown);
        assert!(t.sent().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_start_does_not_wake_again_until_a_non_waking_p_reading_or_10_min() {
        let t = t();
        t.car.set(|s| {
            s.sleep = Sleep::Asleep;
            s.shift = Some(ShiftFull::D);
        });
        // The first start may wake the car; the gate then refuses.
        assert_eq!(t.start(How::Manual, W).await, StartOutcome::NotInPark);
        assert_eq!(t.wakes(), 1);
        // Asleep again: no further wake for this key, even after 10 min,
        // until a reading that needed no wake says P.
        t.car.set(|s| {
            s.sleep = Sleep::Asleep;
            s.awake_at = None;
        });
        assert_eq!(t.start(How::Manual, W).await, StartOutcome::NoWake);
        t.env.advance(11 * 60_000);
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert_eq!(t.start(How::Manual, W).await, StartOutcome::NoWake);
        assert_eq!(t.wakes(), 1);
        // Another key is not held by this one.
        t.car.set(|s| s.shift = Some(ShiftFull::P));
        assert_eq!(t.start(How::Manual, HeatKey::Test(1)).await, StartOutcome::Sent(Outcome::Ok, None));
        assert_eq!(t.wakes(), 2);
        // A non-waking P after the failure lifts the hold (the last wake of W
        // is more than 10 min old).
        t.car.set(|s| {
            s.sleep = Sleep::Asleep;
            s.awake_at = None;
        });
        lock(&t.limiter).note_gear(Some(Shift::P), t.env.mono_ms());
        assert_eq!(t.start(How::Manual, W).await, StartOutcome::Sent(Outcome::Ok, None));
        assert_eq!(t.wakes(), 3);
        // At most one wake per 10 min per key.
        t.car.set(|s| {
            s.sleep = Sleep::Asleep;
            s.awake_at = None;
        });
        assert_eq!(t.start(How::Manual, W).await, StartOutcome::NoWake);
        assert_eq!(t.wakes(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn messages_use_plain_words_for_every_command() {
        use sentryusb_tesla_ble::carlink::lease::UnknownWhy;
        const VERBS: [&str; 6] = [
            "manual-precondition-start", "manual-precondition-stop", "climate-on", "climate-off",
            "precondition-max-on", "precondition-max-off",
        ];
        for (how, on, words) in [
            (How::Manual, true, "start battery heating"),
            (How::Manual, false, "stop battery heating"),
            (How::Climate, true, "turn climate on"),
            (How::Climate, false, "turn climate off"),
            (How::Max, true, "turn Max (Defrost) on"),
            (How::Max, false, "turn Max (Defrost) off"),
        ] {
            let maybe = format!("The car did not answer when asked to {words}; it may have happened");
            let long = format!("The car refused to {words}: {}", "\u{e9}".repeat(300));
            for (o, outcome, want) in [
                (SendOutcome::Replied(CarReply::Refused("low battery".into())), Outcome::Refused, format!("The car refused to {words}: low battery")),
                (SendOutcome::Replied(CarReply::Refused("\u{e9}".repeat(300))), Outcome::Refused, long.chars().take(200).collect()),
                (SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "x".repeat(300) }, Outcome::Unknown, maybe.clone()),
                (SendOutcome::WaitingForTap, Outcome::Unknown, maybe.clone()),
                (SendOutcome::NotSent(NotSent::Connect("out of range".into())), Outcome::Failed, format!("Could not {words}: out of range")),
                (SendOutcome::NotExecuted("busy".into()), Outcome::Failed, format!("Could not {words}: busy")),
            ] {
                let t = t();
                t.car.outcomes([o]);
                let (got, msg) = if on {
                    let StartOutcome::Sent(got, msg) = t.start(how, W).await else { panic!("sent") };
                    (got, msg.unwrap())
                } else {
                    let StopOutcome::Sent(got, msg) = t.stop(how).await else { panic!("sent") };
                    (got, msg.unwrap())
                };
                assert_eq!((got, msg.as_str()), (outcome, want.as_str()));
                assert!(msg.chars().count() <= 200 && !VERBS.iter().any(|v| msg.contains(v)), "{msg}");
            }
            // The helper ended while the frame was out.
            let t = t();
            t.car.break_next_send(None);
            let msg = if on {
                let StartOutcome::Sent(Outcome::Unknown, msg) = t.start(how, W).await else { panic!("unknown") };
                msg
            } else {
                let StopOutcome::Sent(Outcome::Unknown, msg) = t.stop(how).await else { panic!("unknown") };
                msg
            };
            assert_eq!(msg, Some(maybe));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_cars_refusal_and_its_manual_flags_are_refusals() {
        let t = t();
        t.car.outcomes([SendOutcome::Replied(CarReply::Refused("low battery".into()))]);
        assert_eq!(
            t.start(How::Manual, W).await,
            StartOutcome::Sent(Outcome::Refused, Some("The car refused to start battery heating: low battery".into()))
        );
        let t = super::tests::t();
        t.car.set(|s| s.charge.precon_supported = Some(false));
        assert!(matches!(t.start(How::Manual, W).await, StartOutcome::Sent(Outcome::Refused, Some(m)) if m.ends_with("does not support manual battery preconditioning")));
        assert!(t.sent().is_empty());
        t.car.set(|s| {
            s.charge.precon_supported = Some(true);
            s.charge.precon_allowed = Some(false);
        });
        assert!(matches!(t.start(How::Manual, W).await, StartOutcome::Sent(Outcome::Refused, Some(m)) if m.ends_with("right now")));
        // The flags only concern manual preconditioning.
        assert_eq!(t.start(How::Climate, W).await, StartOutcome::Sent(Outcome::Ok, None));
    }

    #[tokio::test(start_paused = true)]
    async fn no_method_starts_heating_when_the_starts_own_read_says_unplugged() {
        for how in [How::Manual, How::Climate, How::Max] {
            let t = t();
            t.car.set(|s| {
                s.charge.charging_state = Some(ChargingState::Disconnected);
                s.charge.plugged = Some(false);
            });
            assert_eq!(t.start(how, HeatKey::Test(1)).await, StartOutcome::Unplugged, "{how:?}");
            assert!(t.sent().is_empty());
            // An unknown plug (read failed or absent) is no refusal here.
            t.car.set(|s| s.charge.plugged = None);
            assert_eq!(t.start(how, HeatKey::Test(1)).await, StartOutcome::Sent(Outcome::Ok, None));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn out_of_park_stops_manual_and_releases_climate_and_max() {
        for how in [How::Manual, How::Climate, How::Max] {
            let t = t();
            t.car.set(|s| s.shift = Some(ShiftFull::D));
            let r = t.stop(how).await;
            if how == How::Manual {
                assert_eq!(r, StopOutcome::Sent(Outcome::Ok, None));
                assert_eq!(t.sent(), vec![command(How::Manual, false)]);
            } else {
                assert_eq!(r, StopOutcome::Released, "{how:?}");
                assert!(t.sent().is_empty());
            }
            // In P every method is stopped.
            let t2 = super::tests::t();
            assert_eq!(t2.stop(how).await, StopOutcome::Sent(Outcome::Ok, None));
            assert_eq!(t2.sent(), vec![command(how, false)]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_gear_releases_climate_and_a_failed_read_does_not() {
        for how in [How::Manual, How::Climate, How::Max] {
            for last_try in [false, true] {
                for (what, fail) in [("a good read of SNA", 0), ("the read fails", 5)] {
                    let t = t();
                    t.car.set(|s| {
                        s.shift = Some(ShiftFull::Sna);
                        s.drive_fail = fail;
                    });
                    let r = t.stop_last(how, last_try).await;
                    let drives = t.car.ops().iter().filter(|o| **o == "drive").count();
                    if how == How::Manual {
                        assert_eq!(r, StopOutcome::Sent(Outcome::Ok, None), "{what}");
                        continue;
                    }
                    assert!(t.sent().is_empty(), "{what}");
                    match (fail, last_try) {
                        (0, _) => assert_eq!((r, drives), (StopOutcome::Released, 1)),
                        (_, false) => {
                            let StopOutcome::Retry(m) = r else { panic!("{r:?}") };
                            assert!(m.starts_with("Could not turn ") && m.ends_with(" off: the gear could not be read"), "{m}");
                        }
                        (_, true) => {
                            let StopOutcome::GaveUp(m) = r else { panic!("{r:?}") };
                            assert!(m.contains("could not confirm that the heating stopped") && m.contains("Check the car"), "{m}");
                            assert!(!m.contains("may have happened"), "nothing was sent: {m}");
                        }
                    }
                    assert_eq!(drives, 1, "one try per pass");
                }
            }
        }
    }

    /// No contact with the car (the lease does not open) is a read not taken:
    /// tried again, given up on the last try. Manual is a failed stop either way.
    #[tokio::test(start_paused = true)]
    async fn no_lease_is_a_read_not_taken() {
        for how in [How::Manual, How::Climate, How::Max] {
            for last_try in [false, true] {
                let t = t();
                t.car.set(|s| s.lease_fail = true);
                let r = t.stop_last(how, last_try).await;
                match (how, last_try) {
                    (How::Manual, _) => assert!(matches!(r, StopOutcome::Sent(Outcome::Failed, Some(_))), "{r:?}"),
                    (_, false) => assert!(matches!(r, StopOutcome::Retry(_)), "{r:?}"),
                    (_, true) => assert!(matches!(r, StopOutcome::GaveUp(_)), "{r:?}"),
                }
            }
        }
    }

    /// The off of Climate or Max goes out at most 2 s after its P reading.
    #[tokio::test(start_paused = true)]
    async fn a_climate_off_never_goes_out_on_an_old_park_reading() {
        let t = t();
        let slow = AtomicBool::new(true);
        // The write comes late the first time: the car may have left Park.
        let wanted = || {
            if slow.swap(false, Ordering::SeqCst) {
                t.env.advance(park::FRESH_MS + 100);
            }
            true
        };
        assert_eq!(stop_with(&t.ctx(), How::Climate, false, &wanted).await, StopOutcome::Sent(Outcome::Ok, None));
        assert_eq!(t.car.ops().iter().filter(|o| **o == "drive").count(), 2, "read again");
        crate::carlink::sim::assert_fresh_reads(&t.car);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_never_wakes_the_car() {
        for how in [How::Manual, How::Climate, How::Max] {
            let t = t();
            t.car.set(|s| s.sleep = Sleep::Asleep);
            // E.2 v1.3 (Q105): a sleeping car is not heating.
            assert_eq!(t.stop(how).await, StopOutcome::NothingToStop);
            assert_eq!(t.wakes(), 0);
            assert!(t.sent().is_empty());
        }
    }

    /// The warm-up page's preconditioning status comes from the telemetry
    /// read after a start, never from an extra read here: nothing is read
    /// after the send, whatever the method.
    #[tokio::test(start_paused = true)]
    async fn a_start_reads_nothing_after_the_send() {
        for how in [How::Manual, How::Climate, How::Max] {
            let t = super::tests::t();
            assert_eq!(t.start(how, W).await, StartOutcome::Sent(Outcome::Ok, None));
            let ops: Vec<_> = t.car.events().iter().map(|e| e.op).collect();
            let send = ops.iter().position(|o| *o == "send").unwrap();
            assert!(!ops[send + 1..].contains(&"read"), "{how:?}: {ops:?}");
            assert_eq!(t.wakes(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_ble_is_busy_for_a_start() {
        let t = t();
        let _g = t.ble.lock().await;
        assert_eq!(t.start(How::Manual, W).await, StartOutcome::Busy);
    }

    #[test]
    fn park_json_heat_stop_cases_match_the_decision_heat_stop_uses() {
        // `stop_with` decides with `park::heat_stop` on its reads; the shared
        // vectors (`park.json` `heat_stop`) already pass through that function
        // in the crate's vector tests. Here: the read → input mapping.
        use sentryusb_carlink::park::{Bcs, Drive, heat_stop};
        let awake = Some(Bcs::default());
        assert_eq!(heat_stop(How::Climate, awake, Some(Drive { shift: Some(Shift::P), speed: Some(0.0) }), false), HeatStop::Send);
        assert_eq!(heat_stop(How::Climate, awake, None, false), HeatStop::Retry);
        assert_eq!(heat_stop(How::Max, None, None, true), HeatStop::GiveUp);
        assert_eq!(heat_stop(How::Manual, None, None, true), HeatStop::Send);
        // v1.3 (Q105): asleep is `Nothing` for every method, even with an older P.
        let asleep = Some(Bcs { asleep: true, ..Bcs::default() });
        let p = Some(Drive { shift: Some(Shift::P), speed: Some(0.0) });
        for how in [How::Manual, How::Climate, How::Max] {
            assert_eq!(heat_stop(how, asleep, p, false), HeatStop::Nothing);
            // A failed BCS read is not asleep: a P read still sends the stop.
            assert_eq!(heat_stop(how, None, p, false), HeatStop::Send);
        }
    }

    /// Q105: only a positive ASLEEP read counts. A failed BCS read (or an
    /// UNKNOWN sleep state) is not asleep: `manual` is still sent, and
    /// `climate`/`max` follow the gear rule.
    #[tokio::test(start_paused = true)]
    async fn a_failed_or_unknown_sleep_read_is_not_asleep_for_a_stop() {
        for how in [How::Manual, How::Climate, How::Max] {
            let t = t();
            t.car.set(|s| s.sleep = Sleep::Unknown);
            let r = t.stop(how).await;
            if how == How::Manual {
                assert_eq!(r, StopOutcome::Sent(Outcome::Ok, None));
            } else {
                // No gear read while the sleep state is unknown: nothing is
                // known of the car, so the stop is tried again (v1.3.4).
                assert!(matches!(r, StopOutcome::Retry(_)), "{how:?}: {r:?}");
            }
            assert_eq!(t.wakes(), 0);
        }
    }

    /// Item 1: "certainly not run" is kept apart from "may have run", for
    /// every way a send can come back.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_start_is_unknown_and_an_unwritten_one_is_failed() {
        use sentryusb_tesla_ble::carlink::lease::UnknownWhy;
        let unknown = |why| SendOutcome::Unknown { why, msg: "x".into() };
        for (o, want) in [
            (SendOutcome::NotSent(NotSent::Connect("out of range".into())), Outcome::Failed),
            (SendOutcome::NotSent(NotSent::Handshake("no session".into())), Outcome::Failed),
            (SendOutcome::NotSent(NotSent::Cancelled), Outcome::Failed),
            (SendOutcome::NotExecuted("busy".into()), Outcome::Failed),
            (SendOutcome::Replied(CarReply::Refused("no".into())), Outcome::Refused),
            (unknown(UnknownWhy::Timeout), Outcome::Unknown),
            (unknown(UnknownWhy::Transport), Outcome::Unknown),
            (unknown(UnknownWhy::Unreadable), Outcome::Unknown),
            (SendOutcome::WaitingForTap, Outcome::Unknown),
            (SendOutcome::Replied(CarReply::Already("already_set".into())), Outcome::Ok),
        ] {
            let t = t();
            t.car.outcomes([o.clone(), o.clone()]);
            assert!(matches!(t.start(How::Manual, W).await, StartOutcome::Sent(got, _) if got == want), "{o:?}");
            assert!(matches!(t.stop(How::Manual).await, StopOutcome::Sent(got, _) if got == want), "{o:?}");
        }
        // The op itself broke while the send was out: it may have been written.
        for o in [None, Some(Reply::Err { kind: ErrKind::Other, msg: "?".into() }), Some(Reply::Bye)] {
            let t = t();
            t.car.break_next_send(o.clone());
            assert!(matches!(t.start(How::Climate, W).await, StartOutcome::Sent(Outcome::Unknown, _)), "{o:?}");
        }
        let t = t();
        t.car.break_next_send(Some(Reply::Err { kind: ErrKind::Invalid, msg: "?".into() }));
        assert!(matches!(t.start(How::Climate, W).await, StartOutcome::Sent(Outcome::Failed, _)), "never built, never written");
    }

    /// A state that can't be saved: no start of any kind touches the car (no
    /// read, no wake, not even the BLE is waited for). It starts once it can be.
    #[tokio::test(start_paused = true)]
    async fn a_start_that_cannot_be_saved_never_contacts_the_car() {
        for how in [How::Manual, How::Climate, How::Max] {
            for kind in [StartKind::First, StartKind::Resend] {
                let t = t();
                let ok = AtomicBool::new(false);
                let can_save = || ok.load(Ordering::SeqCst);
                let go = || Ready::Go;
                let req = StartReq { how, key: W, kind, can_save: &can_save, before_send: &go, asleep: &|| {} };
                {
                    let _busy = t.ble.lock().await;
                    let r = start_with(&t.ctx(), &req).await;
                    assert!(matches!(&r, StartOutcome::Sent(Outcome::Failed, Some(m)) if m.ends_with(NOT_SAVED)), "{r:?}");
                }
                assert!(t.car.events().is_empty(), "{:?}", t.car.ops());
                assert_eq!(t.stop(how).await, StopOutcome::Sent(Outcome::Ok, None), "a stop goes out");
                ok.store(true, Ordering::SeqCst);
                assert_eq!(start_with(&t.ctx(), &req).await, StartOutcome::Sent(Outcome::Ok, None));
            }
        }
    }

    /// The hook runs after the gate passed and before the write; its "no"
    /// sends nothing. A start that does not get that far never calls it.
    #[tokio::test(start_paused = true)]
    async fn the_hook_has_the_last_word_before_the_write() {
        let t = t();
        let seen = AtomicBool::new(false);
        let r = t
            .start_kind(How::Climate, W, StartKind::First, &|| {
                assert!(t.sent().is_empty(), "before the frame goes out");
                assert!(t.car.ops().contains(&"drive"), "after the gate's reads");
                seen.store(true, Ordering::SeqCst);
                false
            }, &|| {})
            .await;
        assert_eq!(r, StartOutcome::NotWanted);
        assert!(seen.load(Ordering::SeqCst) && t.sent().is_empty());
        t.car.set(|s| s.shift = Some(ShiftFull::D));
        let r = t.start_kind(How::Climate, W, StartKind::First, &|| unreachable!("the gate refused"), &|| {}).await;
        assert_eq!(r, StartOutcome::NotInPark);
        // The same for a stop that is no longer wanted.
        t.car.set(|s| s.shift = Some(ShiftFull::P));
        assert_eq!(stop_with(&t.ctx(), How::Climate, false, &|| false).await, StopOutcome::NotWanted);
        assert!(t.sent().is_empty());
    }

    /// Item 10: a re-send that finds the car asleep sends nothing, does not
    /// wake it and ends the heating on record; a first start wakes it (and
    /// ends what was on record first).
    #[tokio::test(start_paused = true)]
    async fn a_resend_never_wakes_a_sleeping_car() {
        for how in [How::Manual, How::Climate, How::Max] {
            let t = t();
            t.car.set(|s| s.sleep = Sleep::Asleep);
            let ended = AtomicBool::new(false);
            let end = || ended.store(true, Ordering::SeqCst);
            let r = t.start_kind(how, W, StartKind::Resend, &|| unreachable!("nothing is sent"), &end).await;
            assert_eq!((r, t.wakes(), t.sent().len()), (StartOutcome::Asleep, 0, 0), "{how:?}");
            assert!(ended.swap(false, Ordering::SeqCst));
            let r = t.start_kind(how, W, StartKind::First, &|| true, &end).await;
            assert_eq!((r, t.wakes(), t.sent().len()), (StartOutcome::Sent(Outcome::Ok, None), 1, 1), "{how:?}");
            assert!(ended.load(Ordering::SeqCst));
        }
    }

    /// Item 9: while the storage failure lasts no start of any kind touches the
    /// car; a stop still goes out.
    #[tokio::test(start_paused = true)]
    async fn blocked_starts_send_nothing_and_stops_still_go_out() {
        let t = t();
        t.blocked.store(true, Ordering::SeqCst);
        for kind in [StartKind::First, StartKind::Resend] {
            assert_eq!(t.start_kind(How::Manual, W, kind, &|| true, &|| {}).await, StartOutcome::Blocked);
        }
        assert!(t.car.events().is_empty());
        assert_eq!(t.stop(How::Manual).await, StopOutcome::Sent(Outcome::Ok, None));
        // The block that comes while the gate reads stops the write too.
        let t = super::tests::t();
        t.car.set(|s| s.drive_fail = 0);
        let block = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            t.blocked.store(true, Ordering::SeqCst);
        };
        let (r, ()) = tokio::join!(t.start(How::Manual, W), block);
        assert_eq!(r, StartOutcome::Blocked);
        assert!(t.sent().is_empty());
    }
}
