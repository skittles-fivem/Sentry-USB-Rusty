//! Car control piece 2, step A: the core with a fake Pi, the link against an
//! in-process fake broker, and the exclusions of the state folder.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sentryusb_carlink::caps::Bucket;
use sentryusb_carlink::encoding::Ulid;
use sentryusb_carlink::envelope::{self, Topic};
use sentryusb_carlink::json::Obj;
use sentryusb_carlink::keys::{KeyRole, PiKey, PublicKey};
use sentryusb_carlink::payload::{CarCodeProof, LogBatch, LogEntry, LogKind, Req, Res, ResStatus, Status, StatusLimits, Will};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

use super::core::{Core, LinkConfig, Out, totp_now};
use super::env::{Env as _, FakeEnv};
use super::link::{self, Host, LinkEvent, Msg, Outbox, Timing};
use super::ui::*;
use super::{HostRef, Service};
use crate::mqtt_wire::BrokerUrl;

pub(super) const T0: u64 = 1_765_390_000_000;
const VIN: &str = "5YJ3E1EA4JF000001";

pub(super) fn sm_key() -> PiKey {
    PiKey::from_seed(&[9; 32])
}

fn sm_key2() -> PiKey {
    PiKey::from_seed(&[10; 32])
}

pub(super) fn vin_h() -> String {
    sentryusb_carlink::keys::vin_h(VIN).unwrap()
}

pub(super) fn pair_req(sm: &PiKey) -> PairRequest {
    let pk = sm.public();
    PairRequest {
        broker_url: "mqtts://sm.example.com:443".into(),
        user: "carlink-c1-0123abcd".into(),
        pass: zeroize::Zeroizing::new("hunter2-broker".into()),
        car: "c1".into(),
        sm_key: pk.to_text(KeyRole::SentryMate),
        spki_pin: None,
        fingerprint: pk.fingerprint(),
        confirm: true,
        replace_fingerprint: None,
        replace_confirm: false,
    }
}

pub(super) struct Req1 {
    pub(super) id: Ulid,
    pub(super) seq: u64,
    pub(super) verb: &'static str,
    pub(super) args: Obj,
    pub(super) tier: u64,
    pub(super) car: String,
    pub(super) cc: Option<CarCodeProof>,
}

pub(super) fn req(n: u64, seq: u64, verb: &'static str, args: Obj, tier: u64) -> Req1 {
    Req1 { id: Ulid::new(T0 + n, [n as u8; 10]), seq, verb, args, tier, car: "c1".into(), cc: None }
}

pub(super) fn sys_verb(verb: &str) -> bool {
    sentryusb_carlink::check::SWITCH_EXEMPT.contains(&verb)
}

pub(super) fn seal_req(r: &Req1, key: &PiKey, now: u64) -> Vec<u8> {
    let body = Req {
        car: r.car.clone(),
        vin_h: vin_h(),
        id: r.id,
        seq: r.seq,
        verb: r.verb.into(),
        args: r.args.clone(),
        tier: r.tier,
        issued_ms: now,
        exec_deadline_ms: now + 20_000,
        // I.3 step 14a: ping, cancel and log-sync are sent as `sys` (no idem).
        actor: if sys_verb(r.verb) { "sys".into() } else { "u-0123456789ab".into() },
        // One idempotency key per id (D.5 refuses a reused one as duplicate_of).
        idem: (!sys_verb(r.verb))
            .then(|| format!("{:032x}", u128::from_be_bytes(r.id.as_str().as_bytes()[10..26].try_into().unwrap()))),
        cc: r.cc.clone(),
        late_error: None,
    };
    envelope::seal(key, Topic::Req, &body.to_bytes()).unwrap()
}

pub(super) fn open_res(bytes: &[u8], pi: &PublicKey) -> Res {
    let o = envelope::open(bytes, Topic::Res, &pi.kid(), pi).expect("a Pi-signed res");
    Res::from_obj(&o.body).unwrap()
}

pub(super) fn open_log(bytes: &[u8], pi: &PublicKey) -> LogBatch {
    let o = envelope::open(bytes, Topic::Log, &pi.kid(), pi).expect("a Pi-signed log");
    LogBatch::from_bytes(&o.payload).unwrap()
}

pub(super) fn open_status(bytes: &[u8], pi: &PublicKey) -> Status {
    let o = envelope::open(bytes, Topic::Status, &pi.kid(), pi).expect("a Pi-signed status");
    Status::from_obj(&o.body).unwrap()
}

pub(super) fn entry(b: &LogBatch, i: usize) -> LogEntry {
    LogEntry::from_line(&b.entries[i]).unwrap()
}

pub(super) fn obj(json: &str) -> Obj {
    sentryusb_carlink::json::parse_object(json.as_bytes(), &sentryusb_carlink::json::ParseOptions::PAYLOAD).unwrap()
}

pub(super) struct Pi {
    pub(super) _dir: tempfile::TempDir,
    pub(super) root: std::path::PathBuf,
    pub(super) env: Arc<FakeEnv>,
    pub(super) core: Core,
}

impl Pi {
    pub(super) fn new() -> Pi {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ctl");
        let env = Arc::new(FakeEnv::new(T0));
        let (core, outs) = Core::open(&root, &*env).unwrap();
        assert!(outs.is_empty(), "nothing is logged or published while unpaired");
        Pi { _dir: dir, root, env, core }
    }

    pub(super) fn paired() -> Pi {
        let mut pi = Pi::new();
        pi.core.pair(&pair_req(&sm_key()), &*pi.env).unwrap();
        pi
    }

    pub(super) fn pi_pub(&self) -> PublicKey {
        self.core.pi_public().unwrap()
    }

    pub(super) fn handle(&mut self, bytes: &[u8]) -> Vec<Out> {
        self.core.handle_req(bytes, &*self.env).unwrap()
    }

    /// A connection whose first status the broker acknowledged.
    pub(super) fn up(&mut self) -> Status {
        let plan = self.core.begin_connection().unwrap();
        let s = self.core.subscribed(plan.epoch, &*self.env).unwrap().unwrap();
        self.core.first_status_acked(plan.epoch).unwrap();
        open_status(&s, &self.pi_pub())
    }

    pub(super) fn reopen(self) -> Pi {
        let Pi { _dir, root, env, core } = self;
        drop(core);
        let (core, _) = Core::open(&root, &*env).unwrap();
        Pi { _dir, root, env, core }
    }

    pub(super) fn master(&mut self, on: bool) {
        let u = SettingsUpdate { master_on: Some(on), ..SettingsUpdate::default() };
        self.core.set_settings(&u, &*self.env).unwrap();
    }
}

/// The `res` messages in `outs`, opened.
pub(super) fn results(outs: &[Out], pi: &PublicKey) -> Vec<Res> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Res(b) | Out::Final { bytes: b, .. } | Out::Accepted { bytes: b, .. } => Some(open_res(b, pi)),
            _ => None,
        })
        .collect()
}

pub(super) fn logs(outs: &[Out], pi: &PublicKey) -> Vec<LogEntry> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Log(b) => Some(entry(&open_log(b, pi), 0)),
            _ => None,
        })
        .collect()
}

/// The status/page `verbs` list of this build (piece 3) for a car that is
/// not a Model X.
pub(super) fn check_verbs(verbs: &[String]) {
    assert_eq!(verbs, super::core::supported_verbs(&super::verbs::CarFacts::default()).as_slice());
    for v in ["ping", "cancel", "log-sync", "log-push-now", "rotate-key", "wake", "lock", "unlock", "climate-on", "key-remove"] {
        assert!(verbs.iter().any(|x| x == v), "{v}");
    }
    for v in ["door-open", "door-close"] {
        assert!(verbs.iter().any(|x| x == v), "{v} (E.3 door names, v1.2)");
    }
    for v in ["nearby-chargers", "key-add", "key-temporary", "auto-secure", "charge-schedule-add", "scheduled-charging"] {
        assert!(!verbs.iter().any(|x| x == v), "{v}");
    }
    // Piece 4: the six S verbs.
    for v in ["sched-add", "sched-edit", "sched-delete", "warmup-set", "warmup-test-start", "warmup-test-stop"] {
        assert!(verbs.iter().any(|x| x == v), "{v}");
    }
}

// ------------------------------------------------------------------ core

#[test]
fn unpaired_is_off_and_pairing_starts_everything_off() {
    let mut pi = Pi::new();
    assert!(pi.core.link_config().is_none(), "no link before pairing");
    let v = pi.core.view(&*pi.env);
    assert!(v.paired.is_none() && !v.control_on);
    assert!(v.groups.iter().all(|g| !g.on));
    check_verbs(&v.verbs);

    let (outs, cfg) = pi.core.pair(&pair_req(&sm_key()), &*pi.env).unwrap();
    assert_eq!(cfg.car, "c1");
    assert_eq!(cfg.topic(Topic::Req), "sentrymate-cmd/c1/req");
    let pi_pub = pi.pi_pub();
    let l = logs(&outs, &pi_pub);
    assert!(matches!(&l[0].kind, LogKind::Pair { what: sentryusb_carlink::payload::PairWhat::Paired, .. }));
    let s = pi.up();
    assert_eq!(s.car, "c1");
    assert_eq!(s.vin_h, vin_h());
    assert_eq!(s.sm_kid, sm_key().public().kid());
    assert_eq!(s.pi_kid, pi_pub.kid());
    assert_eq!(s.n, 1);
    assert!(s.prev_conn.is_none(), "no prev_conn on the first connection after pairing");
    assert!(!s.control_on);
    assert!(s.allow.is_empty());
    check_verbs(&s.verbs);
    assert!(!s.session_vcsec && !s.session_infotainment);
    assert!(s.busy.is_none() && s.warmup.is_none() && s.sched_ver.is_none());
    assert_eq!(s.version, "test-1.0");
    assert_eq!(s.log_n, l[0].n);
    // The page shows no password.
    let v = serde_json::to_string(&pi.core.view(&*pi.env)).unwrap();
    assert!(!v.contains("hunter2"));
    assert!(v.contains("\"vin_matches\":true"));
    // link.json is 0600 and holds the password; nothing else does.
    let meta = std::fs::metadata(pi.root.join("link.json")).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}

#[test]
fn a_second_connection_carries_the_first_as_prev_conn_and_n_restarts() {
    let mut pi = Pi::paired();
    let first = pi.up();
    // A failed attempt (never subscribed) does not become a prev_conn.
    let _ = pi.core.begin_connection().unwrap();
    let second = pi.up();
    assert_eq!(second.prev_conn.as_deref(), Some(first.conn.as_str()));
    assert_ne!(second.conn, first.conn);
    assert_eq!(second.n, 1);
    // prev_conn survives a restart.
    let mut pi = pi.reopen();
    let third = pi.up();
    assert_eq!(third.prev_conn.as_deref(), Some(second.conn.as_str()));
    // The will is signed for its connection.
    let plan = pi.core.begin_connection().unwrap();
    let pk = pi.pi_pub();
    let o = envelope::open(&plan.will, Topic::Will, &pk.kid(), &pk).unwrap();
    let w = Will::from_bytes(&o.payload).unwrap();
    assert_eq!(w.car, "c1");
    assert!(plan.will.len() <= 512);
}

#[test]
fn ping_with_the_master_switch_off_is_accepted_then_done() {
    let mut pi = Pi::paired();
    let pk = pi.pi_pub();
    let r = req(1, 1, "ping", Obj::new(), 0);
    let outs = pi.handle(&seal_req(&r, &sm_key(), T0));
    let res = results(&outs, &pk);
    assert_eq!(res.len(), 2);
    assert_eq!((res[0].status, res[0].code.as_str()), (ResStatus::Accepted, "ok"));
    assert_eq!((res[1].status, res[1].code.as_str()), (ResStatus::Done, "ok"));
    let log_n = res[1].fin.as_ref().unwrap().log_n;
    let l = logs(&outs, &pk);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].n, log_n);
    match &l[0].kind {
        LogKind::Cmd { id, verb, status, code, .. } => {
            assert_eq!((*id, verb.as_deref(), *status, code.as_str()), (r.id, Some("ping"), ResStatus::Done, "ok"));
        }
        k => panic!("{k:?}"),
    }
    assert!(pi.core.view(&*pi.env).connection.last_ping_ms.is_some());
    // A duplicate id: only the cached final, verbatim.
    let again = pi.handle(&seal_req(&r, &sm_key(), T0));
    assert_eq!(again.len(), 1);
    let fin = outs.iter().find_map(|o| match o {
        Out::Final { bytes, dup: false, .. } => Some(bytes.clone()),
        _ => None,
    });
    assert_eq!(again[0], Out::Res(fin.unwrap()));
    assert_eq!(pi.core.cmd_log().head().n, log_n, "a re-send is not logged again");
}

#[test]
fn drops_are_silent_counted_and_summarised_once() {
    let mut pi = Pi::paired();
    pi.handle(&seal_req(&req(1, 5, "ping", Obj::new(), 0), &sm_key(), T0));
    let head = pi.core.cmd_log().head().n;
    // Old seq, a stranger's signature, another car.
    assert!(pi.handle(&seal_req(&req(2, 5, "ping", Obj::new(), 0), &sm_key(), T0)).is_empty());
    assert!(pi.handle(&seal_req(&req(3, 6, "ping", Obj::new(), 0), &sm_key2(), T0)).is_empty());
    let mut other = req(4, 7, "ping", Obj::new(), 0);
    other.car = "c2".into();
    assert!(pi.handle(&seal_req(&other, &sm_key(), T0)).is_empty());
    let mut bad = seal_req(&req(5, 8, "ping", Obj::new(), 0), &sm_key(), T0);
    let n = bad.len();
    bad[n - 5] ^= 1;
    assert!(pi.handle(&bad).is_empty());
    assert_eq!(pi.core.cmd_log().head().n, head, "drops write nothing per envelope");
    let v = pi.core.view(&*pi.env);
    assert_eq!(v.drops.count, 4);
    let out = pi.core.flush_drops(T0 + 60_000).unwrap().unwrap();
    let Out::Log(b) = out else { panic!() };
    match entry(&open_log(&b, &pi.pi_pub()), 0).kind {
        LogKind::Dropped { count, reasons, .. } => {
            assert_eq!(count, 4);
            assert!(reasons.iter().any(|(r, _)| r == "old_seq"));
            assert!(reasons.iter().any(|(r, _)| r == "wrong_car"));
        }
        k => panic!("{k:?}"),
    }
    assert!(pi.core.flush_drops(T0 + 120_000).unwrap().is_none(), "nothing dropped since: no entry");
}

#[test]
fn unsupported_car_verbs_are_refused_unknown_verb_without_counting_caps() {
    let mut pi = Pi::paired();
    pi.master(true);
    let u = SettingsUpdate { groups: Some([("security".to_string(), true), ("access".to_string(), true)].into()), ..Default::default() };
    pi.core.set_settings(&u, &*pi.env).unwrap();
    let pk = pi.pi_pub();
    let cases = [
        ("key-temporary", "{}", 2),
        ("nearby-chargers", r#"{"count":1,"radius_km":5}"#, 0),
        ("key-add", "{}", 2),
        ("auto-secure", "{}", 1),
    ];
    for (i, (verb, args, tier)) in cases.into_iter().enumerate() {
        let r = req(10 + i as u64, 10 + i as u64, verb, obj(args), tier);
        let outs = pi.handle(&seal_req(&r, &sm_key(), T0));
        let res = results(&outs, &pk);
        assert_eq!(res.len(), 1, "{verb}: only a final, no accepted");
        assert_eq!((res[0].status, res[0].code.as_str()), (ResStatus::Refused, "unknown_verb"), "{verb}");
    }
    for b in Bucket::ALL {
        assert_eq!(pi.core.store().caps().used(b, T0), 0, "{b:?}");
    }
}

#[test]
fn an_unsynced_clock_refuses_everything() {
    let mut pi = Pi::paired();
    pi.env.set_synced(false);
    let pk = pi.pi_pub();
    let outs = pi.handle(&seal_req(&req(1, 1, "ping", Obj::new(), 0), &sm_key(), T0));
    let res = results(&outs, &pk);
    assert_eq!(res.len(), 1);
    assert_eq!((res[0].status, res[0].code.as_str()), (ResStatus::Refused, "clock_unsynced"));
    // The status says so, and car-code enrolment refuses too.
    assert!(!pi.up().clock_synced);
    let (draft, ..) = pi.core.cc_begin("Anna").unwrap();
    assert_eq!(pi.core.cc_finish(&draft, "000000", &*pi.env).unwrap_err().code, "clock_unsynced");
}

#[test]
fn rotate_key_needs_the_master_switch_then_pins_the_new_key() {
    let mut pi = Pi::paired();
    let pk = pi.pi_pub();
    let new = sm_key2().public();
    let args = || obj(&format!(r#"{{"new_pub":"{}","new_kid":"{}"}}"#, new.to_text(KeyRole::SentryMate), new.kid()));
    let outs = pi.handle(&seal_req(&req(1, 1, "rotate-key", args(), 2), &sm_key(), T0));
    assert_eq!(results(&outs, &pk)[0].code, "control_off");

    pi.master(true);
    let outs = pi.handle(&seal_req(&req(2, 2, "rotate-key", args(), 2), &sm_key(), T0));
    let res = results(&outs, &pk);
    assert_eq!(res.iter().map(|r| (r.status, r.code.as_str())).collect::<Vec<_>>(), vec![(ResStatus::Accepted, "ok"), (ResStatus::Done, "ok")]);
    let l = logs(&outs, &pk);
    assert!(matches!(&l[0].kind, LogKind::Rotate { new_kid, .. } if *new_kid == new.kid()));
    assert!(matches!(&l[1].kind, LogKind::Cmd { .. }));
    assert_eq!(pi.core.store().pairing().unwrap().sm_pub, new);
    assert!(pi.core.store().settings().master_on, "the rotation keeps the master switch");
    // The old key is dropped from now on; the new one works (its seq starts afresh).
    assert!(pi.handle(&seal_req(&req(3, 3, "ping", Obj::new(), 0), &sm_key(), T0)).is_empty());
    let res = results(&pi.handle(&seal_req(&req(4, 1, "ping", Obj::new(), 0), &sm_key2(), T0)), &pk);
    assert_eq!(res[1].status, ResStatus::Done);
    assert_eq!(pi.up().sm_kid, new.kid());
    // The same key again: done/already.
    let res = results(&pi.handle(&seal_req(&req(5, 2, "rotate-key", args(), 2), &sm_key2(), T0)), &pk);
    assert_eq!(res[1].code, "already");
}

#[test]
fn the_car_code_switch_makes_rotate_key_need_a_code() {
    let mut pi = Pi::paired();
    pi.master(true);
    let (draft, slot, _uri, _secret) = pi.core.cc_begin("Anna").unwrap();
    let code = totp_now(&draft.secret[..], T0);
    pi.core.cc_finish(&draft, &code, &*pi.env).unwrap();
    pi.core.cc_required(true, &*pi.env).unwrap();
    // The last slot cannot go while the switch is on.
    assert_eq!(pi.core.cc_remove(&slot, &*pi.env).unwrap_err().status, 409);
    let new = sm_key2().public();
    let args = obj(&format!(r#"{{"new_pub":"{}","new_kid":"{}"}}"#, new.to_text(KeyRole::SentryMate), new.kid()));
    let pk = pi.pi_pub();
    let res = results(&pi.handle(&seal_req(&req(1, 1, "rotate-key", args.clone(), 2), &sm_key(), T0)), &pk);
    assert_eq!((res.len(), res[0].code.as_str()), (1, "car_code_needed"));
    // With the code of the next step it goes through.
    pi.env.advance(30_000);
    let mut r = req(2, 2, "rotate-key", args, 2);
    r.cc = Some(CarCodeProof { slot: slot.clone(), code: totp_now(&draft.secret[..], T0 + 30_000) });
    let res = results(&pi.handle(&seal_req(&r, &sm_key(), T0 + 30_000)), &pk);
    assert_eq!(res[1].code, "ok");
    let s = pi.up();
    assert!(s.car_code_required);
    assert_eq!(s.car_code_slots, 1);
}

#[test]
fn log_sync_answers_then_hands_out_paced_batches() {
    let mut pi = Pi::paired();
    for i in 1..=25u64 {
        pi.env.advance(7_000);
        let now = pi.env.now_ms();
        let res = results(&pi.handle(&seal_req(&req(i, i, "ping", Obj::new(), 0), &sm_key(), now)), &pi.pi_pub());
        assert_eq!(res[1].status, ResStatus::Done);
    }
    let pk = pi.pi_pub();
    pi.env.advance(7_000);
    let now = pi.env.now_ms();
    let outs = pi.handle(&seal_req(&req(100, 100, "log-sync", obj(r#"{"from_n":1}"#), 0), &sm_key(), now));
    assert_eq!(results(&outs, &pk)[1].status, ResStatus::Done);
    let Some(Out::LogSync { from_n, upto_n }) = outs.last().cloned() else { panic!("{outs:?}") };
    assert_eq!((from_n, upto_n), (1, pi.core.cmd_log().head().n));
    let (b1, next) = pi.core.log_batch(from_n, upto_n).unwrap().unwrap();
    let Out::Log(b1) = b1 else { panic!() };
    let b1 = open_log(&b1, &pk);
    assert_eq!((b1.first_n, b1.entries.len(), next), (1, 20, 21));
    let (b2, next) = pi.core.log_batch(next, upto_n).unwrap().unwrap();
    let Out::Log(b2) = b2 else { panic!() };
    assert_eq!(open_log(&b2, &pk).first_n, 21);
    assert!(next > upto_n);
}

#[test]
fn a_command_received_before_a_restart_gets_the_restart_answer() {
    let pi = Pi::paired();
    let r = req(1, 1, "ping", Obj::new(), 0);
    let bytes = seal_req(&r, &sm_key(), T0);
    let pk = pi.pi_pub();
    // The receipt is saved, then the Pi stops before answering.
    let root = pi.root.clone();
    let Pi { _dir, env, core, .. } = pi;
    drop(core);
    {
        let dir = sentryusb_carlink::state::StateDir::new(&root, None).unwrap();
        let mut store = sentryusb_carlink::state::Store::open(dir, T0).unwrap();
        let local = sentryusb_carlink::check::Local { busy: false, sched_queue_full: false, control_on: true, supported: &|r| super::core::supported_this_build(r, &super::verbs::CarFacts::default()), groups_off: &[] };
        let out = sentryusb_carlink::check::check(&bytes, &mut store, sentryusb_carlink::check::Clock { now_ms: T0, synced: true }, &local).unwrap();
        assert!(matches!(out, sentryusb_carlink::check::Outcome::Accept(_)));
    }
    let (core, boot) = Core::open(&root, &*env).unwrap();
    assert!(matches!(logs(&boot, &pk)[0].kind, LogKind::Boot { .. }));
    let mut pi = Pi { _dir, root, env, core };
    let res = results(&pi.handle(&bytes), &pk);
    assert_eq!(res.len(), 1);
    assert_eq!((res[0].status, res[0].code.as_str()), (ResStatus::Failed, "internal"));
    assert_eq!(res[0].msg.as_deref(), Some(sentryusb_carlink::check::RESTART_MSG));
}

#[test]
fn unpair_keeps_the_log_and_the_pi_key() {
    let mut pi = Pi::paired();
    let pk = pi.pi_pub();
    pi.handle(&seal_req(&req(1, 1, "ping", Obj::new(), 0), &sm_key(), T0));
    let head = pi.core.cmd_log().head().n;
    pi.core.unpair(&*pi.env).unwrap();
    assert!(pi.core.link_config().is_none());
    assert!(!pi.root.join("link.json").exists());
    assert_eq!(pi.core.cmd_log().head().n, head + 1, "the unpair is logged");
    assert!(pi.core.cmd_log().verify().is_ok());
    // Envelopes are dropped now, and nothing is published.
    assert!(pi.handle(&seal_req(&req(2, 2, "ping", Obj::new(), 0), &sm_key(), T0)).is_empty());
    // Pairing again keeps the Pi key (SPEC-Q55).
    pi.core.pair(&pair_req(&sm_key()), &*pi.env).unwrap();
    assert_eq!(pi.pi_pub(), pk);
    // A new Pi key replaces it.
    let (_, cfg) = pi.core.new_pi_key(&*pi.env).unwrap();
    assert!(cfg.is_some());
    assert_ne!(pi.pi_pub(), pk);
    let page = pi.core.log_page(None, 3).unwrap();
    assert_eq!(page.entries.len(), 3);
    assert!(page.more);
    assert_eq!(page.entries[0].kind, "pair");
    assert!(page.entries[0].n > page.entries[1].n);
    assert!(pi.core.log_verify().ok);
}

#[test]
fn pairing_checks_the_tick_the_fingerprint_the_vin_and_a_replace() {
    let mut pi = Pi::new();
    let mut r = pair_req(&sm_key());
    r.confirm = false;
    assert_eq!(pi.core.pair(&r, &*pi.env).unwrap_err().status, 400);
    let mut r = pair_req(&sm_key());
    r.fingerprint = sm_key2().public().fingerprint();
    assert_eq!(pi.core.pair(&r, &*pi.env).unwrap_err().status, 400);
    let mut r = pair_req(&sm_key());
    r.sm_key = PiKey::from_seed(&[3; 32]).public().to_text(KeyRole::Pi);
    assert!(pi.core.pair(&r, &*pi.env).unwrap_err().message.contains("Pi's key"));
    let mut r = pair_req(&sm_key());
    r.broker_url = "mqtt://sm.example.com".into();
    assert_eq!(pi.core.pair(&r, &*pi.env).unwrap_err().status, 400);
    *pi.env.vin.lock().unwrap() = None;
    assert_eq!(pi.core.pair(&pair_req(&sm_key()), &*pi.env).unwrap_err().status, 409);
    *pi.env.vin.lock().unwrap() = Some(VIN.into());
    let mut r = pair_req(&sm_key());
    r.spki_pin = Some("ab".repeat(32));
    pi.core.pair(&r, &*pi.env).unwrap();
    assert_eq!(pi.core.link_config().unwrap().pin, Some([0xab; 32]));
    // Re-pair: refused without the replace tick and the current fingerprint.
    let r2 = pair_req(&sm_key2());
    assert_eq!(pi.core.pair(&r2, &*pi.env).unwrap_err().status, 409);
    let mut r2 = pair_req(&sm_key2());
    r2.replace_confirm = true;
    r2.replace_fingerprint = Some(sm_key().public().fingerprint());
    pi.core.pair(&r2, &*pi.env).unwrap();
    assert!(!pi.core.store().settings().master_on);
    // A changed VIN shows on the page.
    *pi.env.vin.lock().unwrap() = Some("5YJ3E1EA4JF000002".into());
    assert!(!pi.core.view(&*pi.env).paired.unwrap().vin_matches);
}

#[test]
fn the_status_says_why_bluetooth_or_schedules_are_off() {
    use sentryusb_carlink::payload::{BleState, BleWhy, SchedOff};
    let mut pi = Pi::paired();
    pi.up();
    let pk = pi.pi_pub();
    let next = |pi: &mut Pi| {
        pi.env.advance(2_000);
        pi.core.status_if_due(&*pi.env).unwrap().map(|o| match o {
            Out::Status { bytes, .. } => {
                assert!(bytes.len() <= Topic::Status.size_cap());
                open_status(&bytes, &pk)
            }
            _ => panic!(),
        })
    };
    let set_ble = |pi: &Pi, ble, why| {
        let mut c = pi.env.car.lock().unwrap();
        (c.ble, c.ble_why) = (ble, why);
    };
    set_ble(&pi, BleState::Error, None);
    let s = next(&mut pi).unwrap();
    assert_eq!((s.ble, s.ble_why, s.sched_off), (BleState::Error, None, None));
    // A changed reason alone makes a status, at most one per 2 s.
    for why in BleWhy::ALL {
        set_ble(&pi, BleState::Error, Some(why));
        let s = next(&mut pi).unwrap();
        assert_eq!((s.ble, s.ble_why), (BleState::Error, Some(why)));
        // It flaps: not within 2 s, and back again means nothing to send.
        set_ble(&pi, BleState::Error, None);
        assert!(pi.core.status_if_due(&*pi.env).unwrap().is_none(), "too soon");
        set_ble(&pi, BleState::Error, Some(why));
        assert!(next(&mut pi).is_none(), "nothing changed");
    }
    // Only ever next to `error`.
    for ble in [BleState::Connected, BleState::NoKey] {
        set_ble(&pi, ble, Some(BleWhy::Paused));
        assert_eq!(next(&mut pi).unwrap().ble_why, None);
    }

    // No zone while the Schedules switch is off: the switch is the reason.
    let info = Arc::new(Mutex::new(super::sched::SchedInfo::default()));
    pi.core.set_sched_info(Arc::clone(&info));
    let tz = |unknown| info.lock().unwrap().tz_unknown = unknown;
    let groups = |pi: &mut Pi, on| {
        let g = [("schedules".to_string(), on), ("charging".to_string(), true)].into();
        pi.core.set_settings(&SettingsUpdate { groups: Some(g), ..Default::default() }, &*pi.env).unwrap();
    };
    tz(true);
    groups(&mut pi, false);
    let s = next(&mut pi).unwrap();
    assert_eq!((s.allow, s.sched_off), (vec!["charging".to_string()], None));
    groups(&mut pi, true);
    let s = next(&mut pi).unwrap();
    assert_eq!((s.allow, s.sched_off), (vec!["charging".to_string()], Some(SchedOff::TzUnknown)));
    tz(false);
    let s = next(&mut pi).unwrap();
    assert_eq!((s.allow, s.sched_off), (vec!["charging".to_string(), "schedules".to_string()], None));

    // The longest status still fits its envelope with room to spare.
    pi.master(true);
    info.lock().unwrap().warmup = Some(sentryusb_carlink::payload::WarmupLive {
        state: sentryusb_carlink::payload::WarmupState::Error,
        test: false,
        how: None,
        msg: Some("\u{1F697}".repeat(200)),
        pack_min_dc: Some(-289),
        pack_max_dc: Some(-289),
        in_window: false,
        plugged_in: Some(false),
        held: true,
        since_ms: T0,
        age_ms: Some(T0),
    });
    set_ble(&pi, BleState::Error, Some(BleWhy::RepairRequired));
    pi.env.advance(2_000);
    let Some(Out::Status { bytes, .. }) = pi.core.status_if_due(&*pi.env).unwrap() else { panic!() };
    let s = open_status(&bytes, &pk);
    assert!(s.warmup.is_some() && s.ble_why.is_some());
    assert!(bytes.len() + 800 <= Topic::Status.size_cap(), "{}", bytes.len());
}

#[test]
fn master_off_logs_a_kill_and_status_follows_the_switches() {
    let mut pi = Pi::paired();
    let first = pi.up();
    assert!(pi.core.status_if_due(&*pi.env).unwrap().is_none(), "nothing changed, too soon");
    pi.master(true);
    let u = SettingsUpdate { groups: Some([("schedules".to_string(), true), ("charging".to_string(), true)].into()), ..Default::default() };
    pi.core.set_settings(&u, &*pi.env).unwrap();
    assert!(pi.core.status_if_due(&*pi.env).unwrap().is_none(), "at most one per 2 s");
    pi.env.advance(2_000);
    let Some(Out::Status { bytes, .. }) = pi.core.status_if_due(&*pi.env).unwrap() else { panic!() };
    let s = open_status(&bytes, &pi.pi_pub());
    assert_eq!(s.n, first.n + 1);
    assert!(s.control_on);
    assert_eq!(s.allow, vec!["charging", "schedules"]);
    pi.env.advance(2_000);
    assert!(pi.core.status_if_due(&*pi.env).unwrap().is_none());
    pi.env.advance(30_000);
    assert!(pi.core.status_if_due(&*pi.env).unwrap().is_some(), "every 30 s regardless");
    let pk = pi.pi_pub();
    let outs = pi.core.set_settings(&SettingsUpdate { master_on: Some(false), ..Default::default() }, &*pi.env).unwrap();
    assert!(matches!(logs(&outs, &pk)[0].kind, LogKind::Kill { .. }));
    let bad = SettingsUpdate { groups: Some([("basic".to_string(), true)].into()), ..Default::default() };
    assert_eq!(pi.core.set_settings(&bad, &*pi.env).unwrap_err().status, 400);
    let bad = LimitsUpdate { all_per_min: Some(Some(0)), ..Default::default() };
    let bad = SettingsUpdate { limits: Some(bad), ..Default::default() };
    assert_eq!(pi.core.set_settings(&bad, &*pi.env).unwrap_err().status, 400);
}

/// D.7: `access_used_hour` is a pure count, with no limit set and above 3.
#[test]
fn the_status_counts_openings_without_a_limit() {
    let mut pi = Pi::paired();
    let u = SettingsUpdate { master_on: Some(true), groups: Some([("access".to_string(), true)].into()), ..Default::default() };
    pi.core.set_settings(&u, &*pi.env).unwrap();
    for i in 1..=8u64 {
        let r = req(i, i, "unlock", Obj::new(), 2);
        let now = pi.env.now_ms();
        let outs = pi.handle(&seal_req(&r, &sm_key(), now));
        let job = outs.iter().find_map(|o| if let Out::Run(j) = o { Some(j.clone()) } else { None }).expect("runs");
        let done = super::exec::CarResult {
            status: ResStatus::Refused,
            code: "not_in_park".into(),
            msg: None,
            woke: false,
            attempts: 0,
            before: Obj::new(),
            after: Obj::new(),
            may_have_run: false,
            sched: None,
        };
        pi.core.finish_car(&job, &done, &*pi.env).unwrap();
    }
    assert_eq!(pi.up().access_used_hour, 8);
}

/// D.7 `limits`: always sent, as really in force, and a change is sent as soon
/// as a status may go out.
#[test]
fn the_status_shows_the_limits_and_a_change_is_sent_at_once() {
    let mut pi = Pi::paired();
    assert_eq!(pi.up().limits, Some(StatusLimits::default()));
    let set = |pi: &mut Pi, l: LimitsUpdate| {
        pi.core.set_settings(&SettingsUpdate { limits: Some(l), ..Default::default() }, &*pi.env).unwrap();
        pi.env.advance(2_000);
        let pk = pi.pi_pub();
        pi.core.status_if_due(&*pi.env).unwrap().map(|o| match o {
            Out::Status { bytes, .. } => open_status(&bytes, &pk).limits.unwrap(),
            o => panic!("{o:?}"),
        })
    };
    let l = LimitsUpdate { opening_per_h: Some(Some(0)), ..Default::default() };
    let mut want = StatusLimits { opening_per_h: Some(0), ..Default::default() };
    assert_eq!(set(&mut pi, l), Some(want));
    let l = LimitsUpdate { risky_per_h: Some(Some(6)), all_per_min: Some(Some(30)), ..Default::default() };
    (want.risky_per_h, want.all_per_min) = (Some(6), Some(30));
    assert_eq!(set(&mut pi, l.clone()), Some(want));
    assert_eq!(set(&mut pi, l), None, "nothing changed");
    // After a restart too: what is in force, not what was typed.
    let mut pi = pi.reopen();
    assert_eq!(pi.up().limits, Some(want));
    let l = LimitsUpdate { opening_per_h: Some(None), ..Default::default() };
    want.opening_per_h = None;
    assert_eq!(set(&mut pi, l), Some(want));
}

#[test]
fn the_master_switch_cannot_go_on_unpaired() {
    let mut pi = Pi::new();
    let u = SettingsUpdate { master_on: Some(true), ..Default::default() };
    assert_eq!(pi.core.set_settings(&u, &*pi.env).unwrap_err().code, "not_paired");
}

#[test]
fn pins_parse_as_hex_with_colons_spaces_and_either_case() {
    use super::core::parse_pin;
    let colons = format!("{}AB", "Ab:".repeat(31));
    assert_eq!(parse_pin(&colons).unwrap(), [0xab; 32]);
    assert_eq!(parse_pin(&"0F ".repeat(32)).unwrap(), [0x0f; 32]);
    assert_eq!(parse_pin(&"0f".repeat(32)).unwrap(), [0x0f; 32]);
    // v1.2 (B.2, `encoding.json` `spki_pin`): base64 is refused.
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    assert!(parse_pin(&b64).is_err());
    assert!(parse_pin("abcd").is_err());
}

// ------------------------------------------------------------------ service

#[test]
fn the_service_reports_a_failed_state_and_connects_nothing() {
    let dir = tempfile::tempdir().unwrap();
    // A file where the folder should be: the state cannot open.
    let root = dir.path().join("ctl");
    std::fs::write(&root, b"x").unwrap();
    let svc = Service::for_tests(&root, Arc::new(FakeEnv::new(T0)));
    let v = svc.view();
    assert_eq!(v.state, "failed");
    assert!(svc.link_config().is_none());
    assert_eq!(svc.set_settings_now(SettingsUpdate::default()).unwrap_err().code, "not_running");
}

#[test]
fn service_pairing_turns_the_link_on_and_unpair_turns_it_off() {
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
    assert!(svc.link_config().is_none());
    let v = svc.pair(pair_req(&sm_key())).unwrap();
    assert!(v.paired.is_some());
    assert_eq!(svc.link_config().unwrap().car, "c1");
    assert_eq!(svc.outbox().len(), 1, "the pair entry waits for the link");
    // Car codes through the service: begin, a wrong code, the right one.
    let e = svc.cc_begin("Anna").unwrap();
    let json = serde_json::to_value(&e).unwrap();
    assert!(json["uri"].as_str().unwrap().starts_with("otpauth://totp/"));
    assert_eq!(svc.cc_finish(&e.token, "000000").unwrap_err().status, 400);
    let secret = super::lock(&svc.enrol).as_ref().unwrap().draft.secret.to_vec();
    assert_eq!(svc.cc_finish("wrong-token", &totp_now(&secret, T0)).unwrap_err().status, 409);
    let v = svc.cc_finish(&e.token, &totp_now(&secret, T0)).unwrap();
    assert_eq!(v.car_codes.slots.len(), 1);
    assert!(!serde_json::to_string(&v).unwrap().contains(e.secret.as_str()));
    let v = svc.unpair().unwrap();
    assert!(v.paired.is_none());
    assert!(svc.link_config().is_none());
    assert_eq!(svc.outbox().len(), 0);
    assert!(svc.log_verify().ok);
}

// ------------------------------------------------------------------ exclusions

#[test]
fn backups_and_the_support_bundle_never_name_the_control_folder() {
    for (name, src) in [("backup.rs", include_str!("../backup.rs")), ("support.rs", include_str!("../support.rs"))] {
        assert!(!src.contains("sentry-mate-control"), "{name}");
        assert!(!src.contains("carlink"), "{name}");
    }
    assert_eq!(super::DIR_NAME, "sentry-mate-control");
}

// ------------------------------------------------------------------ the link

fn fast() -> Timing {
    Timing {
        connect: Duration::from_secs(5),
        ping_every: Duration::from_secs(25),
        silent: Duration::from_secs(75),
        puback: Duration::from_millis(600),
        handle: Duration::from_secs(5),
        healthy_after: Duration::from_secs(60),
        backoff_min: Duration::from_millis(300),
        backoff_max: Duration::from_secs(2),
        tick: Duration::from_millis(50),
    }
}

fn plain_cfg(port: u16, car: &str) -> LinkConfig {
    LinkConfig {
        broker: BrokerUrl { tls: false, host: "127.0.0.1".into(), port },
        user: "carlink-c1-0123abcd".into(),
        pass: zeroize::Zeroizing::new("pw".into()),
        pin: None,
        car: car.into(),
    }
}

/// One raw MQTT packet as the broker sees it.
#[derive(Debug, Clone)]
struct Raw {
    header: u8,
    body: Vec<u8>,
}

struct Conn<S> {
    s: S,
    buf: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Conn<S> {
    async fn read(&mut self) -> Option<Raw> {
        loop {
            if self.buf.len() >= 2 {
                let mut len = 0usize;
                let mut i = 1;
                let mut complete = false;
                while i < self.buf.len() && i <= 4 {
                    let b = self.buf[i];
                    len |= ((b & 0x7f) as usize) << (7 * (i - 1));
                    i += 1;
                    if b & 0x80 == 0 {
                        complete = true;
                        break;
                    }
                }
                if complete && self.buf.len() >= i + len {
                    let header = self.buf[0];
                    let body = self.buf[i..i + len].to_vec();
                    self.buf.drain(..i + len);
                    return Some(Raw { header, body });
                }
            }
            let mut chunk = [0u8; 4096];
            match tokio::time::timeout(Duration::from_secs(5), self.s.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
                Ok(Ok(n)) => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    async fn write(&mut self, b: &[u8]) {
        let _ = self.s.write_all(b).await;
    }

    async fn publish_in(&mut self, topic: &str, payload: &[u8], id: u16) {
        self.write(&crate::mqtt_wire::publish_packet(topic, payload, 1, false, false, id)).await;
    }

    async fn puback(&mut self, id: u16) {
        self.write(&[0x40, 2, (id >> 8) as u8, id as u8]).await;
    }
}

fn read_str(b: &[u8], at: &mut usize) -> Vec<u8> {
    let n = u16::from_be_bytes([b[*at], b[*at + 1]]) as usize;
    let s = b[*at + 2..*at + 2 + n].to_vec();
    *at += 2 + n;
    s
}

#[derive(Debug)]
struct Connect {
    flags: u8,
    keepalive: u16,
    client_id: String,
    will_topic: String,
    will: Vec<u8>,
    user: String,
    pass: String,
}

fn parse_connect(r: &Raw) -> Connect {
    assert_eq!(r.header, 0x10);
    let b = &r.body;
    assert_eq!(&b[..7], &[0, 4, b'M', b'Q', b'T', b'T', 4]);
    let flags = b[7];
    let keepalive = u16::from_be_bytes([b[8], b[9]]);
    let mut at = 10;
    let client_id = String::from_utf8(read_str(b, &mut at)).unwrap();
    let (mut will_topic, mut will) = (String::new(), Vec::new());
    if flags & 0x04 != 0 {
        will_topic = String::from_utf8(read_str(b, &mut at)).unwrap();
        will = read_str(b, &mut at);
    }
    let user = String::from_utf8(read_str(b, &mut at)).unwrap();
    let pass = String::from_utf8(read_str(b, &mut at)).unwrap();
    Connect { flags, keepalive, client_id, will_topic, will, user, pass }
}

#[derive(Debug, Clone)]
struct Pub {
    topic: String,
    id: u16,
    dup: bool,
    retain: bool,
    qos: u8,
    payload: Vec<u8>,
}

fn parse_pub(r: &Raw) -> Option<Pub> {
    if r.header >> 4 != 3 {
        return None;
    }
    let mut at = 0;
    let topic = String::from_utf8(read_str(&r.body, &mut at)).unwrap();
    let qos = (r.header >> 1) & 3;
    let id = if qos > 0 {
        let id = u16::from_be_bytes([r.body[at], r.body[at + 1]]);
        at += 2;
        id
    } else {
        0
    };
    Some(Pub { topic, id, dup: r.header & 0x08 != 0, retain: r.header & 1 != 0, qos, payload: r.body[at..].to_vec() })
}

/// Accept CONNECT and SUBSCRIBE; answer SUBACK with `grant`.
async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(c: &mut Conn<S>, grant: u8) -> (Connect, Vec<(String, u8)>) {
    let connect = parse_connect(&c.read().await.expect("CONNECT"));
    c.write(&[0x20, 2, 0, 0]).await;
    let sub = c.read().await.expect("SUBSCRIBE");
    assert_eq!(sub.header, 0x82);
    let id = u16::from_be_bytes([sub.body[0], sub.body[1]]);
    let mut at = 2;
    let mut topics = Vec::new();
    while at < sub.body.len() {
        let t = String::from_utf8(read_str(&sub.body, &mut at)).unwrap();
        topics.push((t, sub.body[at]));
        at += 1;
    }
    c.write(&[0x90, 3, (id >> 8) as u8, id as u8, grant]).await;
    (connect, topics)
}

/// The next PUBLISH from the client (skipping PINGREQ and PUBACK).
async fn next_pub<S: AsyncRead + AsyncWrite + Unpin>(c: &mut Conn<S>) -> Option<Pub> {
    loop {
        let r = c.read().await?;
        if let Some(p) = parse_pub(&r) {
            return Some(p);
        }
    }
}

/// A host that records what the link asks.
#[derive(Default)]
struct TestHost {
    epoch: AtomicU64,
    fail: AtomicBool,
    handled: AtomicBool,
    reqs: Mutex<Vec<Vec<u8>>>,
    events: Mutex<Vec<LinkEvent>>,
    outbox: Arc<Outbox>,
    acked_status: Mutex<Vec<u64>>,
    acked_res: Mutex<Vec<String>>,
}

impl Host for TestHost {
    fn begin_connection(&self) -> Result<super::core::ConnectPlan, String> {
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(super::core::ConnectPlan { epoch, will: format!("WILL-{epoch}").into_bytes() })
    }
    fn subscribed(&self, epoch: u64) -> Result<Option<Vec<u8>>, String> {
        Ok(Some(format!("STATUS-{epoch}").into_bytes()))
    }
    fn first_status_acked(&self, epoch: u64) {
        self.acked_status.lock().unwrap().push(epoch);
    }
    fn res_acked(&self, ack: String) {
        self.acked_res.lock().unwrap().push(ack);
    }
    fn handle_req(&self, payload: Vec<u8>) -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(100));
        if self.fail.load(Ordering::SeqCst) {
            return Err("disk full".into());
        }
        self.reqs.lock().unwrap().push(payload.clone());
        self.outbox.push(Msg::new(Topic::Res, [b"RES-".as_slice(), &payload].concat()));
        self.handled.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn event(&self, ev: LinkEvent) {
        self.events.lock().unwrap().push(ev);
    }
}

fn start_link(cfg: LinkConfig, host: Arc<TestHost>) -> (watch::Sender<Option<LinkConfig>>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = watch::channel(Some(cfg));
    let outbox = host.outbox.clone();
    let task = tokio::spawn(link::run(rx, host, outbox, fast()));
    (tx, task)
}

async fn accept(l: &TcpListener) -> Conn<tokio::net::TcpStream> {
    let (s, _) = tokio::time::timeout(Duration::from_secs(10), l.accept()).await.expect("a connection").unwrap();
    Conn { s, buf: Vec::new() }
}

#[tokio::test]
async fn link_connects_with_a_will_subscribes_once_and_sends_status_first() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost::default());
    host.outbox.push(Msg::new(Topic::Log, b"LOG-1".to_vec()));
    let (_tx, task) = start_link(plain_cfg(port, "c1"), host.clone());
    let mut c = accept(&l).await;
    let (connect, topics) = handshake(&mut c, 1).await;
    // Clean session, will without QoS or retain, user + password.
    assert_eq!(connect.flags, 0x02 | 0x04 | 0x80 | 0x40);
    assert_eq!(connect.keepalive, 30);
    assert_eq!(connect.client_id, "smpi-c1");
    assert_eq!(connect.will_topic, "sentrymate-cmd/c1/will");
    assert_eq!(connect.will, b"WILL-1");
    assert_eq!((connect.user.as_str(), connect.pass.as_str()), ("carlink-c1-0123abcd", "pw"));
    assert_eq!(topics, vec![("sentrymate-cmd/c1/req".to_string(), 1)]);
    let first = next_pub(&mut c).await.unwrap();
    assert_eq!((first.topic.as_str(), first.payload.as_slice()), ("sentrymate-cmd/c1/status", b"STATUS-1".as_slice()));
    let second = next_pub(&mut c).await.unwrap();
    assert_eq!((second.topic.as_str(), second.payload.as_slice()), ("sentrymate-cmd/c1/log", b"LOG-1".as_slice()));
    for p in [&first, &second] {
        assert_eq!((p.qos, p.retain, p.dup), (1, false, false));
    }
    assert!(host.events.lock().unwrap().iter().any(|e| matches!(e, LinkEvent::Up { epoch: 1, .. })));
    task.abort();
}

#[tokio::test]
async fn puback_only_after_the_host_saved_the_request() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost::default());
    let (_tx, task) = start_link(plain_cfg(port, "c1"), host.clone());
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let st = next_pub(&mut c).await.unwrap();
    c.puback(st.id).await;
    // Another topic is acknowledged and ignored.
    c.publish_in("sentrymate-cmd/c1/other", b"X", 76).await;
    c.publish_in("sentrymate-cmd/c1/req", b"REQ", 77).await;
    let mut acks = Vec::new();
    let res = loop {
        let r = c.read().await.expect("packet");
        if r.header == 0x40 {
            let id = u16::from_be_bytes([r.body[0], r.body[1]]);
            if id == 77 {
                assert!(host.handled.load(Ordering::SeqCst), "PUBACK before the host returned");
            }
            acks.push(id);
        } else if let Some(p) = parse_pub(&r) {
            break p;
        }
    };
    assert_eq!(acks, vec![76, 77]);
    assert_eq!(res.payload, b"RES-REQ");
    assert_eq!(host.reqs.lock().unwrap().as_slice(), &[b"REQ".to_vec()]);
    task.abort();
}

#[tokio::test]
async fn a_failing_host_gets_no_puback_and_the_link_reconnects() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost { fail: AtomicBool::new(true), ..TestHost::default() });
    let (_tx, task) = start_link(plain_cfg(port, "c1"), host.clone());
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let st = next_pub(&mut c).await.unwrap();
    c.puback(st.id).await;
    c.publish_in("sentrymate-cmd/c1/req", b"REQ", 5).await;
    // The connection closes with no PUBACK.
    while let Some(r) = c.read().await {
        assert_ne!(r.header, 0x40, "no PUBACK for a request that was not saved");
    }
    let started = std::time::Instant::now();
    let mut c2 = accept(&l).await;
    assert!(started.elapsed() >= Duration::from_millis(250), "backoff before reconnecting");
    let (connect, _) = handshake(&mut c2, 1).await;
    assert_eq!(connect.will, b"WILL-2", "each connection signs its own will");
    assert!(host.events.lock().unwrap().iter().any(|e| matches!(e, LinkEvent::Down { error: Some(m), .. } if m.contains("Could not save"))));
    task.abort();
}

#[tokio::test]
async fn unacknowledged_results_go_again_with_dup_but_statuses_do_not() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost::default());
    let (_tx, task) = start_link(plain_cfg(port, "c1"), host.clone());
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let st = next_pub(&mut c).await.unwrap();
    assert_eq!(st.payload, b"STATUS-1");
    c.publish_in("sentrymate-cmd/c1/req", b"A", 9).await;
    let res = next_pub(&mut c).await.unwrap();
    assert_eq!((res.payload.as_slice(), res.dup), (b"RES-A".as_slice(), false));
    // Neither is acknowledged; the broker goes away (a takeover looks the same).
    drop(c);
    let mut c2 = accept(&l).await;
    handshake(&mut c2, 1).await;
    let mut seen = Vec::new();
    for _ in 0..2 {
        let p = next_pub(&mut c2).await.unwrap();
        c2.puback(p.id).await;
        seen.push((p.payload, p.dup, p.retain));
    }
    assert_eq!(seen, vec![(b"STATUS-2".to_vec(), false, false), (b"RES-A".to_vec(), true, false)]);
    task.abort();
}

#[tokio::test]
async fn a_missing_puback_closes_the_connection() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost::default());
    let (_tx, task) = start_link(plain_cfg(port, "c1"), host.clone());
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let started = std::time::Instant::now();
    let _ = next_pub(&mut c).await.unwrap();
    // Never acknowledged: the Pi closes within the PUBACK limit plus a tick.
    while c.read().await.is_some() {}
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(host.events.lock().unwrap().iter().any(|e| matches!(e, LinkEvent::Down { error: Some(m), .. } if m.contains("acknowledge"))));
    task.abort();
}

#[tokio::test]
async fn a_refused_subscription_is_an_error_with_backoff() {
    for grant in [0x00u8, 0x80] {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let host = Arc::new(TestHost::default());
        let (_tx, task) = start_link(plain_cfg(port, "c1"), host.clone());
        let mut c = accept(&l).await;
        handshake(&mut c, grant).await;
        while c.read().await.is_some() {}
        let started = std::time::Instant::now();
        let _c2 = accept(&l).await;
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert!(host.events.lock().unwrap().iter().any(|e| matches!(e, LinkEvent::Down { error: Some(m), .. } if m.contains("command topic"))));
        task.abort();
    }
}

#[tokio::test]
async fn a_new_config_disconnects_cleanly_and_none_turns_the_link_off() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost::default());
    let (tx, task) = start_link(plain_cfg(port, "c1"), host.clone());
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let _ = next_pub(&mut c).await;
    tx.send(None).unwrap();
    let mut got_disconnect = false;
    while let Some(r) = c.read().await {
        got_disconnect |= r.header == 0xE0;
    }
    assert!(got_disconnect, "DISCONNECT first, so SM gets no will for an owner's change");
    for _ in 0..100 {
        if host.events.lock().unwrap().last() == Some(&LinkEvent::Off) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(host.events.lock().unwrap().last(), Some(&LinkEvent::Off));
    task.abort();
}

#[test]
fn the_outbox_drops_logs_first_and_forgets_on_clear() {
    let o = Outbox::default();
    for i in 0..link::OUTBOX_MAX_MSGS {
        let t = if i % 2 == 0 { Topic::Log } else { Topic::Res };
        o.push(Msg::new(t, vec![i as u8]));
    }
    o.push(Msg::new(Topic::Res, vec![0xff]));
    assert_eq!(o.len(), link::OUTBOX_MAX_MSGS);
    assert_eq!(o.dropped(), 1);
    let q: VecDeque<Msg> = o.snapshot().into();
    assert_eq!(q.front().unwrap().bytes, vec![1], "the oldest log went first");
    o.clear();
    assert_eq!(o.len(), 0);
}

async fn tls_broker(listener: TcpListener) -> (tokio::task::JoinHandle<()>, [u8; 32], Arc<AtomicBool>) {
    sentryusb_tls::ensure_provider();
    let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_der = made.cert.der().clone();
    let spki = crate::mqtt_wire::spki_sha256(&cert_der).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let reached = Arc::new(AtomicBool::new(false));
    let r = reached.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((s, _)) = listener.accept().await else { return };
            if let Ok(tls) = acceptor.accept(s).await {
                let mut c = Conn { s: tls, buf: Vec::new() };
                handshake(&mut c, 1).await;
                r.store(true, Ordering::SeqCst);
                while c.read().await.is_some() {}
            }
        }
    });
    (task, spki, reached)
}

#[tokio::test]
async fn the_spki_pin_admits_only_that_key() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (broker, spki, reached) = tls_broker(l).await;
    let cfg = |pin| LinkConfig {
        broker: BrokerUrl { tls: true, host: "localhost".into(), port },
        user: "u".into(),
        pass: zeroize::Zeroizing::new("p".into()),
        pin,
        car: "c1".into(),
    };
    // Pinned: accepted although the certificate is self-signed.
    let host = Arc::new(TestHost::default());
    let (_tx, task) = start_link(cfg(Some(spki)), host.clone());
    for _ in 0..200 {
        if reached.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(reached.load(Ordering::SeqCst));
    task.abort();
    // A wrong pin, or no pin (system trust), is refused in the TLS handshake.
    for pin in [Some([0u8; 32]), None] {
        reached.store(false, Ordering::SeqCst);
        let host = Arc::new(TestHost::default());
        let (_tx, task) = start_link(cfg(pin), host.clone());
        let mut refused = false;
        for _ in 0..200 {
            if host.events.lock().unwrap().iter().any(|e| matches!(e, LinkEvent::Down { error: Some(m), .. } if m.contains("TLS"))) {
                refused = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(refused, "{pin:?}");
        assert!(!reached.load(Ordering::SeqCst));
        task.abort();
    }
    broker.abort();
}

/// The next `n` publishes, each acknowledged; none retained.
async fn collect(c: &mut Conn<tokio::net::TcpStream>, n: usize) -> Vec<Pub> {
    let mut v = Vec::new();
    while v.len() < n {
        let p = next_pub(c).await.expect("publish");
        c.puback(p.id).await;
        assert!(!p.retain);
        v.push(p);
    }
    v
}

/// P4.6 end to end: with the master switch and the `schedules` group on,
/// the retained `sched` after the first status is shared and carries the Pi
/// items; a Pi change makes one `sched` log entry and a new `sched` with a
/// higher `ver` and `n`; the status names `sched_ver`.
#[tokio::test]
async fn a_shared_sched_follows_the_first_status_and_a_pi_change_is_logged_then_published() {
    use sentryusb_carlink::{encoding::ItemId, payload::ItemBody};
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
    svc.pair(pair_req(&sm_key())).unwrap();
    let u = SettingsUpdate { master_on: Some(true), groups: Some([("schedules".to_string(), true)].into()), ..Default::default() };
    svc.set_settings_now(u).unwrap();
    let pk = svc.with_core(|c, _| Ok(c.pi_public().unwrap())).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (_tx, rx) = watch::channel(Some(plain_cfg(port, "c1")));
    let host: Arc<dyn Host> = Arc::new(HostRef(svc));
    let task = tokio::spawn(link::run(rx, host, svc.outbox().clone(), fast()));
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let open_sched = |p: &Pub| -> serde_json::Value {
        let o = envelope::open(&p.payload, Topic::Sched, &pk.kid(), &pk).unwrap();
        serde_json::from_slice(&o.payload).unwrap()
    };
    let mut first = None;
    while first.is_none() {
        let p = next_pub(&mut c).await.unwrap();
        c.puback(p.id).await;
        if p.topic.ends_with("/sched") {
            assert!(p.retain);
            first = Some(open_sched(&p));
        }
    }
    let first = first.unwrap();
    assert_eq!(first["shared"], true);
    assert_eq!(first["tz"], "Europe/Amsterdam");
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "wu");
    let ver0 = first["ver"].as_u64().unwrap();
    let n0 = first["n"].as_u64().unwrap();

    // A Pi change (the battery-heat file gained a schedule).
    let body = ItemBody::BatteryHeat { name: None, days: 2, start: 360, max_minutes: None, one_time: true, times: None, target_dc: None, start_below_dc: None, enabled: true };
    svc.fake_sources.items.lock().unwrap().push((ItemId::BatteryHeat(1_765_000_000), body));
    env.advance(3_000);
    svc.sched_tick();
    let mut sched = None;
    let mut logged = None;
    while sched.is_none() || logged.is_none() {
        let p = next_pub(&mut c).await.unwrap();
        c.puback(p.id).await;
        match p.topic.rsplit('/').next().unwrap() {
            "sched" => sched = Some(open_sched(&p)).filter(|v| v["ver"].as_u64() > Some(ver0)),
            "log" => {
                let b = open_log(&p.payload, &pk);
                for i in 0..b.entries.len() {
                    // Earlier `sched` entries (the pairing's sharing change) come first.
                    if let LogKind::Sched { ver, origin, items_changed } = entry(&b, i).kind {
                        if ver > ver0 {
                            logged = Some((ver, origin, items_changed));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let sched = sched.unwrap();
    let (ver, origin, items) = logged.unwrap();
    assert_eq!(ver, ver0 + 1);
    assert_eq!(origin, sentryusb_carlink::payload::Origin::Pi);
    assert_eq!(items, vec!["bh-1765000000".to_string()]);
    assert_eq!(sched["ver"].as_u64(), Some(ver0 + 1));
    assert!(sched["n"].as_u64().unwrap() > n0);
    assert_eq!(svc.sched.info().lock().unwrap().sched_ver, Some(ver0 + 1), "the status's sched_ver");
    task.abort();
}

/// S.2 v1.3 (Q108) on the fake broker: when the count of hidden battery-heat
/// schedules changes, a fresh `sched` goes out with `pi_invalid`, the same
/// `ver` and a new `n`; back to 0 it is absent again.
#[tokio::test]
async fn a_change_of_pi_invalid_alone_publishes_with_the_same_ver() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
    svc.pair(pair_req(&sm_key())).unwrap();
    let u = SettingsUpdate { master_on: Some(true), groups: Some([("schedules".to_string(), true)].into()), ..Default::default() };
    svc.set_settings_now(u).unwrap();
    svc.sched_tick();
    let pk = svc.with_core(|c, _| Ok(c.pi_public().unwrap())).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (_tx, rx) = watch::channel(Some(plain_cfg(port, "c1")));
    let host: Arc<dyn Host> = Arc::new(HostRef(svc));
    let task = tokio::spawn(link::run(rx, host, svc.outbox().clone(), fast()));
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let open_sched = |p: &Pub| -> serde_json::Value {
        let o = envelope::open(&p.payload, Topic::Sched, &pk.kid(), &pk).unwrap();
        serde_json::from_slice(&o.payload).unwrap()
    };
    let mut first = None;
    while first.is_none() {
        let p = next_pub(&mut c).await.unwrap();
        c.puback(p.id).await;
        if p.topic.ends_with("/sched") {
            first = Some(open_sched(&p));
        }
    }
    let first = first.unwrap();
    assert!(first.get("pi_invalid").is_none(), "absent rather than 0");
    let (ver0, n0) = (first["ver"].as_u64().unwrap(), first["n"].as_u64().unwrap());
    for (count, want) in [(2u64, Some(2u64)), (0, None)] {
        svc.fake_sources.invalid.store(count, Ordering::SeqCst);
        env.advance(3_000);
        svc.sched_tick();
        let mut next = None;
        while next.is_none() {
            let p = next_pub(&mut c).await.unwrap();
            c.puback(p.id).await;
            if p.topic.ends_with("/sched") {
                next = Some(open_sched(&p));
            }
        }
        let next = next.unwrap();
        assert_eq!(next["pi_invalid"].as_u64(), want);
        assert_eq!(next["ver"].as_u64(), Some(ver0), "the count alone keeps ver");
        assert!(next["n"].as_u64().unwrap() > n0);
    }
    task.abort();
}

/// S.3 step 1/3 end to end: a `warmup-set` from Sentry Mate on the fake broker
/// is `accepted`, then the new retained `sched` (with the edit, `origin:"sm"`)
/// goes out before the final, whose `sched.ver` is that list's `ver`; the log
/// has the `sched` entry before the command's `cmd` entry.
#[tokio::test]
async fn an_sm_edit_publishes_the_new_sched_before_its_final() {
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
    svc.pair(pair_req(&sm_key())).unwrap();
    let u = SettingsUpdate { master_on: Some(true), groups: Some([("schedules".to_string(), true)].into()), ..Default::default() };
    svc.set_settings_now(u).unwrap();
    svc.sched_tick();
    let pk = svc.with_core(|c, _| Ok(c.pi_public().unwrap())).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (_tx, rx) = watch::channel(Some(plain_cfg(port, "c1")));
    let host: Arc<dyn Host> = Arc::new(HostRef(svc));
    let task = tokio::spawn(link::run(rx, host, svc.outbox().clone(), fast()));
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let open_sched = |p: &Pub| -> serde_json::Value {
        let o = envelope::open(&p.payload, Topic::Sched, &pk.kid(), &pk).unwrap();
        serde_json::from_slice(&o.payload).unwrap()
    };
    let mut ver0 = None;
    while ver0.is_none() {
        let p = next_pub(&mut c).await.unwrap();
        c.puback(p.id).await;
        if p.topic.ends_with("/sched") {
            ver0 = open_sched(&p)["ver"].as_u64();
        }
    }
    let ver0 = ver0.unwrap();
    let args = format!(
        r#"{{"base_version":{ver0},"on":false,"mode":"once","low_dc":44,"high_dc":211,"target_dc":200,"how":"climate","start":300,"end":480,"days":127}}"#
    );
    let r = req(1, 1, "warmup-set", obj(&args), 1);
    c.publish_in("sentrymate-cmd/c1/req", &seal_req(&r, &sm_key(), T0), 1).await;
    let mut seen: Vec<(String, Option<serde_json::Value>, Option<Res>)> = Vec::new();
    while !seen.iter().any(|(_, _, res)| res.as_ref().is_some_and(|x| x.fin.is_some())) {
        let p = tokio::time::timeout(std::time::Duration::from_secs(10), next_pub(&mut c)).await.unwrap().unwrap();
        c.puback(p.id).await;
        let t = p.topic.rsplit('/').next().unwrap().to_string();
        match t.as_str() {
            "sched" => {
                assert!(p.retain);
                seen.push((t, Some(open_sched(&p)), None));
            }
            "res" => seen.push((t, None, Some(open_res(&p.payload, &pk)))),
            "log" => {
                let b = open_log(&p.payload, &pk);
                for i in 0..b.entries.len() {
                    let k = match entry(&b, i).kind {
                        LogKind::Sched { .. } => "log:sched",
                        LogKind::Cmd { .. } => "log:cmd",
                        _ => "log",
                    };
                    seen.push((k.to_string(), None, None));
                }
            }
            _ => seen.push((t, None, None)),
        }
    }
    let fin_at = seen.iter().position(|(_, _, r)| r.as_ref().is_some_and(|x| x.fin.is_some())).unwrap();
    let fin = seen[fin_at].2.clone().unwrap();
    assert_eq!((fin.status, fin.code.as_str()), (ResStatus::Done, "ok"));
    let rs = fin.sched.unwrap();
    assert_eq!((rs.ver, rs.item), (ver0 + 1, sentryusb_carlink::encoding::ItemId::Warmup));
    let sched_at = seen
        .iter()
        .position(|(_, s, _)| s.as_ref().is_some_and(|s| s["ver"].as_u64() == Some(ver0 + 1)))
        .expect("the new sched");
    assert!(sched_at < fin_at, "sched before the final: {:?}", seen.iter().map(|x| &x.0).collect::<Vec<_>>());
    let s = seen[sched_at].1.clone().unwrap();
    let wu = s["items"].as_array().unwrap().iter().find(|i| i["id"] == "wu").unwrap().clone();
    assert_eq!((wu["origin"].as_str(), wu["how"].as_str(), wu["mode"].as_str()), (Some("sm"), Some("climate"), Some("once")));
    assert_eq!(s["origin"], "sm");
    let accepted_at = seen.iter().position(|(_, _, r)| r.as_ref().is_some_and(|x| x.status == ResStatus::Accepted)).unwrap();
    assert!(accepted_at < sched_at);
    let ls = seen.iter().position(|(t, _, _)| t == "log:sched");
    let lc = seen.iter().position(|(t, _, _)| t == "log:cmd");
    if let (Some(ls), Some(lc)) = (ls, lc) {
        assert!(ls < lc, "the sched entry before the cmd entry");
    }
    task.abort();
}

/// S.3 step 2/3, I.8 on the fake broker: a car-item edit (`sched-add` on the
/// simulated car) publishes the new `sched` (the item with `origin:"sm"`)
/// before its final, whose `sched.ver` is that list's `ver`.
#[tokio::test]
async fn a_car_item_edit_publishes_the_new_sched_before_its_final() {
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    env.follow_tokio();
    let car = super::sim::SimCar::new(env.clone());
    *car.0.read_ms.lock().unwrap() = 5;
    *car.0.send_ms.lock().unwrap() = 5;
    let svc = Service::for_tests_with(&dir.path().join("ctl"), env.clone(), Arc::new(car.clone()), None);
    svc.pair(pair_req(&sm_key())).unwrap();
    let groups = sentryusb_carlink::registry::Group::SWITCHABLE.iter().map(|g| (g.as_str().to_string(), true)).collect();
    svc.set_settings_now(SettingsUpdate { master_on: Some(true), groups: Some(groups), ..Default::default() }).unwrap();
    svc.sched_tick();
    let pk = svc.with_core(|c, _| Ok(c.pi_public().unwrap())).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (_tx, rx) = watch::channel(Some(plain_cfg(port, "c1")));
    let host: Arc<dyn Host> = Arc::new(HostRef(svc));
    let task = tokio::spawn(link::run(rx, host, svc.outbox().clone(), fast()));
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let open_sched = |p: &Pub| -> serde_json::Value {
        let o = envelope::open(&p.payload, Topic::Sched, &pk.kid(), &pk).unwrap();
        serde_json::from_slice(&o.payload).unwrap()
    };
    let mut ver0 = None;
    while ver0.is_none() {
        let p = next_pub(&mut c).await.unwrap();
        c.puback(p.id).await;
        if p.topic.ends_with("/sched") {
            ver0 = open_sched(&p)["ver"].as_u64();
        }
    }
    let ver0 = ver0.unwrap();
    let args = format!(
        r#"{{"base_version":{ver0},"type":"charge","days":62,"start":1380,"one_time":false,"enabled":true,"lat":52370216,"lon":4895168}}"#
    );
    let r = req(1, 1, "sched-add", obj(&args), 0);
    c.publish_in("sentrymate-cmd/c1/req", &seal_req(&r, &sm_key(), T0), 1).await;
    let mut seen: Vec<(Option<serde_json::Value>, Option<Res>)> = Vec::new();
    while !seen.iter().any(|(_, res)| res.as_ref().is_some_and(|x| x.fin.is_some())) {
        let p = tokio::time::timeout(Duration::from_secs(20), next_pub(&mut c)).await.unwrap();
        let p = p.unwrap_or_else(|| panic!("the link ended: {seen:?}"));
        c.puback(p.id).await;
        match p.topic.rsplit('/').next().unwrap() {
            "sched" => seen.push((Some(open_sched(&p)), None)),
            "res" => seen.push((None, Some(open_res(&p.payload, &pk)))),
            _ => {}
        }
    }
    let fin_at = seen.iter().position(|(_, r)| r.as_ref().is_some_and(|x| x.fin.is_some())).unwrap();
    let fin = seen[fin_at].1.clone().unwrap();
    assert_eq!((fin.status, fin.code.as_str()), (ResStatus::Done, "ok"), "{:?}", fin.msg);
    let rs = fin.sched.unwrap();
    let sched_at = seen
        .iter()
        .position(|(s, _)| s.as_ref().is_some_and(|s| s["ver"].as_u64() == Some(rs.ver)))
        .expect("the new sched");
    assert!(sched_at < fin_at, "sched before the final");
    let s = seen[sched_at].0.clone().unwrap();
    let id = rs.item.to_string();
    let item = s["items"].as_array().unwrap().iter().find(|i| i["id"] == id.as_str()).unwrap().clone();
    assert_eq!(item["origin"], "sm");
    task.abort();
}

/// End to end: the real service behind the link, a ping, a refused car
/// verb and a forged envelope.
#[tokio::test]
async fn end_to_end_ping_refusal_and_a_silent_drop() {
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
    svc.pair(pair_req(&sm_key())).unwrap();
    let pk = svc.with_core(|c, _| Ok(c.pi_public().unwrap())).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (_tx, rx) = watch::channel(Some(plain_cfg(port, "c1")));
    let host: Arc<dyn Host> = Arc::new(HostRef(svc));
    let task = tokio::spawn(link::run(rx, host, svc.outbox().clone(), fast()));
    let mut c = accept(&l).await;
    let (connect, _) = handshake(&mut c, 1).await;
    // The will verifies with the Pi key.
    let o = envelope::open(&connect.will, Topic::Will, &pk.kid(), &pk).unwrap();
    let will = Will::from_bytes(&o.payload).unwrap();
    let st = next_pub(&mut c).await.unwrap();
    c.puback(st.id).await;
    assert_eq!(st.topic, "sentrymate-cmd/c1/status");
    let status = open_status(&st.payload, &pk);
    assert_eq!(status.conn, will.conn);
    assert!(!status.control_on);
    // S.2/P4.6: the retained `sched` right after the first status; not shared
    // while the master switch is off.
    let sp = next_pub(&mut c).await.unwrap();
    c.puback(sp.id).await;
    assert_eq!(sp.topic, "sentrymate-cmd/c1/sched");
    assert!(sp.retain, "sched is the only retained topic");
    let o = envelope::open(&sp.payload, Topic::Sched, &pk.kid(), &pk).unwrap();
    let sched: serde_json::Value = serde_json::from_slice(&o.payload).unwrap();
    assert_eq!(sched["shared"], false);
    assert_eq!(sched["items"], serde_json::json!([]));
    assert_eq!((sched["n"].as_u64(), sched["ver"].as_u64()), (Some(1), Some(1)));
    let pair_log = next_pub(&mut c).await.unwrap();
    c.puback(pair_log.id).await;
    assert_eq!(pair_log.topic, "sentrymate-cmd/c1/log");

    c.publish_in("sentrymate-cmd/c1/req", &seal_req(&req(1, 1, "ping", Obj::new(), 0), &sm_key(), T0), 1).await;
    let got = collect(&mut c, 3).await;
    let topics: Vec<&str> = got.iter().map(|p| p.topic.rsplit('/').next().unwrap()).collect();
    assert_eq!(topics, vec!["res", "res", "log"]);
    assert_eq!(open_res(&got[0].payload, &pk).status, ResStatus::Accepted);
    assert_eq!(open_res(&got[1].payload, &pk).status, ResStatus::Done);

    c.publish_in("sentrymate-cmd/c1/req", &seal_req(&req(2, 2, "key-add", Obj::new(), 0), &sm_key(), T0), 2).await;
    let got = collect(&mut c, 2).await;
    let r = open_res(&got[0].payload, &pk);
    assert_eq!((r.status, r.code.as_str()), (ResStatus::Refused, "unknown_verb"));

    // A forged envelope: acknowledged at the MQTT level, answered by nothing.
    c.publish_in("sentrymate-cmd/c1/req", &seal_req(&req(3, 3, "ping", Obj::new(), 0), &sm_key2(), T0), 3).await;
    c.publish_in("sentrymate-cmd/c1/req", &seal_req(&req(4, 4, "ping", Obj::new(), 0), &sm_key(), T0), 4).await;
    let got = collect(&mut c, 3).await;
    let r = open_res(&got[0].payload, &pk);
    assert_eq!(r.seq, 4, "nothing was published for the forged one");
    assert_eq!(svc.view().drops.count, 1);
    task.abort();
}

// ------------------------------------------------------------------ review fixes (piece 2)

/// A Pi whose state writes fail once armed: the `n`th write after arming.
struct Hooked {
    pi: Pi,
    arm: Arc<AtomicU64>,
}

fn hooked() -> Hooked {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ctl");
    let env = Arc::new(FakeEnv::new(T0));
    let arm = Arc::new(AtomicU64::new(0));
    let a = arm.clone();
    let hook: sentryusb_carlink::state::PreWrite = Arc::new(move || {
        // 0: never fail; k > 1: count down; 1: fail this write (and stay armed).
        match a.load(Ordering::SeqCst) {
            0 => Ok(()),
            1 => Err(std::io::Error::other("disk failed")),
            k => {
                a.store(k - 1, Ordering::SeqCst);
                Ok(())
            }
        }
    });
    let (core, _) = Core::open_with(&root, &*env, Some(hook)).unwrap();
    Hooked { pi: Pi { _dir: dir, root, env, core }, arm }
}

/// The finals in `outs`: (id, dup, opened).
fn finals(outs: &[Out], pi: &PublicKey) -> Vec<(Ulid, bool, Res)> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Final { id, bytes, dup } => Some((*id, *dup, open_res(bytes, pi))),
            _ => None,
        })
        .collect()
}

#[test]
fn a_store_failure_after_the_receipt_stops_the_service_and_the_restart_answers() {
    // Writes while handling a ping: 1 received, 2 accepted, 3 final; a wake:
    // 1 received, 2 its count and `idem`, 3 accepted.
    for (verb, fail_at) in ["ping", "wake"].into_iter().flat_map(|v| (1..=3u64).map(move |n| (v, n))) {
        let mut h = hooked();
        h.pi.core.pair(&pair_req(&sm_key()), &*h.pi.env).unwrap();
        let u = SettingsUpdate { master_on: Some(true), groups: Some([("security".to_string(), true)].into()), ..Default::default() };
        h.pi.core.set_settings(&u, &*h.pi.env).unwrap();
        let pk = h.pi.pi_pub();
        let r = req(1, 1, verb, Obj::new(), 0);
        h.arm.store(fail_at, Ordering::SeqCst);
        let e = h.pi.core.handle_req(&seal_req(&r, &sm_key(), T0), &*h.pi.env).unwrap_err();
        h.arm.store(0, Ordering::SeqCst);
        // Before the receipt is saved nothing is owed (SPEC-Q47); after it, the
        // service must stop so the restart answers (SPEC-Q62).
        assert_eq!(e.fatal, fail_at > 1, "fail_at {fail_at}: {}", e.msg);
        let Hooked { pi, .. } = h;
        let head = pi.core.cmd_log().head().n;
        let Pi { _dir, root, env, core } = pi;
        drop(core);
        let (core, boot) = Core::open(&root, &*env).unwrap();
        let f = finals(&boot, &pk);
        if fail_at == 1 {
            assert!(f.is_empty(), "fail_at 1: nothing was received");
            continue;
        }
        // Exactly one final for the id: the restart answer, with its cmd entry.
        assert_eq!(f.len(), 1, "fail_at {fail_at}: {f:?}");
        assert_eq!(f[0].0, r.id);
        assert_eq!((f[0].2.status, f[0].2.code.as_str()), (ResStatus::Failed, "internal"));
        let l = logs(&boot, &pk);
        assert!(l.iter().any(|e| matches!(&e.kind, LogKind::Cmd { id, .. } if *id == r.id)), "fail_at {fail_at}");
        assert!(core.cmd_log().head().n > head);
        // A duplicate now gets the cached final, nothing new.
        let mut pi = Pi { _dir, root, env, core };
        let again = pi.handle(&seal_req(&r, &sm_key(), T0));
        assert_eq!(results(&again, &pk), vec![f[0].2.clone()]);
    }
}

#[test]
fn a_command_orphaned_by_a_restart_is_answered_and_logged_at_start() {
    let pi = Pi::paired();
    let pk = pi.pi_pub();
    let r = req(1, 1, "ping", Obj::new(), 0);
    let bytes = seal_req(&r, &sm_key(), T0);
    let Pi { _dir, root, env, core } = pi;
    drop(core);
    {
        let dir = sentryusb_carlink::state::StateDir::new(&root, None).unwrap();
        let mut store = sentryusb_carlink::state::Store::open(dir, T0).unwrap();
        let local = sentryusb_carlink::check::Local { busy: false, sched_queue_full: false, control_on: true, supported: &|r| super::core::supported_this_build(r, &super::verbs::CarFacts::default()), groups_off: &[] };
        sentryusb_carlink::check::check(&bytes, &mut store, sentryusb_carlink::check::Clock { now_ms: T0, synced: true }, &local).unwrap();
    }
    let (core, boot) = Core::open(&root, &*env).unwrap();
    let f = finals(&boot, &pk);
    assert_eq!(f.len(), 1);
    assert_eq!((f[0].0, f[0].1), (r.id, false));
    assert_eq!(f[0].2.msg.as_deref(), Some(sentryusb_carlink::check::RESTART_MSG));
    let l = logs(&boot, &pk);
    assert!(matches!(l[0].kind, LogKind::Boot { .. }));
    assert!(matches!(&l[1].kind, LogKind::Cmd { id, status: ResStatus::Failed, .. } if *id == r.id));
    assert_eq!(f[0].2.fin.as_ref().unwrap().log_n, l[1].n);
    // Not answered twice: the next start has nothing owed but the unacknowledged re-send.
    drop(core);
    let (core, boot) = Core::open(&root, &*env).unwrap();
    let f = finals(&boot, &pk);
    assert_eq!(f.len(), 1);
    assert!(f[0].1, "only the re-send of the unacknowledged final");
    assert!(core.cmd_log().verify().is_ok());
}

#[test]
fn unacknowledged_finals_are_published_again_after_a_restart() {
    let mut pi = Pi::paired();
    let pk = pi.pi_pub();
    let r1 = req(1, 1, "ping", Obj::new(), 0);
    let r2 = req(2, 2, "ping", Obj::new(), 0);
    let o1 = pi.handle(&seal_req(&r1, &sm_key(), T0));
    let o2 = pi.handle(&seal_req(&r2, &sm_key(), T0));
    let b1 = finals(&o1, &pk);
    let b2 = finals(&o2, &pk);
    assert_eq!((b1.len(), b1[0].1), (1, false));
    // The broker acknowledged the first final only.
    pi.core.res_acked(r1.id.as_str());
    let mut pi = pi.reopen();
    let (_, boot) = {
        let Pi { _dir, root, env, core } = pi;
        drop(core);
        let (core, boot) = Core::open(&root, &*env).unwrap();
        pi = Pi { _dir, root, env, core };
        ((), boot)
    };
    let f = finals(&boot, &pk);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!((f[0].0, f[0].1), (r2.id, true));
    let Some(Out::Final { bytes, .. }) = boot.iter().find(|o| matches!(o, Out::Final { .. })) else { panic!() };
    let Some(Out::Final { bytes: first, .. }) = o2.iter().find(|o| matches!(o, Out::Final { .. })) else { panic!() };
    assert_eq!(bytes, first, "the cached bytes, verbatim");
    assert_eq!(b2[0].2, f[0].2);
    // Acknowledged now: not again. A new Pi key forgets every mark.
    pi.core.res_acked(r2.id.as_str());
    pi.handle(&seal_req(&req(3, 3, "ping", Obj::new(), 0), &sm_key(), T0));
    pi.core.new_pi_key(&*pi.env).unwrap();
    let pi = pi.reopen();
    let Pi { _dir, root, env, core } = pi;
    drop(core);
    let (_, boot) = Core::open(&root, &*env).unwrap();
    assert!(boot.iter().all(|o| !matches!(o, Out::Final { .. })), "{boot:?}");
}

#[test]
fn a_rotation_whose_final_was_lost_is_sent_again_at_start_and_the_old_key_is_dropped() {
    let mut pi = Pi::paired();
    pi.master(true);
    let pk = pi.pi_pub();
    let new = sm_key2().public();
    let args = obj(&format!(r#"{{"new_pub":"{}","new_kid":"{}"}}"#, new.to_text(KeyRole::SentryMate), new.kid()));
    let r = req(1, 1, "rotate-key", args, 2);
    let env_bytes = seal_req(&r, &sm_key(), T0);
    let outs = pi.handle(&env_bytes);
    let f = finals(&outs, &pk);
    assert_eq!(f[0].2.status, ResStatus::Done);
    // The final never reached the broker. SM's redelivery (signed with the old
    // key) is dropped before the id is looked up (SPEC-Q60).
    let before = pi.core.view(&*pi.env).drops.count;
    assert!(pi.handle(&env_bytes).is_empty());
    assert_eq!(pi.core.view(&*pi.env).drops.count, before + 1);
    // A restart re-sends the cached `done`; the status names the new kid.
    let Pi { _dir, root, env, core } = pi;
    drop(core);
    let (core, boot) = Core::open(&root, &*env).unwrap();
    let again = finals(&boot, &pk);
    assert_eq!(again.len(), 1);
    assert_eq!((again[0].0, again[0].1, again[0].2.status), (r.id, true, ResStatus::Done));
    let mut pi = Pi { _dir, root, env, core };
    assert_eq!(pi.up().sm_kid, new.kid());
}

#[test]
fn prev_conn_is_only_a_conn_whose_first_status_the_broker_acknowledged() {
    let mut pi = Pi::paired();
    let a = pi.up();
    // B subscribes and signs its status, but dies before the PUBACK.
    let plan = pi.core.begin_connection().unwrap();
    let b = open_status(&pi.core.subscribed(plan.epoch, &*pi.env).unwrap().unwrap(), &pi.pi_pub());
    assert_eq!(b.prev_conn.as_deref(), Some(a.conn.as_str()));
    pi.core.link_down(plan.epoch);
    // C still names A, the last conn SM can have seen.
    let c = pi.up();
    assert_eq!(c.prev_conn.as_deref(), Some(a.conn.as_str()));
    // An ack for a connection that is gone changes nothing.
    pi.core.first_status_acked(plan.epoch).unwrap();
    let d = pi.up();
    assert_eq!(d.prev_conn.as_deref(), Some(c.conn.as_str()));
}

#[test]
fn a_failed_replacement_pairing_never_mixes_one_sm_key_with_another_login() {
    // fail_at 1: pairing.json; 2: state.json (the pairing is in memory by then).
    for fail_at in 1..=2u64 {
        let mut h = hooked();
        h.pi.core.pair(&pair_req(&sm_key()), &*h.pi.env).unwrap();
        let old_link = std::fs::read(h.pi.root.join("link.json")).unwrap();
        let mut r2 = pair_req(&sm_key2());
        r2.broker_url = "mqtts://other.example.net:8883".into();
        r2.user = "carlink-c9-ffffffff".into();
        r2.car = "c9".into();
        r2.replace_confirm = true;
        r2.replace_fingerprint = Some(sm_key().public().fingerprint());
        h.arm.store(fail_at, Ordering::SeqCst);
        assert!(h.pi.core.pair(&r2, &*h.pi.env).is_err());
        h.arm.store(0, Ordering::SeqCst);
        assert!(!h.pi.root.join("link.json.new").exists());
        let pinned_new = h.pi.core.store().pairing().is_some_and(|p| p.sm_pub == sm_key2().public());
        match h.pi.core.link_config() {
            // The old pairing with its own login.
            Some(cfg) => {
                assert!(!pinned_new, "fail_at {fail_at}");
                assert_eq!((cfg.car.as_str(), cfg.broker.host.as_str()), ("c1", "sm.example.com"));
                assert_eq!(std::fs::read(h.pi.root.join("link.json")).unwrap(), old_link);
            }
            // Or no link at all in memory (a repeat pairing unpairs first, I.1;
            // a failed wipe leaves the old login on disk with the old pairing,
            // checked on reopen below).
            None => {
                if let Ok(l) = std::fs::read(h.pi.root.join("link.json")) {
                    assert_eq!(l, old_link, "fail_at {fail_at}");
                }
            }
        }
        // Whatever is on disk opens to a consistent state.
        let Hooked { pi, .. } = h;
        let Pi { _dir, root, env, core } = pi;
        drop(core);
        let (core, _) = Core::open(&root, &*env).unwrap();
        if let Some(cfg) = core.link_config() {
            let p = core.store().pairing().unwrap();
            assert_eq!(cfg.car, p.car);
            assert_eq!(p.sm_pub == sm_key().public(), cfg.broker.host == "sm.example.com", "fail_at {fail_at}");
        }
    }
}

#[test]
fn unpair_and_a_new_pairing_turn_every_group_off() {
    let mut pi = Pi::paired();
    pi.master(true);
    let u = SettingsUpdate { groups: Some([("access".to_string(), true), ("media".to_string(), true)].into()), ..Default::default() };
    pi.core.set_settings(&u, &*pi.env).unwrap();
    pi.core.unpair(&*pi.env).unwrap();
    assert!(pi.core.view(&*pi.env).groups.iter().all(|g| !g.on), "unpair: every group off");
    pi.core.pair(&pair_req(&sm_key2()), &*pi.env).unwrap();
    let v = pi.core.view(&*pi.env);
    assert!(!v.control_on && v.groups.iter().all(|g| !g.on));
    // Groups can be switched off (and on) while the master switch is off.
    let u = SettingsUpdate { groups: Some([("access".to_string(), true)].into()), ..Default::default() };
    pi.core.set_settings(&u, &*pi.env).unwrap();
    let u = SettingsUpdate { groups: Some([("access".to_string(), false)].into()), ..Default::default() };
    pi.core.set_settings(&u, &*pi.env).unwrap();
    // A replacement pairing over groups that are on turns them off too.
    pi.core.set_settings(&SettingsUpdate { groups: Some([("media".to_string(), true)].into()), ..Default::default() }, &*pi.env).unwrap();
    let mut r = pair_req(&sm_key());
    r.replace_confirm = true;
    r.replace_fingerprint = Some(sm_key2().public().fingerprint());
    pi.core.pair(&r, &*pi.env).unwrap();
    assert!(pi.core.view(&*pi.env).groups.iter().all(|g| !g.on));
}

/// I.8 negative cases through the core: each is dropped silently (nothing
/// out, nothing counted, the drop reason recorded) or gets only a final.
#[test]
fn i3_drops_and_refusals_table() {
    fn sealed(key: &PiKey, f: impl FnOnce(&mut Req)) -> Vec<u8> {
        let r = req(1, 50, "ping", Obj::new(), 0);
        let mut body = Req {
            car: "c1".into(),
            vin_h: vin_h(),
            id: r.id,
            seq: r.seq,
            verb: "ping".into(),
            args: Obj::new(),
            tier: 0,
            issued_ms: T0,
            exec_deadline_ms: T0 + 20_000,
            actor: "sys".into(),
            idem: None,
            cc: None,
            late_error: None,
        };
        f(&mut body);
        envelope::seal(key, Topic::Req, &body.to_bytes()).unwrap()
    }
    // Drops: (case, bytes, reason).
    let drops: Vec<(&str, Vec<u8>, &str)> = vec![
        ("wrong vin_h", sealed(&sm_key(), |b| b.vin_h = "f".repeat(16)), "wrong_vin_h"),
        ("wrong car", sealed(&sm_key(), |b| b.car = "c2".into()), "wrong_car"),
        ("bad signature", sealed(&sm_key2(), |_| {}), "wrong_kid"),
        ("garbage", b"{not json".to_vec(), "bad_outer"),
        ("oversized", vec![b' '; 70_000], "too_large"),
        ("old seq", sealed(&sm_key(), |b| b.seq = 1), "old_seq"),
    ];
    for (case, bytes, reason) in drops {
        let mut pi = Pi::paired();
        pi.handle(&seal_req(&req(9, 1, "ping", Obj::new(), 0), &sm_key(), T0));
        let head = pi.core.cmd_log().head().n;
        let used = pi.core.store().caps().used(Bucket::All, T0);
        let out = pi.handle(&bytes);
        assert!(out.is_empty(), "{case}: {out:?}");
        assert_eq!(pi.core.cmd_log().head().n, head, "{case}");
        assert_eq!(pi.core.store().caps().used(Bucket::All, T0), used, "{case}: nothing counted");
        let v = pi.core.view(&*pi.env);
        assert_eq!(v.drops.reasons.get(reason).copied(), Some(1), "{case}: {:?}", v.drops.reasons);
    }
    // Refusals: only a final, no accepted, nothing counted.
    type Make = Box<dyn Fn(&mut Pi) -> Vec<u8>>;
    let refusals: Vec<(&str, Make, ResStatus, &str)> = vec![
        ("expired", Box::new(|_| sealed(&sm_key(), |b| b.exec_deadline_ms = T0 - 1)), ResStatus::Expired, "expired"),
        ("issued in the future", Box::new(|_| sealed(&sm_key(), |b| b.issued_ms = T0 + 6_000)), ResStatus::Refused, "clock_skew"),
        (
            "duplicate idem",
            Box::new(|pi: &mut Pi| {
                let groups = sentryusb_carlink::registry::Group::SWITCHABLE.iter().map(|g| (g.as_str().to_string(), true)).collect();
                let u = SettingsUpdate { master_on: Some(true), groups: Some(groups), ..SettingsUpdate::default() };
                pi.core.set_settings(&u, &*pi.env).unwrap();
                let dup = |b: &mut Req| {
                    b.verb = "lock".into();
                    b.actor = "u-0123456789ab".into();
                    b.idem = Some("0".repeat(32));
                };
                pi.handle(&sealed(&sm_key(), |b| {
                    dup(b);
                    b.seq = 40;
                    b.id = Ulid::new(T0, [40; 10]);
                }));
                sealed(&sm_key(), dup)
            }),
            ResStatus::Refused,
            "duplicate_of:",
        ),
    ];
    for (case, make, status, code) in refusals {
        let mut pi = Pi::paired();
        let bytes = make(&mut pi);
        let used = pi.core.store().caps().used(Bucket::All, T0);
        let pk = pi.pi_pub();
        let out = pi.handle(&bytes);
        let res = results(&out, &pk);
        assert_eq!(res.len(), 1, "{case}: {res:?}");
        assert_eq!(res[0].status, status, "{case}");
        assert!(res[0].code.starts_with(code), "{case}: {}", res[0].code);
        assert_eq!(pi.core.store().caps().used(Bucket::All, T0), used, "{case}: nothing counted");
    }
}

// ------------------------------------------------------------------ service: review fixes

/// The log can no longer be written (a file where its folder was).
fn break_log(root: &std::path::Path) {
    let log = root.join("log");
    std::fs::rename(&log, root.join("log.moved")).unwrap();
    std::fs::write(&log, b"x").unwrap();
}

#[test]
fn a_failed_unpair_or_re_pair_leaves_the_link_as_the_core_now_says() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ctl");
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&root, env.clone());
    svc.pair(pair_req(&sm_key())).unwrap();
    assert!(svc.link_config().is_some());
    break_log(&root);
    // Unpair is written, its log entry is not: the link is off all the same.
    assert!(svc.unpair().is_err());
    assert!(svc.link_config().is_none(), "nothing may be published after an unpair");
    assert_eq!(svc.outbox().len(), 0);
    // Pair again (the pair entry cannot be logged): the link follows the new pairing.
    let mut r = pair_req(&sm_key2());
    r.user = "carlink-c7-0123abcd".into();
    r.car = "c7".into();
    assert!(svc.pair(r).is_err());
    let cfg = svc.link_config().expect("the committed pairing's link");
    assert_eq!((cfg.car.as_str(), cfg.user.as_str()), ("c7", "carlink-c7-0123abcd"));
    // A form error leaves the running link alone.
    let mut bad = pair_req(&sm_key());
    bad.confirm = false;
    assert_eq!(svc.pair(bad).unwrap_err().status, 400);
    assert_eq!(svc.link_config().unwrap().car, "c7");
}

#[test]
fn a_state_that_cannot_open_is_retried_and_can_be_reset_locally() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ctl");
    let env = Arc::new(FakeEnv::new(T0));
    // Paired, with a log, then pairing.json is damaged (an SD card after a power cut).
    {
        let svc = Service::for_tests(&root, env.clone());
        svc.pair(pair_req(&sm_key())).unwrap();
    }
    let head = std::fs::read(root.join("log/cmd.log")).unwrap();
    std::fs::write(root.join("limits.json"), b"{broken").unwrap();
    std::fs::write(root.join("pairing.json"), b"{broken").unwrap();
    let svc = Service::for_tests(&root, env.clone());
    assert_eq!(svc.view().state, "failed");
    assert_eq!(svc.unpair().unwrap_err().code, "not_running");
    // Retried, but still damaged: still failed, still off.
    env.advance(super::REOPEN_MS);
    svc.retry_open();
    assert_eq!(svc.view().state, "failed");
    assert!(svc.link_config().is_none());
    // The local reset: unpaired, everything off, the log kept and extended.
    let v = svc.reset().unwrap();
    assert!(!root.join("limits.json").exists());
    assert_eq!(v.state, "ok");
    assert!(v.paired.is_none() && !v.control_on && v.groups.iter().all(|g| !g.on));
    assert!(svc.link_config().is_none());
    assert!(std::fs::read(root.join("log/cmd.log")).unwrap().starts_with(&head));
    assert!(svc.log_verify().ok);
    assert_eq!(svc.reset().unwrap_err().status, 409, "only while the state cannot open");

    // A transient failure (no folder yet) clears up by itself.
    let dir2 = tempfile::tempdir().unwrap();
    let root2 = dir2.path().join("ctl");
    std::fs::write(&root2, b"x").unwrap();
    let svc = Service::for_tests(&root2, env.clone());
    assert_eq!(svc.view().state, "failed");
    std::fs::remove_file(&root2).unwrap();
    svc.retry_open();
    assert_eq!(svc.view().state, "failed", "not before the retry interval");
    env.advance(super::REOPEN_MS);
    svc.retry_open();
    assert_eq!(svc.view().state, "ok");
}

#[test]
fn an_enrolment_ends_after_ten_minutes_whatever_the_wall_clock_does() {
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
    svc.pair(pair_req(&sm_key())).unwrap();
    let e = svc.cc_begin("Anna").unwrap();
    let secret = super::lock(&svc.enrol).as_ref().unwrap().draft.secret.to_vec();
    // The wall clock steps back an hour, then 11 minutes pass.
    env.step_wall(T0 - 3_600_000);
    env.advance(11 * 60_000);
    let code = totp_now(&secret, env.now_ms());
    assert_eq!(svc.cc_finish(&e.token, &code).unwrap_err().status, 409);
    assert!(super::lock(&svc.enrol).is_none(), "the secret is gone");
    // And the cleanup drops an expired one without a finish attempt.
    let _ = svc.cc_begin("Ben").unwrap();
    env.step_wall(T0 - 7_200_000);
    env.advance(10 * 60_000 + 1);
    svc.expire_enrol();
    assert!(super::lock(&svc.enrol).is_none());
}

#[test]
fn log_sync_waits_while_a_log_message_is_still_queued() {
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
    svc.pair(pair_req(&sm_key())).unwrap();
    for i in 0..60u64 {
        svc.set_settings_now(SettingsUpdate { master_on: Some(i % 2 == 0), ..Default::default() }).unwrap();
    }
    svc.outbox().clear();
    let epoch = svc.with_core(|c, _| c.begin_connection().map(|p| p.epoch)).unwrap();
    svc.with_core(|c, e| c.subscribed(epoch, e).map(|_| ())).unwrap();
    let head = svc.view().log.head_n;
    assert!(head > 25);
    *super::lock(&svc.log_job) = Some((1, head));
    svc.log_sync_step();
    assert_eq!(svc.outbox().snapshot().iter().filter(|m| m.t == Topic::Log).count(), 1);
    // The first batch has not left: no second one.
    svc.log_sync_step();
    assert_eq!(svc.outbox().snapshot().iter().filter(|m| m.t == Topic::Log).count(), 1);
    svc.outbox().clear();
    svc.log_sync_step();
    assert_eq!(svc.outbox().snapshot().iter().filter(|m| m.t == Topic::Log).count(), 1);
}

#[test]
fn the_outbox_sends_answers_and_statuses_before_logs() {
    let o = Outbox::default();
    o.push(Msg::new(Topic::Log, b"L1".to_vec()));
    o.push(Msg::new(Topic::Log, b"L2".to_vec()));
    o.push(Msg { epoch: Some(1), ..Msg::new(Topic::Status, b"S".to_vec()) });
    o.push(Msg::new(Topic::Res, b"R1".to_vec()));
    o.push(Msg::new(Topic::Res, b"R2".to_vec()));
    assert!(o.has_log_waiting());
    let order: Vec<Vec<u8>> = std::iter::from_fn(|| o.pop_for_tests(true)).map(|m| m.bytes).collect();
    assert_eq!(order, vec![b"R1".to_vec(), b"R2".to_vec(), b"S".to_vec(), b"L1".to_vec(), b"L2".to_vec()]);
    o.push(Msg::new(Topic::Log, b"L3".to_vec()));
    assert!(o.pop_for_tests(false).is_none(), "no log while one is in flight");
}

/// P4.6: an S command's `sched` leaves before its final (FIFO among `res`
/// and `sched`), ahead of statuses and logs; one queued `sched` at most.
#[test]
fn sched_is_published_before_the_final_and_a_newer_sched_replaces_a_queued_one() {
    let o = Outbox::default();
    o.push(Msg::new(Topic::Log, b"L".to_vec()));
    o.push(Msg { epoch: Some(1), ..Msg::new(Topic::Status, b"S".to_vec()) });
    o.push(Msg::new(Topic::Sched, b"old".to_vec()));
    o.push(Msg::new(Topic::Res, b"R1".to_vec()));
    o.push(Msg::new(Topic::Sched, b"new".to_vec()));
    o.push(Msg::new(Topic::Res, b"final".to_vec()));
    let order: Vec<Vec<u8>> = std::iter::from_fn(|| o.pop_for_tests(true)).map(|m| m.bytes).collect();
    assert_eq!(order, vec![b"R1".to_vec(), b"new".to_vec(), b"final".to_vec(), b"S".to_vec(), b"L".to_vec()]);
}

#[test]
fn backoff_doubles_to_the_cap_and_starts_again_after_a_healthy_connection() {
    let t = Timing::default();
    let mut b = link::Backoff::new(&t);
    let seq: Vec<u64> = (0..9).map(|_| b.next(false).as_secs()).collect();
    assert_eq!(seq, vec![1, 2, 4, 8, 16, 32, 60, 60, 60]);
    assert_eq!(b.next(true).as_secs(), 1, "healthy: back to 1 s");
    assert_eq!(b.next(false).as_secs(), 2);
    b.reset();
    assert_eq!(b.next(false).as_secs(), 1);
    for step in [Duration::from_secs(1), Duration::from_secs(60)] {
        for _ in 0..200 {
            let j = link::jitter(step);
            assert!(j <= (step / 5).max(Duration::from_millis(250)), "{step:?} {j:?}");
        }
    }
}

#[tokio::test]
async fn a_write_that_cannot_finish_closes_the_connection() {
    // A peer that never reads: a 64-byte pipe fills at once.
    let (a, _b) = tokio::io::duplex(64);
    let mut s: Box<dyn crate::mqtt_wire::Stream> = Box::new(a);
    let started = std::time::Instant::now();
    let r = link::send_within_for_tests(&mut s, &[0u8; 4096], Duration::from_millis(200)).await;
    assert!(r.unwrap_err().contains("stalled"));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn one_log_in_flight_answers_first_and_acks_reach_the_host() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost::default());
    host.outbox.push(Msg::new(Topic::Log, b"LOG-1".to_vec()));
    host.outbox.push(Msg::new(Topic::Log, b"LOG-2".to_vec()));
    host.outbox.push(Msg { ack: Some("ID-1".into()), ..Msg::new(Topic::Res, b"RES-1".to_vec()) });
    let mut t = fast();
    t.puback = Duration::from_secs(5);
    let (tx, rx) = watch::channel(Some(plain_cfg(port, "c1")));
    let task = tokio::spawn(link::run(rx, host.clone(), host.outbox.clone(), t));
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let st = next_pub(&mut c).await.unwrap();
    let res = next_pub(&mut c).await.unwrap();
    let log1 = next_pub(&mut c).await.unwrap();
    assert_eq!(
        (st.payload.as_slice(), res.payload.as_slice(), log1.payload.as_slice()),
        (b"STATUS-1".as_slice(), b"RES-1".as_slice(), b"LOG-1".as_slice()),
        "the answer before the logs"
    );
    c.puback(st.id).await;
    c.puback(res.id).await;
    // LOG-2 waits for LOG-1's PUBACK.
    assert!(tokio::time::timeout(Duration::from_millis(400), next_pub(&mut c)).await.is_err());
    c.puback(log1.id).await;
    let log2 = next_pub(&mut c).await.unwrap();
    assert_eq!(log2.payload, b"LOG-2");
    for _ in 0..100 {
        if !host.acked_res.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(host.acked_status.lock().unwrap().as_slice(), &[1]);
    assert_eq!(host.acked_res.lock().unwrap().as_slice(), &["ID-1".to_string()]);
    drop(tx);
    task.abort();
}

#[tokio::test]
async fn a_status_that_waited_too_long_is_not_sent_but_signed_again() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost::default());
    // Signed for the first connection, but the broker is slow to accept it.
    host.outbox.push(Msg { epoch: Some(1), ..Msg::new(Topic::Status, b"OLD-STATUS".to_vec()) });
    host.outbox.push(Msg::new(Topic::Res, b"RES-1".to_vec()));
    let (_tx, task) = start_link(plain_cfg(port, "c1"), host.clone());
    let mut c = accept(&l).await;
    tokio::time::sleep(link::STATUS_STALE + Duration::from_millis(300)).await;
    handshake(&mut c, 1).await;
    let got = collect(&mut c, 2).await;
    assert_eq!(got.iter().map(|p| p.payload.clone()).collect::<Vec<_>>(), vec![b"STATUS-1".to_vec(), b"RES-1".to_vec()]);
    assert!(host.events.lock().unwrap().contains(&LinkEvent::StatusStale { epoch: 1 }));
    task.abort();
}

#[tokio::test]
async fn a_silent_broker_is_closed_after_the_silence_limit() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let host = Arc::new(TestHost::default());
    let mut t = fast();
    t.silent = Duration::from_millis(400);
    t.puback = Duration::from_secs(30);
    let (_tx, rx) = watch::channel(Some(plain_cfg(port, "c1")));
    let task = tokio::spawn(link::run(rx, host.clone(), host.outbox.clone(), t));
    let mut c = accept(&l).await;
    handshake(&mut c, 1).await;
    let started = std::time::Instant::now();
    // Read everything, answer nothing.
    while c.read().await.is_some() {}
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(host.events.lock().unwrap().iter().any(|e| matches!(e, LinkEvent::Down { error: Some(m), .. } if m.contains("stopped answering"))));
    task.abort();
}

// ------------------------------------------------------------------ the settings revision

/// Every way these settings change moves the revision, a write that fails too:
/// the change may be on the disk by then.
#[test]
fn a_change_that_fails_half_way_moves_the_revision_and_a_refused_one_does_not() {
    let mut h = hooked();
    let first = h.pi.core.settings_rev();
    let mut seen = vec![first.clone()];
    let mut moved = |core: &Core, what: &str| {
        let rev = core.settings_rev();
        assert!(!seen.contains(&rev), "{what}");
        seen.push(rev);
    };
    let on = SettingsUpdate { master_on: Some(true), ..Default::default() };
    assert_eq!(h.pi.core.set_settings(&on, &*h.pi.env).unwrap_err().code, "not_paired");
    assert_eq!(h.pi.core.settings_rev(), first, "nothing was changed");
    h.pi.core.pair(&pair_req(&sm_key()), &*h.pi.env).unwrap();
    moved(&h.pi.core, "pairing");
    h.pi.core.set_settings(&on, &*h.pi.env).unwrap();
    moved(&h.pi.core, "master on");
    h.arm.store(1, Ordering::SeqCst);
    let off = SettingsUpdate { master_on: Some(false), ..Default::default() };
    assert_eq!(h.pi.core.set_settings(&off, &*h.pi.env).unwrap_err().status, 500);
    moved(&h.pi.core, "an off that was not saved");
    assert!(h.pi.core.unpair(&*h.pi.env).is_err());
    moved(&h.pi.core, "an unpair that failed");
    h.arm.store(0, Ordering::SeqCst);
    h.pi.core.unpair(&*h.pi.env).unwrap();
    moved(&h.pi.core, "unpair");
    h.arm.store(1, Ordering::SeqCst);
    assert!(h.pi.core.pair(&pair_req(&sm_key()), &*h.pi.env).is_err());
    moved(&h.pi.core, "a pairing that failed");
}

/// A state that stopped and opened again, by itself or by the reset, counts
/// from a new start: a page from before it is stale.
#[test]
fn a_reopened_or_reset_state_has_a_new_revision() {
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(FakeEnv::new(T0));
    let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
    let first = svc.view().settings_rev;
    assert!(first.is_some());
    let on = |rev: &Option<String>| SettingsUpdate { relock_s: Some(90), settings_rev: rev.clone(), ..Default::default() };
    let stop = || svc.with_core(|_, _| Err::<(), _>(super::core::CoreError { fatal: true, msg: "stopped".into() })).unwrap_err();
    stop();
    assert_eq!(svc.view().settings_rev, None);
    env.advance(super::REOPEN_MS + 1);
    svc.retry_open();
    let second = svc.view().settings_rev;
    assert!(second.is_some() && second != first);
    assert_eq!(svc.set_settings(on(&first)).unwrap_err().code, "stale");
    stop();
    let third = svc.reset().unwrap().settings_rev;
    assert!(third.is_some() && third != second && third != first);
    assert_eq!(svc.set_settings(on(&second)).unwrap_err().code, "stale");
    svc.set_settings(on(&third)).unwrap();
}
