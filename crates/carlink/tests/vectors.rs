//! Checks the crate against every vector in `crates/carlink/vectors/`.
//!
//! SPEC-Q1: these vectors are the Pi's own (`"source":"pi-provisional"`), made
//! by `vectors/tools/generate.py` from the spec text with an independent
//! Python implementation. They must be diffed against Sentry Mate's normative
//! vectors once those are published.

use sentryusb_carlink::encoding::{self, ItemId, Ulid};
use sentryusb_carlink::envelope::{self, EnvelopeError, Topic};
use sentryusb_carlink::json::{self, JsonError, ParseOptions};
use sentryusb_carlink::keys::{self, KeyError, KeyRole, PiKey, PublicKey};
use sentryusb_carlink::log::{self, LogError};
use sentryusb_carlink::payload::{LogBatch, Req, Res, Sched, Status, Will};
use serde_json::Value as J;

fn load(name: &str, text: &str) -> J {
    let v: J = serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(v["source"], "pi-provisional", "{name}: every vector file is marked provisional (SPEC-Q1)");
    v
}

fn s(v: &J) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

fn arr(v: &J) -> &Vec<J> {
    v.as_array().unwrap_or_else(|| panic!("not an array: {v}"))
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn seed(v: &J) -> [u8; 32] {
    hex(s(v)).try_into().unwrap()
}

fn key_err(e: &KeyError) -> &'static str {
    match e {
        KeyError::IsSentryMateKey => "is_sentry_mate_key",
        KeyError::IsPiKey => "is_pi_key",
        KeyError::Prefix => "prefix",
        KeyError::Encoding => "encoding",
        KeyError::BadPoint => "bad_point",
        _ => "other",
    }
}

fn json_err(e: &JsonError) -> &'static str {
    match e {
        JsonError::Utf8 => "utf8",
        JsonError::Bom => "bom",
        JsonError::Eof => "eof",
        JsonError::Unexpected(_) => "unexpected",
        JsonError::Trailing(_) => "trailing",
        JsonError::DuplicateKey(_) => "duplicate_key",
        JsonError::NotInteger(_) => "not_integer",
        JsonError::LeadingZero(_) => "leading_zero",
        JsonError::NegativeZero(_) => "negative_zero",
        JsonError::OutOfRange(_) => "out_of_range",
        JsonError::Negative(_) => "negative",
        JsonError::ControlInString(_) => "control_in_string",
        JsonError::BadEscape(_) => "bad_escape",
        JsonError::Surrogate(_) => "surrogate",
        JsonError::TooDeep => "too_deep",
        JsonError::NotObject => "not_object",
    }
}

fn env_err(e: &EnvelopeError) -> &'static str {
    match e {
        EnvelopeError::TooLarge(_) => "too_large",
        EnvelopeError::OuterJson(_) => "outer_json",
        EnvelopeError::OuterKeys => "outer_keys",
        EnvelopeError::OuterType => "outer_type",
        EnvelopeError::Version => "version",
        EnvelopeError::UnknownTopic => "unknown_topic",
        EnvelopeError::TopicMismatch => "topic_mismatch",
        EnvelopeError::KidMismatch => "kid_mismatch",
        EnvelopeError::PayloadEncoding => "payload_encoding",
        EnvelopeError::SigEncoding => "sig_encoding",
        EnvelopeError::BadSignature => "bad_signature",
        EnvelopeError::PayloadJson(_) => "payload_json",
        EnvelopeError::PayloadVersion => "payload_version",
    }
}

// ---------------------------------------------------------------- fp.json

#[test]
fn fp_vectors() {
    let v = load("fp.json", include_str!("../vectors/fp.json"));
    for c in arr(&v["cases"]) {
        let k = PiKey::from_seed(&seed(&c["seed_hex"]));
        let p = k.public();
        assert_eq!(encoding::hex_lower(p.as_bytes()), s(&c["pub_hex"]));
        assert_eq!(p.to_text(KeyRole::SentryMate), s(&c["smk1"]));
        assert_eq!(p.to_text(KeyRole::Pi), s(&c["spk1"]));
        assert_eq!(p.kid(), s(&c["kid"]));
        assert_eq!(p.fingerprint(), s(&c["fingerprint"]));
        assert_eq!(PublicKey::parse_text(s(&c["smk1"]), KeyRole::SentryMate).unwrap(), p);
        assert_eq!(PublicKey::parse_text(s(&c["spk1"]), KeyRole::Pi).unwrap(), p);
    }
    for r in arr(&v["refusals"]) {
        let want = match s(&r["want"]) {
            "smk1" => KeyRole::SentryMate,
            _ => KeyRole::Pi,
        };
        let e = PublicKey::parse_text(s(&r["text"]), want).expect_err(s(&r["text"]));
        assert_eq!(key_err(&e), s(&r["error"]), "{}", s(&r["text"]));
    }
}

// ---------------------------------------------------------------- hash.json

#[test]
fn hash_vectors() {
    let v = load("hash.json", include_str!("../vectors/hash.json"));
    for c in arr(&v["vin_h"]) {
        assert_eq!(keys::vin_h(s(&c["vin"])).unwrap(), s(&c["vin_h"]));
    }
    for c in arr(&v["vin_refusals"]) {
        assert!(keys::vin_h(s(c)).is_err(), "{c}");
    }
    for c in arr(&v["actor"]) {
        let secret: [u8; 32] = hex(s(&c["secret_hex"])).try_into().unwrap();
        let acct: u64 = s(&c["account_id"]).parse().unwrap();
        let a = keys::actor(&secret, acct);
        assert_eq!(a, s(&c["actor"]));
        assert!(encoding::is_actor(&a));
    }
    for c in arr(&v["idem"]) {
        let acct: u64 = s(&c["account_id"]).parse().unwrap();
        let i = keys::idem(acct, s(&c["car"]), s(&c["key"])).unwrap();
        assert_eq!(i, s(&c["idem"]));
        assert!(encoding::is_idem(&i));
    }
}

// ---------------------------------------------------------------- encoding.json

fn json_case(c: &J) {
    let bytes = match c.get("json") {
        Some(t) => s(t).as_bytes().to_vec(),
        None => hex(s(&c["json_hex"])),
    };
    let r = json::parse(&bytes, &ParseOptions::PAYLOAD);
    match c.get("error") {
        None => {
            assert_eq!(c["ok"], true);
            r.unwrap_or_else(|e| panic!("{c}: {e}"));
        }
        Some(e) => {
            let got = r.expect_err(&c.to_string());
            assert_eq!(json_err(&got), s(e), "{c}");
        }
    }
}

#[test]
fn encoding_vectors() {
    let v = load("encoding.json", include_str!("../vectors/encoding.json"));
    for c in arr(&v["base64url"]) {
        let raw = hex(s(&c["hex"]));
        assert_eq!(encoding::b64url_encode(&raw), s(&c["text"]));
        assert_eq!(encoding::b64url_decode(s(&c["text"])).unwrap(), raw);
    }
    for c in arr(&v["base64url_refusals"]) {
        assert!(encoding::b64url_decode(s(c)).is_err(), "{c}");
    }
    for c in arr(&v["hex"]) {
        let n = c["len"].as_u64().unwrap() as usize;
        let ok = c["ok"] == true;
        assert_eq!(encoding::parse_hex_lower(s(&c["text"]), n).is_ok(), ok, "{c}");
        assert_eq!(encoding::is_hex_lower(s(&c["text"]), 2 * n), ok, "{c}");
    }
    for c in arr(&v["ulid"]) {
        assert_eq!(Ulid::parse(s(&c["text"])).is_ok(), c["ok"] == true, "{c}");
    }
    for c in arr(&v["ulid_new"]) {
        let rand: [u8; 10] = hex(s(&c["rand_hex"])).try_into().unwrap();
        let u = Ulid::new(c["now_ms"].as_u64().unwrap(), rand);
        assert_eq!(u.as_str(), s(&c["text"]));
        assert_eq!(Ulid::parse(s(&c["text"])).unwrap(), u);
    }
    for c in arr(&v["car_slug"]) {
        assert_eq!(encoding::is_car_slug(s(&c["text"])), c["ok"] == true, "{c}");
    }
    for c in arr(&v["item_id"]) {
        let r = ItemId::parse(s(&c["text"]));
        assert_eq!(r.is_ok(), c["ok"] == true, "{c}");
        if let Ok(id) = r {
            assert_eq!(id.to_string(), s(&c["text"]));
        }
    }
    for c in arr(&v["sched_id"]) {
        let r = encoding::parse_sched_id(s(&c["text"]));
        match c["value"].as_str() {
            Some(want) => assert_eq!(r.unwrap().to_string(), want),
            None => assert!(r.is_err(), "{c}"),
        }
    }
    for c in arr(&v["actor"]) {
        assert_eq!(encoding::is_actor(s(&c["text"])), c["ok"] == true, "{c}");
    }
    for c in arr(&v["idem"]) {
        assert_eq!(encoding::is_idem(s(&c["text"])), c["ok"] == true, "{c}");
    }
    for c in arr(&v["f_to_dc"]) {
        let f = c["f"].as_i64().unwrap() as i32;
        assert_eq!(i64::from(encoding::dc_from_f(f)), c["dc"].as_i64().unwrap(), "{c}");
    }
    for c in arr(&v["dc_to_f"]) {
        let dc = c["dc"].as_i64().unwrap() as i32;
        assert_eq!(i64::from(encoding::f_from_dc(dc)), c["f"].as_i64().unwrap(), "{c}");
    }
    for c in arr(&v["name"]) {
        let max = c["max"].as_u64().unwrap() as usize;
        let r = encoding::check_name(s(&c["text"]), max);
        assert_eq!(r.is_ok(), c["ok"] == true, "{c}");
        if let Ok(n) = r {
            assert_eq!(n, s(&c["nfc"]));
        }
    }
    for c in arr(&v["json_numbers"]) {
        json_case(c);
    }
    for c in arr(&v["json_structure"]) {
        json_case(c);
    }
}

// ---------------------------------------------------------------- log.json

#[test]
fn log_vectors() {
    let v = load("log.json", include_str!("../vectors/log.json"));
    let lines: Vec<Vec<u8>> = arr(&v["lines"]).iter().map(|l| s(l).as_bytes().to_vec()).collect();
    for (l, h) in lines.iter().zip(arr(&v["hashes"])) {
        assert_eq!(log::entry_hash(l), s(h));
        // Our writer reproduces each line byte for byte.
        let e = sentryusb_carlink::payload::LogEntry::from_line(l).unwrap();
        assert_eq!(e.to_line().unwrap(), *l);
    }
    assert_eq!(log::verify_lines(&lines).unwrap(), lines.len() as u64);

    let batch = LogBatch::from_bytes(s(&v["batch_payload"]).as_bytes()).unwrap();
    assert_eq!(batch.first_n, 1);
    assert_eq!(batch.entries, lines);
    assert_eq!(batch.to_bytes().unwrap(), s(&v["batch_payload"]).as_bytes());

    for case in ["broken", "gap"] {
        let c = &v[case];
        let ls: Vec<Vec<u8>> = arr(&c["lines"]).iter().map(|l| s(l).as_bytes().to_vec()).collect();
        match log::verify_lines(&ls) {
            Err(LogError::ChainBreak(n)) => assert_eq!(n, c["break_at"].as_u64().unwrap(), "{case}"),
            other => panic!("{case}: {other:?}"),
        }
    }

    // The same entries appended through CmdLog give the same chain.
    let dir = tempfile::tempdir().unwrap();
    let mut log = log::CmdLog::open(dir.path()).unwrap();
    for l in &lines {
        let e = sentryusb_carlink::payload::LogEntry::from_line(l).unwrap();
        let (_, written) = log.append(e.at_ms, e.kind).unwrap();
        assert_eq!(written, *l);
    }
    assert_eq!(log.head().hash, s(arr(&v["hashes"]).last().unwrap()));
}

// ---------------------------------------------------------------- envelope.json

fn topic(t: &str) -> Topic {
    Topic::parse(t).unwrap()
}

/// The typed payload parser for `t` accepts the bytes and writes them back
/// byte for byte.
fn typed_roundtrip(t: Topic, p: &[u8]) {
    let back = match t {
        Topic::Req => Req::from_bytes(p).unwrap_or_else(|e| panic!("req: {e}")).to_bytes(),
        Topic::Res => Res::from_bytes(p).unwrap().to_bytes().unwrap(),
        Topic::Status => Status::from_bytes(p).unwrap().to_bytes().unwrap(),
        Topic::Log => LogBatch::from_bytes(p).unwrap().to_bytes().unwrap(),
        Topic::Sched => Sched::from_bytes(p).unwrap().to_bytes().unwrap(),
        Topic::Will => Will::from_bytes(p).unwrap().to_bytes().unwrap(),
    };
    assert_eq!(String::from_utf8(back).unwrap(), String::from_utf8(p.to_vec()).unwrap(), "{}", t.as_str());
}

#[test]
fn envelope_vectors() {
    let v = load("envelope.json", include_str!("../vectors/envelope.json"));
    let sm = PiKey::from_seed(&seed(&v["keys"]["sm"]));
    let pi = PiKey::from_seed(&seed(&v["keys"]["pi"]));
    let key_of = |name: &str| if name == "sm" { sm.public() } else { pi.public() };

    let mut seen = Vec::new();
    for c in arr(&v["ok"]) {
        let t = topic(s(&c["t"]));
        seen.push(t);
        let k = PiKey::from_seed(&seed(&c["seed_hex"]));
        let p = s(&c["payload"]).as_bytes();
        assert_eq!(k.public().kid(), s(&c["kid"]));
        assert_eq!(t.size_cap() as u64, c["cap"].as_u64().unwrap());
        assert_eq!(encoding::hex_lower(&envelope::signed_message(t, p)), s(&c["signed_message_hex"]));
        let sig = k.sign(&envelope::signed_message(t, p));
        assert_eq!(encoding::b64url_encode(&sig), s(&c["sig_b64"]));
        assert_eq!(envelope::outer(t, &k.public().kid(), p, &sig), s(&c["envelope"]).as_bytes());
        assert_eq!(envelope::seal(&k, t, p).unwrap(), s(&c["envelope"]).as_bytes());
        assert!(envelope::outer_len(t, p.len()) == s(&c["envelope"]).len());

        let o = envelope::open(s(&c["envelope"]).as_bytes(), t, s(&c["kid"]), &k.public()).unwrap();
        assert_eq!(o.payload, p);
        typed_roundtrip(t, p);
    }
    seen.sort_by_key(|t| t.as_str());
    assert_eq!(seen.len(), Topic::ALL.len(), "one ok vector per t");

    for c in arr(&v["refusals"]) {
        let e = envelope::open(
            s(&c["envelope"]).as_bytes(),
            topic(s(&c["expect_t"])),
            s(&c["kid"]),
            &key_of(s(&c["key"])),
        )
        .expect_err(s(&c["name"]));
        assert_eq!(env_err(&e), s(&c["error"]), "{}", s(&c["name"]));
    }

    // The small-order-R case must separate strict from loose verification: the
    // cofactorless (non-strict) check accepts it, so only `verify_strict`
    // refuses it (D.1). Otherwise the vector would prove nothing.
    let c = arr(&v["refusals"]).iter().find(|c| s(&c["name"]) == "small-order R").unwrap();
    let outer: J = serde_json::from_str(s(&c["envelope"])).unwrap();
    let p = encoding::b64url_decode(s(&outer["p"])).unwrap();
    let sig: [u8; 64] = encoding::b64url_decode(s(&outer["sig"])).unwrap().try_into().unwrap();
    let msg = envelope::signed_message(Topic::Req, &p);
    let vk = ed25519_dalek::VerifyingKey::from_bytes(sm.public().as_bytes()).unwrap();
    let sig = ed25519_dalek::Signature::from_bytes(&sig);
    assert!(ed25519_dalek::Verifier::verify(&vk, &msg, &sig).is_ok(), "loose verify must accept the small-order-R vector");
    assert!(vk.verify_strict(&msg, &sig).is_err());
    assert!(!sm.public().verify_strict(&msg, &sig.to_bytes()));

    for c in arr(&v["size_caps"]) {
        let t = topic(s(&c["t"]));
        let cap = c["cap"].as_u64().unwrap() as usize;
        let base = s(&c["base"]);
        let k = if t == Topic::Req { &sm } else { &pi };
        let pad = |n: usize| format!("{}{}", " ".repeat(n), base).into_bytes();
        let at = pad(cap - base.len());
        assert_eq!(at.len(), cap);
        envelope::open(&at, t, &k.public().kid(), &k.public()).unwrap();
        let over = pad(cap + 1 - base.len());
        let e = envelope::open(&over, t, &k.public().kid(), &k.public()).unwrap_err();
        assert_eq!(env_err(&e), "too_large");
    }
}

// ------------------------------------------------------------------ step 2

use sentryusb_carlink::carcode::{self, CcOutcome, Slot, SlotUse};
use sentryusb_carlink::park::{self, BcsRead, DriveRead, Gate, GateInput, NeedRead, Read, Shift};
use sentryusb_carlink::registry::{self, Lookup, Resolved};
use sentryusb_carlink::sched::{self, Mirror};

fn row(verb: &str) -> &'static registry::Row {
    match registry::lookup(verb) {
        Lookup::Row(r) => r,
        other => panic!("{verb}: not a wire verb: {other:?}"),
    }
}

fn resolved(verb: &str, args: &str) -> Resolved {
    let o = json::parse_object(args.as_bytes(), &ParseOptions::PAYLOAD).unwrap_or_else(|e| panic!("{verb} {args}: {e}"));
    row(verb).resolve(&o).unwrap_or_else(|e| panic!("{verb} {args}: {e}"))
}

#[test]
fn registry_vectors() {
    let v = load("registry.json", include_str!("../vectors/registry.json"));
    let verbs = arr(&v["verbs"]);
    let names: Vec<&str> = verbs.iter().map(|x| s(&x["verb"])).collect();
    let ours: Vec<&str> = registry::wire_verbs().map(|r| r.verb).collect();
    assert_eq!(names, ours, "the wire verbs, in E.3 order");
    for x in verbs {
        let r = row(s(&x["verb"]));
        assert_eq!(u64::from(r.window_s), x["window_s"].as_u64().unwrap(), "{}", r.verb);
        assert_eq!(registry::admin_only_verb(r.verb), x["admin_only"].as_bool().unwrap(), "{}", r.verb);
    }
    let mut n = 0;
    for c in arr(&v["cases"]) {
        let verb = s(&c["verb"]);
        let args = s(&c["args"]);
        let o = match json::parse_object(args.as_bytes(), &ParseOptions::PAYLOAD) {
            Ok(o) => o,
            Err(e) => {
                assert!(!c["ok"].as_bool().unwrap(), "{verb} {args}: parse {e}");
                continue;
            }
        };
        let got = row(verb).resolve(&o);
        match (got, c["ok"].as_bool().unwrap()) {
            (Ok(r), true) => {
                assert_eq!(r.group.as_str(), s(&c["group"]), "{verb} {args}");
                assert_eq!(u64::from(r.tier), c["tier"].as_u64().unwrap(), "{verb} {args}");
                assert_eq!(r.wake.as_str(), s(&c["wake"]), "{verb} {args}");
                assert_eq!(r.pi_only, c["pi_only"].as_bool().unwrap(), "{verb} {args}");
                assert_eq!(r.opening, c["opening"].as_bool().unwrap(), "{verb} {args}");
            }
            (Err(_), false) => {}
            (got, want) => panic!("{verb} {args}: want ok={want}, got {got:?}"),
        }
        n += 1;
    }
    assert!(n > 300, "{n} arg cases");
    for x in arr(&v["blocked"]) {
        assert!(matches!(registry::lookup(s(&x["verb"])), Lookup::Blocked), "{x}");
    }
    for x in arr(&v["unknown"]) {
        assert!(
            matches!(registry::lookup(s(&x["verb"])), Lookup::Reserved | Lookup::Internal(_) | Lookup::Unknown),
            "{x}"
        );
    }
}

fn opt_bool(v: &J) -> Option<bool> {
    v.as_bool()
}

#[test]
fn park_vectors() {
    let v = load("park.json", include_str!("../vectors/park.json"));
    for c in arr(&v["cases"]) {
        let r = resolved(s(&c["verb"]), s(&c["args"]));
        let bcs = match &c["bcs"] {
            J::Null => Read::NotRead,
            J::String(x) if x == "failed" => Read::Failed,
            b => Read::Ok(BcsRead {
                finished_ms: b["finished_ms"].as_u64().unwrap(),
                asleep: b["asleep"].as_bool().unwrap(),
                user_present: opt_bool(&b["user_present"]),
                locked: None,
            }),
        };
        let drive = match &c["drive"] {
            J::Null => Read::NotRead,
            J::String(x) if x == "failed" => Read::Failed,
            d => Read::Ok(DriveRead {
                started_ms: d["started_ms"].as_u64().unwrap(),
                finished_ms: d["finished_ms"].as_u64().unwrap(),
                shift: d["shift"].as_str().map(|x| Shift::parse(x).unwrap()),
                speed: d["speed"].as_i64(),
            }),
        };
        let inp = GateInput {
            accepted_ms: c["accepted_ms"].as_u64().unwrap(),
            send_ms: c["send_ms"].as_u64().unwrap(),
            bcs,
            drive,
        };
        let got = match park::gate(&r, &inp) {
            Gate::Exempt => "exempt",
            Gate::PassAsleep => "pass_asleep",
            Gate::Pass => "pass",
            Gate::Refuse(x) => x.code(),
            Gate::Need(NeedRead::Bcs) => "need_bcs",
            Gate::Need(NeedRead::Drive) => "need_drive",
        };
        assert_eq!(got, s(&c["outcome"]), "{} / {}", s(&c["verb"]), s(&c["name"]));
    }
    for c in arr(&v["remote_start"]) {
        let b = BcsRead { finished_ms: 0, asleep: false, user_present: opt_bool(&c["user_present"]), locked: opt_bool(&c["locked"]) };
        assert_eq!(park::remote_start_ok(&b), c["ok"].as_bool().unwrap(), "{c}");
    }
}

#[test]
fn cc_vectors() {
    let v = load("cc.json", include_str!("../vectors/cc.json"));
    for c in arr(&v["totp"]) {
        let step = carcode::step_of(c["now_ms"].as_u64().unwrap());
        assert_eq!(step, c["step"].as_u64().unwrap());
        assert_eq!(carcode::totp(&hex(s(&c["secret"])), step), s(&c["code"]));
    }
    let secret: [u8; 20] = hex(s(&v["slot"]["secret"])).try_into().unwrap();
    let slot = Slot::new(s(&v["slot"]["id"]), secret, "v").unwrap();
    for sc in arr(&v["scenarios"]) {
        let known = sc["slot_known"].as_bool().unwrap_or(true);
        let mut usage = SlotUse::default();
        for st in arr(&sc["steps"]) {
            let (out, newly) = carcode::verify(
                known.then_some(&slot),
                &mut usage,
                s(&st["code"]),
                st["now_ms"].as_u64().unwrap(),
            );
            let name = s(&sc["name"]);
            match out {
                CcOutcome::Ok { step } => {
                    assert_eq!(s(&st["expect"]), "ok", "{name}");
                    assert_eq!(step, st["step"].as_u64().unwrap(), "{name}");
                }
                other => assert_eq!(other.code().unwrap(), s(&st["expect"]), "{name}"),
            }
            if let Some(n) = st["newly_locked"].as_bool() {
                assert_eq!(newly, n, "{name}");
            }
        }
    }
    // The presence rules are driven through `check` in src/check/tests.rs.
    assert_eq!(arr(&v["presence"]).len(), 24);
}

#[test]
fn sched_vectors() {
    let v = load("sched.json", include_str!("../vectors/sched.json"));
    let m = s(&v["message"]);
    let parsed = Sched::from_bytes(m.as_bytes()).unwrap();
    assert_eq!(parsed.to_bytes().unwrap(), m.as_bytes());
    for c in arr(&v["days"]) {
        let d = c["days"].as_u64().unwrap();
        let want = c["protocol"].as_i64();
        assert_eq!(sched::days_to_protocol(u8::try_from(d).unwrap()).map(i64::from), want, "{c}");
        if let Some(p) = want {
            assert_eq!(sched::days_from_protocol(i32::try_from(p).unwrap()).map(u64::from), Some(d));
        } else {
            assert_eq!(sched::days_from_protocol(i32::try_from(d).unwrap()), None);
        }
    }
    for c in arr(&v["windows"]) {
        let g = |k: &str| c[k].as_u64().unwrap();
        let got = sched::in_window(
            u16::try_from(g("start")).unwrap(),
            u16::try_from(g("end")).unwrap(),
            u8::try_from(g("days")).unwrap(),
            u8::try_from(g("weekday")).unwrap(),
            u16::try_from(g("minute")).unwrap(),
        );
        assert_eq!(got, c["in"].as_bool().unwrap(), "{c}");
    }
    for c in arr(&v["dc_to_f"]) {
        let dc = i32::try_from(c["dc"].as_i64().unwrap()).unwrap();
        assert_eq!(i64::from(encoding::f_from_dc(dc)), c["f"].as_i64().unwrap(), "{c}");
    }
    for c in arr(&v["f_to_dc"]) {
        let f = i32::try_from(c["f"].as_i64().unwrap()).unwrap();
        assert_eq!(i64::from(encoding::dc_from_f(f)), c["dc"].as_i64().unwrap(), "{c}");
    }
    for c in arr(&v["latlon"]) {
        let bits = u32::from_str_radix(s(&c["f32_bits"]), 16).unwrap();
        assert_eq!(sched::micro_degrees(f32::from_bits(bits)), c["micro"].as_i64().unwrap(), "{c}");
    }
    for c in arr(&v["latlon_tolerance"]) {
        assert_eq!(sched::latlon_equal(c["a"].as_i64().unwrap(), c["b"].as_i64().unwrap()), c["equal"].as_bool().unwrap());
    }
    for c in arr(&v["mirror"]) {
        let g = |k: &str| c[k].as_u64().unwrap();
        let got: Mirror = sched::mirror_decision(
            c["stored"].as_bool().unwrap(),
            g("last_n"),
            g("last_ver"),
            g("n"),
            g("ver"),
            c["same_content"].as_bool().unwrap(),
        );
        assert_eq!(got.as_str(), s(&c["decision"]), "{c}");
    }
}
