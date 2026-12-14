//! The one way the Pi's own heating automation (Winter battery warm-up, battery
//! heat schedules, and the warm-up's Test now) sends a heating start or stop
//! (design P4.11). Used whether or not Sentry Mate is paired.
//!
//! - [`start`]: the E.2 gate on fresh reads before the send (BCS, then a
//!   GVD.Drive read started after the decision, both finished ≤ 2 s before the
//!   send). An unknown gear never starts heating. A sleeping car is woken only
//!   when the no-wake-loop limiter allows it (E.2, Q16).
//! - [`stop`]: not gated and never wakes: `park::heat_stop` decides on reads
//!   taken for this stop (E.2 stop rule, v1.3): a positive ASLEEP read sends
//!   nothing and the heating counts as ended (Q105); otherwise `manual` is
//!   always stopped, and `climate`/`max` are released (nothing sent) unless
//!   GVD.Drive positively shows Park. A failed or UNKNOWN BCS read is not
//!   asleep.
//!
//! The BLE lease is the executor's: every user holds the service's BLE mutex
//! (P3.6), so a heating send never overlaps a Sentry Mate command.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sentryusb_carlink::park::{self, BcsRead, DriveRead, Gate, GateInput, HeatStop, NeedRead, ParkRefusal, Read, Shift};
use sentryusb_carlink::payload::How;
use sentryusb_carlink::registry::{Lookup, Resolved, lookup};
use sentryusb_tesla_ble::carlink::cmd::CarCmd;
use sentryusb_tesla_ble::carlink::lease::{CarReply, NotSent, Op, OpReply, Reply, SendOutcome};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartOutcome {
    /// The start was sent: the car's answer (with the car's words on a refusal).
    Sent(Outcome, Option<String>),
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
    /// `climate`/`max` not positively parked: nothing sent; the heating is no
    /// longer the Pi's own.
    Released,
    /// The car is asleep: a sleeping car is not heating (Q105).
    NothingToStop,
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

/// The helper verb name a message talks about (as the warm-up always said).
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

// ---------------------------------------------------------------- the context

/// What a start or stop runs on: the way to the car, the clocks, the BLE
/// mutex and the limiter.
pub(crate) struct Ctx<'a> {
    pub port: &'a dyn CarPort,
    pub env: &'a dyn Env,
    pub ble: &'a tokio::sync::Mutex<()>,
    pub limiter: &'a Mutex<Limiter>,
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
async fn after_send() {
    crate::ble::invalidate_latest_sample();
    let _ = sentryusb_shell::run("systemctl", &["kill", "-s", "SIGUSR1", "sentryusb-telemetry"]).await;
}

/// Start heating with `how` for `key` (production context). After a start
/// the car accepted, the warm-up page is told (a manual start shows the
/// car's preconditioning status from the telemetry read `after_send` asks
/// for: no extra read here).
pub(crate) async fn start(how: How, key: HeatKey) -> StartOutcome {
    let g = global();
    let ble = ble();
    let r = start_with(&Ctx { port: &g.port, env: &g.env, ble: &ble, limiter: &g.limiter }, how, key).await;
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

/// Stop heating the Pi started with `how` (production context).
pub(crate) async fn stop(how: How, owner: HeatOwner) -> StopOutcome {
    let g = global();
    let ble = ble();
    let r = stop_with(&Ctx { port: &g.port, env: &g.env, ble: &ble, limiter: &g.limiter }, how).await;
    match r {
        StopOutcome::Sent(Outcome::Ok, _) => after_send().await,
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
/// record (the warm-up's, a test run, battery-heat runs) has ended, with
/// nothing sent and no wake. Returns whether any was on record.
#[cfg_attr(test, allow(dead_code))] // ProdWarm; the service tests use FakeWarm
pub(crate) fn asleep_ends_all_heating() -> bool {
    let w = crate::winter_precondition::heating_ended_asleep();
    let b = crate::battery_heat::heating_ended_asleep();
    w || b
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

    /// One guarded send. `Err(None)`: the guard stopped it (fresh reads owed).
    async fn send(&mut self, cmd: &CarCmd, not_after: u64, verb: &str) -> Result<(Outcome, Option<String>), Option<String>> {
        let o = match self.lease.op(Op::Send { cmd: cmd.clone(), not_after }).await {
            Ok(OpReply { r: Reply::Send(o), .. }) => o,
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return Ok((Outcome::Failed, Some(format!("{verb} failed: {msg}")))),
            Ok(_) => return Ok((Outcome::Failed, Some(format!("{verb} failed: unexpected answer")))),
            Err(e) => return Ok((Outcome::Failed, Some(format!("{verb} failed: {e}")))),
        };
        Ok(match o {
            SendOutcome::Replied(CarReply::Ok | CarReply::Already(_)) => (Outcome::Ok, None),
            SendOutcome::Replied(CarReply::Refused(m)) => (Outcome::Refused, Some(format!("The car refused {verb}: {m}"))),
            SendOutcome::NotSent(NotSent::Guard) => return Err(None),
            SendOutcome::NotSent(NotSent::Cancelled) => (Outcome::Failed, Some(format!("{verb} failed: cancelled"))),
            SendOutcome::NotSent(NotSent::Connect(m) | NotSent::Handshake(m)) | SendOutcome::NotExecuted(m) => {
                (Outcome::Failed, Some(format!("{verb} failed: {m}")))
            }
            SendOutcome::Unknown { msg, .. } => (Outcome::Failed, Some(format!("{verb} failed: no answer ({msg})"))),
            SendOutcome::WaitingForTap => (Outcome::Failed, Some(format!("{verb} failed: unexpected answer"))),
        })
    }

    async fn bye(self) {
        self.lease.bye().await;
    }
}

async fn open<'a>(ctx: &Ctx<'a>, verb: &str) -> Result<Session<'a>, String> {
    match ctx.port.lease(Cancel::new()).await {
        Ok(lease) => Ok(Session { lease, env: ctx.env }),
        Err(e) => Err(format!("{verb} failed: {e}")),
    }
}

// ---------------------------------------------------------------- start

pub(crate) async fn start_with(ctx: &Ctx<'_>, how: How, key: HeatKey) -> StartOutcome {
    let verb = verb_name(how, true);
    let Ok(_slot) = tokio::time::timeout(START_SLOT_WAIT, ctx.ble.lock()).await else { return StartOutcome::Busy };
    let mut s = match open(ctx, verb).await {
        Ok(s) => s,
        Err(m) => return StartOutcome::Sent(Outcome::Failed, Some(m)),
    };
    let r = start_on(ctx, &mut s, how, key, verb).await;
    s.bye().await;
    r
}

async fn start_on(ctx: &Ctx<'_>, s: &mut Session<'_>, how: How, key: HeatKey, verb: &str) -> StartOutcome {
    let row = resolved(how);
    let cmd = command(how, true);
    let mut bcs = s.bcs().await;
    match bcs {
        Read::Ok(b) if b.asleep => {
            let now = ctx.env.mono_ms();
            if !lock(ctx.limiter).may_wake(key, now) {
                return StartOutcome::NoWake;
            }
            lock(ctx.limiter).woke(key, now);
            match s.wake().await {
                Ok(b) => bcs = b,
                Err(m) => return StartOutcome::Sent(Outcome::Failed, Some(format!("{verb} failed: {m}"))),
            }
        }
        Read::Ok(_) => {}
        _ => return StartOutcome::Sent(Outcome::Failed, Some(format!("{verb} failed: the car's state could not be read"))),
    }
    // The plug (every method: heating never starts off the plug), then for
    // manual battery preconditioning the car's own flags.
    match s.charge_check(how).await {
        Ok(()) => {}
        Err(ChargeRefusal::Unplugged) => return StartOutcome::Unplugged,
        Err(ChargeRefusal::Car(why)) => return StartOutcome::Sent(Outcome::Refused, Some(format!("The car refused {verb}: {why}"))),
    }
    // The decision is now: the GVD.Drive read the gate uses starts after it.
    let decided = ctx.env.mono_ms().saturating_sub(1);
    let mut drive: Read<DriveRead> = Read::NotRead;
    let mut sends = 0;
    let mut rounds = 0;
    loop {
        rounds += 1;
        if rounds > GATE_ROUNDS {
            return StartOutcome::Sent(Outcome::Failed, Some(format!("{verb} failed: the car could not be read in time")));
        }
        let inp = GateInput { accepted_ms: decided, send_ms: ctx.env.mono_ms() + SEND_ALLOWANCE_MS, bcs, drive };
        match park::gate(&row, &inp) {
            Gate::Need(NeedRead::Bcs) => bcs = s.bcs().await,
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
                sends += 1;
                match s.send(&cmd, finished + park::FRESH_MS, verb).await {
                    Ok((o, m)) => return StartOutcome::Sent(o, m),
                    // Nothing written: the reads were too old by then. Read again.
                    Err(_) if sends < SENDS => {
                        bcs = Read::NotRead;
                        drive = Read::NotRead;
                    }
                    Err(_) => return StartOutcome::Sent(Outcome::Failed, Some(format!("{verb} failed: the car could not be reached in time"))),
                }
            }
        }
    }
}

// ---------------------------------------------------------------- stop

pub(crate) async fn stop_with(ctx: &Ctx<'_>, how: How) -> StopOutcome {
    let verb = verb_name(how, false);
    let Ok(_slot) = tokio::time::timeout(STOP_SLOT_WAIT, ctx.ble.lock()).await else {
        return StopOutcome::Sent(Outcome::Failed, Some(format!("{verb} failed: Bluetooth is busy")));
    };
    let mut s = match open(ctx, verb).await {
        Ok(s) => s,
        Err(m) => return StopOutcome::Sent(Outcome::Failed, Some(m)),
    };
    let r = stop_on(ctx, &mut s, how, verb).await;
    s.bye().await;
    r
}

async fn stop_on(ctx: &Ctx<'_>, s: &mut Session<'_>, how: How, verb: &str) -> StopOutcome {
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
        match park::heat_stop(how, to(bcs), dv) {
            HeatStop::Nothing => return StopOutcome::NothingToStop,
            HeatStop::Release => return StopOutcome::Released,
            HeatStop::Send => {}
        }
        let not_after = ctx.env.mono_ms() + park::FRESH_MS + SEND_ALLOWANCE_MS;
        match s.send(&cmd, not_after, verb).await {
            Ok((o, m)) => return StopOutcome::Sent(o, m),
            Err(_) => continue,
        }
    }
    StopOutcome::Sent(Outcome::Failed, Some(format!("{verb} failed: the car could not be reached in time")))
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
    }

    fn t() -> T {
        let env = Arc::new(FakeEnv::new(T0));
        env.follow_tokio();
        let car = SimCar::new(env.clone());
        T { env, car, ble: tokio::sync::Mutex::new(()), limiter: Mutex::new(Limiter::default()) }
    }

    impl T {
        fn ctx(&self) -> Ctx<'_> {
            Ctx { port: &self.car, env: &*self.env, ble: &self.ble, limiter: &self.limiter }
        }
        async fn start(&self, how: How, key: HeatKey) -> StartOutcome {
            start_with(&self.ctx(), how, key).await
        }
        async fn stop(&self, how: How) -> StopOutcome {
            stop_with(&self.ctx(), how).await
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
    async fn the_cars_refusal_and_its_manual_flags_are_refusals() {
        let t = t();
        t.car.outcomes([SendOutcome::Replied(CarReply::Refused("low battery".into()))]);
        assert_eq!(
            t.start(How::Manual, W).await,
            StartOutcome::Sent(Outcome::Refused, Some("The car refused manual-precondition-start: low battery".into()))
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
    async fn gear_unknown_or_a_failed_drive_read_sends_the_manual_stop_and_releases_climate() {
        for setup in [0, 1] {
            for how in [How::Manual, How::Climate, How::Max] {
                let t = t();
                t.car.set(|s| if setup == 0 { s.shift = Some(ShiftFull::Sna) } else { s.drive_fail = 5 });
                let r = t.stop(how).await;
                if how == How::Manual {
                    assert_eq!(r, StopOutcome::Sent(Outcome::Ok, None));
                } else {
                    assert_eq!(r, StopOutcome::Released);
                    assert!(t.sent().is_empty());
                }
            }
        }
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
            assert_eq!(start_with(&t.ctx(), how, W).await, StartOutcome::Sent(Outcome::Ok, None));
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
        assert_eq!(heat_stop(How::Climate, awake, Some(Drive { shift: Some(Shift::P), speed: Some(0.0) })), HeatStop::Send);
        assert_eq!(heat_stop(How::Climate, awake, None), HeatStop::Release);
        assert_eq!(heat_stop(How::Max, None, None), HeatStop::Release);
        assert_eq!(heat_stop(How::Manual, None, None), HeatStop::Send);
        // v1.3 (Q105): asleep is `Nothing` for every method, even with an older P.
        let asleep = Some(Bcs { asleep: true, ..Bcs::default() });
        let p = Some(Drive { shift: Some(Shift::P), speed: Some(0.0) });
        for how in [How::Manual, How::Climate, How::Max] {
            assert_eq!(heat_stop(how, asleep, p), HeatStop::Nothing);
            // A failed BCS read is not asleep: a P read still sends the stop.
            assert_eq!(heat_stop(how, None, p), HeatStop::Send);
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
                // No gear read while the sleep state is unknown: released.
                assert_eq!(r, StopOutcome::Released, "{how:?}");
            }
            assert_eq!(t.wakes(), 0);
        }
    }
}
