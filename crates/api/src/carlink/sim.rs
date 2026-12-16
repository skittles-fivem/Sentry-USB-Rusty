//! A simulated car for the executor tests (design P3.7 B2): it implements
//! [`CarPort`] over the B1 lease types, on tokio's paused clock (the
//! [`FakeEnv`] follows it), and records every operation with its times, the
//! `not_after` it carried, and whether the frame was written.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sentryusb_carlink::payload::Gear;
use sentryusb_tesla_ble::carlink::cmd::CarCmd;
use sentryusb_tesla_ble::carlink::lease::{CarReply, ErrKind, NotSent, Op, OpReply, Reply, SendOutcome};
use sentryusb_tesla_ble::carlink::read::{
    Bcs, ChargeSnap, ChargingState, ClimateSnap, ClosureState, Closures, ClosuresSnap, DriveSnap, LatchState,
    LocationSnap, LockState, MediaSnap, ReadWhat, SentryState, ShiftFull, Sleep, Snap, SwUpdateSnap, WhitelistEntry,
};

use sentryusb_tesla_ble::schedules::{ChargeScheduleJson, PreconditionScheduleJson};

use super::env::{CarView, Env as _, FakeEnv};
use super::port::{BoxFut, CarPort, Cancel, Lease, PortError};

/// No car: every lease is refused (the piece 2 tests).
pub(crate) struct NoCar;

impl CarPort for NoCar {
    fn lease(&self, _: Arc<Cancel>) -> BoxFut<'_, Result<Box<dyn Lease>, PortError>> {
        Box::pin(async { Err(PortError::Lease { kind: "ble_off".into(), msg: "no car in this test".into() }) })
    }
    fn own_key(&self) -> Option<Vec<u8>> {
        None
    }
}

/// What the car is.
#[derive(Debug, Clone)]
pub(crate) struct CarState {
    pub sleep: Sleep,
    /// A wake makes the car AWAKE this long after it was written (None: never).
    pub wakes_after_ms: Option<u64>,
    pub awake_at: Option<u64>,
    pub user_present: Option<bool>,
    pub lock: LockState,
    pub closures: Closures,
    pub shift: Option<ShiftFull>,
    pub speed: Option<f64>,
    pub charge: ChargeSnap,
    pub climate: ClimateSnap,
    pub closures_gvd: ClosuresSnap,
    pub location: LocationSnap,
    pub whitelist: Vec<WhitelistEntry>,
    /// Fail the next n BCS reads / drive reads / any GVD read.
    pub bcs_fail: u32,
    pub drive_fail: u32,
    /// Fail the next n non-drive GVD reads.
    pub read_fail: u32,
    pub lease_fail: bool,
    /// The car's two schedule lists (piece 4).
    pub charge_sched: Vec<ChargeScheduleJson>,
    pub precond_sched: Vec<PreconditionScheduleJson>,
    /// Fail the schedule-list reads after the next n succeed (None: never).
    pub sched_reads_ok: Option<u32>,
}

impl Default for CarState {
    fn default() -> Self {
        let c = ClosureState::Closed;
        CarState {
            sleep: Sleep::Awake,
            wakes_after_ms: Some(3000),
            awake_at: None,
            user_present: Some(false),
            lock: LockState::Locked,
            closures: Closures {
                front_driver_door: c,
                front_passenger_door: c,
                rear_driver_door: c,
                rear_passenger_door: c,
                trunk: c,
                frunk: c,
                charge_port: c,
                tonneau: c,
            },
            shift: Some(ShiftFull::P),
            speed: Some(0.0),
            charge: ChargeSnap {
                charging_state: Some(ChargingState::Stopped),
                limit_soc: Some(80),
                current_request: Some(16),
                latch: Some(LatchState::Engaged),
                precon_status: None,
                plugged: Some(true),
                precon_supported: None,
                precon_allowed: None,
            },
            climate: ClimateSnap {
                is_climate_on: Some(false),
                driver_temp_setting: Some(21.0),
                defrost: None,
                seat_heater: Default::default(),
                seat_fan_fl: None,
                seat_fan_fr: None,
                auto_seat_fl: None,
                auto_seat_fr: None,
                steering_wheel_heater: None,
                bioweapon: None,
                keeper: None,
                cop: None,
                cop_level: None,
            },
            closures_gvd: ClosuresSnap {
                window_driver_front: Some(false),
                window_passenger_front: Some(false),
                window_driver_rear: Some(false),
                window_passenger_rear: Some(false),
                sun_roof_percent_open: None,
                sentry: Some(SentryState::Armed),
                valet_mode: Some(false),
                speed_limit_active: None,
                speed_limit_mph: None,
                remote_start: Some(false),
            },
            location: LocationSnap { lat: Some(52.5), lon: Some(13.4) },
            whitelist: Vec::new(),
            bcs_fail: 0,
            drive_fail: 0,
            read_fail: 0,
            lease_fail: false,
            charge_sched: Vec::new(),
            precond_sched: Vec::new(),
            sched_reads_ok: None,
        }
    }
}

/// One recorded operation.
#[derive(Debug, Clone)]
pub(crate) struct Ev {
    pub op: &'static str,
    pub cmd: Option<CarCmd>,
    /// Mono ms around the op.
    pub t0: u64,
    pub t1: u64,
    /// Wall ms at the op's start.
    pub wall0: u64,
    pub not_after: Option<u64>,
    /// For a send or wake: the frame was written, at mono `w`.
    pub written: Option<u64>,
    /// The car was asleep when the frame was written.
    pub asleep: bool,
    /// The lease's cancel flag was set when the guard was checked.
    pub cancel_seen: bool,
}

pub(crate) struct Inner {
    pub env: Arc<FakeEnv>,
    pub st: Mutex<CarState>,
    /// Latency of a read, and of a send before the frame is written (connect).
    pub read_ms: Mutex<u64>,
    pub send_ms: Mutex<u64>,
    /// Outcomes for the next written sends (then `Replied(Ok)`).
    pub outcomes: Mutex<VecDeque<SendOutcome>>,
    /// Outcomes for the next written wakes (then `Replied(Ok)`).
    pub wake_outcomes: Mutex<VecDeque<SendOutcome>>,
    /// The next wake is written, then its op breaks with this.
    pub break_wake: Mutex<Option<PortError>>,
    /// Run on the car state after each written action send.
    #[allow(clippy::type_complexity)]
    pub on_send: Mutex<Option<Box<dyn Fn(&mut CarState) + Send>>>,
    /// The next action send is written, then its op breaks: no reply at all
    /// (`None`, the helper's pipe ended), or this one.
    pub break_send: Mutex<Option<Option<Reply>>>,
    pub events: Mutex<Vec<Ev>>,
    pub leases: Mutex<u32>,
    pub own: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct SimCar(pub Arc<Inner>);

/// A P-256 public key (65 bytes) per `seed`, the same for the whole run.
pub(crate) fn pub65(seed: u8) -> Vec<u8> {
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
    static KEYS: std::sync::OnceLock<Mutex<std::collections::HashMap<u8, Vec<u8>>>> = std::sync::OnceLock::new();
    let mut m = KEYS.get_or_init(Default::default).lock().unwrap();
    m.entry(seed)
        .or_insert_with(|| {
            let rng = ring::rand::SystemRandom::new();
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
            let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
            kp.public_key().as_ref().to_vec()
        })
        .clone()
}

impl SimCar {
    pub(crate) fn new(env: Arc<FakeEnv>) -> SimCar {
        env.car.lock().unwrap().ble = sentryusb_carlink::payload::BleState::Connected;
        SimCar(Arc::new(Inner {
            env,
            st: Mutex::new(CarState::default()),
            read_ms: Mutex::new(200),
            send_ms: Mutex::new(300),
            outcomes: Mutex::new(VecDeque::new()),
            wake_outcomes: Mutex::new(VecDeque::new()),
            break_wake: Mutex::new(None),
            on_send: Mutex::new(None),
            break_send: Mutex::new(None),
            events: Mutex::new(Vec::new()),
            leases: Mutex::new(0),
            own: pub65(7),
        }))
    }
    pub(crate) fn set(&self, f: impl FnOnce(&mut CarState)) {
        f(&mut self.0.st.lock().unwrap());
    }
    pub(crate) fn state(&self) -> CarState {
        self.0.st.lock().unwrap().clone()
    }
    pub(crate) fn outcomes(&self, o: impl IntoIterator<Item = SendOutcome>) {
        self.0.outcomes.lock().unwrap().extend(o);
    }
    /// Break the op of the next action send ([`Inner::break_send`]).
    pub(crate) fn break_next_send(&self, reply: Option<Reply>) {
        *self.0.break_send.lock().unwrap() = Some(reply);
    }
    pub(crate) fn events(&self) -> Vec<Ev> {
        self.0.events.lock().unwrap().clone()
    }
    /// Action sends whose frame was written.
    pub(crate) fn sends(&self) -> Vec<Ev> {
        self.events().into_iter().filter(|e| e.op == "send" && e.written.is_some()).collect()
    }
    pub(crate) fn ops(&self) -> Vec<&'static str> {
        self.events().iter().map(|e| e.op).collect()
    }
    /// The telemetry gate file says `gear`, `age_ms` old now (older as time goes on).
    pub(crate) fn gate_file(&self, gear: Option<Gear>, age_ms: u64) {
        *self.0.env.gear_read_wall.lock().unwrap() = Some(self.0.env.now_ms().saturating_sub(age_ms));
        let mut c = self.0.env.car.lock().unwrap();
        *c = CarView { vehicle: sentryusb_carlink::payload::Vehicle { gear, gear_age_ms: gear.map(|_| age_ms), ..Default::default() }, ..c.clone() };
    }
}

impl CarPort for SimCar {
    fn lease(&self, cancel: Arc<Cancel>) -> BoxFut<'_, Result<Box<dyn Lease>, PortError>> {
        let car = self.clone();
        Box::pin(async move {
            if car.0.st.lock().unwrap().lease_fail {
                return Err(PortError::Lease { kind: "ble_off".into(), msg: "Bluetooth is off".into() });
            }
            *car.0.leases.lock().unwrap() += 1;
            Ok(Box::new(SimLease { car, cancel }) as Box<dyn Lease>)
        })
    }
    fn own_key(&self) -> Option<Vec<u8>> {
        Some(self.0.own.clone())
    }
}

struct SimLease {
    car: SimCar,
    cancel: Arc<Cancel>,
}

fn apply(cmd: &CarCmd, st: &mut CarState) {
    match cmd {
        CarCmd::Lock => st.lock = LockState::Locked,
        CarCmd::Unlock => st.lock = LockState::Unlocked,
        CarCmd::Sentry { on } => st.closures_gvd.sentry = Some(if *on { SentryState::Armed } else { SentryState::Off }),
        CarCmd::Climate { on } => st.climate.is_climate_on = Some(*on),
        CarCmd::RemoteDrive => st.closures_gvd.remote_start = Some(true),
        CarCmd::ChargeScheduleAdd { id, name, days, start, end, one_time, enabled, lat, lon } => {
            st.charge_sched.retain(|c| c.id != *id);
            st.charge_sched.push(ChargeScheduleJson {
                id: *id,
                name: name.clone(),
                days_of_week: i32::from(*days),
                start_enabled: start.is_some(),
                start_time: start.map_or(0, i32::from),
                end_enabled: end.is_some(),
                end_time: end.map_or(0, i32::from),
                one_time: *one_time,
                enabled: *enabled,
                latitude: *lat,
                longitude: *lon,
            });
        }
        CarCmd::PrecondScheduleAdd { id, name, days, precondition_time, one_time, enabled, lat, lon } => {
            st.precond_sched.retain(|c| c.id != *id);
            st.precond_sched.push(PreconditionScheduleJson {
                id: *id,
                name: name.clone(),
                days_of_week: i32::from(*days),
                precondition_time: i32::from(*precondition_time),
                one_time: *one_time,
                enabled: *enabled,
                latitude: *lat,
                longitude: *lon,
            });
        }
        CarCmd::ChargeScheduleRemove { id } => st.charge_sched.retain(|c| c.id != *id),
        CarCmd::PrecondScheduleRemove { id } => st.precond_sched.retain(|c| c.id != *id),
        _ => {}
    }
}

impl SimLease {
    async fn run(&mut self, op: Op) -> OpReply {
        let inner = &self.car.0;
        let env = &inner.env;
        let t0 = env.mono_ms();
        let wall0 = env.now_ms();
        let mut ev = Ev { op: "", cmd: None, t0, t1: t0, wall0, not_after: None, written: None, asleep: false, cancel_seen: false };
        let read_ms = *inner.read_ms.lock().unwrap();
        let send_ms = *inner.send_ms.lock().unwrap();
        let wake_up = |st: &mut CarState, now: u64| {
            if st.sleep != Sleep::Awake && st.awake_at.is_some_and(|a| now >= a) {
                st.sleep = Sleep::Awake;
            }
        };
        let r = match op {
            Op::Hello => {
                ev.op = "hello";
                let awake = inner.st.lock().unwrap().sleep == Sleep::Awake;
                Reply::Hello { via: "sim".into(), vcsec: true, infotainment: awake }
            }
            Op::Bcs => {
                ev.op = "bcs";
                tokio::time::sleep(Duration::from_millis(read_ms)).await;
                let mut st = inner.st.lock().unwrap();
                wake_up(&mut st, env.mono_ms());
                if st.bcs_fail > 0 {
                    st.bcs_fail -= 1;
                    Reply::Err { kind: ErrKind::Connect, msg: "no answer".into() }
                } else {
                    Reply::Bcs(Bcs { sleep: st.sleep, user_present: st.user_present, lock: st.lock, closures: st.closures, tonneau_pct: None })
                }
            }
            Op::Read { what } => {
                ev.op = if what == ReadWhat::Drive { "drive" } else { "read" };
                tokio::time::sleep(Duration::from_millis(read_ms)).await;
                let mut st = inner.st.lock().unwrap();
                wake_up(&mut st, env.mono_ms());
                if st.sleep != Sleep::Awake {
                    Reply::Err { kind: ErrKind::Timeout, msg: "infotainment asleep".into() }
                } else if what == ReadWhat::Drive && st.drive_fail > 0 {
                    st.drive_fail -= 1;
                    Reply::Err { kind: ErrKind::Unreadable, msg: "bad reply".into() }
                } else if what != ReadWhat::Drive && st.read_fail > 0 {
                    st.read_fail -= 1;
                    Reply::Err { kind: ErrKind::Unreadable, msg: "bad reply".into() }
                } else if matches!(what, ReadWhat::ChargeSched | ReadWhat::PrecondSched) && st.sched_reads_ok == Some(0) {
                    Reply::Err { kind: ErrKind::Timeout, msg: "no answer".into() }
                } else {
                    if matches!(what, ReadWhat::ChargeSched | ReadWhat::PrecondSched)
                        && let Some(n) = st.sched_reads_ok.as_mut()
                    {
                        *n -= 1;
                    }
                    Reply::Read(match what {
                        ReadWhat::Drive => Snap::Drive(DriveSnap { shift: st.shift, speed: st.speed }),
                        ReadWhat::Charge => Snap::Charge(st.charge),
                        ReadWhat::Climate => Snap::Climate(st.climate),
                        ReadWhat::Closures => Snap::Closures(st.closures_gvd),
                        ReadWhat::Location => Snap::Location(st.location),
                        ReadWhat::Media => Snap::Media(MediaSnap { volume: Some(5.0) }),
                        ReadWhat::SwUpdate => Snap::SwUpdate(SwUpdateSnap { status: None }),
                        ReadWhat::ChargeSched => Snap::ChargeSched(st.charge_sched.clone()),
                        ReadWhat::PrecondSched => Snap::PrecondSched(st.precond_sched.clone()),
                    })
                }
            }
            Op::Whitelist => {
                ev.op = "whitelist";
                tokio::time::sleep(Duration::from_millis(read_ms)).await;
                Reply::Whitelist(inner.st.lock().unwrap().whitelist.clone())
            }
            Op::Wake { not_after } | Op::Send { not_after, .. } => {
                let cmd = match &op {
                    Op::Send { cmd, .. } => Some(cmd.clone()),
                    _ => None,
                };
                ev.op = if cmd.is_some() { "send" } else { "wake" };
                ev.cmd = cmd.clone();
                ev.not_after = Some(not_after);
                if let Some(c) = &cmd
                    && let Err(e) = c.check_not_own_key(&inner.own).and_then(|()| c.validate())
                {
                    return self.finish(ev, Reply::Err { kind: ErrKind::Invalid, msg: e.to_string() });
                }
                // Connect / handshake, then the guard right before the write.
                tokio::time::sleep(Duration::from_millis(send_ms)).await;
                let now = env.mono_ms();
                ev.cancel_seen = self.cancel.is_set();
                if now > not_after {
                    return self.finish(ev, Reply::Send(SendOutcome::NotSent(NotSent::Guard)));
                }
                if self.cancel.is_set() {
                    return self.finish(ev, Reply::Send(SendOutcome::NotSent(NotSent::Cancelled)));
                }
                let out = {
                let mut st = inner.st.lock().unwrap();
                wake_up(&mut st, now);
                ev.asleep = st.sleep != Sleep::Awake;
                match &cmd {
                    None => {
                        ev.written = Some(now);
                        if st.sleep != Sleep::Awake {
                            st.awake_at = st.wakes_after_ms.map(|d| now + d);
                        }
                        inner.wake_outcomes.lock().unwrap().pop_front().unwrap_or(SendOutcome::Replied(CarReply::Ok))
                    }
                    Some(c) => {
                        let o = inner.outcomes.lock().unwrap().pop_front().unwrap_or(SendOutcome::Replied(CarReply::Ok));
                        if matches!(o, SendOutcome::NotSent(_)) {
                            o
                        } else {
                            ev.written = Some(now);
                            if matches!(o, SendOutcome::Replied(CarReply::Ok | CarReply::Already(_))) {
                                apply(c, &mut st);
                            }
                            if let Some(f) = inner.on_send.lock().unwrap().as_ref() {
                                f(&mut st);
                            }
                            o
                        }
                    }
                }
                };
                // The reply's round trip.
                tokio::time::sleep(Duration::from_millis(100)).await;
                Reply::Send(out)
            }
            Op::Cancel => {
                self.cancel.set();
                Reply::Bye
            }
            Op::Bye => {
                ev.op = "bye";
                Reply::Bye
            }
        };
        self.finish(ev, r)
    }

    fn finish(&self, mut ev: Ev, r: Reply) -> OpReply {
        ev.t1 = self.car.0.env.mono_ms();
        let (t0, t1) = (ev.t0, ev.t1);
        if !ev.op.is_empty() {
            self.car.0.events.lock().unwrap().push(ev);
        }
        OpReply { n: 0, t0, t1, r }
    }
}

impl Lease for SimLease {
    fn op(&mut self, op: Op) -> BoxFut<'_, Result<OpReply, PortError>> {
        Box::pin(async move {
            let breaks = if matches!(op, Op::Send { .. }) { self.car.0.break_send.lock().unwrap().take() } else { None };
            let wake = if matches!(op, Op::Wake { .. }) { self.car.0.break_wake.lock().unwrap().take() } else { None };
            let r = self.run(op).await;
            if let Some(e) = wake {
                return Err(e);
            }
            match breaks {
                None => Ok(r),
                Some(Some(reply)) => Ok(OpReply { r: reply, ..r }),
                Some(None) => Err(PortError::Io("the helper ended".into())),
            }
        })
    }
    fn bye(mut self: Box<Self>) -> BoxFut<'static, ()> {
        Box::pin(async move {
            let _ = self.run(Op::Bye).await;
        })
    }
}

/// The P3.7 assertion, run on every executor test's log: each written
/// action send had a BCS read that finished ≤ 2 s before the write and, when
/// the car was awake, a drive read that started after `accepted` and
/// finished ≤ 2 s before it; each send (and wake) started with
/// `now + est_ms ≤ deadline`; and no frame was written once the cancel flag
/// was set.
pub(crate) fn assert_rules(car: &SimCar, accepted_mono: u64, deadline_ms: u64) {
    let evs = car.events();
    for (i, e) in evs.iter().enumerate() {
        if !matches!(e.op, "send" | "wake") {
            continue;
        }
        let est = e.cmd.as_ref().map_or(3000, CarCmd::est_ms);
        assert!(e.wall0 + est <= deadline_ms, "op {i} {:?} started past the deadline: {e:?}", e.cmd);
        let Some(w) = e.written else { continue };
        assert!(!e.cancel_seen, "op {i} written after cancel: {e:?}");
        if e.op == "wake" {
            continue;
        }
        let before = &evs[..i];
        let bcs_ok = before.iter().any(|b| b.op == "bcs" && b.t1 <= w && w - b.t1 <= 2000);
        assert!(bcs_ok, "send {i} without a BCS read ≤ 2 s before it: {evs:#?}");
        if !e.asleep {
            let drive_ok =
                before.iter().any(|d| d.op == "drive" && d.t0 > accepted_mono && d.t1 <= w && w - d.t1 <= 2000);
            assert!(drive_ok, "send {i} without a fresh drive read: {evs:#?}");
        }
    }
}

/// The service-level form of [`assert_rules`] for tests that run several
/// commands and watches (P3.7): every written action send, the relock's
/// locks included (they read BCS and the drive state before each try,
/// SPEC-Q92), had a BCS read finished ≤ 2 s before it and, when the car was
/// awake, a drive read finished ≤ 2 s before it; and no frame was written
/// once its lease's cancel flag was set.
pub(crate) fn assert_fresh_reads(car: &SimCar) {
    let evs = car.events();
    for (i, e) in evs.iter().enumerate() {
        let Some(w) = e.written else { continue };
        assert!(!e.cancel_seen, "op {i} written after cancel: {e:?}");
        if e.op != "send" {
            continue;
        }
        let before = &evs[..i];
        assert!(
            before.iter().any(|b| b.op == "bcs" && b.t1 <= w && w - b.t1 <= 2000),
            "send {i} without a BCS read ≤ 2 s before it: {evs:#?}"
        );
        if !e.asleep {
            assert!(
                before.iter().any(|d| d.op == "drive" && d.t1 <= w && w - d.t1 <= 2000),
                "send {i} without a fresh drive read: {evs:#?}"
            );
        }
    }
}
