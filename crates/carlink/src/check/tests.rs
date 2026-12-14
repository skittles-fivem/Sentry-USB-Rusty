//! Every I.3 branch, and the order between neighbouring checks.

use super::*;
use crate::caps::Limits;
use crate::carcode::{step_of, totp};
use crate::encoding::hex_lower;
use crate::json::{Obj, ParseOptions, parse_object};
use crate::keys::PiKey;
use crate::registry::{Group, supported_all, supported_v1};
use crate::log::CmdLog;
use crate::payload::LogKind;
use crate::state::{Pairing, PendingCmd, PreWrite, Settings, StateDir};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const CAR: &str = "c1";
const VIN_H: &str = "0123456789abcdef";
const T0: u64 = 1_765_390_000_000;
const CC_SECRET: [u8; 20] = [5; 20];
const SLOT: &str = "cc-0a0b0c0d";

struct Fx {
    dir: tempfile::TempDir,
    /// While set, every state write fails (the remount hook errors).
    fail_writes: Arc<AtomicBool>,
    store: Store,
    sm: PiKey,
    seq: u64,
    now: u64,
    synced: bool,
    local: Local<'static>,
}

fn obj(s: &str) -> Obj {
    parse_object(s.as_bytes(), &ParseOptions::PAYLOAD).unwrap()
}

fn all_groups() -> Settings {
    Settings { master_on: true, groups: Group::SWITCHABLE.into_iter().collect(), ..Settings::default() }
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let fail_writes = Arc::new(AtomicBool::new(false));
        let fw = fail_writes.clone();
        let hook: PreWrite = Arc::new(move || {
            if fw.load(Ordering::SeqCst) { Err(std::io::Error::other("remount failed")) } else { Ok(()) }
        });
        let mut store = Store::open(StateDir::new(dir.path().join("ctl"), Some(hook)).unwrap(), T0).unwrap();
        let sm = PiKey::from_seed(&[1; 32]);
        store.set_pairing(Some(Pairing { car: CAR.into(), vin_h: VIN_H.into(), sm_pub: sm.public() })).unwrap();
        store.set_settings(all_groups()).unwrap();
        Fx {
            dir,
            fail_writes,
            store,
            sm,
            seq: 0,
            now: T0,
            synced: true,
            local: Local { busy: false, sched_queue_full: false, control_on: true, supported: &supported_all, groups_off: &[] },
        }
    }

    fn settings(&mut self, f: impl FnOnce(&mut Settings)) {
        let mut s = self.store.settings().clone();
        f(&mut s);
        self.store.set_settings(s).unwrap();
    }

    /// A well-formed request for `verb`/`args` with the right tier.
    fn req(&mut self, verb: &str, args: &str) -> Req {
        self.seq += 1;
        let args = obj(args);
        let tier = match lookup(verb) {
            Lookup::Row(r) => r.resolve(&args).map_or(0, |x| x.tier),
            _ => 0,
        };
        let mut rnd = [0u8; 10];
        rnd[..8].copy_from_slice(&self.seq.to_be_bytes());
        let sys = SWITCH_EXEMPT.contains(&verb);
        Req {
            car: CAR.into(),
            vin_h: VIN_H.into(),
            id: Ulid::new(self.now, rnd),
            seq: self.seq,
            verb: verb.into(),
            args,
            tier: u64::from(tier),
            issued_ms: self.now,
            exec_deadline_ms: self.now + 20_000,
            // I.3 step 14a: the switch-exempt system verbs need `sys` (and no idem).
            actor: if sys { "sys".into() } else { "u-0123456789ab".into() },
            idem: (!sys).then(|| {
                hex_lower(&{
                    let mut b = [0u8; 16];
                    b[..8].copy_from_slice(&self.seq.to_be_bytes());
                    b
                })
            }),
            cc: None,
            late_error: None,
        }
    }

    fn seal(&self, payload: &[u8]) -> Vec<u8> {
        envelope::seal(&self.sm, Topic::Req, payload).unwrap()
    }

    fn run_bytes(&mut self, env: &[u8]) -> Outcome {
        check(env, &mut self.store, Clock { now_ms: self.now, synced: self.synced }, &self.local).unwrap()
    }

    fn run(&mut self, r: &Req) -> Outcome {
        let env = self.seal(&r.to_bytes());
        self.run_bytes(&env)
    }

    fn send(&mut self, verb: &str, args: &str) -> Outcome {
        let r = self.req(verb, args);
        self.run(&r)
    }

    fn enrol(&mut self) {
        let p = self.store.carcodes().begin_enrol("A", [0x0a, 0x0b, 0x0c, 0x0d], CC_SECRET).unwrap();
        let code = totp(&CC_SECRET, step_of(self.now));
        self.store.enrol_finish(p, &code, self.now).unwrap();
        self.now += 30_000;
    }

    fn with_cc(&mut self, verb: &str, code: &str, slot: &str) -> Outcome {
        let mut r = self.req(verb, "{}");
        r.cc = Some(crate::payload::CarCodeProof { slot: slot.into(), code: code.into() });
        self.run(&r)
    }

    fn good_code(&self) -> String {
        totp(&CC_SECRET, step_of(self.now))
    }

    /// A code that matches none of the three steps accepted now.
    fn wrong_code(&self) -> String {
        let s = step_of(self.now);
        let taken: Vec<String> = (s - 1..=s + 1).map(|x| totp(&CC_SECRET, x)).collect();
        (0..4).map(|i| format!("{i}{i}{i}{i}{i}{i}")).find(|c| !taken.contains(c)).unwrap()
    }

    fn reopen(&mut self) {
        let root = self.dir.path().join("ctl");
        self.store = Store::open(StateDir::new(&root, None).unwrap(), self.now).unwrap();
    }
}

fn pc(id: Ulid, log_n: u64) -> PendingCmd {
    PendingCmd {
        log_n,
        at_ms: T0,
        kind: LogKind::Cmd {
            id,
            verb: Some("lock".into()),
            actor: None,
            seq: 1,
            status: ResStatus::Done,
            code: "ok".into(),
            cc_slot: None,
        },
    }
}

#[track_caller]
fn refused(o: &Outcome, want: &str) {
    match o {
        Outcome::Refuse { status, code, .. } => {
            assert_eq!(code, want);
            let st = if want == "expired" { ResStatus::Expired } else { ResStatus::Refused };
            assert_eq!(*status, st);
        }
        other => panic!("want refused {want}, got {other:?}"),
    }
}

#[track_caller]
fn accepted(o: &Outcome) -> &Accepted {
    match o {
        Outcome::Accept(a) => a,
        other => panic!("want accept, got {other:?}"),
    }
}

#[track_caller]
fn dropped(o: &Outcome) -> &DropReason {
    match o {
        Outcome::Drop(r) => r,
        other => panic!("want drop, got {other:?}"),
    }
}

// ------------------------------------------------------------ drops

#[test]
fn accept_and_persist() {
    let mut f = Fx::new();
    let a = accepted(&f.send("wake", "{}")).clone();
    assert_eq!(a.req.verb, "wake");
    assert_eq!(f.store.last_seq(&f.sm.public().kid()), 1);
    assert_eq!(f.store.caps().used(crate::caps::Bucket::All, f.now), 1);
    // State survives a reopen.
    let root = f.dir.path().join("ctl");
    let s = Store::open(StateDir::new(&root, None).unwrap(), f.now).unwrap();
    assert_eq!(s.last_seq(&f.sm.public().kid()), 1);
    assert_eq!(s.caps().used(crate::caps::Bucket::All, f.now), 1);
}

#[test]
fn bad_signature_is_silent_and_persists_nothing() {
    let mut f = Fx::new();
    let r = f.req("lock", "{}");
    let payload = r.to_bytes();
    let other = PiKey::from_seed(&[3; 32]);
    let sig = other.sign(&envelope::signed_message(Topic::Req, &payload));
    let env = envelope::outer(Topic::Req, &f.sm.public().kid(), &payload, &sig);
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::Envelope(EnvelopeError::BadSignature));
    // Signed by another key under its own kid.
    let env = envelope::seal(&other, Topic::Req, &payload).unwrap();
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::Envelope(EnvelopeError::WrongKid));
    // Signed as another t.
    let sig = f.sm.sign(&envelope::signed_message(Topic::Res, &payload));
    let env = envelope::outer(Topic::Req, &f.sm.public().kid(), &payload, &sig);
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::Envelope(EnvelopeError::BadSignature));
    // Too large.
    let mut big = env.clone();
    big.resize(4097, b' ');
    assert_eq!(dropped(&f.run_bytes(&big)), &DropReason::Envelope(EnvelopeError::TooLarge(4096)));
    assert_eq!(f.store.last_seq(&f.sm.public().kid()), 0);
    assert_eq!(f.store.id_count(), 0);
}

#[test]
fn wrong_car_and_vin_drop() {
    let mut f = Fx::new();
    let mut r = f.req("lock", "{}");
    r.car = "c2".into();
    assert_eq!(dropped(&f.run(&r)), &DropReason::WrongCar);
    let mut r = f.req("lock", "{}");
    r.vin_h = "fedcba9876543210".into();
    assert_eq!(dropped(&f.run(&r)), &DropReason::WrongVin);
    // The car check comes before the id cache and seq: nothing persisted.
    assert_eq!(f.store.last_seq(&f.sm.public().kid()), 0);
    assert_eq!(f.store.id_count(), 0);
    // A wrong car even with a malformed body is a drop, not bad_args.
    let mut r = f.req("lock", "{}");
    r.car = "c2".into();
    let env = f.seal(&String::from_utf8(r.to_bytes()).unwrap().replace(r#""verb":"lock","#, "").into_bytes());
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::WrongCar);
}

#[test]
fn unanswerable_body_drops_malformed_answerable_is_bad_args_first() {
    let mut f = Fx::new();
    let r = f.req("lock", "{}");
    let s = String::from_utf8(r.to_bytes()).unwrap();
    // No id: drop.
    let no_id = s.replace(&format!(r#""id":"{}","#, r.id), "");
    let env = f.seal(no_id.as_bytes());
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::BadId);
    // seq 0: drop.
    let env = f.seal(s.replace(r#""seq":1,"#, r#""seq":0,"#).as_bytes());
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::BadSeq);
    // No verb: after the persist step, but the clock check comes first (v1.2).
    f.synced = false;
    let env = f.seal(s.replace(r#""verb":"lock","#, "").as_bytes());
    refused(&f.run_bytes(&env), "clock_unsynced");
    assert_eq!(f.store.last_seq(&f.sm.public().kid()), 1);
    // tier as a string, args as an array: bad_args.
    f.synced = true;
    let r = f.req("lock", "{}");
    let s = String::from_utf8(r.to_bytes()).unwrap().replace(r#""tier":0"#, r#""tier":"0""#);
    refused(&f.run_bytes(&f.seal(s.as_bytes())), "bad_args");
}

#[test]
fn duplicate_id_gets_cached_result() {
    let mut f = Fx::new();
    let r = f.req("lock", "{}");
    let env = f.seal(&r.to_bytes());
    accepted(&f.run_bytes(&env));
    // Nothing stored yet: in progress, dropped.
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::InProgress);
    f.store.put_accepted(&r.id, b"ACCEPTED").unwrap();
    match f.run_bytes(&env) {
        Outcome::Cached { id, envelope } => {
            assert_eq!(id, r.id);
            assert_eq!(envelope, b"ACCEPTED");
        }
        o => panic!("{o:?}"),
    }
    f.store.put_final(&r.id, b"FINAL", &pc(r.id, 1)).unwrap();
    match f.run_bytes(&env) {
        Outcome::Cached { envelope, .. } => assert_eq!(envelope, b"FINAL"),
        o => panic!("{o:?}"),
    }
    // Even with the clock unsynced and the master off later: the cache wins, never a new evaluation.
    f.synced = false;
    f.settings(|s| s.master_on = false);
    assert!(matches!(f.run_bytes(&env), Outcome::Cached { .. }));
    // A refused id is cached the same way.
    f.synced = true;
    let r2 = f.req("lock", "{}");
    let env2 = f.seal(&r2.to_bytes());
    refused(&f.run_bytes(&env2), "control_off");
    f.store.put_final(&r2.id, b"REFUSED", &pc(r2.id, 2)).unwrap();
    assert!(matches!(f.run_bytes(&env2), Outcome::Cached { envelope, .. } if envelope == b"REFUSED"));
}

#[test]
fn replay_old_seq_drops() {
    let mut f = Fx::new();
    let r1 = f.req("lock", "{}");
    let r2 = f.req("lock", "{}");
    accepted(&f.run(&r2));
    // A new id with an older seq: drop, never evaluated.
    assert_eq!(dropped(&f.run(&r1)), &DropReason::OldSeq);
    // The same seq with another id: drop.
    let mut r3 = f.req("lock", "{}");
    r3.seq = r2.seq;
    assert_eq!(dropped(&f.run(&r3)), &DropReason::OldSeq);
    // A refusal also uses up its seq.
    f.synced = false;
    let r4 = f.req("lock", "{}");
    refused(&f.run(&r4), "clock_unsynced");
    f.synced = true;
    let mut r5 = f.req("lock", "{}");
    r5.seq = r4.seq;
    assert_eq!(dropped(&f.run(&r5)), &DropReason::OldSeq);
}

#[test]
fn restart_answer_for_received_without_final() {
    let mut f = Fx::new();
    let r = f.req("lock", "{}");
    let env = f.seal(&r.to_bytes());
    accepted(&f.run_bytes(&env));
    f.store.put_accepted(&r.id, b"ACC").unwrap();
    let root = f.dir.path().join("ctl");
    f.store = Store::open(StateDir::new(&root, None).unwrap(), f.now).unwrap();
    match f.run_bytes(&env) {
        Outcome::RestartAnswer { head } => {
            assert_eq!((head.id, head.seq), (r.id, r.seq));
            // The cmd entry of the restart answer keeps the verb and actor (SPEC-Q28).
            assert_eq!(head.verb.as_deref(), Some("lock"));
            assert_eq!(head.actor.as_deref(), Some("u-0123456789ab"));
        }
        o => panic!("{o:?}"),
    }
    f.store.put_final(&r.id, b"RESTART", &pc(r.id, 1)).unwrap();
    assert!(matches!(f.run_bytes(&env), Outcome::Cached { envelope, .. } if envelope == b"RESTART"));
}

// ------------------------------------------------------------ signed refusals, in order

#[test]
fn clock_checks() {
    let mut f = Fx::new();
    f.synced = false;
    refused(&f.send("lock", "{}"), "clock_unsynced");
    // Unsynced comes before skew and before blocked.
    let mut r = f.req("summon", "{}");
    r.issued_ms = f.now + 60_000;
    r.exec_deadline_ms = r.issued_ms + 10_000;
    refused(&f.run(&r), "clock_unsynced");
    f.synced = true;
    // issued ≤ now + 5 s passes; one ms more is skew.
    let mut r = f.req("lock", "{}");
    r.issued_ms = f.now + 5000;
    r.exec_deadline_ms = r.issued_ms + 20_000;
    accepted(&f.run(&r));
    let mut r = f.req("summon", "{}");
    r.issued_ms = f.now + 5001;
    r.exec_deadline_ms = r.issued_ms + 20_000;
    refused(&f.run(&r), "clock_skew");
    // now > deadline: expired (status expired), before blocked.
    let mut r = f.req("summon", "{}");
    r.issued_ms = f.now - 30_000;
    r.exec_deadline_ms = f.now - 1;
    refused(&f.run(&r), "expired");
    // now == deadline still runs.
    let mut r = f.req("lock", "{}");
    r.issued_ms = f.now - 20_000;
    r.exec_deadline_ms = f.now;
    accepted(&f.run(&r));
}

#[test]
fn verb_lookup() {
    let mut f = Fx::new();
    for v in crate::registry::BLOCK {
        refused(&f.send(v, "{}"), "blocked_verb");
    }
    for v in ["boombox", "navigation-share", "calendar-sync", "frobnicate", "scheduled-charging", "charge-schedule-add"] {
        refused(&f.send(v, "{}"), "unknown_verb");
    }
    // Blocked comes before the window and args checks.
    let mut r = f.req("summon", r#"{"x":1}"#);
    r.exec_deadline_ms = r.issued_ms + 999_000;
    refused(&f.run(&r), "blocked_verb");
    // Unsupported by this build (S verbs while SPEC-Q2..Q18 are open).
    f.local.supported = &supported_v1;
    refused(&f.send("warmup-test-start", "{}"), "unknown_verb");
    accepted(&f.send("lock", "{}"));
}

#[test]
fn window_rule() {
    let mut f = Fx::new();
    let mut r = f.req("lock", "{}");
    r.exec_deadline_ms = r.issued_ms;
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("lock", "{}");
    r.exec_deadline_ms = r.issued_ms + 25_001;
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("lock", "{}");
    r.exec_deadline_ms = r.issued_ms + 25_000;
    accepted(&f.run(&r));
    // The window check comes before args and tier.
    let mut r = f.req("unlock", r#"{"bogus":true}"#);
    r.tier = 0;
    r.exec_deadline_ms = r.issued_ms + 30_000;
    refused(&f.run(&r), "bad_args");
}

#[test]
fn actor_idem_args() {
    let mut f = Fx::new();
    let mut r = f.req("lock", "{}");
    r.actor = "u-0123456789AB".into();
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("lock", "{}");
    r.idem = None;
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("lock", "{}");
    r.idem = Some("0123".into());
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("ping", "{}");
    r.idem = Some("0123456789abcdef0123456789abcdef".into());
    refused(&f.run(&r), "bad_args");
    r.idem = None;
    r.seq = {
        f.seq += 1;
        f.seq
    };
    r.id = Ulid::new(f.now, [9; 10]);
    accepted(&f.run(&r));
    let mut r = f.req("lock", "{}");
    r.actor = "sched-42".into();
    accepted(&f.run(&r));
    // Step 14a (v1.2): ping needs sys; sys only with the switch-exempt verbs;
    // rotate-key needs a u- actor; a sched- actor never runs a system verb.
    let mut r = f.req("ping", "{}");
    r.actor = "u-0123456789ab".into();
    r.idem = Some("0123456789abcdef0123456789abcdef".into());
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("lock", "{}");
    r.actor = "sys".into();
    r.idem = None;
    refused(&f.run(&r), "bad_args");
    refused(&f.send("lock", r#"{"extra":1}"#), "bad_args");
    refused(&f.send("set-charge-limit", r#"{"pct":101}"#), "bad_args");
    refused(&f.send("set-charge-limit", r#"{"pct":"80"}"#), "bad_args");
    refused(&f.send("defrost-max", r#"{"on":1}"#), "bad_args");
    accepted(&f.send("set-charge-limit", r#"{"pct":80}"#));
}

#[test]
fn tier_rules() {
    let mut f = Fx::new();
    let mut r = f.req("unlock", "{}");
    r.tier = 1;
    refused(&f.run(&r), "tier_too_low");
    let mut r = f.req("lock", "{}");
    r.tier = 1;
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("lock", "{}");
    r.tier = 3;
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("tonneau", r#"{"action":"open"}"#);
    r.tier = 1;
    refused(&f.run(&r), "tier_too_low");
    accepted(&f.send("tonneau", r#"{"action":"close"}"#));
    let mut r = f.req("sunroof", r#"{"action":"close"}"#);
    r.tier = 2;
    refused(&f.run(&r), "bad_args");
    let mut r = f.req("climate-keeper", r#"{"mode":"dog"}"#);
    r.tier = 0;
    refused(&f.run(&r), "tier_too_low");
    // tier comes before control_off.
    f.settings(|s| s.master_on = false);
    let mut r = f.req("unlock", "{}");
    r.tier = 0;
    refused(&f.run(&r), "tier_too_low");
}

#[test]
fn cc_on_lower_tier_is_bad_args() {
    let mut f = Fx::new();
    f.enrol();
    let code = f.good_code();
    refused(&f.with_cc("lock", &code, SLOT), "bad_args");
    // Before control_off.
    f.settings(|s| s.master_on = false);
    refused(&f.with_cc("honk", &code, SLOT), "bad_args");
    // A malformed cc is bad_args too.
    f.settings(|s| s.master_on = true);
    refused(&f.with_cc("unlock", "12345", SLOT), "bad_args");
    refused(&f.with_cc("unlock", &code, "cc-0A0B0C0D"), "bad_args");
}

#[test]
fn master_switch() {
    let mut f = Fx::new();
    f.settings(|s| s.master_on = false);
    refused(&f.send("lock", "{}"), "control_off");
    refused(&f.send("wake", "{}"), "control_off");
    // SPEC-Q23: ping, cancel, log-sync are exempt; rotate-key is not.
    accepted(&f.send("ping", "{}"));
    accepted(&f.send("cancel", r#"{"all":true}"#));
    accepted(&f.send("log-sync", r#"{"from_n":1}"#));
    let pk = PiKey::from_seed(&[4; 32]).public();
    let args = format!(r#"{{"new_pub":"{}","new_kid":"{}"}}"#, pk.to_text(crate::keys::KeyRole::SentryMate), pk.kid());
    refused(&f.send("rotate-key", &args), "control_off");
    // control_off comes before group_off.
    f.settings(|s| s.groups.clear());
    refused(&f.send("lock", "{}"), "control_off");
    // Default settings: everything off.
    let mut g = Fx::new();
    g.store.set_settings(Settings::default()).unwrap();
    refused(&g.send("lock", "{}"), "control_off");
}

#[test]
fn groups() {
    let mut f = Fx::new();
    f.settings(|s| {
        s.groups.clear();
        s.groups.insert(Group::Schedules);
    });
    refused(&f.send("lock", "{}"), "group_off");
    // basic needs a group other than schedules.
    refused(&f.send("wake", "{}"), "group_off");
    // system is always allowed.
    accepted(&f.send("ping", "{}"));
    f.settings(|s| {
        s.groups.insert(Group::Media);
    });
    accepted(&f.send("wake", "{}"));
    refused(&f.send("charge-start", "{}"), "group_off");
    // sunroof's group depends on args: close is comfort, vent is access.
    f.settings(|s| {
        s.groups.insert(Group::Comfort);
    });
    accepted(&f.send("sunroof", r#"{"action":"close"}"#));
    refused(&f.send("sunroof", r#"{"action":"vent"}"#), "group_off");
    // group_off comes before car_code_needed.
    f.enrol();
    f.store.set_car_code_required(true).unwrap();
    refused(&f.send("unlock", "{}"), "group_off");
}

#[test]
fn car_code_switch_cases() {
    let mut f = Fx::new();
    // Off + T2 without cc runs.
    accepted(&f.send("unlock", "{}"));
    f.enrol();
    // Off + T2 with a wrong cc: car_code_wrong (any cc is verified).
    let w = f.wrong_code();
    refused(&f.with_cc("unlock", &w, SLOT), "car_code_wrong");
    // Unknown slot: car_code_wrong, counted nowhere.
    refused(&f.with_cc("unlock", &w, "cc-ffffffff"), "car_code_wrong");
    assert_eq!(f.store.slot_use("cc-ffffffff"), Default::default());
    // On + T2 without cc: car_code_needed.
    f.store.set_car_code_required(true).unwrap();
    refused(&f.send("unlock", "{}"), "car_code_needed");
    // T1 without cc is fine with the switch on.
    accepted(&f.send("honk", "{}"));
    // rotate-key is T2: it follows the car-code rule too.
    let pk = PiKey::from_seed(&[4; 32]).public();
    let args = format!(r#"{{"new_pub":"{}","new_kid":"{}"}}"#, pk.to_text(crate::keys::KeyRole::SentryMate), pk.kid());
    refused(&f.send("rotate-key", &args), "car_code_needed");
    // A good code passes, once.
    let code = f.good_code();
    accepted(&f.with_cc("unlock", &code, SLOT));
    f.now += 61_000;
    refused(&f.with_cc("unlock", &code, SLOT), "car_code_wrong");
}

#[test]
fn car_code_single_use_survives_later_refusal_and_locks() {
    let mut f = Fx::new();
    f.enrol();
    // A verified code is used up even when a later check (busy) refuses.
    f.local.busy = true;
    let code = f.good_code();
    refused(&f.with_cc("unlock", &code, SLOT), "busy");
    f.local.busy = false;
    refused(&f.with_cc("unlock", &code, SLOT), "car_code_wrong");
    // Five failures (that one included) in 15 min lock the slot.
    for _ in 0..3 {
        let w = f.wrong_code();
        refused(&f.with_cc("unlock", &w, SLOT), "car_code_wrong");
    }
    let w = f.wrong_code();
    match f.with_cc("unlock", &w, SLOT) {
        // B.5: the fifth failure locks the slot and says so (for the log entry).
        Outcome::Refuse { code, locked_slot, .. } => {
            assert_eq!(code, "car_code_wrong");
            assert_eq!(locked_slot.as_deref(), Some(SLOT));
        }
        o => panic!("{o:?}"),
    }
    f.now += 30_000;
    let code = f.good_code();
    refused(&f.with_cc("unlock", &code, SLOT), "car_code_locked");
    // The lock is persisted.
    let root = f.dir.path().join("ctl");
    f.store = Store::open(StateDir::new(&root, None).unwrap(), f.now).unwrap();
    refused(&f.with_cc("unlock", &code, SLOT), "car_code_locked");
    f.now += crate::carcode::LOCK_MS;
    let code = f.good_code();
    accepted(&f.with_cc("unlock", &code, SLOT));
}

/// The owner's limits of a test.
fn limits(f: &mut Fx, opening_per_h: Option<u32>, risky_per_h: Option<u32>, all_per_min: Option<u32>) {
    f.settings(|s| s.limits = Limits { opening_per_h, risky_per_h, all_per_min });
}

const WARMUP_SET: &str = r#"{"base_version":0,"on":true,"mode":"range","low_dc":-50,"high_dc":50,"target_dc":156,"how":"manual","start":240,"end":420,"days":127}"#;

/// No limit is set by default: nothing is refused, however much is sent at once.
#[test]
fn nothing_is_limited_by_default() {
    let mut f = Fx::new();
    for (v, a) in [
        ("unlock", "{}"),
        ("sentry-off", "{}"),
        ("wake", "{}"),
        ("honk", "{}"),
        ("flash", "{}"),
        ("ping", "{}"),
        ("warmup-test-start", "{}"),
        ("warmup-set", WARMUP_SET),
    ] {
        for _ in 0..40 {
            accepted(&f.send(v, a));
        }
    }
    // Still counted: the status shows the openings, and a limit set now sees them.
    assert_eq!(f.store.caps().used(crate::caps::Bucket::Opening, f.now), 40);
    limits(&mut f, Some(40), None, None);
    refused(&f.send("unlock", "{}"), "rate_limited");
}

#[test]
fn limits_opening_risky_and_all() {
    let mut f = Fx::new();
    limits(&mut f, Some(3), Some(6), None);
    for _ in 0..3 {
        accepted(&f.send("unlock", "{}"));
        f.now += 61_000;
    }
    refused(&f.send("unlock", "{}"), "rate_limited");
    refused(&f.send("windows-vent", "{}"), "rate_limited");
    refused(&f.send("tonneau", r#"{"action":"open"}"#), "rate_limited");
    // Not opening: tonneau close.
    accepted(&f.send("tonneau", r#"{"action":"close"}"#));
    // Risky 6/h: the 3 openings count, 3 more that open nothing, then refused.
    for _ in 0..3 {
        accepted(&f.send("sentry-off", "{}"));
        f.now += 61_000;
    }
    refused(&f.send("sentry-off", "{}"), "rate_limited");
    // The counters survive a restart.
    f.reopen();
    refused(&f.send("sentry-off", "{}"), "rate_limited");
    // An hour after the first: one is free again.
    f.now = T0 + 3_600_000;
    accepted(&f.send("unlock", "{}"));

    // The risky limit alone also holds the openings.
    let mut g = Fx::new();
    limits(&mut g, None, Some(1), None);
    accepted(&g.send("unlock", "{}"));
    refused(&g.send("unlock", "{}"), "rate_limited");
    accepted(&g.send("wake", "{}"));

    // All commands per minute.
    let mut g = Fx::new();
    limits(&mut g, None, None, Some(10));
    for _ in 0..10 {
        accepted(&g.send("wake", "{}"));
    }
    refused(&g.send("wake", "{}"), "rate_limited");
    refused(&g.send("honk", "{}"), "rate_limited");
    g.reopen();
    refused(&g.send("wake", "{}"), "rate_limited");
    g.now += 60_000;
    accepted(&g.send("wake", "{}"));
}

/// 0, set by hand before or after the change, blocks every opening command.
#[test]
fn zero_openings_stays_blocked() {
    let root = |f: &Fx| f.dir.path().join("ctl").join(crate::state::SETTINGS);
    let mut f = Fx::new();
    std::fs::write(root(&f), r#"{"v":1,"master_on":true,"groups":["access","security"],"opening_per_h":0,"relock_s":60}"#).unwrap();
    f.reopen();
    for (v, a) in [
        ("unlock", "{}"),
        ("frunk-open", "{}"),
        ("trunk-open", "{}"),
        ("windows-vent", "{}"),
        ("homelink", "{}"),
        ("remote-start", "{}"),
        ("tonneau", r#"{"action":"open"}"#),
        ("sunroof", r#"{"action":"vent"}"#),
    ] {
        refused(&f.send(v, a), "rate_limited");
    }
    accepted(&f.send("lock", "{}"));
    accepted(&f.send("sentry-off", "{}"));
    // The default of the same versions is no limit.
    std::fs::write(root(&f), r#"{"v":1,"master_on":true,"groups":["access"],"opening_per_h":3,"relock_s":60}"#).unwrap();
    f.reopen();
    for _ in 0..10 {
        accepted(&f.send("unlock", "{}"));
    }
}

#[test]
fn refusals_are_not_counted() {
    let mut f = Fx::new();
    limits(&mut f, None, None, Some(2));
    accepted(&f.send("wake", "{}"));
    f.local.busy = true;
    for _ in 0..3 {
        refused(&f.send("wake", "{}"), "busy");
    }
    f.local.busy = false;
    accepted(&f.send("wake", "{}"));
    refused(&f.send("wake", "{}"), "rate_limited");
    // rate_limited comes before duplicate_of and busy.
    f.local.busy = true;
    let r1 = f.req("wake", "{}");
    let mut r2 = f.req("wake", "{}");
    r2.idem = r1.idem.clone();
    refused(&f.run(&r2), "rate_limited");
}

#[test]
fn duplicate_idem() {
    let mut f = Fx::new();
    let r1 = f.req("honk", "{}");
    accepted(&f.run(&r1));
    let mut r2 = f.req("honk", "{}");
    r2.idem = r1.idem.clone();
    refused(&f.run(&r2), &format!("duplicate_of:{}", r1.id));
    // After 10 min the idem is free again.
    f.now += 600_000;
    let mut r3 = f.req("honk", "{}");
    r3.idem = r1.idem.clone();
    accepted(&f.run(&r3));
    // SPEC-Q24: a refused first envelope records no idem.
    f.local.busy = true;
    let r4 = f.req("honk", "{}");
    refused(&f.run(&r4), "busy");
    f.local.busy = false;
    let mut r5 = f.req("honk", "{}");
    r5.idem = r4.idem.clone();
    accepted(&f.run(&r5));
    // duplicate_of comes before busy.
    f.local.busy = true;
    let mut r6 = f.req("honk", "{}");
    r6.idem = r5.idem.clone();
    refused(&f.run(&r6), &format!("duplicate_of:{}", r5.id));
}

#[test]
fn busy_rules() {
    let mut f = Fx::new();
    f.local.busy = true;
    refused(&f.send("lock", "{}"), "busy");
    accepted(&f.send("ping", "{}"));
    accepted(&f.send("cancel", r#"{"all":true}"#));
    accepted(&f.send("log-sync", r#"{"from_n":1}"#));
    // Pi-only edits go to the schedule-store queue: busy only when it is full.
    let w = r#"{"base_version":0,"on":true,"mode":"range","low_dc":-50,"high_dc":50,"target_dc":156,"how":"manual","start":240,"end":420,"days":127}"#;
    assert!(accepted(&f.send("warmup-set", w)).resolved.pi_only);
    let bh = r#"{"base_version":0,"type":"battery_heat","days":1,"start":5,"one_time":false,"enabled":true}"#;
    assert!(accepted(&f.send("sched-add", bh)).resolved.pi_only);
    f.local.sched_queue_full = true;
    refused(&f.send("warmup-set", w), "busy");
    refused(&f.send("sched-add", bh), "busy");
    // A car-item S edit is a car command: busy with the executor, not the queue.
    f.local.sched_queue_full = false;
    let lc = r#"{"base_version":0,"item":"lc","type":"legacy_charge","enabled":true,"minutes":60}"#;
    refused(&f.send("sched-edit", lc), "busy");
    f.local.busy = false;
    f.local.sched_queue_full = true;
    assert!(!accepted(&f.send("sched-edit", lc)).resolved.pi_only);
}

#[test]
fn refusal_head_carries_log_fields() {
    let mut f = Fx::new();
    f.enrol();
    let code = f.good_code();
    f.local.busy = true;
    match f.with_cc("unlock", &code, SLOT) {
        Outcome::Refuse { head, .. } => {
            assert_eq!(head.verb.as_deref(), Some("unlock"));
            assert_eq!(head.actor.as_deref(), Some("u-0123456789ab"));
            assert_eq!(head.cc_slot.as_deref(), Some(SLOT));
        }
        o => panic!("{o:?}"),
    }
}

#[test]
fn not_paired_drops() {
    let mut f = Fx::new();
    let env = {
        let r = f.req("lock", "{}");
        f.seal(&r.to_bytes())
    };
    f.store.set_pairing(None).unwrap();
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::NotPaired);
}

#[test]
fn late_fields_keep_their_i3_position() {
    let mut f = Fx::new();
    // (a) clock unsynced + "actor":5 → clock_unsynced.
    f.synced = false;
    let r = f.req("lock", "{}");
    let s = String::from_utf8(r.to_bytes()).unwrap().replace(r#""actor":"u-0123456789ab""#, r#""actor":5"#);
    refused(&f.run_bytes(&f.seal(s.as_bytes())), "clock_unsynced");
    f.synced = true;
    // (b) a BLOCK verb with a malformed cc → blocked_verb.
    let r = f.req("summon", "{}");
    let s = String::from_utf8(r.to_bytes()).unwrap().replace(r#""tier":0"#, r#""tier":0,"cc":"x""#);
    refused(&f.run_bytes(&f.seal(s.as_bytes())), "blocked_verb");
    // (c) past the deadline with "args":[] → expired/expired.
    let r = f.req("lock", "{}");
    let s = String::from_utf8(r.to_bytes()).unwrap().replace(r#""args":{}"#, r#""args":[]"#);
    let env = f.seal(s.as_bytes());
    f.now += 30_000;
    refused(&f.run_bytes(&env), "expired");
    // Within the window, the mistyped field is bad_args at its own step.
    let r = f.req("lock", "{}");
    let s = String::from_utf8(r.to_bytes()).unwrap().replace(r#""args":{}"#, r#""args":[]"#);
    refused(&f.run_bytes(&f.seal(s.as_bytes())), "bad_args");
    // An unknown verb is unknown_verb even with a mistyped tier.
    let r = f.req("fly", "{}");
    let s = String::from_utf8(r.to_bytes()).unwrap().replace(r#""tier":0"#, r#""tier":"0""#);
    refused(&f.run_bytes(&f.seal(s.as_bytes())), "unknown_verb");
}

/// What no limit holds back and none counts (SPEC-Q126).
const EXEMPT: [(&str, &str); 7] = [
    ("ping", "{}"),
    ("cancel", r#"{"all":true}"#),
    ("log-sync", r#"{"from_n":1}"#),
    ("lock", "{}"),
    ("trunk-stop", "{}"),
    ("tonneau", r#"{"action":"stop"}"#),
    ("warmup-test-stop", "{}"),
];

#[test]
fn exempt_commands_are_never_limited_and_never_counted() {
    let mut f = Fx::new();
    limits(&mut f, Some(0), Some(0), Some(1));
    // Not counted: the one command a minute is still there after all of them.
    for (v, a) in EXEMPT {
        for _ in 0..3 {
            accepted(&f.send(v, a));
        }
    }
    assert_eq!(f.store.caps(), &crate::caps::Caps::default());
    accepted(&f.send("wake", "{}"));
    // Not held back: with every limit used up they still pass.
    for (v, a) in EXEMPT {
        accepted(&f.send(v, a));
    }
    // Everything else is refused, the near names too.
    for (v, a) in [
        ("wake", "{}"),
        ("auto-secure", "{}"),
        ("trunk-close", "{}"),
        ("tonneau", r#"{"action":"close"}"#),
        ("tonneau", r#"{"action":"open"}"#),
        ("sunroof", r#"{"action":"close"}"#),
        ("warmup-test-start", "{}"),
        ("charge-stop", "{}"),
    ] {
        refused(&f.send(v, a), "rate_limited");
    }
    assert_eq!(f.store.caps().used(crate::caps::Bucket::All, f.now), 1);
    // The other checks still hold for them.
    f.local.busy = true;
    refused(&f.send("lock", "{}"), "busy");
    accepted(&f.send("cancel", r#"{"all":true}"#));
    f.settings(|s| s.master_on = false);
    refused(&f.send("lock", "{}"), "control_off");
}

/// `checks.json` asks a lookup that says "a set limit is used up": the cases
/// Sentry Mate will add, on [`decide`] itself.
#[test]
fn decide_with_caps_ok_false() {
    struct Full;
    impl Lookups for Full {
        type Error = StateError;
        fn id_cache(&self, _: &Ulid) -> Cached {
            Cached::No
        }
        fn received(&mut self, _: Ulid, _: u64, _: Option<String>, _: Option<String>) -> Result<(), StateError> {
            Ok(())
        }
        fn car_code(&mut self, _: &str, _: &str, _: u64) -> Result<(CcOutcome, bool), StateError> {
            panic!("no car code here")
        }
        fn caps_ok(&self, _: &Resolved, _: u64) -> bool {
            false
        }
        fn idem_earlier(&self, _: &str, _: &Ulid, _: u64) -> Option<String> {
            None
        }
        fn executor_busy(&self) -> bool {
            false
        }
        fn store_queue_full(&self) -> bool {
            false
        }
    }
    let mut f = Fx::new();
    let sm = f.sm.public();
    let mut run = |v: &str, a: &str| {
        let r = f.req(v, a);
        let bytes = f.seal(&r.to_bytes());
        let view = View {
            sm_kid: &sm.kid(),
            sm_pub: &sm,
            car: CAR,
            vin_h: VIN_H,
            last_seq: 0,
            clock: Clock { now_ms: f.now, synced: true },
            control_on: true,
            car_code_switch: false,
            allow: &Group::SWITCHABLE,
            supported: &|_| true,
        };
        decide(&view, &mut Full, &bytes).unwrap()
    };
    for (v, a) in EXEMPT {
        let d = run(v, a);
        assert!(matches!(d, Decision::Accept { .. }), "{v}: {d:?}");
    }
    for a in [r#"{"action":"close"}"#, r#"{"action":"open"}"#] {
        let d = run("tonneau", a);
        assert!(matches!(&d, Decision::Refuse { status: ResStatus::Refused, code, .. } if code == "rate_limited"), "{d:?}");
    }
}

/// A failed state write: Err, no panic, nothing changed in memory; the
/// redelivery is checked afresh once writes work again.
#[test]
fn failed_write_changes_nothing() {
    let mut f = Fx::new();
    let kid = f.sm.public().kid();
    // A full cache of old finals, so every new id evicts one (index shifts).
    let first = f.now;
    let mut ids = Vec::new();
    for _ in 0..600 {
        let r = f.req("ping", "{}");
        ids.push(r.id);
        let env = f.seal(&r.to_bytes());
        f.store.record_received(&kid, r.id, r.seq, first, None, None).unwrap();
        f.store.put_final(&r.id, &env, &pc(r.id, r.seq)).unwrap();
    }
    f.now += crate::state::ID_CACHE_MS + 1000;
    let before = f.store.last_seq(&kid);
    let count = f.store.id_count();
    let r = f.req("lock", "{}");
    let env = f.seal(&r.to_bytes());
    f.fail_writes.store(true, Ordering::SeqCst);
    let clock = Clock { now_ms: f.now, synced: true };
    assert!(check(&env, &mut f.store, clock, &f.local).is_err());
    assert_eq!(f.store.last_seq(&kid), before);
    assert_eq!(f.store.id_count(), count);
    // QoS redelivery while writes still fail: Err again, never a panic.
    assert!(check(&env, &mut f.store, clock, &f.local).is_err());
    // Every cached id still maps to its own entry.
    for id in &ids {
        assert!(f.store.id_entry(id).is_none_or(|e| e.id == *id));
    }
    f.fail_writes.store(false, Ordering::SeqCst);
    accepted(&f.run_bytes(&env));
    assert_eq!(f.store.last_seq(&kid), r.seq);
    // A failure in a later write (caps/idem) leaves the counters as they were.
    let used = f.store.caps().used(crate::caps::Bucket::All, f.now);
    f.fail_writes.store(true, Ordering::SeqCst);
    let r = f.req("wake", "{}");
    assert!(check(&f.seal(&r.to_bytes()), &mut f.store, clock, &f.local).is_err());
    assert_eq!(f.store.caps().used(crate::caps::Bucket::All, f.now), used);
}

/// A car-code write failure leaves the slot's use unchanged.
#[test]
fn failed_car_code_write_changes_nothing() {
    let mut f = Fx::new();
    f.enrol();
    let w = f.wrong_code();
    let mut r = f.req("unlock", "{}");
    r.cc = Some(crate::payload::CarCodeProof { slot: SLOT.into(), code: w });
    let env = f.seal(&r.to_bytes());
    let before = f.store.slot_use(SLOT);
    // Let the first write (record_received) through, fail the car-code write.
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    let root = f.dir.path().join("ctl");
    let hook: PreWrite = Arc::new(move || {
        if h.fetch_add(1, Ordering::SeqCst) >= 1 { Err(std::io::Error::other("remount failed")) } else { Ok(()) }
    });
    f.store = Store::open(StateDir::new(&root, Some(hook)).unwrap(), f.now).unwrap();
    let clock = Clock { now_ms: f.now, synced: true };
    assert!(check(&env, &mut f.store, clock, &f.local).is_err());
    assert_eq!(f.store.slot_use(SLOT), before);
}

/// D.6/D.8: a crash between caching a final and appending its cmd entry is
/// repaired at start under the final's own log_n, before any other entry.
#[test]
fn final_without_log_entry_is_repaired() {
    let mut f = Fx::new();
    let logdir = f.dir.path().join("log");
    let mut log = CmdLog::open(&logdir).unwrap();
    log.append(T0, LogKind::Boot { version: "1".into() }).unwrap();
    let r = f.req("lock", "{}");
    let env = f.seal(&r.to_bytes());
    accepted(&f.run_bytes(&env));
    let n = log.next_n();
    let cmd = PendingCmd {
        log_n: n,
        at_ms: f.now,
        kind: LogKind::Cmd {
            id: r.id,
            verb: Some("lock".into()),
            actor: Some(r.actor.clone()),
            seq: r.seq,
            status: ResStatus::Done,
            code: "ok".into(),
            cc_slot: None,
        },
    };
    f.store.put_final(&r.id, b"FINAL", &cmd).unwrap();
    // Crash here: no append.
    drop(log);
    f.reopen();
    let mut log = CmdLog::open(&logdir).unwrap();
    assert_eq!(f.store.finals_missing_log(log.head().n).unwrap(), vec![cmd.clone()]);
    assert_eq!(f.store.repair_log(&mut log).unwrap(), vec![n]);
    let last = crate::payload::LogEntry::from_line(log.lines().unwrap().last().unwrap()).unwrap();
    assert_eq!((last.n, last.kind), (n, cmd.kind));
    assert_eq!(log.verify().unwrap(), n);
    // Nothing left to repair; the cached final is re-sent as is.
    assert!(f.store.repair_log(&mut log).unwrap().is_empty());
    assert!(matches!(f.run_bytes(&env), Outcome::Cached { envelope, .. } if envelope == b"FINAL"));
}

/// D.8 entries always fit: an over-long or unknown verb or a malformed actor
/// is left out of the refusal's head, so its cmd entry can always be written.
#[test]
fn bad_args_head_always_serialises() {
    let long = "v".repeat(2100);
    for (from, to, want) in [
        (r#""verb":"lock""#, format!(r#""verb":"{long}""#), "unknown_verb"),
        (r#""actor":"u-0123456789ab""#, format!(r#""actor":"{long}""#), "bad_args"),
    ] {
        let mut f = Fx::new();
        let r = f.req("lock", "{}");
        let s = String::from_utf8(r.to_bytes()).unwrap().replace(from, &to);
        match f.run_bytes(&f.seal(s.as_bytes())) {
            Outcome::Refuse { head, code, .. } => {
                assert_eq!(code, want);
                // Exactly the over-long field is left out.
                assert_eq!(head.verb.is_none(), want == "unknown_verb");
                assert_eq!(head.actor.is_none(), want == "bad_args");
                let e = crate::payload::LogEntry {
                    n: 1,
                    prev: crate::log::ZERO_HASH.into(),
                    at_ms: f.now,
                    kind: LogKind::Cmd {
                        id: head.id,
                        verb: head.verb,
                        actor: head.actor,
                        seq: head.seq,
                        status: ResStatus::Refused,
                        code,
                        cc_slot: head.cc_slot,
                    },
                };
                assert!(e.to_line().is_ok());
            }
            o => panic!("{o:?}"),
        }
    }
}

/// I.1 unpair: pairing, last_seq, the id cache and results, the slots and the
/// switch are wiped and stay wiped after a restart; master off; a new pairing
/// starts clean.
#[test]
fn unpair_wipes_and_repair_starts_clean() {
    let mut f = Fx::new();
    f.enrol();
    f.store.set_car_code_required(true).unwrap();
    let r = f.req("lock", "{}");
    let env = f.seal(&r.to_bytes());
    accepted(&f.run_bytes(&env));
    f.store.put_final(&r.id, b"FINAL", &pc(r.id, 1)).unwrap();
    let kid = f.sm.public().kid();
    assert!(f.store.settings().master_on);
    f.store.unpair().unwrap();
    {
        let st = &f.store;
        assert!(st.pairing().is_none());
        assert!(!st.settings().master_on);
        assert_eq!(st.last_seq(&kid), 0);
        assert_eq!(st.id_count(), 0);
        assert!(st.carcodes().slots().is_empty());
        assert!(!st.carcodes().required);
        assert_eq!(st.slot_use(SLOT), Default::default());
    }
    let root = f.dir.path().join("ctl");
    assert_eq!(std::fs::read_dir(root.join("results")).unwrap().count(), 0);
    assert!(!root.join("carcodes.json").exists());
    f.reopen();
    assert!(f.store.pairing().is_none());
    assert!(f.store.carcodes().slots().is_empty());
    assert_eq!(f.store.id_count(), 0);
    // A redelivered old id gets nothing after the unpair.
    assert_eq!(dropped(&f.run_bytes(&env)), &DropReason::NotPaired);
    // Pair again (same SM): master off, no slots; the old id is not cached any more.
    f.store.set_pairing(Some(Pairing { car: CAR.into(), vin_h: VIN_H.into(), sm_pub: f.sm.public() })).unwrap();
    assert!(!f.store.settings().master_on);
    refused(&f.run_bytes(&env), "control_off");
}

/// An unpair interrupted half way is finished at the next start.
#[test]
fn interrupted_unpair_is_finished_on_open() {
    let mut f = Fx::new();
    f.enrol();
    let root = f.dir.path().join("ctl");
    std::fs::write(root.join(crate::state::UNPAIR_MARK), b"{}").unwrap();
    f.reopen();
    assert!(f.store.pairing().is_none());
    assert!(f.store.carcodes().slots().is_empty());
    assert!(!root.join(crate::state::UNPAIR_MARK).exists());
}

/// B.2 step 2: pairing leaves the master switch off, also over an earlier on.
#[test]
fn pairing_turns_master_off() {
    let mut f = Fx::new();
    limits(&mut f, Some(1), Some(2), Some(30));
    let kept = f.store.settings().limits;
    assert!(f.store.settings().master_on);
    let other = PiKey::from_seed(&[9; 32]);
    f.store.set_pairing(Some(Pairing { car: CAR.into(), vin_h: VIN_H.into(), sm_pub: other.public() })).unwrap();
    assert!(!f.store.settings().master_on);
    // SPEC-Q63: every group goes off too; the limits are kept.
    assert!(f.store.settings().groups.is_empty());
    assert_eq!(f.store.settings().limits, kept);
    f.reopen();
    assert!(!f.store.settings().master_on);
    assert!(f.store.settings().groups.is_empty());
}

/// SPEC-Q41: a clock that stepped back does not lock the owner out until the
/// clock catches up; the counts still hold for one window.
#[test]
fn clock_step_back_through_check() {
    let mut f = Fx::new();
    limits(&mut f, None, None, Some(10));
    f.now = 2_000_000_000_000;
    for _ in 0..10 {
        accepted(&f.send("wake", "{}"));
    }
    f.now = T0 + 120_000;
    refused(&f.send("wake", "{}"), "rate_limited");
    f.now += 60_000;
    accepted(&f.send("wake", "{}"));
}
