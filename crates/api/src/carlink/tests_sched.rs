//! Piece 4, the S verbs (design P4.7, P4.10): the schedule-store queue for
//! Pi-only edits (any gear, FIFO, depth 8, deadline, cancel), the conflict
//! rule, the car-item edits on the simulated car (Park gate, fresh read,
//! B.1a id, read-back, unconfirmed write), the two warm-up test verbs, and
//! `sched` published before the final on a fake broker.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sentryusb_carlink::encoding::{ItemId, Ulid};
use sentryusb_carlink::keys::{KeyRole, PublicKey};
use sentryusb_carlink::payload::{How, ItemBody, LogEntry, LogKind, Origin, Res, ResStatus};
use sentryusb_tesla_ble::carlink::cmd::CarCmd;
use sentryusb_tesla_ble::carlink::lease::{CarReply, NotSent, SendOutcome, UnknownWhy};
use sentryusb_tesla_ble::carlink::read::{ChargingState, ShiftFull, Sleep};
use sentryusb_tesla_ble::schedules::{ChargeScheduleJson, PreconditionScheduleJson};

use super::env::{Env as _, FakeEnv};
use super::sim::{SimCar, assert_fresh_reads};
use super::tests::{T0, obj, open_res, pair_req, req, seal_req, sm_key};
use super::ui::*;
use super::{HostRef, Service, link::Host as _};

struct Rig {
    _dir: tempfile::TempDir,
    svc: &'static Service,
    env: Arc<FakeEnv>,
    car: SimCar,
    n: u64,
    pi: PublicKey,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ctl");
    let env = Arc::new(FakeEnv::new(T0));
    env.follow_tokio();
    let car = SimCar::new(env.clone());
    let flag = dir.path().join("keep_awake_sentry_hold");
    let svc = Service::for_tests_with(&root, env.clone(), Arc::new(car.clone()), Some(flag));
    let v = svc.pair(pair_req(&sm_key())).unwrap();
    let pi = PublicKey::parse_text(&v.paired.unwrap().pi_key, KeyRole::Pi).unwrap();
    let groups = sentryusb_carlink::registry::Group::SWITCHABLE.iter().map(|g| (g.as_str().to_string(), true)).collect();
    svc.set_settings(SettingsUpdate { master_on: Some(true), groups: Some(groups), ..Default::default() }).unwrap();
    // The service loop's 1 s tick: sharing on (a `pi` ver) before the tests start.
    svc.sched_tick();
    Rig { _dir: dir, svc, env, car, n: 0, pi }
}

const BH: &str = r#""type":"battery_heat","days":2,"start":360,"one_time":false,"enabled":true"#;
const CH: &str = r#""type":"charge","days":62,"start":1380,"one_time":false,"enabled":true,"lat":52370216,"lon":4895168"#;
const WU_ON: &str = r#""on":true,"mode":"range","low_dc":44,"high_dc":211,"target_dc":156,"how":"manual","start":300,"end":480,"days":127"#;
const WU_OFF: &str = r#""on":false,"mode":"once","low_dc":44,"high_dc":211,"target_dc":200,"how":"climate","start":300,"end":480,"days":127"#;

impl Rig {
    fn send(&mut self, verb: &'static str, args: &str, tier: u64) -> Ulid {
        self.n += 1;
        let r = req(self.n, self.n, verb, obj(args), tier);
        HostRef(self.svc).handle_req(seal_req(&r, &sm_key(), self.env.now_ms())).unwrap();
        r.id
    }

    async fn settle_car(&self) {
        for _ in 0..4000 {
            if !self.svc.is_running() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the command did not finish");
    }

    async fn settle(&self) {
        for _ in 0..4000 {
            if !self.svc.is_running() && self.svc.sched_queue_len() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the command did not finish");
    }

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

    fn log(&self) -> Vec<LogEntry> {
        let p = self.svc.log_page(None, 500).unwrap();
        p.entries.iter().map(|l| LogEntry::from_line(l.line.as_bytes()).unwrap()).collect()
    }

    fn ver(&self) -> u64 {
        self.svc.sched.ver()
    }

    fn items(&self) -> Vec<(ItemId, ItemBody)> {
        self.svc.fake_sources.items.lock().unwrap().clone()
    }

    fn origin(&self, id: ItemId) -> Option<&'static str> {
        self.svc.sched.view().items.get(&id.to_string()).map(|m| m.origin)
    }

    fn sends(&self) -> Vec<CarCmd> {
        self.car.sends().into_iter().filter_map(|e| e.cmd).collect()
    }
}

fn sc(r: &Res) -> (ResStatus, &str) {
    (r.status, r.code.as_str())
}

// ------------------------------------------------------------------ Pi-only edits

#[tokio::test(start_paused = true)]
async fn a_pi_only_add_applies_in_d_with_no_ble_logs_sched_then_cmd_and_answers_the_new_id() {
    let mut r = rig();
    r.car.set(|s| s.shift = Some(ShiftFull::D));
    let before = r.ver();
    let id = r.send("sched-add", &format!(r#"{{"base_version":{before},{BH}}}"#), 0);
    r.settle().await;
    let res = r.res(id);
    assert_eq!(res[0].status, ResStatus::Accepted);
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "ok"));
    let s = f.sched.expect("D.6 sched");
    assert_eq!(s.ver, before + 1);
    assert!(!s.read_back_failed);
    let ItemId::BatteryHeat(n) = s.item else { panic!("{:?}", s.item) };
    assert!(r.items().iter().any(|(i, _)| *i == ItemId::BatteryHeat(n)));
    assert_eq!(r.origin(s.item), Some("sm"));
    assert!(r.car.events().is_empty(), "a Pi-only edit never touches the car: {:?}", r.car.ops());
    assert_eq!(f.fin.as_ref().unwrap().attempts, 0);
    // The `sched` entry for the new ver, then the command's `cmd` entry.
    let log = r.log();
    let si = log.iter().find(|e| matches!(&e.kind, LogKind::Sched { ver, origin: Origin::Sm, .. } if *ver == before + 1)).unwrap();
    let ci = log.iter().find(|e| matches!(&e.kind, LogKind::Cmd { id: x, .. } if *x == id)).unwrap();
    assert!(si.n < ci.n, "sched entry before the cmd entry");
    assert_eq!(f.fin.unwrap().log_n, ci.n);
}

#[tokio::test(start_paused = true)]
async fn the_conflict_rule() {
    let mut r = rig();
    let v1 = r.ver();
    // A Pi change to `wu` after v1 (the page).
    {
        let mut items = r.svc.fake_sources.items.lock().unwrap();
        items.retain(|(i, _)| *i != ItemId::Warmup);
        let mut wu = super::sched::FakeSources::wu();
        if let ItemBody::Warmup { start, .. } = &mut wu {
            *start = 330;
        }
        items.push((ItemId::Warmup, wu));
    }
    r.svc.sched.reconcile_pi(r.env.now_ms());
    let v2 = r.ver();
    assert_eq!(v2, v1 + 1);
    let snapshot = r.items();
    // An edit based on v1 of the changed item: changed_on_pi, nothing written.
    let id = r.send("warmup-set", &format!(r#"{{"base_version":{v1},{WU_ON}}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Refused, "changed_on_pi"));
    let s = f.sched.unwrap();
    assert_eq!((s.ver, s.item), (v2, ItemId::Warmup));
    assert_eq!(r.ver(), v2, "no new ver");
    assert_eq!(r.items(), snapshot);
    // base_version above the Pi's ver: bad_args.
    let id = r.send("warmup-set", &format!(r#"{{"base_version":{},{WU_ON}}}"#, v2 + 5), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Refused, "bad_args"));
    assert!(f.sched.is_none());
    // An add based on v1 never conflicts; then an unrelated item edited after
    // it does not conflict with an edit of the new item at its own ver.
    let id = r.send("sched-add", &format!(r#"{{"base_version":{v1},{BH}}}"#), 0);
    r.settle().await;
    let s = r.fin(id).sched.unwrap();
    let id = r.send("warmup-set", &format!(r#"{{"base_version":{},{WU_OFF}}}"#, r.ver()), 1);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    let edit = format!(r#"{{"base_version":{},"item":"{}",{}}}"#, s.ver, s.item, BH.replace("360", "420"));
    let id = r.send("sched-edit", &edit, 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"), "an unrelated change does not conflict");
    // A deleted item conflicts.
    let del = format!(r#"{{"base_version":{},"item":"{}"}}"#, r.ver(), s.item);
    let id = r.send("sched-delete", &del, 1);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    assert!(!r.items().iter().any(|(i, _)| *i == s.item), "the deletion propagates");
    assert!(!r.svc.sched.view().items.contains_key(&s.item.to_string()));
    let id = r.send("sched-edit", &edit.replace(&format!(r#""base_version":{}"#, s.ver), &format!(r#""base_version":{}"#, r.ver())), 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Refused, "changed_on_pi"));
}

#[tokio::test(start_paused = true)]
async fn the_broker_precondition_and_too_many_schedules() {
    let mut r = rig();
    r.svc.fake_sources.broker.store(false, Ordering::SeqCst);
    let v = r.ver();
    let id = r.send("warmup-set", &format!(r#"{{"base_version":{v},{WU_ON}}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Refused, "precondition"));
    assert_eq!(f.msg.as_deref(), Some("Set up the Sentry Mate connection on the Pi first"));
    let id = r.send("sched-add", &format!(r#"{{"base_version":{v},{BH},"start_below_dc":10}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(f.msg.as_deref(), Some("Start-below needs the Sentry Mate connection on the Pi"));
    // on:false is always accepted.
    let id = r.send("warmup-set", &format!(r#"{{"base_version":{v},{WU_OFF}}}"#), 1);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    assert_eq!(r.ver(), v + 1);
    // 20 battery-heat items: the 21st add is "Too many schedules".
    {
        let mut items = r.svc.fake_sources.items.lock().unwrap();
        for k in 0..20u64 {
            items.push((
                ItemId::BatteryHeat(100 + k),
                ItemBody::BatteryHeat { name: None, days: 1, start: 60, max_minutes: None, one_time: false, times: None, target_dc: None, start_below_dc: None, enabled: true },
            ));
        }
    }
    r.svc.sched.reconcile_pi(r.env.now_ms());
    let id = r.send("sched-add", &format!(r#"{{"base_version":{},{BH}}}"#, r.ver()), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((sc(&f), f.msg.as_deref()), ((ResStatus::Refused, "precondition"), Some("Too many schedules")));
}

#[tokio::test(start_paused = true)]
async fn the_queue_busy_expired_cancelled_and_dropped_at_unpair() {
    let mut r = rig();
    r.svc.hold_applier.store(true, Ordering::SeqCst);
    let v = r.ver();
    let mut ids = Vec::new();
    for _ in 0..8 {
        ids.push(r.send("sched-add", &format!(r#"{{"base_version":{v},{BH}}}"#), 0));
    }
    assert_eq!(r.svc.sched_queue_len(), 8);
    let ninth = r.send("sched-add", &format!(r#"{{"base_version":{v},{BH}}}"#), 0);
    assert_eq!(sc(&r.fin(ninth)), (ResStatus::Refused, "busy"), "a full queue answers busy");
    // A car command is not blocked by a full queue (separate from the executor).
    let lock = r.send("lock", "{}", 0);
    r.settle_car().await;
    assert_eq!(r.fin(lock).status, ResStatus::Done);
    // A cancel naming two queued edits: `cancelled`, nothing written, a kill entry.
    let c = r.send("cancel", &format!(r#"{{"ids":["{}","{}"]}}"#, ids[0].as_str(), ids[1].as_str()), 0);
    assert_eq!(r.fin(c).status, ResStatus::Done);
    for id in &ids[..2] {
        assert_eq!(sc(&r.fin(*id)), (ResStatus::Cancelled, "cancelled"));
    }
    assert!(r.log().iter().any(|e| matches!(&e.kind, LogKind::Kill { ids: k, .. } if k.contains(&ids[0]) && k.contains(&ids[1]))));
    // Past the deadline: `expired` with nothing written.
    r.env.advance(21_000);
    r.svc.apply_queue();
    for id in &ids[2..] {
        assert_eq!(sc(&r.fin(*id)), (ResStatus::Expired, "expired"));
    }
    assert_eq!(r.ver(), v, "nothing written");
    assert!(!r.items().iter().any(|(i, _)| matches!(i, ItemId::BatteryHeat(_))));
    // Master off drops what is queued with `cancelled` (past the 10/min cap first).
    r.env.advance(61_000);
    let v = r.ver();
    let a = r.send("sched-add", &format!(r#"{{"base_version":{v},{BH}}}"#), 0);
    r.svc.set_settings(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
    assert_eq!(sc(&r.fin(a)), (ResStatus::Cancelled, "cancelled"));
    assert_eq!(r.svc.sched_queue_len(), 0);
    // Unpair drops the queue silently.
    r.svc.set_settings(SettingsUpdate { master_on: Some(true), ..Default::default() }).unwrap();
    let b = r.send("sched-add", &format!(r#"{{"base_version":{v},{BH}}}"#), 0);
    assert_eq!(r.svc.sched_queue_len(), 1);
    let before = r.svc.outbox().snapshot().len();
    r.svc.unpair().unwrap();
    assert_eq!(r.svc.sched_queue_len(), 0);
    assert!(r.res(b).iter().all(|x| x.fin.is_none()), "no final after unpair");
    assert!(r.svc.outbox().snapshot().len() <= before);
}

#[tokio::test(start_paused = true)]
async fn an_unnameable_zone_turns_the_schedules_group_off() {
    let mut r = rig();
    *r.svc.fake_sources.tz.lock().unwrap() = None;
    r.svc.sched.set_sharing(false, None, r.env.now_ms());
    let id = r.send("warmup-set", &format!(r#"{{"base_version":{},{WU_OFF}}}"#, r.ver()), 1);
    assert_eq!(sc(&r.fin(id)), (ResStatus::Refused, "group_off"));
}

#[tokio::test(start_paused = true)]
async fn the_page_view_names_why_the_list_is_not_shared() {
    let r = rig();
    let v = r.svc.sched_view();
    assert!(v.shared && v.paired && v.not_shared.is_none(), "{v:?}");
    let groups = [("schedules".to_string(), false)].into_iter().collect();
    r.svc.set_settings(SettingsUpdate { groups: Some(groups), ..Default::default() }).unwrap();
    r.svc.sched_tick();
    assert_eq!(r.svc.sched_view().not_shared, Some("group_off"));
    r.svc.set_settings(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
    r.svc.sched_tick();
    assert_eq!(r.svc.sched_view().not_shared, Some("control_off"));
    r.svc.unpair().unwrap();
    r.svc.sched_tick();
    let v = r.svc.sched_view();
    assert!(!v.paired && !v.shared);
    assert_eq!(v.not_shared, Some("unpaired"));
    let json = serde_json::to_value(&v).unwrap();
    assert_eq!(json["notShared"], "unpaired");
    assert!(json.get("carRead").is_some() && json.get("sentMs").is_some());
}

#[tokio::test(start_paused = true)]
async fn the_page_view_says_tz_unknown_when_only_the_zone_blocks() {
    let r = rig();
    *r.svc.fake_sources.tz.lock().unwrap() = None;
    r.env.advance(61_000);
    r.svc.sched_tick();
    let v = r.svc.sched_view();
    assert!(!v.shared, "{v:?}");
    assert_eq!(v.not_shared, Some("tz_unknown"));
}

#[tokio::test(start_paused = true)]
async fn a_failed_apply_writes_nothing_and_is_failed() {
    let mut r = rig();
    r.svc.fake_sources.fail_apply.store(true, Ordering::SeqCst);
    let v = r.ver();
    let id = r.send("sched-add", &format!(r#"{{"base_version":{v},{BH}}}"#), 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Failed, "internal"));
    assert_eq!(r.ver(), v);
}

// ------------------------------------------------------------------ car items

fn charge(id: u64, name: &str, start: i32) -> ChargeScheduleJson {
    ChargeScheduleJson {
        id,
        name: name.into(),
        days_of_week: 62,
        start_enabled: true,
        start_time: start,
        enabled: true,
        latitude: 52.370216,
        longitude: 4.895168,
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_car_add_reads_both_lists_picks_a_unique_id_writes_and_reads_back() {
    let mut r = rig();
    let now_s = r.env.now_ms() / 1000;
    // The fresh read holds ids now_s (charge) and now_s+1 (precond, hidden in no list of the Pi's).
    r.car.set(|s| {
        s.charge_sched = vec![charge(now_s, "Home", 60)];
        s.precond_sched = vec![PreconditionScheduleJson { id: now_s + 1, days_of_week: 0, precondition_time: 9999, ..Default::default() }];
    });
    let v = r.ver();
    let id = r.send("sched-add", &format!(r#"{{"base_version":{v},{CH}}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "ok"), "{:?}", f.msg);
    let s = f.sched.unwrap();
    let new_id = now_s + 2;
    assert_eq!(s.item, ItemId::Charge(new_id), "unique against both lists, hidden items included");
    assert!(!s.read_back_failed);
    // The fresh read found the car's own item first (a `car` ver), then the add.
    assert_eq!(r.origin(ItemId::Charge(now_s)), Some("car"));
    assert_eq!(r.origin(s.item), Some("sm"));
    assert_eq!(s.ver, r.ver());
    assert!(r.car.state().charge_sched.iter().any(|c| c.id == new_id && c.start_time == 1380 && c.name.is_empty()));
    let ops = r.car.ops();
    let send = ops.iter().position(|o| *o == "send").unwrap();
    assert!(ops[..send].contains(&"drive"), "the Park gate before the write: {ops:?}");
    assert!(ops[send..].contains(&"read"), "the read-back after it: {ops:?}");
    assert_fresh_reads(&r.car);
    assert!(f.fin.unwrap().before.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_car_edit_out_of_park_writes_nothing_and_pi_only_edits_still_apply() {
    let mut r = rig();
    r.car.set(|s| {
        s.charge_sched = vec![charge(5, "Home", 60)];
        s.shift = Some(ShiftFull::D);
    });
    let raw: Vec<_> = r.car.state().charge_sched.iter().map(crate::schedules::raw_charge).collect();
    r.svc.sched.car_read(&raw, r.env.now_ms());
    let v = r.ver();
    let id = r.send("sched-edit", &format!(r#"{{"base_version":{v},"item":"ch-5",{}}}"#, CH.replace(r#""type":"charge","#, r#""type":"charge","name":"Home","#)), 0);
    let wu = r.send("warmup-set", &format!(r#"{{"base_version":{v},{WU_OFF}}}"#), 1);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Refused, "not_in_park"));
    assert!(r.sends().is_empty());
    assert!(!r.car.ops().contains(&"read"), "no list read before the gate passed");
    assert_eq!(sc(&r.fin(wu)), (ResStatus::Done, "ok"), "a Pi-only edit applies while driving");
}

#[tokio::test(start_paused = true)]
async fn a_car_edit_keeps_the_raw_name_and_a_conflict_needs_no_car() {
    let mut r = rig();
    r.car.set(|s| s.charge_sched = vec![charge(5, "Home\u{200b}", 60)]);
    let raw: Vec<_> = r.car.state().charge_sched.iter().map(crate::schedules::raw_charge).collect();
    r.svc.sched.car_read(&raw, r.env.now_ms());
    let v = r.ver();
    let body = CH.replace(r#""type":"charge","#, r#""type":"charge","name":"Home","#);
    let id = r.send("sched-edit", &format!(r#"{{"base_version":{v},"item":"ch-5",{body}}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "ok"), "{:?}", f.msg);
    assert_eq!(f.sched.unwrap().item, ItemId::Charge(5));
    let sent = r.sends();
    assert!(matches!(&sent[..], [CarCmd::ChargeScheduleAdd { id: 5, name, start: Some(1380), .. }] if name == "Home\u{200b}"), "{sent:?}");
    // An edit based on an old ver of the (now changed) item: refused before
    // any car contact.
    let ops = r.car.events().len();
    let id = r.send("sched-edit", &format!(r#"{{"base_version":{v},"item":"ch-5",{body}}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Refused, "changed_on_pi"));
    assert_eq!(f.sched.unwrap().ver, r.ver());
    assert_eq!(r.car.events().len(), ops, "the car is not touched for a conflict");
}

#[tokio::test(start_paused = true)]
async fn a_failed_fresh_read_writes_nothing() {
    let mut r = rig();
    r.car.set(|s| s.sched_reads_ok = Some(0));
    let id = r.send("sched-add", &format!(r#"{{"base_version":{},{CH}}}"#, r.ver()), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Failed, "timeout"));
    assert!(r.sends().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_read_back_failure_is_done_with_the_old_ver_until_the_next_read() {
    let mut r = rig();
    // The fresh read (two lists) works, the read-back does not.
    r.car.set(|s| s.sched_reads_ok = Some(2));
    let v = r.ver();
    let id = r.send("sched-add", &format!(r#"{{"base_version":{v},{CH}}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((sc(&f), f.msg.as_deref()), ((ResStatus::Done, "ok"), Some("Sent; not read back yet")));
    let s = f.sched.unwrap();
    assert!(s.read_back_failed);
    assert_eq!(s.ver, v, "the version before the write");
    assert_eq!(r.ver(), v, "nothing recorded yet");
    assert_eq!(r.svc.sched.view().unconfirmed.as_deref(), Some(s.item.to_string().as_str()));
    // The next complete read shows exactly the write: recorded as `sm`.
    let raw: Vec<_> = r.car.state().charge_sched.iter().map(crate::schedules::raw_charge).collect();
    r.svc.sched.car_read(&raw, r.env.now_ms());
    assert_eq!(r.origin(s.item), Some("sm"));
    assert!(r.svc.sched.view().unconfirmed.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_car_that_does_not_keep_the_change_is_car_refused_with_a_car_ver() {
    let mut r = rig();
    // The car keeps a shorter name.
    *r.car.0.on_send.lock().unwrap() = Some(Box::new(|s: &mut super::sim::CarState| {
        for c in &mut s.charge_sched {
            c.name.truncate(2);
        }
    }));
    let v = r.ver();
    let id = r.send("sched-add", &format!(r#"{{"base_version":{v},"name":"Garage",{CH}}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((sc(&f), f.msg.as_deref()), ((ResStatus::Refused, "car_refused"), Some("The car did not keep the change")));
    assert!(f.sched.is_none());
    let id = r.car.state().charge_sched[0].id;
    assert_eq!(r.origin(ItemId::Charge(id)), Some("car"));
    assert_eq!(r.ver(), v + 1);
    // I.5 v1.3.4: an earlier try with no usable answer: the words stay, though
    // the next one was answered OK.
    r.car.outcomes([SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no answer".into() }]);
    let sent = r.sends().len();
    let id = r.send("sched-add", &format!(r#"{{"base_version":{},"name":"Garage",{CH}}}"#, r.ver()), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((sc(&f), r.sends().len()), ((ResStatus::Refused, "car_refused"), sent + 2));
    assert_eq!(f.msg.as_deref(), Some("The car did not keep the change; a send got no usable reply; it may have happened"));
}

#[tokio::test(start_paused = true)]
async fn a_car_delete_is_recorded_from_the_read_back_and_a_sleeping_car_is_woken() {
    let mut r = rig();
    r.car.set(|s| s.charge_sched = vec![charge(5, "Home", 60)]);
    let raw: Vec<_> = r.car.state().charge_sched.iter().map(crate::schedules::raw_charge).collect();
    r.svc.sched.car_read(&raw, r.env.now_ms());
    r.car.set(|s| s.sleep = Sleep::Asleep);
    let id = r.send("sched-delete", &format!(r#"{{"base_version":{},"item":"ch-5"}}"#, r.ver()), 1);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "ok"), "{:?}", f.msg);
    assert!(f.fin.as_ref().unwrap().woke);
    assert_eq!(f.sched.unwrap().ver, r.ver());
    assert!(r.car.state().charge_sched.is_empty());
    assert!(r.origin(ItemId::Charge(5)).is_none(), "the deletion propagates");
    assert!(r.log().iter().any(|e| matches!(&e.kind, LogKind::Sched { origin: Origin::Sm, items_changed, .. } if items_changed == &vec!["ch-5".to_string()])));
}

#[tokio::test(start_paused = true)]
async fn a_legacy_item_edit_is_changed_on_pi_without_touching_the_car() {
    let mut r = rig();
    let id = r.send("sched-edit", &format!(r#"{{"base_version":{},"item":"lc","type":"legacy_charge","enabled":true,"minutes":60}}"#, r.ver()), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Refused, "changed_on_pi"));
    assert!(r.car.events().is_empty());
}

// ------------------------------------------------------------------ warm-up test verbs

#[tokio::test(start_paused = true)]
async fn warmup_test_start_is_park_gated_and_refused_when_positively_unplugged() {
    let mut r = rig();
    r.car.set(|s| s.charge.charging_state = Some(ChargingState::Disconnected));
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((sc(&f), f.msg.as_deref()), ((ResStatus::Refused, "precondition"), Some("Plug in the car first")));
    r.car.set(|s| {
        s.charge.charging_state = Some(ChargingState::Stopped);
        s.shift = Some(ShiftFull::D);
    });
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Refused, "not_in_park"));
    assert!(r.sends().is_empty());
    r.car.set(|s| s.shift = Some(ShiftFull::P));
    r.svc.fake_warm.st.lock().unwrap().how = Some(How::Climate);
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "ok"));
    assert_eq!(r.sends(), vec![CarCmd::Climate { on: true }]);
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.test), (Some(How::Climate), Some(id)));
    let fin = f.fin.unwrap();
    assert_eq!(fin.before.get_opt("warmup_state").and_then(|v| v.as_str()), Some("off"));
    assert_eq!(fin.after.get_opt("warmup_state").and_then(|v| v.as_str()), Some("heating"));
    assert!(f.sched.is_none(), "the test verbs carry no sched");
    // A second start while the test runs: already, nothing sent.
    let id2 = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id2)), (ResStatus::Done, "already"));
    assert_eq!(r.sends().len(), 1);
    // A cancel naming the test ends it (and the kill entry lists it).
    let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
    assert_eq!(r.fin(c).status, ResStatus::Done);
    assert!(r.svc.fake_warm.st.lock().unwrap().ending);
    assert!(r.log().iter().any(|e| matches!(&e.kind, LogKind::Kill { ids, .. } if ids.contains(&id))));
    assert_fresh_reads(&r.car);
}

/// "May be heating" cannot be saved (a full disk): nothing is sent, and the
/// final says why in plain words.
#[tokio::test(start_paused = true)]
async fn a_test_start_whose_mark_cannot_be_saved_is_not_sent() {
    // Known before the car is contacted (asleep or not, it is left alone), or
    // only right before the frame.
    for (asleep, fills_up) in [(false, false), (true, false), (false, true)] {
        let mut r = rig();
        if asleep {
            r.car.set(|s| s.sleep = Sleep::Asleep);
        }
        {
            let mut st = r.svc.fake_warm.st.lock().unwrap();
            (st.disk_full, st.disk_fills_up) = (!fills_up, fills_up);
        }
        let before = r.car.events().len();
        let id = r.send("warmup-test-start", "{}", 0);
        r.settle().await;
        let f = r.fin(id);
        assert_eq!((f.status, f.code.as_str()), (ResStatus::Failed, "internal"));
        assert_eq!(f.msg.as_deref(), Some("the Pi could not save its state (storage full or read-only)"));
        assert!(r.car.sends().is_empty());
        assert_eq!(r.car.events().len() > before, fills_up, "{:?}", r.car.ops());
        assert!(r.svc.fake_warm.st.lock().unwrap().maybe.is_none());
    }
}

/// A `warmup-test-start` the car accepted makes no read after the send (the
/// warm-up page's preconditioning status comes from telemetry): the final
/// is not held back and no BLE time is spent past the send.
#[tokio::test(start_paused = true)]
async fn a_test_start_reads_nothing_after_the_send() {
    for how in [How::Manual, How::Climate] {
        let mut r = rig();
        r.svc.fake_warm.st.lock().unwrap().how = Some(how);
        let id = r.send("warmup-test-start", "{}", 0);
        r.settle().await;
        assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
        assert_eq!(r.svc.fake_warm.st.lock().unwrap().heating, Some(how));
        let ops: Vec<_> = r.car.events().iter().map(|e| e.op).collect();
        let send = ops.iter().position(|o| *o == "send").unwrap();
        assert!(!ops[send + 1..].contains(&"read"), "{how:?}: {ops:?}");
        assert!(!ops.contains(&"wake"), "{ops:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_test_while_auto_heating_or_joining_battery_heat_sends_nothing() {
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Manual);
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "already"));
    assert!(r.svc.fake_warm.st.lock().unwrap().test.is_none(), "it stays automatic");
    {
        let mut w = r.svc.fake_warm.st.lock().unwrap();
        w.heating = None;
        w.bh_holds_manual = true;
    }
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "already"));
    assert_eq!(f.fin.unwrap().attempts, 0);
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.joined && w.test == Some(id));
    assert!(r.sends().is_empty());
}

/// Item 8: the test verbs wait for the shared manual turn without the BLE: a
/// battery-heat runner that has the turn (a safety stop) gets the BLE at once.
/// The wait ends with the turn, the deadline or a cancel.
#[tokio::test(start_paused = true)]
async fn a_test_verb_waits_for_the_manual_turn_without_the_ble() {
    for verb in ["warmup-test-start", "warmup-test-stop"] {
        let mut r = rig();
        let turn = std::sync::Arc::clone(&r.svc.fake_warm.turn);
        // A Stop with warm-up heating on record reaches the turn (with none
        // it is answered from the record before anything else).
        r.svc.fake_warm.st.lock().unwrap().heating = (verb == "warmup-test-stop").then_some(How::Climate);
        let held = Arc::clone(&turn).lock_owned().await;
        let id = r.send(verb, "{}", 0);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(r.svc.ble_mutex().try_lock().is_ok(), "{verb}: the BLE is free for the turn's holder");
        assert!(r.car.events().is_empty() && r.res(id).iter().all(|x| x.fin.is_none()), "{verb}: still waiting");
        drop(held);
        r.settle().await;
        assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"), "{verb}");
        assert_eq!(r.sends().len(), 1);

        // Never given back: the deadline ends the wait, nothing read or sent.
        let mut r = rig();
        r.svc.fake_warm.st.lock().unwrap().heating = (verb == "warmup-test-stop").then_some(How::Climate);
        let turn = std::sync::Arc::clone(&r.svc.fake_warm.turn);
        let held = turn.lock().await;
        let id = r.send(verb, "{}", 0);
        r.settle().await;
        assert_eq!(sc(&r.fin(id)), (ResStatus::Expired, "expired"), "{verb}");
        // And a cancel ends it at once.
        let id = r.send(verb, "{}", 0);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
        let _ = r.fin(c);
        r.settle().await;
        assert_eq!(sc(&r.fin(id)), (ResStatus::Cancelled, "cancelled"), "{verb}");
        assert!(r.car.events().is_empty());
        drop(held);
    }
}

#[tokio::test(start_paused = true)]
async fn warmup_test_stop_cases() {
    let mut r = rig();
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "already"));
    {
        let mut w = r.svc.fake_warm.st.lock().unwrap();
        w.heating = Some(How::Manual);
        w.bh_holds_manual = true;
    }
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((sc(&f), f.msg.as_deref()), ((ResStatus::Done, "ok"), Some("Heating continues for a battery-heat schedule")));
    assert!(r.sends().is_empty());
    {
        let mut w = r.svc.fake_warm.st.lock().unwrap();
        w.heating = Some(How::Max);
        w.bh_holds_manual = false;
    }
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    assert_eq!(r.sends(), vec![CarCmd::DefrostMax { on: false }]);
    assert_eq!(r.svc.fake_warm.st.lock().unwrap().stops, 2);
}

/// Review: a start with no usable answer, then a Stop the car refuses: the
/// next Stop still sends the off instead of answering `already`.
#[tokio::test(start_paused = true)]
async fn a_refused_stop_does_not_end_a_start_with_no_answer() {
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().how = Some(How::Climate);
    r.car.outcomes(vec![SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no answer".into() }; 3]);
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(r.fin(id).status, ResStatus::Failed);
    assert_eq!(r.svc.fake_warm.st.lock().unwrap().maybe, Some((How::Climate, Some(id))));
    r.car.0.outcomes.lock().unwrap().clear();
    let before = r.sends().len();

    r.car.outcomes([SendOutcome::Replied(CarReply::Refused("no".into()))]);
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Refused, "car_refused"));
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.maybe.is_some() && w.stops_refused == 1 && w.stops == 0);

    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    assert_eq!(r.sends()[before..], [CarCmd::Climate { on: false }, CarCmd::Climate { on: false }]);
    assert!(r.svc.fake_warm.st.lock().unwrap().maybe.is_none());
}

#[tokio::test(start_paused = true)]
async fn master_off_and_unpair_end_an_sm_test() {
    let mut r = rig();
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    r.svc.set_settings(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
    assert!(r.svc.fake_warm.st.lock().unwrap().ending);
    assert!(r.log().iter().any(|e| matches!(&e.kind, LogKind::Kill { ids, .. } if ids.contains(&id))));
    r.svc.fake_warm.st.lock().unwrap().ending = false;
    r.svc.unpair().unwrap();
    assert!(r.svc.fake_warm.st.lock().unwrap().ending);
}

// ------------------------------------------------- v1.3: answers before the wake (Q105, Q110)

fn warm_keys(f: &Res) -> (Option<String>, Option<String>) {
    let fin = f.fin.as_ref().unwrap();
    let k = |o: &sentryusb_carlink::json::Obj| o.get_opt("warmup_state").and_then(|v| v.as_str()).map(str::to_string);
    (k(&fin.before), k(&fin.after))
}

fn wakes(r: &Rig) -> usize {
    r.car.events().iter().filter(|e| e.op == "wake").count()
}

/// S.3, E.2 v1.3: a Stop with no warm-up heating on record is answered from
/// the record, before the Bluetooth check (it needs no Bluetooth), and still
/// reports `warmup_state` in `before` and `after`.
#[tokio::test(start_paused = true)]
async fn a_stop_with_nothing_on_record_needs_no_bluetooth() {
    let mut r = rig();
    r.env.car.lock().unwrap().ble = sentryusb_carlink::payload::BleState::AdapterOff;
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "already"));
    let fin = f.fin.as_ref().unwrap();
    assert_eq!((fin.attempts, fin.woke), (0, false));
    assert_eq!(warm_keys(&f), (Some("off".into()), Some("off".into())));
    assert!(r.car.events().is_empty(), "no Bluetooth at all");
    // A start still needs Bluetooth: `ble_down`, with `warmup_state` in both.
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Failed, "ble_down"));
    assert_eq!(warm_keys(&f), (Some("off".into()), Some("off".into())));
}

/// E.1, E.2 v1.3: `warmup-test-stop` never wakes. Asleep with warm-up
/// heating on record: every heating on record ends (a battery-heat run's
/// too, so it is `already`, not "Heating continues"), nothing is sent.
#[tokio::test(start_paused = true)]
async fn a_stop_on_a_sleeping_car_ends_every_heating_and_sends_nothing() {
    let mut r = rig();
    {
        let mut w = r.svc.fake_warm.st.lock().unwrap();
        w.heating = Some(How::Manual);
        w.bh_holds_manual = true;
    }
    r.car.set(|s| s.sleep = Sleep::Asleep);
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((sc(&f), f.msg.as_deref()), ((ResStatus::Done, "already"), None));
    let fin = f.fin.as_ref().unwrap();
    assert_eq!((fin.attempts, fin.woke), (0, false));
    assert_eq!(warm_keys(&f), (Some("heating".into()), Some("off".into())));
    assert_eq!(wakes(&r), 0);
    assert!(r.sends().is_empty());
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.bh_holds_manual, w.asleep_ends, w.stops), (None, false, 1, 0));
}

/// Q105, Q110 on a retry: the first off gets no usable answer and the car
/// falls asleep before the retry. The retry's gate finds it asleep: no second
/// send, no wake, and every recorded heating ends (not just the warm-up's).
#[tokio::test(start_paused = true)]
async fn a_stop_retry_on_a_car_that_fell_asleep_sends_nothing_more() {
    let mut r = rig();
    {
        let mut w = r.svc.fake_warm.st.lock().unwrap();
        w.heating = Some(How::Max);
        w.bh_holds_manual = false;
    }
    r.car.outcomes([sentryusb_tesla_ble::carlink::lease::SendOutcome::Unknown {
        why: sentryusb_tesla_ble::carlink::lease::UnknownWhy::Timeout,
        msg: "no answer".into(),
    }]);
    *r.car.0.on_send.lock().unwrap() = Some(Box::new(|s| s.sleep = Sleep::Asleep));
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "already"));
    assert!(!f.fin.as_ref().unwrap().woke);
    assert_eq!(wakes(&r), 0);
    assert_eq!(r.sends(), vec![CarCmd::DefrostMax { on: false }], "only the first send");
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.asleep_ends, w.stops), (None, 1, 0));
}

/// Q110: with heating on record and a failed BCS read, both test verbs are
/// `gear_unknown` with no wake, nothing sent and the record kept. An UNKNOWN
/// sleep state is the same for a start.
#[tokio::test(start_paused = true)]
async fn a_failed_sleep_read_with_heating_on_record_is_gear_unknown() {
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Climate);
    for verb in ["warmup-test-start", "warmup-test-stop"] {
        r.car.set(|s| s.bcs_fail = 50);
        let id = r.send(verb, "{}", 0);
        r.settle().await;
        let f = r.fin(id);
        assert_eq!(sc(&f), (ResStatus::Refused, "gear_unknown"), "{verb}");
        assert_eq!(warm_keys(&f), (Some("heating".into()), Some("heating".into())), "{verb}");
        assert_eq!(f.fin.as_ref().unwrap().attempts, 0);
    }
    r.car.set(|s| {
        s.bcs_fail = 0;
        s.sleep = Sleep::Unknown;
    });
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Refused, "gear_unknown"));
    assert_eq!(wakes(&r), 0);
    assert!(r.sends().is_empty());
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.asleep_ends), (Some(How::Climate), 0), "the record is kept");
}

/// E.2 v1.3.4: `warmup-test-stop` with the gear unreadable: `gear_unknown`,
/// nothing sent, and the heating stays on record (its end rules go on).
#[tokio::test(start_paused = true)]
async fn a_test_stop_that_cannot_read_the_gear_keeps_the_heating() {
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Climate);
    r.car.set(|s| s.drive_fail = 50);
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Refused, "gear_unknown"));
    assert!(f.msg.as_deref().is_none_or(|m| !m.contains("may have happened")));
    assert_eq!((f.fin.as_ref().unwrap().attempts, wakes(&r)), (0, 0));
    assert!(r.sends().is_empty());
    assert_eq!(r.svc.fake_warm.st.lock().unwrap().heating, Some(How::Climate));
}

/// Q110: a test start whose recorded heating ended because the car fell
/// asleep is a new start (wake, plug check, gate, its own start), not
/// `already`; an old battery-heat run on record no longer makes it join.
#[tokio::test(start_paused = true)]
async fn a_start_on_a_sleeping_car_with_heating_on_record_is_a_new_start() {
    let mut r = rig();
    {
        let mut w = r.svc.fake_warm.st.lock().unwrap();
        w.heating = Some(How::Manual);
        w.bh_holds_manual = true;
    }
    r.car.set(|s| s.sleep = Sleep::Asleep);
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "ok"));
    assert!(f.fin.as_ref().unwrap().woke);
    assert_eq!(r.sends(), vec![CarCmd::BatteryPrecondition { on: true }]);
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.asleep_ends, w.joined, w.test), (1, false, Some(id)));
}

/// Awake with heating on record: the record answers, before the plug check
/// (an "already" never needs the plug read).
#[tokio::test(start_paused = true)]
async fn an_awake_car_with_heating_on_record_is_answered_from_the_record() {
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Climate);
    r.car.set(|s| s.charge.charging_state = Some(ChargingState::Disconnected));
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "already"));
    assert_eq!(warm_keys(&f), (Some("heating".into()), Some("heating".into())));
    assert!(!r.car.events().iter().any(|e| e.op == "read"), "no plug read for an answer from the record");
    assert!(r.sends().is_empty());
}

/// E.2 "Answers before the wake" (v1.3, Q112): "Too many schedules" is
/// decided from the Pi's own list; a sleeping car is not woken or read.
#[tokio::test(start_paused = true)]
async fn too_many_schedules_on_a_sleeping_car_needs_no_wake_and_no_read() {
    let mut r = rig();
    let list: Vec<_> = (1..=63).map(|i| charge(i, "Home", 60)).collect();
    let raw: Vec<_> = list.iter().map(crate::schedules::raw_charge).collect();
    r.svc.sched.car_read(&raw, r.env.now_ms());
    r.car.set(|s| s.sleep = Sleep::Asleep);
    let v = r.ver();
    let id = r.send("sched-add", &format!(r#"{{"base_version":{v},{CH}}}"#), 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!((sc(&f), f.msg.as_deref()), ((ResStatus::Refused, "precondition"), Some("Too many schedules")));
    assert!(!f.fin.as_ref().unwrap().woke);
    assert!(r.car.events().is_empty(), "no wake, no read, no send");
}

// ------------------------------------------------- v1.3: the hold of a Stop (Q111)

/// S.3 v1.3 (Q111, I.8): the hold of `warmup-test-stop` is taken right after
/// `accepted`, whatever the final: when the off is sent, when Bluetooth is
/// down, when the car is asleep with heating on record, and when the off
/// fails. A Stop with nothing on record holds nothing back.
#[tokio::test(start_paused = true)]
async fn a_stop_holds_the_automation_whatever_its_final() {
    // Nothing on record: no hold.
    let mut r = rig();
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "already"));
    assert!(!r.svc.fake_warm.st.lock().unwrap().held);
    // Sent and done.
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Max);
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    assert!(r.svc.fake_warm.st.lock().unwrap().held);

    // Bluetooth down: the hold is saved before the Bluetooth check.
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Climate);
    r.env.car.lock().unwrap().ble = sentryusb_carlink::payload::BleState::AdapterOff;
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Failed, "ble_down"));
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.held);
    assert_eq!(w.heating, Some(How::Climate), "a failed Stop keeps the heating on record");

    // Asleep with heating on record: the record decides, the hold is set.
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Manual);
    r.car.set(|s| s.sleep = Sleep::Asleep);
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "already"));
    assert!(r.svc.fake_warm.st.lock().unwrap().held);
    assert!(r.sends().is_empty());

    // The car refuses the off: the hold stays, the heating stays on record.
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Manual);
    r.car.outcomes([sentryusb_tesla_ble::carlink::lease::SendOutcome::Replied(
        sentryusb_tesla_ble::carlink::lease::CarReply::Refused("busy".into()),
    )]);
    let id = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)).0, ResStatus::Refused);
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.held);
    assert_eq!((w.heating, w.stops), (Some(How::Manual), 0));
}

/// S.3 v1.3 (Q111, I.8): a `cancel` or master off that ends an SM test run
/// sets the same hold.
#[tokio::test(start_paused = true)]
async fn a_cancel_or_master_off_that_ends_a_test_sets_the_hold() {
    let mut r = rig();
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    assert!(!r.svc.fake_warm.st.lock().unwrap().held, "a start holds nothing");
    let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
    assert_eq!(r.fin(c).status, ResStatus::Done);
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.ending && w.held);

    let mut r = rig();
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    r.svc.set_settings(SettingsUpdate { master_on: Some(false), ..Default::default() }).unwrap();
    assert!(r.svc.fake_warm.st.lock().unwrap().held);
}

// ------------------------------- Q115, Q117 (answered in v1.3.2)

/// Q115: a `warmup-test-start` after a Stop's hold is not held back: it is
/// sent under the normal gate and plug checks and its test is not held back
/// (the warm-up re-sends it). A test that was on record when the hold was
/// taken is held back (no re-send).
#[tokio::test(start_paused = true)]
async fn q115_a_test_started_after_the_hold_is_not_held_back() {
    let mut r = rig();
    // A test runs; a Stop is taken but its off fails: the test was on record.
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    r.car.outcomes([sentryusb_tesla_ble::carlink::lease::SendOutcome::Replied(
        sentryusb_tesla_ble::carlink::lease::CarReply::Refused("busy".into()),
    )]);
    let stop = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)).0, ResStatus::Refused);
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.held && w.test_held_back, "the test on record gets no re-send");
    // A Stop that works, then "Start heating": sent, and not held back.
    let stop = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)), (ResStatus::Done, "ok"));
    assert!(r.svc.fake_warm.st.lock().unwrap().heating.is_none());
    let sends = r.sends().len();
    // The plug check still applies under the hold.
    r.car.set(|s| s.charge.charging_state = Some(ChargingState::Disconnected));
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Refused, "precondition"));
    assert_eq!(r.sends().len(), sends);
    r.car.set(|s| s.charge.charging_state = Some(ChargingState::Stopped));
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    assert_eq!(r.sends().len(), sends + 1, "the start went out under the hold");
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.held, "the hold stays for automatic heating");
    assert_eq!((w.test, w.test_held_back), (Some(id), false));
    assert_fresh_reads(&r.car);
}

/// Q117: `warmup-test-start` while automatic heating is on record under a
/// hold (a Stop whose off failed) answers `done`/`already` with nothing sent,
/// and that heating becomes this job's test run (so a `cancel` naming the job
/// ends it); the hold stays. Without a hold it stays automatic.
#[tokio::test(start_paused = true)]
async fn q117_start_heating_under_a_hold_adopts_the_automatic_heating() {
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Climate);
    r.car.outcomes([sentryusb_tesla_ble::carlink::lease::SendOutcome::Replied(
        sentryusb_tesla_ble::carlink::lease::CarReply::Refused("busy".into()),
    )]);
    let stop = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)).0, ResStatus::Refused);
    let sends = r.sends().len();
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.held && w.test.is_none() && w.heating == Some(How::Climate));
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "already"));
    assert_eq!(f.fin.as_ref().unwrap().attempts, 0);
    assert_eq!(r.sends().len(), sends, "nothing sent at that moment");
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.test, w.adopted, w.test_held_back, w.held), (Some(id), 1, false, true));
    assert_eq!(w.heating, Some(How::Climate));
    // A second start: the test runs, already, nothing more adopted.
    let id2 = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id2)), (ResStatus::Done, "already"));
    assert_eq!(r.svc.fake_warm.st.lock().unwrap().adopted, 1);
    // It is the job's test: a cancel naming it ends it.
    let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
    assert_eq!(r.fin(c).status, ResStatus::Done);
    assert!(r.svc.fake_warm.st.lock().unwrap().ending);
    assert_eq!(r.sends().len(), sends);

    // No hold: automatic heating stays automatic.
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Climate);
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "already"));
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.test, w.adopted), (None, 0));
    assert!(r.sends().is_empty());
}

// ------------------------------------------- v1.3.2: Q119 and a Stop during a start

/// Q119: `warmup-test-start` while a held-back test is on record (a Stop of
/// it whose off failed) answers `done`/`already` with nothing sent, and that
/// test becomes a test started now for the new job (a `cancel` naming the new
/// id ends it). Not for a test already ending because of a cancel.
#[tokio::test(start_paused = true)]
async fn q119_start_heating_starts_a_held_back_test_over_for_the_new_id() {
    let mut r = rig();
    let first = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(first)), (ResStatus::Done, "ok"));
    r.car.outcomes([sentryusb_tesla_ble::carlink::lease::SendOutcome::Replied(
        sentryusb_tesla_ble::carlink::lease::CarReply::Refused("busy".into()),
    )]);
    let stop = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)).0, ResStatus::Refused);
    assert!(r.svc.fake_warm.st.lock().unwrap().test_held_back);
    let sends = r.sends().len();
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    let f = r.fin(id);
    assert_eq!(sc(&f), (ResStatus::Done, "already"));
    assert_eq!(f.fin.as_ref().unwrap().attempts, 0);
    assert_eq!(r.sends().len(), sends, "nothing sent");
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.test, w.restarted, w.test_held_back, w.held), (Some(id), 1, false, true));
    // A cancel naming the old id ends nothing; one naming the new id does.
    let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, first.as_str()), 0);
    let _ = r.fin(c);
    assert!(!r.svc.fake_warm.st.lock().unwrap().ending);
    let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
    assert_eq!(r.fin(c).status, ResStatus::Done);
    assert!(r.svc.fake_warm.st.lock().unwrap().ending);
    // Now ending because of the cancel (and held back): not started over.
    r.svc.fake_warm.st.lock().unwrap().test_held_back = true;
    let id2 = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id2)), (ResStatus::Done, "already"));
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.test, w.restarted, w.ending), (Some(id), 1, true));
    assert_eq!(r.sends().len(), sends);
}

/// v1.3.2 (S.3 `warmup-test-stop`): an automatic start that has been sent
/// but has not returned yet counts as heating on record. The Stop takes the
/// hold at once, waits for the start to return, then sends the off; it never
/// answers "nothing on record" because of it.
#[tokio::test(start_paused = true)]
async fn a_stop_while_a_start_is_being_sent_waits_then_sends_the_off() {
    let mut r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    let t0 = tokio::time::Instant::now();
    // Like every real start, it sends while holding the BLE.
    let start = warm.slow_start_ble(How::Climate, Duration::from_secs(10), false, Some(r.svc.ble_mutex()));
    let stop = r.send("warmup-test-stop", "{}", 0);
    // The hold is taken while the start is still being sent.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let w = warm.st.lock().unwrap().clone();
    assert!(w.held && w.heating.is_none() && w.starting() == 1);
    assert!(r.sends().is_empty(), "nothing sent while the start is out");
    r.settle().await;
    start.await.unwrap();
    let f = r.fin(stop);
    assert_eq!(sc(&f), (ResStatus::Done, "ok"));
    assert!(t0.elapsed() >= Duration::from_secs(10), "after the start returned");
    assert!(t0.elapsed() < Duration::from_secs(12), "no wait past the start's return");
    assert_eq!(r.sends(), vec![super::heat::command(How::Climate, false)]);
    let w = warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.stops, w.held, w.busy_starts), (None, 1, true, 0));
    assert_fresh_reads(&r.car);

    // A start that comes back failed: nothing on record after it, so the
    // Stop is `already` with nothing sent; the hold stays.
    let mut r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    let sending = warm.start();
    let stop = r.send("warmup-test-stop", "{}", 0);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(r.res(stop).iter().all(|x| x.fin.is_none()), "no final while the start is out");
    drop(sending);
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)), (ResStatus::Done, "already"));
    assert!(warm.st.lock().unwrap().held);
    assert!(r.sends().is_empty());

    // A Pi page test being sent: the test it records was on record when the
    // hold was taken, so it is held back if the off then fails.
    let mut r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    let start = warm.slow_start_ble(How::Max, Duration::from_secs(3), true, Some(r.svc.ble_mutex()));
    r.car.outcomes([sentryusb_tesla_ble::carlink::lease::SendOutcome::Replied(
        sentryusb_tesla_ble::carlink::lease::CarReply::Refused("busy".into()),
    )]);
    let stop = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    start.await.unwrap();
    assert_eq!(sc(&r.fin(stop)).0, ResStatus::Refused);
    let w = warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.held, w.test_held_back), (Some(How::Max), true, true));
}

/// v1.3.2: the Stop's wait for a start being sent is bounded by its deadline
/// (`expired`, nothing sent) and ended by a cancel (`cancelled`).
#[tokio::test(start_paused = true)]
async fn a_stop_waiting_for_a_start_sends_nothing_after_its_deadline() {
    let mut r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    let start = warm.slow_start_ble(How::Manual, Duration::from_secs(600), false, Some(r.svc.ble_mutex()));
    let stop = r.send("warmup-test-stop", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)), (ResStatus::Expired, "expired"));
    assert!(r.sends().is_empty() && r.car.events().is_empty(), "nothing read or sent");
    let w = warm.st.lock().unwrap().clone();
    assert!(w.held && w.starting() == 1, "the hold stays; the start is still out");
    start.abort();

    let mut r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    let sending = warm.start();
    let stop = r.send("warmup-test-stop", "{}", 0);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, stop.as_str()), 0);
    let _ = r.fin(c);
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)), (ResStatus::Cancelled, "cancelled"));
    assert!(r.sends().is_empty());
    assert!(warm.st.lock().unwrap().held);
    drop(sending);
}

/// v1.3.2, a start that cannot get going yet: it counts as being sent while
/// it waits for the shared manual turn, whose holder (a battery-heat stop)
/// waits for the BLE. The Stop waits for the start without holding the BLE,
/// so the holder gets the BLE at once, the start then sends and returns, and
/// the Stop sends exactly one off: nobody waits for a time limit.
#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_a_queued_start_without_holding_the_ble() {
    let mut r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    let ble = r.svc.ble_mutex();
    let turn = Arc::clone(&warm.turn);
    let t0 = tokio::time::Instant::now();
    let held_turn = Arc::clone(&turn).lock_owned().await;
    // The start: being sent from its decision, then the turn, then the BLE.
    let sending = warm.start();
    let start = {
        let (turn, ble) = (Arc::clone(&turn), Arc::clone(&ble));
        tokio::spawn(async move {
            let _turn = turn.lock().await;
            let _ble = tokio::time::timeout(Duration::from_secs(5), ble.lock_owned()).await.expect("the BLE is free for the start");
            tokio::time::sleep(Duration::from_secs(1)).await;
            warm.st.lock().unwrap().heating = Some(How::Climate);
            drop(sending);
        })
    };
    let stop = r.send("warmup-test-stop", "{}", 0);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(warm.st.lock().unwrap().held, "the hold is taken while the start waits");
    // The turn holder (a battery-heat stop) needs the BLE: it gets it now.
    let holder = {
        let ble = Arc::clone(&ble);
        tokio::spawn(async move {
            let _b = tokio::time::timeout(Duration::from_secs(2), ble.lock_owned()).await.expect("the Stop does not hold the BLE while it waits");
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(held_turn);
        })
    };
    holder.await.unwrap();
    start.await.unwrap();
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)), (ResStatus::Done, "ok"));
    assert!(t0.elapsed() < Duration::from_secs(5), "no time limit ran out: {:?}", t0.elapsed());
    assert_eq!(r.sends(), vec![super::heat::command(How::Climate, false)]);
    let w = warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.stops, w.held), (None, 1, true));
}

/// v1.3.2: a `warmup-test-start` counts as being sent from its plan, before
/// the plug pre-read (a BLE read that can take seconds). A Pi page Stop
/// during that read takes the hold, and the test the start then records
/// was on record when the hold was taken, so it is held back (Q115).
#[tokio::test(start_paused = true)]
async fn a_test_start_counts_as_being_sent_before_its_plug_read() {
    let mut r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    warm.st.lock().unwrap().how = Some(How::Climate);
    *r.car.0.read_ms.lock().unwrap() = 1500;
    let id = r.send("warmup-test-start", "{}", 0);
    let mut first_sent = None;
    for _ in 0..400 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if warm.st.lock().unwrap().starting() > 0 {
            first_sent = Some(r.env.mono_ms());
            break;
        }
    }
    let first_sent = first_sent.expect("the start is marked as being sent");
    assert!(r.sends().is_empty());
    // A Pi page Stop now.
    drop(super::warmup::WarmupCtl::stop_in_flight(warm));
    assert!(warm.st.lock().unwrap().held, "a start being sent counts as heating on record");
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    let ev = r.car.events();
    let send = ev.iter().position(|e| e.op == "send").unwrap();
    let plug = ev[..send].iter().rev().find(|e| e.op == "read").expect("the plug pre-read");
    assert!(first_sent < plug.t1, "marked before the plug read ended ({first_sent} vs {}..{})", plug.t0, plug.t1);
    let w = warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.test, w.test_held_back), (Some(How::Climate), Some(id), true));
}

/// v1.3.2 with Q115: a test whose start began after the hold was taken
/// (while an earlier start was still out) is not held back.
#[tokio::test(start_paused = true)]
async fn a_test_started_after_the_hold_keeps_its_re_sends() {
    let r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    let early = warm.start();
    drop(super::warmup::WarmupCtl::stop_in_flight(warm));
    let late = warm.start();
    let id = Ulid::new(T0, [3; 10]);
    super::warmup::WarmupCtl::test_started(warm, id, How::Climate, false, Some(late.seq()));
    assert!(!warm.st.lock().unwrap().test_held_back, "began after the hold");
    super::warmup::WarmupCtl::test_started(warm, id, How::Climate, false, Some(early.seq()));
    assert!(warm.st.lock().unwrap().test_held_back, "out when the hold was taken");
    drop((early, late));
}

/// v1.3.2: the Stop's hold is taken right after `accepted`, before the job
/// gets the BLE: with the BLE busy (another job) the automation is already
/// held back while the Stop waits for it.
#[tokio::test(start_paused = true)]
async fn a_stop_takes_the_hold_before_it_gets_the_ble() {
    let mut r = rig();
    let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
    warm.st.lock().unwrap().heating = Some(How::Climate);
    let busy = r.svc.ble_mutex().lock_owned().await;
    let stop = r.send("warmup-test-stop", "{}", 0);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(warm.st.lock().unwrap().held, "held while the BLE is still busy");
    assert!(r.car.events().is_empty() && r.res(stop).iter().all(|x| x.fin.is_none()));
    drop(busy);
    r.settle().await;
    assert_eq!(sc(&r.fin(stop)), (ResStatus::Done, "ok"));
    assert_eq!(r.sends(), vec![super::heat::command(How::Climate, false)]);
}

// ---- the review of the heating commands

fn no_answer() -> SendOutcome {
    SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no answer".into() }
}

/// Item 1: `warmup-test-start` whose frame was written with no usable answer
/// leaves "may be heating", and a Stop then sends the off; one that certainly
/// did not run leaves nothing. A later refusal does not undo an earlier try
/// with no answer.
#[tokio::test(start_paused = true)]
async fn a_test_start_with_no_answer_can_be_stopped() {
    let refused = || SendOutcome::Replied(CarReply::Refused("no".into()));
    let not_written = || SendOutcome::NotSent(NotSent::Connect("out of range".into()));
    for (what, outcomes, may) in [
        ("not written", vec![not_written(); 8], false),
        ("not executed", vec![SendOutcome::NotExecuted("busy".into()); 8], false),
        ("refused", vec![refused()], false),
        ("written, no answer", vec![no_answer(); 8], true),
        ("no answer, then refused", vec![no_answer(), refused()], true),
        ("no answer, then not written", [vec![no_answer()], vec![not_written(); 8]].concat(), true),
    ] {
        let mut r = rig();
        r.svc.fake_warm.st.lock().unwrap().how = Some(How::Climate);
        r.car.outcomes(outcomes);
        let id = r.send("warmup-test-start", "{}", 0);
        r.settle().await;
        assert_ne!(sc(&r.fin(id)).0, ResStatus::Done, "{what}");
        let w = r.svc.fake_warm.st.lock().unwrap().clone();
        assert_eq!((w.heating, w.maybe), (None, may.then_some((How::Climate, Some(id)))), "{what}");
        assert_eq!(super::warmup::WarmupCtl::wire_state(&*r.svc.fake_warm), "off", "{what}: not shown as heating");
        r.car.0.outcomes.lock().unwrap().clear();
        let before = r.sends().len();
        let stop = r.send("warmup-test-stop", "{}", 0);
        r.settle().await;
        assert_eq!(sc(&r.fin(stop)), (ResStatus::Done, if may { "ok" } else { "already" }), "{what}");
        let want = if may { vec![super::heat::command(How::Climate, false)] } else { vec![] };
        assert_eq!(r.sends()[before..], want, "{what}");
        assert_eq!(r.svc.fake_warm.st.lock().unwrap().maybe, None, "{what}");
    }
    // The send's op broke after the frame was written.
    let mut r = rig();
    r.car.break_next_send(None);
    r.car.outcomes(vec![SendOutcome::NotSent(NotSent::Connect("x".into())); 8]);
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_ne!(sc(&r.fin(id)).0, ResStatus::Done);
    assert!(r.svc.fake_warm.st.lock().unwrap().maybe.is_some());
}

/// Item 2: a cancel of everything while the start's frame is out: the start
/// ran, so the final is `done`, and the test it records is ending and held
/// back (the warm-up's next pass stops it).
#[tokio::test(start_paused = true)]
async fn a_cancel_while_the_test_start_is_out_ends_its_test() {
    let mut r = rig();
    // The frame is written; the car's answer takes its way back.
    let written = Arc::new(tokio::sync::Notify::new());
    let w = Arc::clone(&written);
    *r.car.0.on_send.lock().unwrap() = Some(Box::new(move |_| w.notify_one()));
    let id = r.send("warmup-test-start", "{}", 0);
    written.notified().await;
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.maybe.is_some() && w.heating.is_none(), "the mark is there before the answer");
    let c = r.send("cancel", r#"{"all":true}"#, 0);
    let _ = r.fin(c);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.heating.is_some(), w.ending, w.test_held_back), (true, true, true));
}

/// Item 2: a cancel during the reads before the plan: the held automatic
/// heating does not become a test nobody can end.
#[tokio::test(start_paused = true)]
async fn a_cancel_before_the_plan_takes_nothing_over() {
    let mut r = rig();
    {
        let mut w = r.svc.fake_warm.st.lock().unwrap();
        (w.heating, w.held) = (Some(How::Climate), true);
    }
    *r.car.0.read_ms.lock().unwrap() = 3000;
    let id = r.send("warmup-test-start", "{}", 0);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let c = r.send("cancel", &format!(r#"{{"ids":["{}"]}}"#, id.as_str()), 0);
    let _ = r.fin(c);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Cancelled, "cancelled"));
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.test, w.adopted), (None, 0));
    assert!(r.sends().is_empty());
}

/// Item 5: a `cancel` of everything, and the off switch, reach the warm-up's
/// test also when no command of this run is there to stop (a test saved before
/// a restart).
#[tokio::test(start_paused = true)]
async fn cancel_all_reaches_a_test_with_nothing_else_to_stop() {
    let mut r = rig();
    let before = r.svc.fake_warm.st.lock().unwrap().end_calls;
    let log = r.log().len();
    let c = r.send("cancel", r#"{"all":true}"#, 0);
    assert_eq!(r.fin(c).status, ResStatus::Done);
    assert_eq!(r.svc.fake_warm.st.lock().unwrap().end_calls, before + 1);
    assert!(r.log().len() <= log + 1, "no empty kill entry");
}

/// Items 7 and 8: an off of the warm-up's own rules is on its way: the test
/// start waits for it without the BLE, then plans again and sends a new start
/// instead of answering "already" for heating that is being stopped. The same
/// when the off begins during the reads.
#[tokio::test(start_paused = true)]
async fn a_test_start_waits_for_an_off_then_starts() {
    for late in [false, true] {
        let mut r = rig();
        let warm: &'static super::warmup::FakeWarm = &r.svc.fake_warm;
        {
            let mut w = warm.st.lock().unwrap();
            (w.heating, w.how) = (Some(How::Climate), Some(How::Climate));
        }
        *r.car.0.read_ms.lock().unwrap() = 1000;
        let mut off = (!late).then(|| warm.runner_off());
        let id = r.send("warmup-test-start", "{}", 0);
        tokio::time::sleep(Duration::from_millis(300)).await;
        if late {
            assert!(r.svc.ble_mutex().try_lock().is_err(), "reading");
            off = Some(warm.runner_off());
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(r.svc.ble_mutex().try_lock().is_ok(), "late {late}: the BLE is free for the off");
        assert!(r.res(id).iter().all(|x| x.fin.is_none()) && r.sends().is_empty());
        warm.st.lock().unwrap().heating = None;
        drop(off);
        r.settle().await;
        assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"), "late {late}");
        assert_eq!(r.sends(), [super::heat::command(How::Climate, true)], "late {late}");
        assert_fresh_reads(&r.car);
    }
}

/// Review: other heating goes on record between the test start's plan and its
/// frame: the frame does not go out, and the record answers.
#[tokio::test(start_paused = true)]
async fn a_test_start_sends_nothing_when_heating_was_recorded_meanwhile() {
    let mut r = rig();
    r.svc.fake_warm.st.lock().unwrap().how = Some(How::Climate);
    *r.car.0.read_ms.lock().unwrap() = 1000;
    let id = r.send("warmup-test-start", "{}", 0);
    // BCS is read and the start planned; the charge read is going on.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    r.svc.fake_warm.st.lock().unwrap().heating = Some(How::Max);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "already"));
    assert!(r.sends().is_empty());
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert_eq!((w.heating, w.test, w.maybe), (Some(How::Max), None, None));
}

/// Review: the D.3 block is switched while the core is locked, so it can never
/// end up the other way round than the state.
#[tokio::test(start_paused = true)]
async fn the_start_block_changes_together_with_the_state() {
    let r = rig();
    let svc: &'static Service = r.svc;
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    *svc.fake_warm.on_block.lock().unwrap() = Some(Box::new(move |blocked| {
        seen.lock().unwrap().push((blocked, svc.core.try_lock().is_err()));
    }));
    let fail = || svc.with_core(|_, _| Err::<(), _>(super::core::CoreError { fatal: true, msg: "test".into() }));
    let _ = fail();
    tokio::time::advance(Duration::from_secs(61)).await;
    r.env.advance(61_000);
    svc.retry_open();
    let _ = fail();
    svc.reset().unwrap();
    assert_eq!(*calls.lock().unwrap(), [(true, true), (false, true), (true, true), (false, true)]);
}

/// Review: ending the test waits for the disk, so it comes last in a fatal
/// failure: the link is off by then, and a reopen cannot come in between (its
/// link would be switched off, and a new test ended, for good).
#[tokio::test(start_paused = true)]
async fn a_fatal_failure_switches_the_link_off_before_it_ends_the_test() {
    let r = rig();
    let svc: &'static Service = r.svc;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let s = Arc::clone(&seen);
    *svc.fake_warm.on_end.lock().unwrap() = Some(Box::new(move || {
        let off = svc.link_cfg.borrow().is_none() && svc.outbox.len() == 0;
        let blocked = svc.fake_warm.st.lock().unwrap().blocked;
        s.lock().unwrap().push((off, blocked, svc.core.try_lock().is_err()));
    }));
    svc.outbox.push(super::Msg::new(sentryusb_carlink::envelope::Topic::Res, vec![1]));
    assert!(svc.link_cfg.borrow().is_some());
    let _ = svc.with_core(|_, _| Err::<(), _>(super::core::CoreError { fatal: true, msg: "test".into() }));
    assert_eq!(*seen.lock().unwrap(), [(true, true, true)]);
    tokio::time::advance(Duration::from_secs(61)).await;
    r.env.advance(61_000);
    svc.retry_open();
    assert!(svc.link_cfg.borrow().is_some(), "the reopened link stays on");
}

/// Item 9: a storage failure of the service (D.3) ends Sentry Mate's test and
/// blocks every heating start until the state opens again; a paired Pi whose
/// state does not open at start is in that state too, one that was never
/// paired is not.
#[tokio::test(start_paused = true)]
async fn a_storage_failure_blocks_heating_starts_until_the_state_opens() {
    let mut r = rig();
    let id = r.send("warmup-test-start", "{}", 0);
    r.settle().await;
    assert_eq!(sc(&r.fin(id)), (ResStatus::Done, "ok"));
    let _ = r.svc.with_core(|_, _| Err::<(), _>(super::core::CoreError { fatal: true, msg: "test".into() }));
    let w = r.svc.fake_warm.st.lock().unwrap().clone();
    assert!(w.blocked && w.ending);
    tokio::time::advance(Duration::from_secs(61)).await;
    r.env.advance(61_000);
    r.svc.retry_open();
    assert!(!r.svc.fake_warm.st.lock().unwrap().blocked);

    for paired in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ctl");
        if paired {
            let svc = Service::for_tests(&root, Arc::new(FakeEnv::new(T0)));
            svc.pair(pair_req(&sm_key())).unwrap();
            assert!(root.join(sentryusb_carlink::state::PAIRING).exists());
            std::fs::write(root.join(sentryusb_carlink::state::PAIRING), b"not json").unwrap();
        } else {
            // Not a folder: the state cannot be opened.
            std::fs::write(&root, b"").unwrap();
        }
        let svc = Service::for_tests(&root, Arc::new(FakeEnv::new(T0)));
        assert!(svc.with_core(|_, _| Ok(())).is_err(), "paired {paired}: the state did not open");
        assert_eq!(svc.fake_warm.st.lock().unwrap().blocked, paired);
    }
}
