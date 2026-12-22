//! Piece 3, build step B2: the executor, the Park gate on fresh reads, the
//! deadline, retries and results against a simulated car (design P3.7), and
//! the service around it (busy, cancel, the relock watches, the Sentry hold).
//! Every executor test ends with [`assert_rules`] on the car's log.

use std::sync::Arc;
use std::time::Duration;

use sentryusb_carlink::encoding::{Ulid, b64url_encode};
use sentryusb_carlink::json::{Obj, Value};
use sentryusb_carlink::keys::{KeyRole, PublicKey};
use sentryusb_carlink::payload::{Gear, LogEntry, LogKind, Res, ResStatus};
use sentryusb_carlink::registry::{Lookup, lookup};
use sentryusb_tesla_ble::carlink::cmd::{
    CarCmd, ClosureMove, ClosurePart, CopLevel, FrontSeat, HeatSeat, KeeperMode, Pin4, Pub65, SunroofMove,
    VehicleName, WindowMove,
};
use sentryusb_tesla_ble::carlink::lease::{CarReply, NotSent, SendOutcome, UnknownWhy};
use sentryusb_tesla_ble::carlink::read::{ChargingState, ClosureState, LockState, ShiftFull, Sleep, WhitelistEntry};

use super::core::Out;
use super::env::{Env as _, FakeEnv};
use super::exec::{self, CarResult, Job, NoFx};
use super::port::Cancel;
use super::sim::{SimCar, assert_fresh_reads, assert_rules, pub65};
use super::tests::{T0, obj, open_res, pair_req, req, seal_req, sm_key};
use super::ui::*;
use super::{HostRef, Service, link::Host as _};

// ------------------------------------------------------------------ the executor alone

/// Sentry Mate's "battery heating off" also settles what battery heat still
/// says about a schedule whose heating it could not stop, deleted or not.
#[tokio::test(start_paused = true)]
async fn an_accepted_battery_heating_off_settles_check_the_car() {
    let _g = crate::winter_precondition::test_runtime().await;
    assert_eq!(crate::battery_heat::test_stop_failed(true), 2);
    let t = t();
    t.run("battery-precondition", r#"{"on":false}"#).await;
    assert_eq!(crate::battery_heat::test_stop_failed(false), 0);
}

struct T {
    env: Arc<FakeEnv>,
    car: SimCar,
    cancel: Arc<Cancel>,
}

fn t() -> T {
    let env = Arc::new(FakeEnv::new(T0));
    env.follow_tokio();
    let car = SimCar::new(env.clone());
    T { env, car, cancel: Cancel::new() }
}

impl T {
    fn job(&self, verb: &str, args: &str, window_ms: u64) -> Job {
        let Lookup::Row(row) = lookup(verb) else { panic!("{verb}") };
        let args = obj(args);
        let resolved = row.resolve(&args).unwrap_or_else(|e| panic!("{verb}: {e:?}"));
        let now = self.env.now_ms();
        // Published at once (the tests that need it late use a fresh mark).
        let sent = super::link::SentMark::new();
        sent.mark(self.env.mono_ms());
        Job {
            head: sentryusb_carlink::check::Head {
                id: Ulid::new(now, [1; 10]),
                seq: 1,
                verb: Some(verb.into()),
                actor: None,
                cc_slot: None,
            },
            resolved,
            args,
            receipt_ms: now,
            deadline_ms: now + window_ms,
            accepted_mono: self.env.mono_ms(),
            accepted_sent: sent,
            cancel: std::sync::Arc::clone(&self.cancel),
        }
    }

    async fn run_job(&self, job: &Job) -> CarResult {
        let r = exec::run(job, &self.car, &*self.env, &self.cancel, &NoFx).await;
        assert_rules(&self.car, job.accepted_mono, job.deadline_ms);
        r
    }

    async fn run(&self, verb: &str, args: &str) -> CarResult {
        let job = self.job(verb, args, 20_000);
        self.run_job(&job).await
    }
}

fn sc(r: &CarResult) -> (ResStatus, &str) {
    (r.status, r.code.as_str())
}

fn o(pairs: &[(&str, Value)]) -> Obj {
    let mut x = Obj::new();
    for (k, v) in pairs {
        x.push(k, v.clone());
    }
    x
}

#[tokio::test(start_paused = true)]
async fn asleep_lock_is_vcsec_only_with_no_wake_and_no_drive_read() {
    let t = t();
    t.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.lock = LockState::Unlocked;
    });
    let r = t.run("lock", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
    assert!(!r.woke);
    assert_eq!(r.attempts, 1);
    let ops = t.car.ops();
    assert!(!ops.contains(&"drive") && !ops.contains(&"wake"), "{ops:?}");
    assert_eq!(r.before, o(&[("locked", Value::Bool(false))]));
    assert_eq!(r.after, o(&[("locked", Value::Bool(true))]));
}

#[tokio::test(start_paused = true)]
async fn asleep_climate_wakes_polls_reads_drive_then_sends() {
    let t = t();
    t.car.set(|s| s.sleep = Sleep::Asleep);
    let r = t.run("climate-on", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
    assert!(r.woke);
    assert_eq!(r.attempts, 1, "the automatic wake is not an attempt (SPEC-Q65)");
    let ops = t.car.ops();
    let wake = ops.iter().position(|x| *x == "wake").unwrap();
    let drive = ops.iter().position(|x| *x == "drive").unwrap();
    let send = ops.iter().position(|x| *x == "send").unwrap();
    assert!(wake < drive && drive < send, "{ops:?}");
    assert_eq!(r.before, o(&[("hvac_on", Value::Bool(false))]));
    assert_eq!(r.after, o(&[("hvac_on", Value::Bool(true))]));
}

#[tokio::test(start_paused = true)]
async fn park_gate_cases() {
    // (shift, speed, user_present, expected)
    type Case = (Option<ShiftFull>, Option<f64>, Option<bool>, (ResStatus, &'static str));
    let cases: &[Case] = &[
        (Some(ShiftFull::P), Some(0.0), Some(true), (ResStatus::Done, "ok")),
        (Some(ShiftFull::D), Some(0.0), Some(false), (ResStatus::Refused, "not_in_park")),
        (Some(ShiftFull::R), Some(0.0), Some(false), (ResStatus::Refused, "not_in_park")),
        (Some(ShiftFull::N), None, Some(false), (ResStatus::Refused, "not_in_park")),
        (Some(ShiftFull::Sna), Some(0.0), Some(false), (ResStatus::Done, "ok")),
        // E.2 (answer Q70): 0.4 mph from speed_float is moving.
        (Some(ShiftFull::Sna), Some(0.4), Some(false), (ResStatus::Refused, "gear_unknown")),
        (Some(ShiftFull::Sna), Some(3.0), Some(false), (ResStatus::Refused, "gear_unknown")),
        (Some(ShiftFull::Invalid), None, Some(true), (ResStatus::Refused, "gear_unknown")),
        (None, None, Some(false), (ResStatus::Done, "ok")),
        (None, Some(0.0), None, (ResStatus::Refused, "gear_unknown")),
    ];
    for (shift, speed, up, want) in cases {
        let t = t();
        t.car.set(|s| {
            s.shift = *shift;
            s.speed = *speed;
            s.user_present = *up;
            s.lock = LockState::Unlocked;
        });
        let r = t.run("lock", "{}").await;
        assert_eq!(sc(&r), *want, "{shift:?} {speed:?} {up:?}");
        if r.status == ResStatus::Refused {
            assert_eq!(r.attempts, 0);
            assert!(t.car.sends().is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn failed_reads_refuse_gear_unknown() {
    let t = t();
    t.car.set(|s| s.bcs_fail = 1);
    assert_eq!(sc(&t.run("lock", "{}").await), (ResStatus::Refused, "gear_unknown"));
    let t = super::tests_exec::t();
    t.car.set(|s| s.drive_fail = 2);
    let r = t.run("lock", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Refused, "gear_unknown"));
    assert!(t.car.sends().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_drive_read_that_fails_right_after_a_wake_is_read_once_more() {
    let t = t();
    t.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.drive_fail = 1;
    });
    // SPEC-Q69: the failure is `unreadable` in the sim, not connect/timeout:
    // no second read, gear_unknown.
    assert_eq!(sc(&t.run("climate-on", "{}").await), (ResStatus::Refused, "gear_unknown"));
}

#[tokio::test(start_paused = true)]
async fn slow_reads_force_fresh_gate_reads() {
    let t = t();
    *t.car.0.read_ms.lock().unwrap() = 1200;
    let r = t.run("climate-on", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
    // The BCS of step 1 and the before read are too old by the send: the gate
    // read again (assert_rules checks every send).
    let bcs = t.car.ops().iter().filter(|x| **x == "bcs").count();
    assert!(bcs >= 2, "{:?}", t.car.ops());
}

#[tokio::test(start_paused = true)]
async fn a_slow_reconnect_is_never_a_late_send() {
    let t = t();
    // Connect + handshake longer than the 2 s freshness: the guard refuses the
    // write each time; the executor reads again and never resends blindly.
    *t.car.0.send_ms.lock().unwrap() = 2600;
    let r = t.run("lock", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Failed, "ble_error"));
    assert_eq!(r.attempts, 0);
    assert!(t.car.sends().is_empty());
    let guarded = t.car.events().iter().filter(|e| e.op == "send" && e.written.is_none()).count();
    assert_eq!(guarded, 3);
}

#[tokio::test(start_paused = true)]
async fn a_gate_read_from_before_accepted_is_not_used() {
    let t = t();
    // A drive read made before `accepted` (an earlier command) does not count:
    // this command's own drive read started after it.
    let r = t.run("lock", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Done, "already"));
    t.car.0.events.lock().unwrap().clear();
    let job = t.job("unlock", "{}", 20_000);
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
    assert!(t.car.events().iter().any(|e| e.op == "drive" && e.t0 > job.accepted_mono));
}

#[tokio::test(start_paused = true)]
async fn a_retry_runs_the_gate_again() {
    let t = t();
    t.car.outcomes([SendOutcome::NotExecuted("BUSY".into())]);
    *t.car.0.on_send.lock().unwrap() = Some(Box::new(|s| s.shift = Some(ShiftFull::D)));
    let r = t.run("climate-on", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Refused, "not_in_park"));
    assert_eq!(r.attempts, 1);
    assert_eq!(t.car.sends().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_deadline_bounds_every_send() {
    // No room for the first send.
    let t = t();
    let job = t.job("lock", "{}", 2500);
    let r = t.run_job(&job).await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Expired, "expired"), 0));
    assert!(t.car.sends().is_empty());

    // A wake that uses the window.
    let t = super::tests_exec::t();
    t.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.wakes_after_ms = None;
    });
    let job = t.job("climate-on", "{}", 12_000);
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Expired, "expired"));
    assert!(r.woke);
    assert_eq!(r.attempts, 0);

    // Retries stop at the deadline.
    let t = super::tests_exec::t();
    t.car.outcomes([SendOutcome::NotExecuted("BUSY".into()), SendOutcome::NotExecuted("BUSY".into()), SendOutcome::NotExecuted("BUSY".into())]);
    let job = t.job("lock", "{}", 5_500);
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Expired, "expired"));
    assert_eq!(r.attempts, 2);
}

#[tokio::test(start_paused = true)]
async fn a_car_that_never_wakes_is_wake_failed() {
    let t = t();
    t.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.wakes_after_ms = None;
    });
    let job = t.job("climate-on", "{}", 40_000);
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Failed, "wake_failed"));
    assert!(r.woke);
}

#[tokio::test(start_paused = true)]
async fn cancel_before_mid_retry_and_after_success() {
    let t = t();
    t.cancel.set();
    let r = t.run("lock", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Cancelled, "cancelled"), 0));
    assert!(t.car.ops().is_empty(), "nothing touched the car");

    let t = super::tests_exec::t();
    t.car.outcomes([SendOutcome::NotExecuted("BUSY".into())]);
    let c = Arc::clone(&t.cancel);
    *t.car.0.on_send.lock().unwrap() = Some(Box::new(move |_| c.set()));
    let r = t.run("climate-on", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Cancelled, "cancelled"), 1));
    assert_eq!(t.car.sends().len(), 1);

    // SPEC-Q68: the car ran it, so it is done.
    let t = super::tests_exec::t();
    let c = Arc::clone(&t.cancel);
    *t.car.0.on_send.lock().unwrap() = Some(Box::new(move |_| c.set()));
    let r = t.run("climate-on", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));

    // During a wake.
    let t = super::tests_exec::t();
    t.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.wakes_after_ms = Some(10_000);
    });
    let c = Arc::clone(&t.cancel);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(3000)).await;
        c.set();
    });
    let r = t.run("climate-on", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Cancelled, "cancelled"));
    assert!(t.car.sends().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_cars_answer_decides() {
    let t = t();
    t.car.outcomes([SendOutcome::Replied(CarReply::Refused("vehicle is moving\nreally".into()))]);
    let r = t.run("climate-on", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Refused, "car_refused"));
    assert_eq!(r.msg.as_deref(), Some("vehicle is moving really"));
    assert_eq!(t.car.sends().len(), 1, "a refusal is not retried");

    let t = super::tests_exec::t();
    t.car.outcomes([SendOutcome::Replied(CarReply::Already("already_set".into()))]);
    assert_eq!(sc(&t.run("climate-on", "{}").await), (ResStatus::Done, "already"));

    // before == target: already, and the send still happened (SPEC-Q67).
    let t = super::tests_exec::t();
    let r = t.run("lock", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Done, "already"));
    assert_eq!(t.car.sends().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn ambiguous_outcomes() {
    // honk must not run twice: one send, timeout.
    let t = t();
    t.car.outcomes([SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no reply".into() }]);
    let r = t.run("honk", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Failed, "timeout"), 1));
    assert_eq!(t.car.sends().len(), 1);
    assert_eq!(r.before, Obj::new());

    // lock is safe to resend.
    let t = super::tests_exec::t();
    t.car.set(|s| s.lock = LockState::Unlocked);
    t.car.outcomes([SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no reply".into() }]);
    let r = t.run("lock", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Done, "ok"), 2));

    // Three "not run" answers use the cap.
    let t = super::tests_exec::t();
    t.car.outcomes((0..3).map(|_| SendOutcome::NotExecuted("BUSY".into())));
    let r = t.run("climate-on", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Failed, "ble_error"), 3));

    // Connect failures are not attempts; they end ble_down.
    let t = super::tests_exec::t();
    t.car.outcomes((0..3).map(|_| SendOutcome::NotSent(NotSent::Connect("no link".into()))));
    let r = t.run("climate-on", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Failed, "ble_down"), 0));
}

#[tokio::test(start_paused = true)]
async fn preconditions() {
    let t = t();
    t.car.set(|s| s.lock = LockState::Unlocked);
    let r = t.run("remote-start", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Refused, "precondition"));
    let t = super::tests_exec::t();
    t.car.set(|s| s.user_present = Some(true));
    assert_eq!(sc(&t.run("remote-start", "{}").await), (ResStatus::Refused, "precondition"));
    let t = super::tests_exec::t();
    let r = t.run("remote-start", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
    assert_eq!(r.after, o(&[("drive_enabled", Value::Bool(true))]));

    let t = super::tests_exec::t();
    t.car.set(|s| s.sleep = Sleep::Asleep);
    let r = t.run("media-next", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Refused, "precondition"));
    assert!(!t.car.ops().contains(&"wake"));

    let t = super::tests_exec::t();
    t.car.set(|s| {
        s.charge.charging_state = Some(sentryusb_tesla_ble::carlink::read::ChargingState::Disconnected);
        s.charge.plugged = Some(false);
    });
    assert_eq!(sc(&t.run("charge-cable-unlatch", "{}").await), (ResStatus::Refused, "precondition"));
    let t = super::tests_exec::t();
    let r = t.run("charge-cable-unlatch", "{}").await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
    assert_eq!(t.car.sends()[0].cmd, Some(CarCmd::ChargePortOpen));

    let t = super::tests_exec::t();
    t.car.set(|s| s.location.lat = None);
    assert_eq!(sc(&t.run("homelink", "{}").await), (ResStatus::Refused, "precondition"));
    let t = super::tests_exec::t();
    assert_eq!(sc(&t.run("homelink", "{}").await), (ResStatus::Done, "ok"));
    assert_eq!(t.car.sends()[0].cmd, Some(CarCmd::Homelink { lat: 52.5, lon: 13.4 }));

    // key-remove: the Pi's own key, an owner key, a key the car does not have.
    let own = pub65(7);
    let other = pub65(8);
    let owner = pub65(9);
    let wl = vec![
        WhitelistEntry { pub65: own.clone(), role: 3, slot: 0 },
        WhitelistEntry { pub65: other.clone(), role: 3, slot: 1 },
        WhitelistEntry { pub65: owner.clone(), role: 2, slot: 2 },
    ];
    for (k, want) in [
        (own, (ResStatus::Refused, "precondition")),
        (owner, (ResStatus::Refused, "precondition")),
        (pub65(10), (ResStatus::Refused, "precondition")),
        (other.clone(), (ResStatus::Done, "ok")),
    ] {
        let t = super::tests_exec::t();
        t.car.set(|s| s.whitelist = wl.clone());
        let r = t.run("key-remove", &format!(r#"{{"pub":"{}"}}"#, b64url_encode(&k))).await;
        assert_eq!(sc(&r), want);
        if want.0 == ResStatus::Refused {
            assert!(t.car.sends().is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn results_carry_the_rows_keys() {
    let t = t();
    t.car.set(|s| s.lock = LockState::Unlocked);
    let r = t.run("auto-secure", "{}").await;
    assert_eq!(r.before, o(&[("locked", Value::Bool(false)), ("doors_open", Value::Int(0))]));
    // A key no BLE read carries is null (SPEC-Q79).
    let t = super::tests_exec::t();
    let r = t.run("guest-mode", r#"{"on":true}"#).await;
    assert_eq!(r.before, o(&[("guest_on", Value::Null)]));
    assert_eq!(r.after, o(&[("guest_on", Value::Null)]));
    // A GVD read that fails gives null.
    let t = super::tests_exec::t();
    t.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.lock = LockState::Unlocked;
    });
    let r = t.run("remote-start", "{}").await;
    assert_eq!(r.before, o(&[("drive_enabled", Value::Null)]));

    // wake: awake → already, nothing sent; asleep → one send, woke.
    let t = super::tests_exec::t();
    let r = t.run("wake", "{}").await;
    assert_eq!((sc(&r), r.attempts, r.woke), ((ResStatus::Done, "already"), 0, false));
    assert_eq!(r.after, Obj::new());
    let t = super::tests_exec::t();
    t.car.set(|s| s.sleep = Sleep::Asleep);
    let r = t.run("wake", "{}").await;
    assert_eq!((sc(&r), r.attempts, r.woke), ((ResStatus::Done, "ok"), 1, true));
    assert_eq!(r.before, o(&[("asleep", Value::Bool(true))]));
    assert_eq!(r.after, o(&[("asleep", Value::Bool(false))]));
    let t = super::tests_exec::t();
    t.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.wakes_after_ms = None;
    });
    let r = t.run_job(&t.job("wake", "{}", 40_000)).await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Failed, "wake_failed"), 1));

    // No lease: ble_down; no BLE key: no_session.
    let t = super::tests_exec::t();
    t.car.set(|s| s.lease_fail = true);
    assert_eq!(sc(&t.run("lock", "{}").await), (ResStatus::Failed, "ble_down"));
    let t = super::tests_exec::t();
    t.env.car.lock().unwrap().ble = sentryusb_carlink::payload::BleState::NoKey;
    assert_eq!(sc(&t.run("lock", "{}").await), (ResStatus::Failed, "no_session"));

    // The health gate's refusal names its reason; without one, the plain text.
    use sentryusb_carlink::payload::{BleState, BleWhy};
    let mut seen = std::collections::BTreeSet::new();
    for why in BleWhy::ALL.into_iter().map(Some).chain([None]) {
        let t = super::tests_exec::t();
        {
            let mut c = t.env.car.lock().unwrap();
            (c.ble, c.ble_why) = (BleState::Error, why);
        }
        let r = t.run("lock", "{}").await;
        assert_eq!(sc(&r), (ResStatus::Failed, "ble_down"));
        let msg = r.msg.clone().unwrap();
        assert_eq!(msg == "Bluetooth on the Pi is not working", why.is_none(), "{msg}");
        assert!(seen.insert(msg));
    }
}

#[tokio::test(start_paused = true)]
async fn each_verb_sends_its_command() {
    let pin = || Pin4::new("1234").unwrap();
    let cases: Vec<(&str, &str, CarCmd)> = vec![
        ("lock", "{}", CarCmd::Lock),
        ("unlock", "{}", CarCmd::Unlock),
        ("auto-secure", "{}", CarCmd::AutoSecure),
        ("remote-start", "{}", CarCmd::RemoteDrive),
        ("frunk-open", "{}", CarCmd::Closure { part: ClosurePart::Frunk, mv: ClosureMove::Open }),
        ("trunk-open", "{}", CarCmd::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Open }),
        ("trunk-close", "{}", CarCmd::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Close }),
        ("trunk-stop", "{}", CarCmd::Closure { part: ClosurePart::Trunk, mv: ClosureMove::Stop }),
        ("tonneau", r#"{"action":"stop"}"#, CarCmd::Closure { part: ClosurePart::Tonneau, mv: ClosureMove::Stop }),
        // E.3 v1.2 door names, OPEN/CLOSE only.
        ("door-open", r#"{"door":"driver_front"}"#, CarCmd::Closure { part: ClosurePart::DriverFrontDoor, mv: ClosureMove::Open }),
        ("door-open", r#"{"door":"passenger_rear"}"#, CarCmd::Closure { part: ClosurePart::PassengerRearDoor, mv: ClosureMove::Open }),
        ("door-close", r#"{"door":"passenger_front"}"#, CarCmd::Closure { part: ClosurePart::PassengerFrontDoor, mv: ClosureMove::Close }),
        ("door-close", r#"{"door":"driver_rear"}"#, CarCmd::Closure { part: ClosurePart::DriverRearDoor, mv: ClosureMove::Close }),
        ("charge-port-open", "{}", CarCmd::ChargePortOpen),
        ("charge-port-close", "{}", CarCmd::ChargePortClose),
        ("charge-start", "{}", CarCmd::ChargeStart),
        ("charge-stop", "{}", CarCmd::ChargeStop),
        ("set-charge-limit", r#"{"pct":90}"#, CarCmd::SetChargeLimit { pct: 90 }),
        ("set-charging-amps", r#"{"amps":24}"#, CarCmd::SetChargingAmps { amps: 24 }),
        ("climate-off", "{}", CarCmd::Climate { on: false }),
        ("climate-set-temp", r#"{"driver_dc":215}"#, CarCmd::ClimateTemp { driver_dc: 215, passenger_dc: 215 }),
        ("defrost-max", r#"{"on":true}"#, CarCmd::DefrostMax { on: true }),
        ("battery-precondition", r#"{"on":true}"#, CarCmd::BatteryPrecondition { on: true }),
        ("seat-heater", r#"{"seat":"3l","level":2}"#, CarCmd::SeatHeater { seat: HeatSeat::ThirdLeft, level: 2 }),
        ("seat-cooler", r#"{"seat":"fr","level":1}"#, CarCmd::SeatCooler { seat: FrontSeat::FrontRight, level: 1 }),
        ("auto-seat-climate", r#"{"seat":"fl","on":true}"#, CarCmd::AutoSeatClimate { seat: FrontSeat::FrontLeft, on: true }),
        ("steering-heater", r#"{"on":false}"#, CarCmd::SteeringHeater { on: false }),
        ("climate-keeper", r#"{"mode":"camp"}"#, CarCmd::ClimateKeeper { mode: KeeperMode::Camp }),
        ("bioweapon-mode", r#"{"on":true}"#, CarCmd::Bioweapon { on: true }),
        ("cabin-overheat", r#"{"on":true,"fan_only":true}"#, CarCmd::CabinOverheat { on: true, fan_only: true }),
        ("cop-temp", r#"{"level":"high"}"#, CarCmd::CopTemp { level: CopLevel::High }),
        ("windows-vent", "{}", CarCmd::Windows { mv: WindowMove::Vent }),
        ("windows-close", "{}", CarCmd::Windows { mv: WindowMove::Close }),
        ("sunroof", r#"{"action":"close"}"#, CarCmd::Sunroof { mv: SunroofMove::Close }),
        ("sentry-on", "{}", CarCmd::Sentry { on: true }),
        ("sentry-off", "{}", CarCmd::Sentry { on: false }),
        ("honk", "{}", CarCmd::Honk),
        ("flash", "{}", CarCmd::Flash),
        ("media-toggle", "{}", CarCmd::MediaToggle),
        ("media-fav-prev", "{}", CarCmd::MediaFavPrev),
        ("volume", r#"{"abs_x10":45}"#, CarCmd::VolumeAbs { x10: 45 }),
        ("volume", r#"{"delta":-1}"#, CarCmd::VolumeDelta { delta: -1 }),
        ("guest-mode", r#"{"on":false}"#, CarCmd::GuestMode { on: false }),
        ("keep-accessory", r#"{"on":true}"#, CarCmd::KeepAccessory { on: true }),
        ("low-power-mode", r#"{"on":true}"#, CarCmd::LowPower { on: true }),
        ("speed-limit-set", r#"{"mph":65}"#, CarCmd::SpeedLimitSet { mph: 65 }),
        ("speed-limit-activate", r#"{"pin":"1234"}"#, CarCmd::SpeedLimit { activate: true, pin: pin() }),
        ("speed-limit-deactivate", r#"{"pin":"1234"}"#, CarCmd::SpeedLimit { activate: false, pin: pin() }),
        ("speed-limit-clear-pin", r#"{"pin":"1234"}"#, CarCmd::SpeedLimitClearPin { pin: pin() }),
        ("valet-mode", r#"{"on":false}"#, CarCmd::Valet { on: false, pin: None }),
        ("valet-mode", r#"{"on":true,"pin":"1234"}"#, CarCmd::Valet { on: true, pin: Some(pin()) }),
        ("valet-reset-pin", "{}", CarCmd::ValetResetPin),
        ("pin-to-drive", r#"{"on":true,"pin":"1234"}"#, CarCmd::PinToDrive { on: true, pin: pin() }),
        ("pin-to-drive-reset", "{}", CarCmd::PinToDriveReset),
        ("sw-update-schedule", r#"{"offset_s":3600}"#, CarCmd::SwUpdateSchedule { offset_s: 3600 }),
        ("sw-update-cancel", "{}", CarCmd::SwUpdateCancel),
        ("set-vehicle-name", r#"{"name":"Red"}"#, CarCmd::SetVehicleName { name: VehicleName("Red".into()) }),
    ];
    for (verb, args, want) in cases {
        let t = t();
        if verb != "remote-start" {
            t.car.set(|s| s.lock = LockState::Unlocked);
        }
        if verb == "charge-port-open" {
            t.car.set(|s| s.charge.charging_state = Some(ChargingState::Disconnected));
        }
        let r = t.run(verb, args).await;
        assert_eq!(r.status, ResStatus::Done, "{verb} {args}: {r:?}");
        let sends = t.car.sends();
        assert_eq!(sends.len(), 1, "{verb}");
        assert_eq!(sends[0].cmd.as_ref(), Some(&want), "{verb} {args}");
        let Lookup::Row(row) = lookup(verb) else { panic!() };
        assert_eq!(r.before.keys().collect::<Vec<_>>(), row.state_keys.to_vec(), "{verb}: before keys");
        assert_eq!(r.after.keys().collect::<Vec<_>>(), row.state_keys.to_vec(), "{verb}: after keys");
    }
    let k = pub65(8);
    let t = t();
    t.car.set(|s| s.whitelist = vec![WhitelistEntry { pub65: k.clone(), role: 3, slot: 1 }]);
    let r = t.run("key-remove", &format!(r#"{{"pub":"{}"}}"#, b64url_encode(&k))).await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
    assert_eq!(t.car.sends()[0].cmd, Some(CarCmd::KeyRemove { pub65: Pub65::new(&k).unwrap() }));
}

#[tokio::test(start_paused = true)]
async fn charge_port_open_needs_a_disconnected_cable() {
    // E.3 cable check, answer Q71: the same car message releases a plugged-in
    // cable, so anything but `Disconnected` refuses with nothing sent.
    for (st, fail, want_msg) in [
        (Some(ChargingState::Charging), 0, "a charge cable is plugged in; use Release cable"),
        (Some(ChargingState::Complete), 0, "a charge cable is plugged in; use Release cable"),
        (Some(ChargingState::Unknown), 0, "the car does not know whether a charge cable is plugged in"),
        (None, 0, "the charge state could not be read"),
        (Some(ChargingState::Disconnected), 1, "the charge state could not be read"),
    ] {
        let t = t();
        t.car.set(|s| {
            s.charge.charging_state = st;
            s.read_fail = fail;
        });
        let r = t.run("charge-port-open", "{}").await;
        assert_eq!((sc(&r), r.msg.as_deref()), ((ResStatus::Refused, "precondition"), Some(want_msg)), "{st:?}");
        assert!(t.car.sends().is_empty(), "{st:?}");
        assert_eq!(r.attempts, 0);
    }
    let t = t();
    t.car.set(|s| s.charge.charging_state = Some(ChargingState::Disconnected));
    assert_eq!(sc(&t.run("charge-port-open", "{}").await), (ResStatus::Done, "ok"));
    // charge-cable-unlatch: only a plugged-in state.
    let t = super::tests_exec::t();
    t.car.set(|s| s.charge.charging_state = None);
    assert_eq!(sc(&t.run("charge-cable-unlatch", "{}").await), (ResStatus::Refused, "precondition"));
    assert!(t.car.sends().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_powered_motion_with_no_usable_answer_is_never_resent() {
    // I.5, answer Q66: every powered motion is `once`.
    for (verb, args) in [
        ("trunk-open", "{}"),
        ("trunk-close", "{}"),
        ("door-close", r#"{"door":"driver_front"}"#),
        ("tonneau", r#"{"action":"open"}"#),
        ("sunroof", r#"{"action":"close"}"#),
        ("windows-close", "{}"),
        ("charge-port-close", "{}"),
    ] {
        let t = t();
        t.car.outcomes([SendOutcome::Unknown { why: UnknownWhy::Unreadable, msg: "fault 2: MESSAGEFAULT_ERROR_TIMEOUT".into() }]);
        let r = t.run(verb, args).await;
        assert_eq!((sc(&r), r.attempts), ((ResStatus::Failed, "ble_error"), 1), "{verb}");
        assert_eq!(r.msg.as_deref(), Some("no usable reply from the car; it may have happened"));
        assert_eq!(t.car.sends().len(), 1, "{verb} resent");
    }
    // A stop and a latch release are `safe`: resent.
    for (verb, args) in [("trunk-stop", "{}"), ("frunk-open", "{}")] {
        let t = t();
        t.car.outcomes([SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no reply".into() }]);
        let r = t.run(verb, args).await;
        assert_eq!((sc(&r), r.attempts), ((ResStatus::Done, "ok"), 2), "{verb}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_cancel_after_a_send_with_no_answer_is_failed() {
    // I.5, answer Q68: the last frame got no usable answer, so it may have
    // run: `failed`, not `cancelled`.
    let t = t();
    t.car.outcomes([SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no reply".into() }]);
    let c = Arc::clone(&t.cancel);
    *t.car.0.on_send.lock().unwrap() = Some(Box::new(move |_| c.set()));
    let r = t.run("climate-on", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Failed, "timeout"), 1));
    assert_eq!(r.msg.as_deref(), Some("cancelled after a send with no reply; it may have happened"));
    assert_eq!(t.car.sends().len(), 1);
    // After a "not run" answer the code is `cancelled`, but the first send
    // may still have run, and the final says so.
    let t = super::tests_exec::t();
    t.car.outcomes([
        SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no reply".into() },
        SendOutcome::NotExecuted("BUSY".into()),
    ]);
    let n = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let c = Arc::clone(&t.cancel);
    let n2 = Arc::clone(&n);
    *t.car.0.on_send.lock().unwrap() = Some(Box::new(move |_| {
        if n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            c.set();
        }
    }));
    let r = t.run("climate-on", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Cancelled, "cancelled"), 2));
    assert_eq!(r.msg.as_deref(), Some("cancelled after a send with no reply; it may have happened"));
}

#[tokio::test(start_paused = true)]
async fn a_once_verb_cancelled_after_a_send_with_no_answer_says_so() {
    const CANCELLED: &str = "cancelled after a send with no reply; it may have happened";
    for (verb, args) in [("trunk-open", "{}"), ("trunk-close", "{}"), ("tonneau", r#"{"action":"open"}"#)] {
        for (why, code) in [(UnknownWhy::Timeout, "timeout"), (UnknownWhy::Transport, "ble_error")] {
            for cancelled in [true, false] {
                let t = t();
                t.car.outcomes([SendOutcome::Unknown { why, msg: "no reply".into() }]);
                let c = Arc::clone(&t.cancel);
                if cancelled {
                    *t.car.0.on_send.lock().unwrap() = Some(Box::new(move |_| c.set()));
                }
                let r = t.run(verb, args).await;
                assert_eq!((sc(&r), r.attempts), ((ResStatus::Failed, code), 1), "{verb}");
                assert_eq!(r.msg.as_deref(), Some(if cancelled { CANCELLED } else { MAYBE }), "{verb}");
                assert!(r.may_have_run);
                assert_eq!(t.car.sends().len(), 1, "{verb} resent");
            }
        }
    }
}

fn no_reply() -> SendOutcome {
    SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no reply".into() }
}

const MAYBE: &str = "no usable reply from the car; it may have happened";
const MAYBE_TAIL: &str = "; a send got no usable reply; it may have happened";

#[tokio::test(start_paused = true)]
async fn the_last_try_after_a_send_with_no_answer_says_it_may_have_happened() {
    let busy = || SendOutcome::NotExecuted("BUSY".into());
    let connect = || SendOutcome::NotSent(NotSent::Connect("no link".into()));
    let handshake = || SendOutcome::NotSent(NotSent::Handshake("no session".into()));
    let guard = || SendOutcome::NotSent(NotSent::Guard);
    for (outcomes, code, cause, attempts) in [
        (vec![no_reply(), no_reply(), no_reply()], "timeout", "no reply", 3),
        (vec![busy(), busy(), no_reply()], "timeout", "no reply", 3),
        // A later try that was not run or not sent does not clear the first.
        (vec![no_reply(), busy(), busy()], "ble_error", "BUSY", 3),
        (vec![no_reply(), connect(), connect()], "ble_down", "no link", 1),
        (vec![no_reply(), busy(), handshake()], "no_session", "no session", 2),
        (vec![no_reply(), guard(), guard(), guard()], "ble_error", "the car could not be reached in time", 1),
    ] {
        let t = t();
        t.car.outcomes(outcomes);
        let r = t.run("climate-on", "{}").await;
        assert_eq!((sc(&r), r.attempts), ((ResStatus::Failed, code), attempts), "{cause}");
        assert_eq!(r.msg, Some(format!("{cause}{MAYBE_TAIL}")));
        assert!(r.may_have_run);
    }
    // With no such send the words stay away.
    for (outcomes, cause) in [(vec![busy(), busy(), busy()], "BUSY"), (vec![connect(), connect(), connect()], "no link")] {
        let t = t();
        t.car.outcomes(outcomes);
        assert_eq!(t.run("climate-on", "{}").await.msg.as_deref(), Some(cause));
    }
    // And from a `done`.
    let t = t();
    t.car.outcomes([no_reply()]);
    let r = t.run("climate-on", "{}").await;
    assert_eq!((r.status, r.attempts, r.msg), (ResStatus::Done, 2, None));
}

#[tokio::test(start_paused = true)]
async fn expired_after_a_send_with_no_answer_says_it_may_have_happened() {
    for outcomes in [vec![no_reply(), no_reply(), no_reply()], vec![no_reply(), SendOutcome::NotExecuted("BUSY".into())]] {
        let t = t();
        t.car.outcomes(outcomes);
        let job = t.job("lock", "{}", 5_500);
        let r = t.run_job(&job).await;
        assert_eq!((sc(&r), r.attempts), ((ResStatus::Expired, "expired"), 2));
        assert_eq!(r.msg.as_deref(), Some(MAYBE));
    }
    let t = t();
    t.car.outcomes((0..3).map(|_| SendOutcome::NotExecuted("BUSY".into())));
    let job = t.job("lock", "{}", 5_500);
    let r = t.run_job(&job).await;
    assert_eq!((sc(&r), r.msg.as_deref()), ((ResStatus::Expired, "expired"), None));
}

#[tokio::test(start_paused = true)]
async fn a_refusal_after_a_send_with_no_answer_says_it_may_have_happened() {
    // The Park gate on the retry.
    for (moves, code) in [(true, "not_in_park"), (false, "gear_unknown")] {
        let t = t();
        t.car.outcomes([no_reply()]);
        *t.car.0.on_send.lock().unwrap() = Some(Box::new(move |s| if moves { s.shift = Some(ShiftFull::D) } else { s.drive_fail = 2 }));
        let r = t.run("climate-on", "{}").await;
        assert_eq!((sc(&r), r.attempts), ((ResStatus::Refused, code), 1));
        assert_eq!(r.msg.as_deref(), Some(MAYBE));
    }
    // The car's own refusal: its words stay, within 200 characters.
    for (said, kept) in [("vehicle is moving".to_string(), 17), ("\u{e9}".repeat(300), 200 - MAYBE_TAIL.len())] {
        let t = t();
        t.car.outcomes([no_reply(), SendOutcome::Replied(CarReply::Refused(said.clone()))]);
        let r = t.run("climate-on", "{}").await;
        assert_eq!((sc(&r), r.attempts), ((ResStatus::Refused, "car_refused"), 2));
        let msg = r.msg.unwrap();
        assert_eq!(msg, format!("{}{MAYBE_TAIL}", said.chars().take(kept).collect::<String>()));
        assert!(msg.chars().count() <= 200);
    }
}

/// I.5 for the `wake` verb's one frame: every end that is not `done` after a
/// wake with no usable answer says that it may have happened; a cancel after
/// one the car answered OK is `done`.
#[tokio::test(start_paused = true)]
async fn a_wake_with_no_answer_says_it_may_have_happened() {
    const CANCELLED: &str = "cancelled after a send with no reply; it may have happened";
    let lost = || SendOutcome::Unknown { why: UnknownWhy::Transport, msg: "link lost".into() };
    let busy = || SendOutcome::NotExecuted("BUSY".into());
    let ok = || SendOutcome::Replied(CarReply::Ok);
    let woken = "the car did not wake up";
    for (outcome, ends, status, code, msg) in [
        (no_reply(), "cancel", ResStatus::Failed, "timeout", Some(CANCELLED.to_string())),
        (lost(), "cancel", ResStatus::Failed, "ble_error", Some(CANCELLED.to_string())),
        (SendOutcome::WaitingForTap, "cancel", ResStatus::Failed, "ble_error", Some(CANCELLED.to_string())),
        (ok(), "cancel", ResStatus::Done, "ok", None),
        (busy(), "cancel", ResStatus::Cancelled, "cancelled", None),
        (no_reply(), "asleep", ResStatus::Failed, "wake_failed", Some(format!("{woken}{MAYBE_TAIL}"))),
        (ok(), "asleep", ResStatus::Failed, "wake_failed", Some(woken.to_string())),
        (no_reply(), "deadline", ResStatus::Expired, "expired", Some(MAYBE.to_string())),
        (ok(), "deadline", ResStatus::Expired, "expired", None),
        (no_reply(), "wakes", ResStatus::Done, "ok", None),
    ] {
        let t = t();
        t.car.set(|s| {
            s.sleep = Sleep::Asleep;
            s.wakes_after_ms = (ends == "wakes").then_some(3000);
        });
        t.car.0.wake_outcomes.lock().unwrap().push_back(outcome.clone());
        if ends == "cancel" {
            let c = Arc::clone(&t.cancel);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(3000)).await;
                c.set();
            });
        }
        let r = t.run_job(&t.job("wake", "{}", if ends == "deadline" { 8_000 } else { 40_000 })).await;
        assert_eq!((sc(&r), r.msg.clone(), r.attempts), ((status, code), msg, 1), "{outcome:?} {ends}");
    }
}

/// The lease breaks while the `wake` verb's frame is out: the same as a wake
/// with no usable answer (counted, its code, looked at again).
#[tokio::test(start_paused = true)]
async fn a_wake_whose_helper_breaks_is_a_send_with_no_answer() {
    const CANCELLED: &str = "cancelled after a send with no reply; it may have happened";
    use super::port::PortError;
    let woken = || Some(format!("the car did not wake up{MAYBE_TAIL}"));
    for (broke, code) in [(PortError::OpTimeout, "timeout"), (PortError::Io("the helper ended".into()), "ble_error")] {
        for (ends, want) in [
            ("cancel", (ResStatus::Failed, code, Some(CANCELLED.to_string()))),
            ("asleep", (ResStatus::Failed, "wake_failed", woken())),
            ("wakes", (ResStatus::Done, "ok", None)),
        ] {
            let t = t();
            t.car.set(|s| {
                s.sleep = Sleep::Asleep;
                s.wakes_after_ms = (ends == "wakes").then_some(3000);
            });
            *t.car.0.break_wake.lock().unwrap() = Some(broke.clone());
            if ends == "cancel" {
                let c = Arc::clone(&t.cancel);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(3000)).await;
                    c.set();
                });
            }
            let r = t.run_job(&t.job("wake", "{}", 40_000)).await;
            assert_eq!((sc(&r), r.msg.clone(), r.attempts), ((want.0, want.1), want.2, 1), "{broke:?} {ends}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_cancel_on_a_later_try_keeps_that_it_may_have_happened() {
    // The code is the last written send's, as before; the words always stay.
    for (later, want) in [
        (vec![SendOutcome::NotSent(NotSent::Cancelled)], (ResStatus::Failed, "timeout")),
        (vec![SendOutcome::NotExecuted("BUSY".into()), SendOutcome::NotSent(NotSent::Cancelled)], (ResStatus::Cancelled, "cancelled")),
    ] {
        let t = t();
        t.car.outcomes(std::iter::once(no_reply()).chain(later));
        let r = t.run("climate-on", "{}").await;
        assert_eq!(sc(&r), want);
        assert_eq!(r.msg.as_deref(), Some("cancelled after a send with no reply; it may have happened"));
    }
}

#[tokio::test(start_paused = true)]
async fn sentry_off_while_asleep_is_already_with_nothing_sent() {
    // E.1, E.3, answer Q34: wake `none_already_if_asleep`.
    let t = t();
    t.car.set(|s| s.sleep = Sleep::Asleep);
    let r = t.run("sentry-off", "{}").await;
    assert_eq!((sc(&r), r.attempts, r.woke), ((ResStatus::Done, "already"), 0, false));
    assert_eq!(r.before, o(&[("sentry_on", Value::Bool(false))]));
    assert_eq!(r.after, o(&[("sentry_on", Value::Bool(false))]));
    assert!(!t.car.ops().contains(&"wake") && t.car.sends().is_empty(), "{:?}", t.car.ops());
    // Awake: an infotainment send.
    let t = super::tests_exec::t();
    let r = t.run("sentry-off", "{}").await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Done, "ok"), 1));
}

#[tokio::test(start_paused = true)]
async fn a_wall_clock_step_does_not_make_a_stale_read_fresh() {
    // E.2, answer Q37: every gate time is monotonic. The wall clock steps
    // back 30 s between the gear read and the send; the slow reads still
    // force fresh ones (assert_rules checks each send on the monotonic clock).
    let t = t();
    *t.car.0.read_ms.lock().unwrap() = 1500;
    let env = t.env.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1700)).await;
        let wall = env.now.load(std::sync::atomic::Ordering::SeqCst);
        env.step_wall(wall - 30_000);
    });
    let job = t.job("climate-on", "{}", 60_000);
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
}

#[tokio::test(start_paused = true)]
async fn the_drive_read_must_start_after_accepted_was_published() {
    // E.2, answer Q37: GVD.Drive starts strictly after `accepted` was
    // published. The PUBLISH is written 450 ms late: no drive read starts
    // before it (the executor waits for the mark, never the hand-off time).
    let t = t();
    let mut job = t.job("climate-on", "{}", 20_000);
    job.accepted_sent = super::link::SentMark::new();
    let sent = Arc::clone(&job.accepted_sent);
    let env = t.env.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(450)).await;
        sent.mark(env.mono_ms());
    });
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Done, "ok"));
    let published = job.accepted_sent.get().unwrap();
    let send = t.car.sends()[0].written.unwrap();
    let drives: Vec<_> = t.car.events().into_iter().filter(|e| e.op == "drive").collect();
    assert!(!drives.is_empty() && drives.iter().all(|e| e.t0 > published), "{drives:?} vs {published}");
    assert!(drives.iter().any(|e| e.t0 > published && e.t1 <= send));
}

#[tokio::test(start_paused = true)]
async fn an_accepted_that_is_never_published_sends_nothing() {
    // E.2: with `accepted` still unpublished at the deadline, no drive read is
    // made and nothing is sent; the command expires.
    let t = t();
    let mut job = t.job("climate-on", "{}", 20_000);
    job.accepted_sent = super::link::SentMark::new();
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Expired, "expired"));
    assert!(t.car.sends().is_empty());
    assert!(!t.car.ops().contains(&"drive"), "{:?}", t.car.ops());
    assert_eq!(r.attempts, 0);
}

#[tokio::test(start_paused = true)]
async fn key_add_waits_for_the_key_card_tap() {
    // E.3 `key-add` (built, not in this build's `verbs`): the unsigned
    // key-card request, then the whitelist every 5 s until the deadline.
    let k = pub65(11);
    let args = format!(r#"{{"pub":"{}","role":"driver","form":"cloud_key"}}"#, b64url_encode(&k));
    // Tapped after ~12 s with the asked role: done/ok.
    let t = t();
    t.car.outcomes([SendOutcome::WaitingForTap]);
    let kk = k.clone();
    let car = t.car.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(12_000)).await;
        car.set(|s| s.whitelist.push(WhitelistEntry { pub65: kk, role: 3, slot: 4 }));
    });
    let r = t.run_job(&t.job("key-add", &args, 60_000)).await;
    assert_eq!((sc(&r), r.attempts), ((ResStatus::Done, "ok"), 1));
    assert_eq!(t.car.sends().len(), 1, "one request, never resent");
    assert!(matches!(t.car.sends()[0].cmd, Some(CarCmd::KeyAdd { .. })));
    let polls = t.car.ops().iter().filter(|o| **o == "whitelist").count();
    assert!((2..=4).contains(&polls), "{polls}");
    // Another role: failed/internal.
    let t = super::tests_exec::t();
    t.car.outcomes([SendOutcome::WaitingForTap]);
    t.car.set(|s| s.whitelist.push(WhitelistEntry { pub65: k.clone(), role: 5, slot: 4 }));
    let r = t.run_job(&t.job("key-add", &args, 60_000)).await;
    assert_eq!(sc(&r), (ResStatus::Failed, "internal"));
    assert!(r.msg.as_deref().is_some_and(|m| m.contains("VEHICLE_MONITOR")), "{:?}", r.msg);
    // Never tapped: failed/timeout at the deadline.
    let t = super::tests_exec::t();
    t.car.outcomes([SendOutcome::WaitingForTap]);
    let job = t.job("key-add", &args, 30_000);
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Failed, "timeout"));
    assert!(t.env.now_ms() <= job.deadline_ms);
    // The car refuses the request: car_refused.
    let t = super::tests_exec::t();
    t.car.outcomes([SendOutcome::Replied(CarReply::Refused("no".into()))]);
    assert_eq!(sc(&t.run_job(&t.job("key-add", &args, 30_000)).await), (ResStatus::Refused, "car_refused"));
}

#[test]
fn the_registry_resend_class_matches_the_commands_own() {
    // B1: for every shared `args` case the planner accepts, the command's own
    // class is never `safe` where the registry says `once`.
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../carlink/vectors/registry.json");
    let file: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut checked = 0;
    for c in file["cases"].as_array().unwrap() {
        if c["op"] != "args" || c["out"]["result"] != "ok" {
            continue;
        }
        let verb = c["in"]["verb"].as_str().unwrap();
        let Lookup::Row(row) = lookup(verb) else { continue };
        let args = obj(&c["in"]["args"].to_string());
        let Ok(r) = row.resolve(&args) else { continue };
        let Ok(plan) = super::verbs::plan(&r, &args) else { continue };
        let super::verbs::CmdPlan::Ready(cmd) = plan.cmd else { continue };
        let want = c["out"]["resend"].as_str().unwrap();
        assert_eq!(r.resend.as_str(), want, "{verb} {}", c["in"]["args"]);
        assert_eq!(cmd.repeat() == sentryusb_tesla_ble::carlink::cmd::Repeat::Once, want == "once", "{verb} {}", c["in"]["args"]);
        checked += 1;
    }
    assert!(checked > 50, "{checked}");
}

// ------------------------------------------------------------------ the service

struct Rig {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    flag: std::path::PathBuf,
    svc: &'static Service,
    env: Arc<FakeEnv>,
    car: SimCar,
    n: u64,
    pi: PublicKey,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ctl");
    let flag = dir.path().join("keep_awake_sentry_hold");
    let env = Arc::new(FakeEnv::new(T0));
    env.follow_tokio();
    let car = SimCar::new(env.clone());
    let svc = Service::for_tests_with(&root, env.clone(), Arc::new(car.clone()), Some(flag.clone()));
    let v = svc.pair(pair_req(&sm_key())).unwrap();
    let pi = PublicKey::parse_text(&v.paired.unwrap().pi_key, KeyRole::Pi).unwrap();
    let groups = sentryusb_carlink::registry::Group::SWITCHABLE.iter().map(|g| (g.as_str().to_string(), true)).collect();
    svc.set_settings_now(SettingsUpdate { master_on: Some(true), groups: Some(groups), ..Default::default() }).unwrap();
    Rig { _dir: dir, root, flag, svc, env, car, n: 0, pi }
}

impl Rig {
    fn send(&mut self, verb: &'static str, args: &str, tier: u64) -> Ulid {
        self.n += 1;
        let r = req(self.n, self.n, verb, obj(args), tier);
        HostRef(self.svc).handle_req(seal_req(&r, &sm_key(), self.env.now_ms())).unwrap();
        r.id
    }

    async fn settle(&self) {
        for _ in 0..2000 {
            if !self.svc.is_running() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the command did not finish");
    }

    async fn watches_end(&self) {
        for _ in 0..20_000 {
            if self.svc.watch_count() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the watch did not end");
    }

    /// Every res the service queued for `id`, in order.
    fn res(&self, id: Ulid) -> Vec<Res> {
        self.svc
            .outbox()
            .snapshot()
            .iter()
            .filter(|m| m.t == sentryusb_carlink::envelope::Topic::Res)
            .map(|m| open_res(&m.bytes, &self.pi))
            .filter(|r| r.id == id)
            .collect()
    }

    fn fin(&self, id: Ulid) -> Res {
        self.res(id).into_iter().find(|r| r.fin.is_some()).unwrap_or_else(|| panic!("no final for {id:?}"))
    }

    fn log_kinds(&self) -> Vec<LogEntry> {
        let p = self.svc.log_page(None, 200).unwrap();
        p.entries.iter().map(|l| LogEntry::from_line(l.line.as_bytes()).unwrap()).collect()
    }

    fn relocks(&self) -> Vec<(Ulid, ResStatus, String)> {
        self.log_kinds()
            .into_iter()
            .filter_map(|e| match e.kind {
                LogKind::Relock { id, status, code, .. } => Some((id, status, code)),
                _ => None,
            })
            .collect()
    }

    fn hold(&self) -> bool {
        self.root.join("sentry-hold").exists()
    }
}

#[tokio::test(start_paused = true)]
async fn a_car_verb_is_accepted_then_finished_with_the_d6_fields() {
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = r.send("lock", "{}", 0);
    r.settle().await;
    let res = r.res(id);
    assert_eq!(res[0].status, ResStatus::Accepted);
    let f = r.fin(id);
    assert_eq!((f.status, f.code.as_str()), (ResStatus::Done, "ok"));
    let fin = f.fin.unwrap();
    assert_eq!(fin.attempts, 1);
    assert!(!fin.woke);
    assert_eq!(fin.before, o(&[("locked", Value::Bool(false))]));
    assert_eq!(fin.after, o(&[("locked", Value::Bool(true))]));
    assert!(fin.took_ms > 0);
    let st = r.svc.view();
    assert!(st.busy.is_none());
}

#[tokio::test(start_paused = true)]
async fn one_car_verb_at_a_time() {
    let mut r = rig();
    *r.car.0.read_ms.lock().unwrap() = 1500;
    let first = r.send("climate-on", "{}", 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(r.svc.view().busy.is_some_and(|b| b.verb == "climate-on"));
    let second = r.send("lock", "{}", 0);
    let f = r.fin(second);
    assert_eq!((f.status, f.code.as_str()), (ResStatus::Refused, "busy"));
    let ping = r.send("ping", "{}", 0);
    assert_eq!(r.fin(ping).status, ResStatus::Done, "ping answers while busy");
    r.settle().await;
    assert_eq!(r.fin(first).status, ResStatus::Done);
    assert_fresh_reads(&r.car);
}

#[tokio::test(start_paused = true)]
async fn cancel_and_master_off_stop_the_running_command() {
    let mut r = rig();
    r.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.wakes_after_ms = Some(15_000);
    });
    let id = r.send("climate-on", "{}", 0);
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
    assert_eq!(r.fin(c).status, ResStatus::Done);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Cancelled);
    assert!(r.car.sends().is_empty());
    assert!(r.log_kinds().iter().any(|e| matches!(&e.kind, LogKind::Kill { ids, .. } if ids == &vec![id])));

    let id = r.send("climate-on", "{}", 0);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    r.svc.set_settings_now(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Cancelled);
}

#[test]
fn a_restart_mid_command_gives_the_restart_answer() {
    let mut pi = super::tests::Pi::paired();
    pi.master(true);
    let u = SettingsUpdate { groups: Some([("security".to_string(), true)].into()), ..Default::default() };
    pi.core.set_settings(&u, &*pi.env).unwrap();
    let r1 = req(5, 5, "lock", Obj::new(), 0);
    let outs = pi.handle(&seal_req(&r1, &sm_key(), T0));
    assert!(outs.iter().any(|o| matches!(o, Out::Run(_))), "{outs:?}");
    // The executor never finishes (the process died).
    let pk = pi.pi_pub();
    let mut pi = pi.reopen();
    let outs = pi.core.status(&*pi.env).unwrap();
    let _ = outs;
    let r = pi.core.cmd_log().lines().unwrap();
    let last = LogEntry::from_line(r.last().unwrap()).unwrap();
    match last.kind {
        LogKind::Cmd { id, status, code, .. } => {
            assert_eq!((id, status, code.as_str()), (r1.id, ResStatus::Failed, "internal"));
        }
        k => panic!("{k:?}"),
    }
    let _ = pk;
}

#[tokio::test(start_paused = true)]
async fn auto_relock_locks_when_no_door_opens_without_the_gate() {
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = r.send("unlock", "{}", 2);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Done);
    assert_eq!(r.svc.watch_count(), 1);
    // The gate would refuse now (gear absent, moving): the relock sends anyway.
    r.car.set(|s| {
        s.shift = None;
        s.speed = Some(5.0);
    });
    let t0 = r.env.mono_ms();
    r.watches_end().await;
    let locks: Vec<_> = r.car.sends().into_iter().filter(|e| e.cmd == Some(CarCmd::Lock)).collect();
    assert_eq!(locks.len(), 1);
    let at = locks[0].written.unwrap() - t0;
    assert!((59_000..=62_000).contains(&at), "locked {at} ms after the unlock");
    assert_eq!(r.relocks(), vec![(id, ResStatus::Done, "ok".to_string())]);
    assert_eq!(r.car.state().lock, LockState::Locked);
    assert_fresh_reads(&r.car);
}

#[tokio::test(start_paused = true)]
async fn auto_relock_ends_without_a_send() {
    type Setup = Box<dyn Fn(&mut Rig)>;
    let cases: Vec<(&str, Setup)> = vec![
        ("door opens", Box::new(|r: &mut Rig| r.car.set(|s| s.closures.front_driver_door = ClosureState::Open))),
        ("user present", Box::new(|r: &mut Rig| r.car.set(|s| s.user_present = Some(true)))),
        ("drive D", Box::new(|r: &mut Rig| r.car.set(|s| s.shift = Some(ShiftFull::R)))),
        ("gate file N", Box::new(|r: &mut Rig| r.car.gate_file(Some(Gear::N), 2000))),
        ("locked by someone", Box::new(|r: &mut Rig| r.car.set(|s| s.lock = LockState::Locked))),
        ("a lock accepted", Box::new(|r: &mut Rig| {
            r.send("lock", "{}", 0);
        })),
    ];
    for (name, setup) in cases {
        let mut r = rig();
        r.car.set(|s| s.lock = LockState::Unlocked);
        r.send("unlock", "{}", 2);
        r.settle().await;
        tokio::time::sleep(Duration::from_millis(20_000)).await;
        setup(&mut r);
        r.settle().await;
        r.watches_end().await;
        assert!(r.relocks().is_empty(), "{name}: {:?}", r.relocks());
        let watch_locks = r.car.sends().into_iter().filter(|e| e.cmd == Some(CarCmd::Lock)).count();
        let expect = usize::from(name == "a lock accepted");
        assert_eq!(watch_locks, expect, "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn auto_relock_window_failed_final_read_and_refusal() {
    for secs in [30u32, 300] {
        let mut r = rig();
        r.svc.set_settings_now(SettingsUpdate { relock_s: Some(secs), ..Default::default() }).unwrap();
        r.car.set(|s| s.lock = LockState::Unlocked);
        r.send("unlock", "{}", 2);
        r.settle().await;
        let t0 = r.env.mono_ms();
        r.watches_end().await;
        let at = r.car.sends().last().unwrap().written.unwrap() - t0;
        assert!(at >= u64::from(secs) * 1000 && at <= u64::from(secs) * 1000 + 2000, "{secs}: {at}");
    }
    assert!(rig().svc.set_settings_now(SettingsUpdate { relock_s: Some(29), ..Default::default() }).is_err());
    assert!(rig().svc.set_settings_now(SettingsUpdate { relock_s: Some(301), ..Default::default() }).is_err());

    // The final BCS fails: the lock still goes.
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    r.send("unlock", "{}", 2);
    r.settle().await;
    tokio::time::sleep(Duration::from_millis(57_000)).await;
    r.car.set(|s| s.bcs_fail = 10);
    r.watches_end().await;
    assert_eq!(r.relocks().len(), 1);
    assert_eq!(r.relocks()[0].1, ResStatus::Done);

    // A refused relock is logged failed/car_refused (D.8: done or failed).
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    r.send("unlock", "{}", 2);
    r.settle().await;
    r.car.outcomes([SendOutcome::Replied(CarReply::Refused("no".into()))]);
    r.watches_end().await;
    assert_eq!(r.relocks()[0].1, ResStatus::Failed);
    assert_eq!(r.relocks()[0].2, "car_refused");
    assert_eq!(*r.svc.told.lock().unwrap(),
        ["The Pi could not lock the car again after an unlock from Sentry Mate (the car refused). Check that it is locked."]);

    // The car's "already locked" is done/already (I.6).
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    r.send("unlock", "{}", 2);
    r.settle().await;
    r.car.outcomes([SendOutcome::Replied(CarReply::Already("already locked".into()))]);
    r.watches_end().await;
    assert_eq!(r.relocks().len(), 1);
    assert_eq!((r.relocks()[0].1, r.relocks()[0].2.as_str()), (ResStatus::Done, "already"));
}

/// The `relock` entries with their `dropped` reason and attempts.
fn dropped_relocks(r: &Rig) -> Vec<(Ulid, String, String, u64)> {
    r.log_kinds()
        .into_iter()
        .filter_map(|e| match e.kind {
            LogKind::Relock { id, status, code, attempts, dropped: Some(d), .. } => {
                assert_eq!(status, ResStatus::Failed);
                Some((id, code, d.as_str().to_string(), attempts))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_cancel_never_ends_a_relock_watch() {
    // I.6, answer Q81: SM's kill switch sends `cancel {all:true}`; the car
    // must not be left unlocked.
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = r.send("unlock", "{}", 2);
    r.settle().await;
    tokio::time::sleep(Duration::from_millis(10_000)).await;
    let c = r.send("cancel", r#"{"all":true}"#, 0);
    assert_eq!(r.fin(c).status, ResStatus::Done);
    let c2 = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
    assert_eq!(r.fin(c2).status, ResStatus::Done);
    assert_eq!(r.svc.watch_count(), 1, "the watch runs on");
    // No kill entry names the watch.
    assert!(!r.log_kinds().iter().any(|e| matches!(&e.kind, LogKind::Kill { ids, .. } if ids.contains(&id))));
    r.watches_end().await;
    assert_eq!(r.relocks(), vec![(id, ResStatus::Done, "ok".to_string())]);
    assert_eq!(r.car.state().lock, LockState::Locked);
}

#[tokio::test(start_paused = true)]
async fn master_off_and_unpair_drop_the_watches_with_entries() {
    // Master off: kill master_off, then a relock entry dropped:"master_off",
    // no lock sent.
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = r.send("unlock", "{}", 2);
    r.settle().await;
    tokio::time::sleep(Duration::from_millis(10_000)).await;
    r.svc.set_settings_now(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
    r.watches_end().await;
    assert_eq!(dropped_relocks(&r), vec![(id, "internal".to_string(), "master_off".to_string(), 0)]);
    assert!(r.svc.told.lock().unwrap().is_empty(), "the page warned already");
    assert!(r.relocks().iter().all(|x| x.1 == ResStatus::Failed));
    let kinds: Vec<&'static str> = r.log_kinds().iter().rev().map(|e| e.kind.name()).collect();
    let k = kinds.iter().rposition(|k| *k == "kill").unwrap();
    assert_eq!(kinds[k + 1], "relock", "the relock entry right after the kill: {kinds:?}");
    assert_eq!(r.car.sends().iter().filter(|e| e.cmd == Some(CarCmd::Lock)).count(), 0);
    assert!(r.log_kinds().iter().all(|e| !matches!(&e.kind, LogKind::Kill { ids, .. } if ids.contains(&id))));
    assert!(super::sidefx::read_watch_record(&r.root, super::sidefx::WatchKind::Unlock).is_none());

    // Unpair after a lock try that got no answer: the last try's code, and the
    // relock entry before pair/unpaired.
    let mut r = rig();
    r.svc.set_settings_now(SettingsUpdate { relock_s: Some(30), ..Default::default() }).unwrap();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = r.send("unlock", "{}", 2);
    r.settle().await;
    r.car.outcomes((0..5).map(|_| SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no reply".into() }));
    tokio::time::sleep(Duration::from_millis(33_000)).await;
    r.svc.unpair().unwrap();
    r.watches_end().await;
    let d = dropped_relocks(&r);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!((d[0].0, d[0].1.as_str(), d[0].2.as_str()), (id, "timeout", "unpaired"));
    assert!(d[0].3 >= 1);
    let kinds: Vec<&'static str> = r.log_kinds().iter().rev().map(|e| e.kind.name()).collect();
    assert_eq!(&kinds[kinds.len() - 2..], &["relock", "pair"], "{kinds:?}");
}

#[tokio::test(start_paused = true)]
async fn remote_start_relocks_after_120_s_without_drive() {
    let mut r = rig();
    let id = r.send("remote-start", "{}", 2);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Done);
    r.car.set(|s| s.lock = LockState::Unlocked);
    let t0 = r.env.mono_ms();
    r.watches_end().await;
    let at = r.car.sends().last().unwrap().written.unwrap() - t0;
    assert!((119_000..=122_000).contains(&at), "{at}");
    assert_eq!(r.relocks(), vec![(id, ResStatus::Done, "ok".to_string())]);

    let mut r = rig();
    r.send("remote-start", "{}", 2);
    r.settle().await;
    tokio::time::sleep(Duration::from_millis(30_000)).await;
    r.car.set(|s| s.shift = Some(ShiftFull::D));
    r.watches_end().await;
    assert!(r.relocks().is_empty());
    assert_eq!(r.car.sends().len(), 1, "only the remote-start");
}

/// I.6: the fresh check before the lock after a remote start sends nothing
/// when a door, the trunk or the frunk is open.
#[tokio::test(start_paused = true)]
async fn remote_start_sends_no_lock_while_something_is_open() {
    type Change = fn(&mut super::sim::CarState);
    let opens: [(&str, Change); 7] = [
        ("driver door", |s| s.closures.front_driver_door = ClosureState::Open),
        ("passenger door", |s| s.closures.front_passenger_door = ClosureState::Ajar),
        ("rear driver door", |s| s.closures.rear_driver_door = ClosureState::Open),
        ("rear passenger door", |s| s.closures.rear_passenger_door = ClosureState::Open),
        ("trunk", |s| s.closures.trunk = ClosureState::Open),
        ("trunk closing", |s| s.closures.trunk = ClosureState::Closing),
        ("frunk", |s| s.closures.frunk = ClosureState::Open),
    ];
    async fn watching() -> (Rig, Ulid) {
        let mut r = rig();
        let id = r.send("remote-start", "{}", 2);
        r.settle().await;
        r.car.set(|s| s.lock = LockState::Unlocked);
        tokio::time::sleep(Duration::from_millis(100_000)).await;
        assert_eq!(r.svc.watch_count(), 1);
        (r, id)
    }
    for (name, open) in opens {
        // Open at the 120 s check: no lock, no entry, the watch is over.
        let (r, _) = watching().await;
        r.car.set(open);
        r.watches_end().await;
        assert_eq!(r.locks(), 0, "{name}");
        assert!(r.relocks().is_empty(), "{name}: {:?}", r.relocks());
        assert!(!r.root.join("relock-remote-start.json").exists(), "{name}");

        // Opened during the 30 s of tries, none of which reached the car: the same.
        let (r, _) = watching().await;
        r.car.set(|s| s.lease_fail = true);
        tokio::time::sleep(Duration::from_millis(30_000)).await;
        assert_eq!(r.svc.watch_count(), 1, "{name}: still trying");
        r.car.set(open);
        r.car.set(|s| s.lease_fail = false);
        r.watches_end().await;
        assert_eq!(r.locks(), 0, "{name}");
        assert!(r.relocks().is_empty(), "{name}: {:?}", r.relocks());

        // Opened after a lock was written: no further try, and the one written
        // is logged, as after an unlock.
        let (r, id) = watching().await;
        r.car.outcomes([SendOutcome::NotExecuted("busy".into())]);
        *r.car.0.on_send.lock().unwrap() = Some(Box::new(open));
        r.watches_end().await;
        assert_eq!(r.locks(), 1, "{name}: no second try");
        assert_eq!(r.relocks(), vec![(id, ResStatus::Failed, "ble_error".to_string())], "{name}");
    }
}

/// I.6: what does not stop the lock after a remote start.
#[tokio::test(start_paused = true)]
async fn remote_start_still_locks_when_nothing_reads_open() {
    type Change = fn(&mut super::sim::CarState);
    let cases: [(&str, Change); 5] = [
        ("user present", |s| s.user_present = Some(true)),
        ("unknown door", |s| s.closures.front_driver_door = ClosureState::Unknown),
        ("failed read", |s| s.bcs_fail = 100),
        ("charge port", |s| s.closures.charge_port = ClosureState::Open),
        // Opened during the 120 s and closed again before their end.
        ("trunk closed again", |s| s.closures.trunk = ClosureState::Open),
    ];
    for (name, change) in cases {
        let mut r = rig();
        let id = r.send("remote-start", "{}", 2);
        r.settle().await;
        r.car.set(|s| s.lock = LockState::Unlocked);
        tokio::time::sleep(Duration::from_millis(90_000)).await;
        r.car.set(change);
        tokio::time::sleep(Duration::from_millis(12_000)).await;
        assert_eq!(r.svc.watch_count(), 1, "{name}");
        r.car.set(|s| s.closures.trunk = ClosureState::Closed);
        r.watches_end().await;
        assert_eq!(r.relocks(), vec![(id, ResStatus::Done, "ok".to_string())], "{name}");
    }
}

/// I.6: an unlock or a remote start that may have run but did not end `done`
/// gets its re-lock as after `done`; one that certainly did not run gets none.
#[tokio::test(start_paused = true)]
async fn an_unlock_or_remote_start_that_may_have_run_is_locked_again() {
    let connect = || SendOutcome::NotSent(NotSent::Connect("no link".into()));
    for (verb, record) in [("unlock", "relock-unlock.json"), ("remote-start", "relock-remote-start.json")] {
        for (outcomes, ends, may) in [
            (vec![no_reply(), connect(), connect()], ResStatus::Failed, true),
            (vec![connect(), connect(), connect()], ResStatus::Failed, false),
            (vec![SendOutcome::Replied(CarReply::Refused("no".into()))], ResStatus::Refused, false),
        ] {
            let mut r = rig();
            r.car.outcomes(outcomes);
            let id = r.send(verb, "{}", 2);
            r.settle().await;
            assert_eq!(r.fin(id).status, ends, "{verb}");
            assert_eq!(r.svc.watch_count(), usize::from(may), "{verb}");
            assert_eq!(r.root.join(record).exists(), may, "{verb}");
            // The car did unlock: the answer was lost.
            r.car.0.outcomes.lock().unwrap().clear();
            r.car.set(|s| s.lock = LockState::Unlocked);
            r.watches_end().await;
            let want = if may { vec![(id, ResStatus::Done, "ok".to_string())] } else { vec![] };
            assert_eq!(r.relocks(), want, "{verb}");
            assert_eq!(r.car.state().lock == LockState::Locked, may, "{verb}");
            // The usual end conditions hold: it never unlocked, or drives off.
            if may {
                r.car.outcomes([no_reply(), connect(), connect()]);
                r.send(verb, "{}", 2);
                r.settle().await;
                r.car.set(|s| if verb == "unlock" { s.lock = LockState::Locked } else { s.shift = Some(ShiftFull::D) });
                r.watches_end().await;
                assert_eq!(r.relocks(), want, "{verb}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn sentry_hold_set_kept_cleared() {
    let path_eq = sentryusb_tesla_ble::carlink::sentry_hold_path() == super::state_root().join("sentry-hold");
    assert!(path_eq, "the hold file is the one keep-awake reads");

    // Done: the hold is written and keep-awake's own flag is gone.
    let mut r = rig();
    std::fs::write(&r.flag, b"").unwrap();
    let id = r.send("sentry-off", "{}", 2);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Done);
    assert!(r.hold());
    assert!(!r.flag.exists());
    assert!(r.svc.view().sentry_hold.is_some());
    // sentry-on from Sentry Mate clears it.
    let id = r.send("sentry-on", "{}", 0);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Done);
    assert!(!r.hold());

    // Refused: removed again.
    let mut r = rig();
    r.car.outcomes([SendOutcome::Replied(CarReply::Refused("low battery".into()))]);
    r.send("sentry-off", "{}", 2);
    r.settle().await;
    assert!(!r.hold());

    // Nothing sent: removed again.
    let mut r = rig();
    r.car.outcomes((0..3).map(|_| SendOutcome::NotSent(NotSent::Connect("x".into()))));
    r.send("sentry-off", "{}", 2);
    r.settle().await;
    assert!(!r.hold());

    // Gate refused: never written.
    let mut r = rig();
    r.car.set(|s| s.shift = Some(ShiftFull::D));
    r.send("sentry-off", "{}", 2);
    r.settle().await;
    assert!(!r.hold());

    // Timeouts: it may have happened, so the hold stays.
    let mut r = rig();
    r.car.outcomes((0..3).map(|_| SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "x".into() }));
    let id = r.send("sentry-off", "{}", 2);
    r.settle().await;
    assert_eq!(r.fin(id).code, "timeout");
    assert!(r.hold());
    // A drive reading of D clears it (any lease's reading).
    r.car.set(|s| s.shift = Some(ShiftFull::D));
    r.send("climate-on", "{}", 0);
    r.settle().await;
    assert!(!r.hold());

    // The gate file showing R clears it on the service's tick.
    let mut r = rig();
    r.send("sentry-off", "{}", 2);
    r.settle().await;
    assert!(r.hold());
    tokio::time::sleep(Duration::from_millis(6000)).await;
    r.car.gate_file(Some(Gear::R), 5000);
    r.svc.hold_tick();
    assert!(!r.hold());

    // Asleep (B9, answer Q34): done/already with nothing sent, and the hold
    // stays, so keep-awake cannot wake the car and turn Sentry back on.
    let mut r = rig();
    std::fs::write(&r.flag, b"").unwrap();
    r.car.set(|s| s.sleep = Sleep::Asleep);
    let id = r.send("sentry-off", "{}", 2);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((f.status, f.code.as_str()), (ResStatus::Done, "already"));
    assert!(r.car.sends().is_empty());
    assert!(r.hold(), "the asleep answer keeps its hold");
    assert!(!r.flag.exists());
    assert_eq!(r.hold_id().as_deref(), Some(id.as_str()));

    // The page's release.
    let mut r = rig();
    r.send("sentry-off", "{}", 2);
    r.settle().await;
    assert!(r.hold());
    let v = r.svc.release_hold().unwrap();
    assert!(v.sentry_hold.is_none());
    assert!(!r.hold());
}

#[test]
fn keep_awake_respects_the_hold() {
    use sentryusb_tesla_ble::command::sentry_ensure_stop;
    assert_eq!(sentry_ensure_stop(true, true), Some("HeldOff"));
    assert_eq!(sentry_ensure_stop(false, true), None);
}

// ------------------------------------------------------------------ the helper port

fn fake_helper(dir: &std::path::Path, body: &str) -> super::port::HelperPort {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = dir.join("helper.sh");
    std::fs::write(&bin, format!("#!/bin/sh\n[ \"$1\" = carlink-lease ] || exit 9\n{body}\n")).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    super::port::HelperPort {
        bin,
        key_path: dir.join("no-key.pem"),
        op_timeout: Duration::from_millis(500),
        start_timeout: Duration::from_secs(5),
    }
}

#[tokio::test]
async fn helper_port_maps_a_refused_lease_and_kills_a_silent_helper() {
    use super::port::{CarPort as _, PortError};
    use sentryusb_tesla_ble::carlink::lease::{Op, Reply};
    let dir = tempfile::tempdir().unwrap();
    let p = fake_helper(dir.path(), r#"echo '{"lease":"err","kind":"ble_off","msg":"Bluetooth is off"}'"#);
    match p.lease(Cancel::new()).await {
        Err(PortError::Lease { kind, .. }) => assert_eq!(kind, "ble_off"),
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("a refused lease opened"),
    }
    assert!(p.own_key().is_none());

    // Answers hello, then never answers again: the op times out and the lease is over.
    let p = fake_helper(
        dir.path(),
        r#"echo '{"lease":"ok","via":"direct"}'
read l; echo '{"n":1,"t0":1,"t1":2,"r":{"hello":{"via":"direct","vcsec":true,"infotainment":false}}}'
sleep 30"#,
    );
    let mut l = p.lease(Cancel::new()).await.unwrap();
    let r = l.op(Op::Hello).await.unwrap();
    assert!(matches!(r.r, Reply::Hello { vcsec: true, .. }));
    assert_eq!(l.op(Op::Bcs).await.unwrap_err(), PortError::OpTimeout);
    assert!(l.op(Op::Bcs).await.is_err(), "a timed-out lease is not used again");
    l.bye().await;
}

#[tokio::test]
async fn helper_port_sends_cancel_out_of_band() {
    use super::port::CarPort as _;
    use sentryusb_tesla_ble::carlink::lease::Op;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("got");
    let p = fake_helper(
        dir.path(),
        &format!(
            r#"echo '{{"lease":"ok","via":"direct"}}'
read l; echo "$l" >> {o}; read l; echo "$l" >> {o}
echo '{{"n":1,"t0":1,"t1":2,"r":{{"send":{{"not_sent":"cancelled"}}}}}}'"#,
            o = out.display()
        ),
    );
    let cancel = Cancel::new();
    let mut l = p.lease(Arc::clone(&cancel)).await.unwrap();
    let c2 = Arc::clone(&cancel);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        c2.set();
    });
    let r = l.op(Op::Send { cmd: CarCmd::Lock, not_after: 0 }).await.unwrap();
    assert!(matches!(r.r, sentryusb_tesla_ble::carlink::lease::Reply::Send(SendOutcome::NotSent(NotSent::Cancelled))));
    let got = std::fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = got.lines().collect();
    assert!(lines[0].contains(r#""op":"send""#), "{got}");
    assert_eq!(lines[1], r#"{"op":"cancel"}"#);
    l.bye().await;
}

// ------------------------------------------------------------------ piece 3 review fixes

impl Rig {
    fn hold_id(&self) -> Option<String> {
        let b = std::fs::read(self.root.join("sentry-hold")).ok()?;
        let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
        v.get("id").and_then(serde_json::Value::as_str).map(str::to_string)
    }

    fn locks(&self) -> usize {
        self.car.sends().into_iter().filter(|e| e.cmd == Some(CarCmd::Lock)).count()
    }
}

#[tokio::test(start_paused = true)]
async fn a_later_sentry_off_that_is_not_run_keeps_the_older_hold() {
    // Gate refused, car refused, nothing sent: the hold of sentry-off #1 stays.
    for case in ["gear_unknown", "car_refused", "ble_down"] {
        let mut r = rig();
        let first = r.send("sentry-off", "{}", 2);
        r.settle().await;
        assert_eq!(r.fin(first).status, ResStatus::Done);
        assert_eq!(r.hold_id().as_deref(), Some(first.as_str()), "{case}");
        match case {
            "gear_unknown" => r.car.set(|s| s.drive_fail = 10),
            "car_refused" => r.car.outcomes([SendOutcome::Replied(CarReply::Refused("no".into()))]),
            _ => r.car.outcomes((0..3).map(|_| SendOutcome::NotSent(NotSent::Connect("x".into())))),
        }
        let second = r.send("sentry-off", "{}", 2);
        r.settle().await;
        assert_ne!(r.fin(second).status, ResStatus::Done, "{case}");
        assert_eq!(r.hold_id().as_deref(), Some(first.as_str()), "{case}: the first hold is kept");
        assert_fresh_reads(&r.car);
    }
}

#[tokio::test(start_paused = true)]
async fn a_hold_that_cannot_be_written_ends_the_sentry_off_with_nothing_sent() {
    let mut r = rig();
    std::fs::write(&r.flag, b"").unwrap();
    // The hold's temp file cannot be made (a directory is in its way).
    std::fs::create_dir_all(r.root.join(".sentry-hold.tmp/x")).unwrap();
    let id = r.send("sentry-off", "{}", 2);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((f.status, f.code.as_str()), (ResStatus::Failed, "internal"));
    assert_eq!(f.fin.unwrap().attempts, 0);
    assert!(r.car.sends().is_empty());
    assert!(!r.hold());
    assert!(r.flag.exists(), "keep-awake's own flag is left alone");
}

#[tokio::test(start_paused = true)]
async fn master_off_or_unpair_between_acceptance_and_start_stops_the_command() {
    for unpair in [false, true] {
        let mut r = rig();
        r.car.set(|s| s.lock = LockState::Unlocked);
        r.n += 1;
        let q = req(r.n, r.n, "lock", Obj::new(), 0);
        let sealed = seal_req(&q, &sm_key(), r.env.now_ms());
        // The core accepts it; the service has not started it yet.
        let outs = r.svc.with_core(|c, e| c.handle_req(&sealed, e)).unwrap();
        assert!(outs.iter().any(|o| matches!(o, Out::Run(_))));
        if unpair {
            r.svc.unpair().unwrap();
        } else {
            r.svc.set_settings_now(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
        }
        r.svc.dispatch(outs);
        r.settle().await;
        assert!(r.car.sends().is_empty(), "unpair={unpair}: nothing is sent");
        assert!(!r.car.ops().contains(&"bcs"), "unpair={unpair}: no lease at all: {:?}", r.car.ops());
        if !unpair {
            assert_eq!(r.fin(q.id).status, ResStatus::Cancelled);
        }
        assert_fresh_reads(&r.car);
    }
}

#[tokio::test(start_paused = true)]
async fn no_watch_starts_while_the_master_switch_is_off() {
    let r = rig();
    r.svc.set_settings_now(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
    let id = Ulid::new(T0, [9; 10]);
    assert!(!r.svc.start_watch(id, super::sidefx::WatchKind::Unlock, 60_000, None, r.env.now_ms()));
    assert_eq!(r.svc.watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_fatal_core_error_stops_the_command_but_the_relock_still_locks() {
    let mut r = rig();
    r.car.set(|s| {
        s.sleep = Sleep::Asleep;
        s.wakes_after_ms = Some(15_000);
    });
    let id = r.send("climate-on", "{}", 0);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let _ = r.svc.with_core(|_, _| Err::<(), _>(super::core::CoreError { fatal: true, msg: "test".into() }));
    r.settle().await;
    assert!(r.car.sends().is_empty(), "nothing sent after the service stopped");
    let _ = id;

    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    r.send("unlock", "{}", 2);
    r.settle().await;
    assert_eq!(r.svc.watch_count(), 1);
    let _ = r.svc.with_core(|_, _| Err::<(), _>(super::core::CoreError { fatal: true, msg: "test".into() }));
    r.watches_end().await;
    // D.3 stop flag, answers Q62/Q81: a running relock watch still locks.
    assert_eq!(r.locks(), 1, "the watch locked");
    assert_eq!(r.car.state().lock, LockState::Locked);
}

#[tokio::test(start_paused = true)]
async fn the_relock_reads_again_before_every_try() {
    // The first lock is not run; a door opens before the next try.
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = r.send("unlock", "{}", 2);
    r.settle().await;
    tokio::time::sleep(Duration::from_millis(55_000)).await;
    r.car.outcomes([SendOutcome::NotExecuted("busy".into())]);
    *r.car.0.on_send.lock().unwrap() = Some(Box::new(|s| s.closures.front_driver_door = ClosureState::Open));
    r.watches_end().await;
    assert_eq!(r.locks(), 1, "no lock after the door opened");
    assert_eq!(r.relocks(), vec![(id, ResStatus::Failed, "ble_error".to_string())]);

    // The car leaves P between tries (remote-start: D ends it).
    let mut r = rig();
    r.send("remote-start", "{}", 2);
    r.settle().await;
    tokio::time::sleep(Duration::from_millis(115_000)).await;
    r.car.outcomes([SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "x".into() }]);
    *r.car.0.on_send.lock().unwrap() = Some(Box::new(|s| s.shift = Some(ShiftFull::D)));
    r.watches_end().await;
    assert_eq!(r.locks(), 1);
    assert_fresh_reads(&r.car);
}

#[tokio::test(start_paused = true)]
async fn key_remove_refuses_a_key_whose_role_is_not_known_to_be_removable() {
    let k = pub65(8);
    for role in [0, 1, 2, 4, 7, 42] {
        let t = t();
        t.car.set(|s| s.whitelist = vec![WhitelistEntry { pub65: k.clone(), role, slot: 1 }]);
        let r = t.run("key-remove", &format!(r#"{{"pub":"{}"}}"#, b64url_encode(&k))).await;
        assert_eq!(sc(&r), (ResStatus::Refused, "precondition"), "role {role}");
        assert!(t.car.sends().is_empty(), "role {role}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_car_is_not_woken_for_an_action_that_cannot_be_sent_in_time() {
    let t = t();
    t.car.set(|s| s.sleep = Sleep::Asleep);
    // 4 s left: enough for the wake (3 s), not for climate-on (5 s).
    let job = t.job("climate-on", "{}", 4000);
    let r = t.run_job(&job).await;
    assert_eq!(sc(&r), (ResStatus::Expired, "expired"));
    assert!(!r.woke);
    assert!(!t.car.ops().contains(&"wake"), "{:?}", t.car.ops());
}

#[tokio::test(start_paused = true)]
async fn an_already_reason_counts_only_for_its_verb() {
    let already = |m: &str| SendOutcome::Replied(CarReply::Already(m.into()));
    // (verb, the car's reason, expected)
    let cases: &[(&str, &str, (ResStatus, &str))] = &[
        ("charge-start", "is_charging", (ResStatus::Done, "already")),
        ("charge-start", "complete", (ResStatus::Refused, "car_refused")),
        ("charge-start", "not_charging", (ResStatus::Refused, "car_refused")),
        ("charge-stop", "not_charging", (ResStatus::Done, "already")),
        ("charge-stop", "is_charging", (ResStatus::Refused, "car_refused")),
        ("climate-on", "is_charging", (ResStatus::Refused, "car_refused")),
        ("climate-on", "already_on", (ResStatus::Done, "already")),
    ];
    for (verb, why, want) in cases {
        let t = t();
        t.car.outcomes([already(why)]);
        let r = t.run(verb, "{}").await;
        assert_eq!(sc(&r), *want, "{verb} {why}");
        assert_eq!(r.msg.as_deref(), Some(*why), "{verb} {why}: the car's words are kept");
        assert_eq!(t.car.sends().len(), 1, "{verb} {why}: no resend");
    }
}

#[tokio::test(start_paused = true)]
async fn a_gate_file_reading_from_before_the_unlock_does_not_end_the_watch() {
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    // The daemon read D just before the car was parked and unlocked.
    r.car.gate_file(Some(Gear::D), 1000);
    let id = r.send("unlock", "{}", 2);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Done);
    r.watches_end().await;
    assert_eq!(r.relocks(), vec![(id, ResStatus::Done, "ok".to_string())]);

    // A reading made after the unlock still ends it.
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    r.send("unlock", "{}", 2);
    r.settle().await;
    tokio::time::sleep(Duration::from_millis(10_000)).await;
    r.car.gate_file(Some(Gear::R), 1000);
    r.watches_end().await;
    assert!(r.relocks().is_empty());
    assert_fresh_reads(&r.car);
}

#[tokio::test(start_paused = true)]
async fn a_gate_file_reading_from_before_the_sentry_off_keeps_the_hold() {
    let mut r = rig();
    r.car.gate_file(Some(Gear::D), 5000);
    let id = r.send("sentry-off", "{}", 2);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Done);
    r.svc.hold_tick();
    assert!(r.hold(), "a D read before the hold does not clear it");
}

#[tokio::test(start_paused = true)]
async fn a_failed_lock_leaves_the_unlock_watch_running() {
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let unlock = r.send("unlock", "{}", 2);
    r.settle().await;
    tokio::time::sleep(Duration::from_millis(10_000)).await;
    r.car.outcomes([SendOutcome::Replied(CarReply::Refused("no".into()))]);
    let lock = r.send("lock", "{}", 0);
    r.settle().await;
    assert_eq!(r.fin(lock).status, ResStatus::Refused);
    assert_eq!(r.svc.watch_count(), 1, "the watch is still there");
    r.watches_end().await;
    assert_eq!(r.relocks(), vec![(unlock, ResStatus::Done, "ok".to_string())]);
    assert_eq!(r.car.state().lock, LockState::Locked);
    assert_fresh_reads(&r.car);
}

#[tokio::test(start_paused = true)]
async fn a_late_cancel_does_not_drop_the_remote_start_relock() {
    let mut r = rig();
    *r.car.0.read_ms.lock().unwrap() = 1000;
    let id = r.send("remote-start", "{}", 2);
    for _ in 0..400 {
        if !r.car.sends().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(r.car.sends().len(), 1);
    // The car ran it; the cancel arrives while the after read is out.
    r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Done);
    assert_eq!(r.svc.watch_count(), 1, "the re-lock watch runs");
    assert_fresh_reads(&r.car);
}

#[tokio::test(start_paused = true)]
async fn a_restart_resumes_the_relock_watch() {
    let mut r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = r.send("unlock", "{}", 2);
    r.settle().await;
    let rec = super::sidefx::read_watch_record(&r.root, super::sidefx::WatchKind::Unlock).expect("the watch is saved");
    assert_eq!(rec.id, id.as_str());
    assert!(rec.end_wall_ms.is_some());
    // The API restarts 20 s later (the old process's watch is gone with it).
    tokio::time::sleep(Duration::from_millis(20_000)).await;
    let svc2 = Service::for_tests_with(&r.root, r.env.clone(), Arc::new(r.car.clone()), Some(r.flag.clone()));
    // Silence the old process.
    r.svc.drop_watch_handles();
    wait_until(|| svc2.watch_count() == 1).await;
    let t0 = r.env.mono_ms();
    for _ in 0..2000 {
        if svc2.watch_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(svc2.watch_count(), 0);
    let at = r.car.sends().last().unwrap().written.unwrap() - t0;
    assert!(at <= 42_000, "locked {at} ms after the restart, at the old window's end");
    assert_eq!(r.car.state().lock, LockState::Locked);
    assert!(super::sidefx::read_watch_record(&r.root, super::sidefx::WatchKind::Unlock).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_watch_record_from_a_command_cut_off_mid_send_is_resumed() {
    let r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = Ulid::new(T0, [5; 10]);
    super::sidefx::write_watch_record(&r.root, super::sidefx::WatchKind::Unlock, id.as_str(), r.env.now_ms(), None).unwrap();
    let svc2 = Service::for_tests_with(&r.root, r.env.clone(), Arc::new(r.car.clone()), Some(r.flag.clone()));
    wait_until(|| svc2.watch_count() == 1).await;
    for _ in 0..2000 {
        if svc2.watch_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(r.car.state().lock, LockState::Locked);
    // Unpaired, or the master switch off: nothing resumes.
    let r = rig();
    r.svc.set_settings_now(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
    super::sidefx::write_watch_record(&r.root, super::sidefx::WatchKind::Unlock, id.as_str(), r.env.now_ms(), None).unwrap();
    let svc3 = Service::for_tests_with(&r.root, r.env.clone(), Arc::new(r.car.clone()), Some(r.flag.clone()));
    wait_until(|| super::sidefx::read_watch_record(&r.root, super::sidefx::WatchKind::Unlock).is_none()).await;
    assert_eq!(svc3.watch_count(), 0);
    // I.6, answer Q98: the dropped record is logged `dropped:"restart"`.
    let entries: Vec<LogEntry> = svc3
        .log_page(None, 200)
        .unwrap()
        .entries
        .iter()
        .map(|l| LogEntry::from_line(l.line.as_bytes()).unwrap())
        .collect();
    assert!(entries.iter().any(|e| matches!(
        &e.kind,
        LogKind::Relock { id: x, status: ResStatus::Failed, code, dropped: Some(sentryusb_carlink::payload::RelockDropped::Restart), .. }
            if *x == id && code == "internal"
    )));
}

/// Poll (on tokio's paused clock) until `f` holds.
async fn wait_until(f: impl Fn() -> bool) {
    for _ in 0..2000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the condition never held");
}

#[tokio::test(start_paused = true)]
async fn a_relock_record_restored_before_ntp_sync_is_age_checked_after_sync() {
    // The record is 10 min old when the Pi restarts with an unsynced clock;
    // sync comes 6 min later: on the synced clock it is 16 min old, so it is
    // dropped (never aged on the unsynced clock at start).
    let r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = Ulid::new(T0, [6; 10]);
    let saved = r.env.now_ms() - 10 * 60_000;
    super::sidefx::write_watch_record(&r.root, super::sidefx::WatchKind::Unlock, id.as_str(), saved, None).unwrap();
    r.env.set_synced(false);
    let svc2 = Service::for_tests_with(&r.root, r.env.clone(), Arc::new(r.car.clone()), Some(r.flag.clone()));
    tokio::time::sleep(Duration::from_millis(6 * 60_000)).await;
    assert!(super::sidefx::read_watch_record(&r.root, super::sidefx::WatchKind::Unlock).is_some(), "waits for sync");
    assert_eq!(svc2.watch_count(), 0);
    r.env.set_synced(true);
    wait_until(|| super::sidefx::read_watch_record(&r.root, super::sidefx::WatchKind::Unlock).is_none()).await;
    assert_eq!(svc2.watch_count(), 0);
    assert!(r.car.sends().is_empty(), "no surprise lock long after the unlock");

    // A young record waits for sync, then resumes.
    let r = rig();
    r.car.set(|s| s.lock = LockState::Unlocked);
    let id = Ulid::new(T0, [7; 10]);
    super::sidefx::write_watch_record(&r.root, super::sidefx::WatchKind::Unlock, id.as_str(), r.env.now_ms(), None)
        .unwrap();
    r.env.set_synced(false);
    let svc2 = Service::for_tests_with(&r.root, r.env.clone(), Arc::new(r.car.clone()), Some(r.flag.clone()));
    tokio::time::sleep(Duration::from_millis(30_000)).await;
    assert_eq!(svc2.watch_count(), 0, "not before sync");
    r.env.set_synced(true);
    wait_until(|| svc2.watch_count() == 1).await;

    // Never synced within 15 min: dropped.
    let r = rig();
    let id = Ulid::new(T0, [8; 10]);
    super::sidefx::write_watch_record(&r.root, super::sidefx::WatchKind::Unlock, id.as_str(), r.env.now_ms(), None)
        .unwrap();
    r.env.set_synced(false);
    let svc2 = Service::for_tests_with(&r.root, r.env.clone(), Arc::new(r.car.clone()), Some(r.flag.clone()));
    tokio::time::sleep(Duration::from_millis(16 * 60_000)).await;
    wait_until(|| super::sidefx::read_watch_record(&r.root, super::sidefx::WatchKind::Unlock).is_none()).await;
    assert_eq!(svc2.watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_lost_accepted_is_waited_for_until_its_re_publish() {
    // E.2 / I.2: the first `accepted` is lost with the outbox (link off); the
    // command waits. The re-publish at the next connection carries the
    // running command's own mark, so the command then goes on.
    let mut r = rig();
    r.svc.hold_publish.store(true, std::sync::atomic::Ordering::SeqCst);
    let id = r.send("climate-on", "{}", 0);
    tokio::time::sleep(Duration::from_millis(3_000)).await;
    assert!(r.svc.is_running());
    assert!(r.car.sends().is_empty() && !r.car.ops().contains(&"drive"), "{:?}", r.car.ops());
    r.svc.outbox().clear();
    r.svc.hold_publish.store(false, std::sync::atomic::Ordering::SeqCst);
    let outs = r.svc.with_core(|c, _| c.republish()).unwrap();
    assert!(outs.iter().any(|o| matches!(o, Out::Accepted { .. })));
    r.svc.dispatch(outs);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Done);
    assert_eq!(r.car.sends().len(), 1);
    assert_fresh_reads(&r.car);
}

#[tokio::test(start_paused = true)]
async fn a_refusal_after_a_send_with_no_answer_keeps_the_sentry_hold() {
    // I.6 Undo: try 1 got no usable answer (it may have run), try 2 was
    // refused. The command may have run, so the hold stays.
    let mut r = rig();
    r.car.outcomes([
        SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "x".into() },
        SendOutcome::Replied(CarReply::Refused("no".into())),
    ]);
    let id = r.send("sentry-off", "{}", 2);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((f.status, f.code.as_str()), (ResStatus::Refused, "car_refused"));
    assert_eq!(f.fin.unwrap().attempts, 2);
    assert!(r.hold(), "the first try may have switched Sentry off");
}
