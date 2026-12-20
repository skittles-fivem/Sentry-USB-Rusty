//! The vector ops (`vectors/README.md` "Ops") on the Pi's implementation.

use sentryusb_carlink::carcode::{self, CcOutcome, Slot, SlotUse};
use sentryusb_carlink::encoding::{self, ItemId, Ulid};
use sentryusb_carlink::envelope::{self, Topic};
use sentryusb_carlink::files;
use sentryusb_carlink::json::{self, ParseOptions};
use sentryusb_carlink::keys::{self, KeyRole, PiKey, PublicKey};
use sentryusb_carlink::check;
use sentryusb_carlink::log;
use sentryusb_carlink::park;
use sentryusb_carlink::payload::How;
use sentryusb_carlink::registry::{self, Group, Lookup, Resolved, Row};
use sentryusb_carlink::sched;
use sentryusb_carlink::schema;
use serde_json::{Value as J, json};

pub const SM_SEED: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
pub const PI_SEED: &str = "202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f";
pub const SM2_SEED: &str = "404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f";

pub fn s<'a>(v: &'a J, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_else(|| panic!("`{k}` is not a string in {v}"))
}

pub fn u(v: &J, k: &str) -> u64 {
    v[k].as_u64().unwrap_or_else(|| panic!("`{k}` is not a u64 in {v}"))
}

pub fn i(v: &J, k: &str) -> i64 {
    v[k].as_i64().unwrap_or_else(|| panic!("`{k}` is not an i64 in {v}"))
}

pub fn unhex(h: &str) -> Vec<u8> {
    encoding::hex_decode(h).unwrap_or_else(|_| panic!("bad hex {h}"))
}

pub fn seed(h: &str) -> [u8; 32] {
    unhex(h).try_into().unwrap()
}

pub fn key(name: &str) -> PiKey {
    PiKey::from_seed(&seed(match name {
        "sm" => SM_SEED,
        "pi" => PI_SEED,
        "sm2" => SM2_SEED,
        _ => panic!("no key {name}"),
    }))
}

/// `{"text": …}` or `{"hex": …}` (README "Format"), or a plain string.
pub fn bytes_of(v: &J) -> Vec<u8> {
    if let Some(t) = v.as_str() {
        return t.as_bytes().to_vec();
    }
    if let Some(t) = v.get("text").and_then(J::as_str) {
        return t.as_bytes().to_vec();
    }
    unhex(s(v, "hex"))
}

/// A serde_json object as the crate's strict JSON object (through its own parser).
pub fn obj(v: &J) -> json::Obj {
    json::parse_object(serde_json::to_string(v).unwrap().as_bytes(), &ParseOptions::PAYLOAD)
        .unwrap_or_else(|e| panic!("{v}: {e}"))
}

fn topic(t: &str) -> Topic {
    Topic::parse(t).unwrap_or_else(|| panic!("no type {t}"))
}

fn side(x: &str) -> KeyRole {
    if x == "sm" { KeyRole::SentryMate } else { KeyRole::Pi }
}

/// Computes a case's `out` from its op and `in`.
pub fn run(op: &str, x: &J) -> J {
    match op {
        // ---------------------------------------------------- fp.json
        "key_text" => {
            let p = PiKey::from_seed(&seed(s(x, "seed"))).public();
            json!({"pub": encoding::hex_lower(p.as_bytes()), "text": p.to_text(side(s(x, "side"))), "kid": p.kid(),
                   "fingerprint": p.fingerprint()})
        }
        "parse_key_text" => match PublicKey::parse_text(s(x, "text"), side(s(x, "expect"))) {
            Ok(p) => json!({"result": "ok", "pub": encoding::hex_lower(p.as_bytes())}),
            Err(e) => json!({"result": e.code(), "message": e.to_string()}),
        },
        "check_public" => match keys::check_public(&seed(s(x, "pub"))) {
            Ok(_) => json!({"result": "ok"}),
            Err(e) => json!({"result": e.code()}),
        },
        // ---------------------------------------------------- hash.json
        "vin_h" => match encoding::canonical_vin(s(x, "vin")) {
            Ok(v) => {
                let mut m = b"sentrymate-vin\x00".to_vec();
                m.extend_from_slice(v.as_bytes());
                json!({"result": "ok", "vin": v, "hashed_hex": encoding::hex_lower(&m),
                       "vin_h": keys::vin_h(s(x, "vin")).unwrap()})
            }
            Err(_) => {
                assert!(keys::vin_h(s(x, "vin")).is_err());
                json!({"result": "bad_vin"})
            }
        },
        "actor" => {
            let mut m = b"sentrymate-actor\x00".to_vec();
            m.extend_from_slice(u(x, "account").to_string().as_bytes());
            let a = keys::actor(&seed(s(x, "secret")), u(x, "account"));
            assert!(encoding::is_actor(&a));
            json!({"hmac_msg_hex": encoding::hex_lower(&m), "actor": a})
        }
        "idem" => {
            let (acct, car, k) = (u(x, "account"), s(x, "car"), s(x, "key"));
            let mut m = b"sentrymate-idem\x00".to_vec();
            m.extend_from_slice(format!("{acct}\0{car}\0{k}").as_bytes());
            let ok = encoding::is_idempotency_key(k);
            let h = keys::idem_hash(acct, car, k);
            assert_eq!(keys::idem(acct, car, k).ok(), ok.then(|| h.clone()));
            json!({"hashed_hex": encoding::hex_lower(&m), "idem": h, "key_format_ok": ok})
        }
        // ---------------------------------------------------- encoding.json
        "b64url_decode" => match encoding::b64url_decode(s(x, "text")) {
            Ok(b) => json!({"result": "ok", "hex": encoding::hex_lower(&b)}),
            Err(_) => json!({"result": "bad_base64"}),
        },
        "b64url_encode" => json!({"text": encoding::b64url_encode(&unhex(s(x, "hex")))}),
        "hex_decode" => match encoding::hex_decode(s(x, "text")) {
            Ok(b) => json!({"result": "ok", "len": b.len()}),
            Err(_) => json!({"result": "bad_hex"}),
        },
        "ulid" => json!({"result": if Ulid::parse(s(x, "text")).is_ok() { "ok" } else { "bad_ulid" }}),
        "car_slug" => json!({"result": if encoding::is_car_slug(s(x, "text")) { "ok" } else { "bad_slug" }}),
        "car_slug_of_id" => match encoding::car_slug(u(x, "id")) {
            Some(t) => json!({"result": "ok", "text": t}),
            None => json!({"result": "bad_id"}),
        },
        "item_id" => match ItemId::parse(s(x, "text")) {
            Ok(id) => {
                assert_eq!(id.to_string(), s(x, "text"));
                json!({"result": "ok", "type": id.item_type(), "pi_only": id.pi_only()})
            }
            Err(_) => json!({"result": "bad_item_id"}),
        },
        "sched_id" => match encoding::sched_id(s(x, "text"), x["zero_ok"].as_bool().unwrap()) {
            Ok(n) => json!({"result": "ok", "value": n.to_string(), "above_2_53": n > (1u64 << 53)}),
            Err(_) => json!({"result": "bad_sched_id"}),
        },
        "login_car" => json!({"car": encoding::login_car(s(x, "text"))}),
        "spki_pin" => json!({"pin": encoding::parse_spki_pin(s(x, "text")).map(|p| encoding::hex_lower(&p))}),
        "json" => match json::parse_object(&bytes_of(x), &ParseOptions::PAYLOAD) {
            Ok(_) => json!({"result": "ok"}),
            Err(e) => json!({"result": "refused", "code": e.code()}),
        },
        // ---------------------------------------------------- envelope.json
        "seal" => {
            let k = key(s(x, "signer"));
            let t = topic(s(x, "t"));
            let payload = bytes_of(&x["payload"]);
            let msg = envelope::signed_message(t, &payload);
            let sig = k.sign(&msg);
            let env = envelope::outer(t, &k.public().kid(), &payload, &sig);
            // The Pi's own sealing path gives the same bytes for a payload it may send.
            if let Ok(e2) = envelope::seal(&k, t, &payload) {
                assert_eq!(e2, env);
                assert_eq!(envelope::outer_len(t, payload.len()), env.len());
            }
            json!({"message_hex": encoding::hex_lower(&msg), "sig": encoding::b64url_encode(&sig),
                   "envelope": String::from_utf8(env.clone()).unwrap(), "envelope_len": env.len()})
        }
        "open" => {
            let (pk, kid) = match x.get("pinned_pub").and_then(J::as_str) {
                Some(h) => (seed(h), s(x, "pinned_kid").to_string()),
                None => {
                    let p = key(s(x, "pinned")).public();
                    (*p.as_bytes(), p.kid())
                }
            };
            let bytes = bytes_of(&x["envelope"]);
            let mut out = match PublicKey::from_bytes(pk) {
                // A key that fails B.1's check can never be pinned on the Pi (the
                // pairing dialog refuses it), so nothing it signed verifies.
                Err(_) => json!({"result": "drop", "code": "bad_signature", "detail": ""}),
                Ok(p) => match envelope::open(&bytes, topic(s(x, "t")), &kid, &p) {
                    Ok(o) => json!({"result": "ok", "payload": String::from_utf8(o.payload).unwrap()}),
                    Err(e) => json!({"result": "drop", "code": e.code(), "detail": e.detail()}),
                },
            };
            if x.get("show_legacy").is_some() {
                out["legacy_verify_accepts"] = json!(legacy_verify(&pk, &bytes));
            }
            out
        }
        _ => crate::ops::more(op, x),
    }
}

/// What a non-strict `verify` would answer (informative; never used by the crate).
fn legacy_verify(pk: &[u8; 32], bytes: &[u8]) -> bool {
    let o: J = serde_json::from_slice(bytes).unwrap();
    let p = encoding::b64url_decode(s(&o, "p")).unwrap();
    let sig: [u8; 64] = encoding::b64url_decode(s(&o, "sig")).unwrap().try_into().unwrap();
    let m = envelope::signed_message(topic(s(&o, "t")), &p);
    ed25519_dalek::VerifyingKey::from_bytes(pk)
        .map(|vk| ed25519_dalek::Verifier::verify(&vk, &m, &ed25519_dalek::Signature::from_bytes(&sig)).is_ok())
        .unwrap_or(false)
}

fn more(op: &str, x: &J) -> J {
    match op {
        // ---------------------------------------------------- cc.json
        "totp" => {
            let step = carcode::step_of(u(x, "unix_s") * 1000);
            json!({"step": step, "code": carcode::totp(&unhex(s(x, "secret")), step)})
        }
        "car_code" => {
            let st = &x["slot"];
            if st.is_null() {
                let mut usage = SlotUse::default();
                let (r, _) = carcode::verify(None, &mut usage, s(x, "code"), u(x, "now_ms"));
                return json!({"result": r.code().unwrap_or("ok"), "slot_after": null});
            }
            let secret: [u8; carcode::SECRET_LEN] = unhex(s(st, "secret")).try_into().unwrap();
            let slot = Slot::new("cc-00000000", secret, "").unwrap();
            let mut usage = SlotUse {
                last_step: st["last_step"].as_u64(),
                fails: st["failures"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect(),
                locked_until: st["locked_until_ms"].as_u64(),
            };
            let (r, newly) = carcode::verify(Some(&slot), &mut usage, s(x, "code"), u(x, "now_ms"));
            assert_eq!(newly, usage.locked_until == Some(u(x, "now_ms") + carcode::LOCK_MS) && usage.fails.is_empty()
                && r == CcOutcome::Wrong);
            json!({"result": r.code().unwrap_or("ok"), "slot_after": {
                "secret": s(st, "secret"), "last_step": usage.last_step, "failures": usage.fails,
                "locked_until_ms": usage.locked_until}})
        }
        "cc_rule" => {
            let t = u8::try_from(u(x, "tier")).unwrap();
            json!({"rule": carcode::cc_rule(t, x["cc"].as_bool().unwrap(), x["pi_switch"].as_bool().unwrap()).word()})
        }
        _ => crate::ops::more2(op, x),
    }
}

fn more2(op: &str, x: &J) -> J {
    match op {
        // ---------------------------------------------------- log.json
        "entry_hash" => json!({"hash": log::entry_hash(s(x, "line").as_bytes())}),
        "log_batch" => {
            let entries: Vec<String> =
                x["entries"].as_array().unwrap().iter().map(|e| e.as_str().unwrap().to_string()).collect();
            match log::check_batch(u(x, "first_n"), &entries, x["prev_hash"].as_str()) {
                Ok(h) => json!({"result": "ok", "last_hash": h}),
                Err(e) => json!({"result": e.word()}),
            }
        }
        _ => crate::ops::more3(op, x),
    }
}

/// A Pi JSON object as serde JSON (for comparing).
fn to_j(o: &json::Obj) -> J {
    serde_json::from_slice(&o.to_bytes()).unwrap()
}

fn row(verb: &str) -> &'static Row {
    registry::rows().iter().find(|r| r.verb == verb).unwrap_or_else(|| panic!("no row {verb}"))
}

fn bcs_of(v: &J) -> Option<park::Bcs> {
    (s(v, "read") == "ok").then(|| {
        let b = &v["value"];
        park::Bcs { asleep: b["asleep"].as_bool().unwrap(), user_present: b["user_present"].as_bool(), locked: b["locked"].as_bool() }
    })
}

fn drive_of(v: &J) -> Option<park::Drive> {
    (s(v, "read") == "ok").then(|| {
        let d = &v["value"];
        park::Drive { shift: d["shift_state"].as_str().and_then(park::Shift::parse), speed: d["speed"].as_f64() }
    })
}

fn more3(op: &str, x: &J) -> J {
    match op {
        // ---------------------------------------------------- encoding.json (receiver checks)
        "schema" => match json::parse_object(s(x, "payload").as_bytes(), &ParseOptions::PAYLOAD) {
            Err(e) => json!({"result": "refused", "field": "", "why": e.code()}),
            Ok(m) => match schema::check(s(x, "t"), &m) {
                Ok(()) => json!({"result": "ok"}),
                Err(e) => json!({"result": "refused", "field": e.field, "why": e.why}),
            },
        },
        "res_kept" => {
            let m = json::parse_object(s(x, "payload").as_bytes(), &ParseOptions::PAYLOAD).unwrap();
            let verb = s(x, "verb");
            match schema::check_res(&m) {
                Err(e) => json!({"result": "refused", "field": e.field, "why": e.why}),
                Ok(()) => {
                    let mut out = json!({"result": "ok", "sched": schema::res_sched(verb, &m).map(to_j)});
                    for k in ["before", "after"] {
                        if let Some(o) = m.get(k).and_then(json::Value::as_obj) {
                            out[k] = to_j(&schema::filter_state(verb, o));
                        }
                    }
                    out
                }
            }
        }
        // ---------------------------------------------------- registry.json
        "verb" => {
            let r = row(s(x, "verb"));
            json!({"group": r.group.as_str(), "tier": r.tier, "wake": r.wake.as_str(), "window_s": r.window_s,
                   "state_keys": r.state_keys, "phase": r.phase.as_str(), "backend": r.backend,
                   "admin_only_verb": registry::admin_only_verb(r.verb), "s_verb": r.s_verb(), "internal": r.internal,
                   "args": r.args.iter().map(|a| json!({"name": a.name, "required": a.required})).collect::<Vec<_>>()})
        }
        "name" => json!({"class": match registry::lookup(s(x, "verb")) {
            Lookup::Row(_) => "verb",
            Lookup::Internal(_) => "internal (unknown_verb on the wire)",
            Lookup::Blocked => "blocked_verb",
            Lookup::Reserved => "reserved (unknown_verb)",
            Lookup::Unknown => "unknown_verb",
        }}),
        "args" => match row(s(x, "verb")).resolve(&obj(&x["args"])) {
            Ok(r) => json!({"result": "ok", "tier": r.tier, "group": r.group.as_str(), "wake": r.wake.as_str(),
                            "pi_only": r.pi_only, "park_exempt": r.park_exempt(), "opening": r.opening,
                            "est_ms": r.est_ms(), "resend": r.resend.as_str()}),
            Err(e) => json!({"result": "bad_args", "field": e.field, "why": e.why}),
        },
        "cable_check" => {
            json!({"result": registry::cable_check(s(x, "verb"), x["charging_state"].as_str()).unwrap_or("ok")})
        }
        // ---------------------------------------------------- park.json
        "park" => {
            let r = row(s(x, "verb")).resolve(&obj(&x["args"])).unwrap();
            json!({"gate": park::decide(&r, bcs_of(&x["bcs"]), drive_of(&x["drive"])).word()})
        }
        "heat_stop" => {
            let how = How::parse(s(x, "how")).unwrap();
            // Absent means false; any other type is a broken case.
            let past_cap = x.get("past_cap").is_some_and(|v| v.as_bool().unwrap());
            json!({"stop": park::heat_stop(how, bcs_of(&x["bcs"]), drive_of(&x["drive"]), past_cap).word()})
        }
        "fresh" => {
            let drive =
                (!x["drive_started_ms"].is_null()).then(|| (u(x, "drive_started_ms"), u(x, "drive_finished_ms")));
            json!({"result": park::reads_fresh(u(x, "accepted_ms"), u(x, "send_ms"), u(x, "bcs_finished_ms"), drive).word()})
        }
        // ---------------------------------------------------- sched.json
        "sched_message" => match json::parse_object(s(x, "payload").as_bytes(), &ParseOptions::PAYLOAD) {
            Err(e) => json!({"result": "refused", "field": "", "why": e.code()}),
            Ok(m) => match schema::check_sched(&m) {
                Ok(()) => json!({"result": "ok"}),
                Err(e) => json!({"result": "refused", "field": e.field, "why": e.why}),
            },
        },
        "car_name" => json!({"name": sched::car_name(s(x, "name"))}),
        "days_active" => {
            let n = |k| u16::try_from(u(x, k)).unwrap();
            let active = sched::in_window(n("start"), n("end"), u8::try_from(u(x, "days")).unwrap(),
                                          u8::try_from(u(x, "weekday")).unwrap(), n("minute"));
            json!({"active": active})
        }
        "days_to_protocol" => json!({"days_of_week": sched::days_to_protocol(u8::try_from(u(x, "days")).unwrap())}),
        "f_from_dc" => json!({"f": encoding::f_from_dc(i32::try_from(i(x, "dc")).unwrap())}),
        "dc_from_f" => json!({"dc": encoding::dc_from_f(i32::try_from(i(x, "f")).unwrap())}),
        "micro_degrees" => {
            let f = f32::from_bits(u32::from_be_bytes(unhex(s(x, "f32_bits")).try_into().unwrap()));
            json!({"f32_exact_as_f64": format!("{:.17e}", f64::from(f)), "micro": sched::micro_degrees(f)})
        }
        "latlon_equal" => json!({"equal": sched::latlon_equal(i(x, "a"), i(x, "b"))}),
        "mirror" => {
            let (m, msg) = (&x["mirror"], &x["msg"]);
            let stored = &m["stored"];
            let same = !stored.is_null()
                && stored["shared"] == msg["shared"]
                && stored["tz"] == msg["tz"]
                && stored["items"] == msg["items"];
            let a = sched::mirror_decision(!stored.is_null(), u(m, "last_n"), u(m, "last_ver"), u(msg, "n"),
                                           u(msg, "ver"), same);
            json!({"action": a.as_str()})
        }
        // ---------------------------------------------------- checks.json
        "i3" => i3(x),
        // ---------------------------------------------------- pi-logs.json
        op if op.starts_with("files_") => pi_logs(op, x),
        _ => panic!("unknown op {op}"),
    }
}

struct Fake {
    l: J,
    received: bool,
}

impl check::Lookups for Fake {
    type Error = std::convert::Infallible;
    fn id_cache(&self, _id: &Ulid) -> check::Cached {
        match s(&self.l, "id_cache") {
            "in_progress" => check::Cached::InProgress,
            "accepted" | "final" => check::Cached::Republish,
            "orphaned" => check::Cached::Orphaned,
            _ => check::Cached::No,
        }
    }
    fn received(&mut self, _: Ulid, _: u64, _: Option<String>, _: Option<String>) -> Result<(), Self::Error> {
        self.received = true;
        Ok(())
    }
    fn car_code(&mut self, _slot: &str, _code: &str, _now: u64) -> Result<(CcOutcome, bool), Self::Error> {
        Ok(match s(&self.l, "car_code") {
            "car_code_wrong" => (CcOutcome::Wrong, false),
            "car_code_locked" => (CcOutcome::Locked, false),
            _ => (CcOutcome::Ok { step: 0 }, false),
        })
    }
    fn caps_ok(&self, _r: &Resolved, _now: u64) -> bool {
        self.l["caps_ok"].as_bool().unwrap()
    }
    fn idem_earlier(&self, _idem: &str, _id: &Ulid, _now: u64) -> Option<String> {
        self.l["idem_earlier"].as_str().map(str::to_string)
    }
    fn executor_busy(&self) -> bool {
        self.l["executor_busy"].as_bool().unwrap()
    }
    fn store_queue_full(&self) -> bool {
        self.l["store_queue_full"].as_bool().unwrap()
    }
}

fn merged(base: J, over: Option<&J>) -> J {
    let mut b = base;
    if let Some(o) = over.and_then(J::as_object) {
        for (k, v) in o {
            b[k] = v.clone();
        }
    }
    b
}

/// `checks.json`: the base state and lookups of the file's `fixtures`, with the
/// case's `state`/`lookups` keys over them.
fn i3(x: &J) -> J {
    let base_state = json!({
        "sm_kid": key("sm").public().kid(), "sm_pub": encoding::hex_lower(key("sm").public().as_bytes()), "car": "c1",
        "vin_h": keys::vin_h("XP7YGCEK0RB000042").unwrap(), "last_seq": 1042, "now_ms": 1_765_390_000_000u64,
        "clock_synced": true, "control_on": true,
        "allow": ["security", "access", "charging", "comfort", "schedules", "alerts", "media", "software", "admin"],
        "supported": null, "car_code_switch": false
    });
    let base_lookups = json!({"id_cache": "no", "car_code": "ok", "caps_ok": true, "idem_earlier": null,
                              "executor_busy": false, "store_queue_full": false});
    let st = merged(base_state, x.get("state"));
    let lk = merged(base_lookups, x.get("lookups"));
    let sm_pub = PublicKey::from_bytes(seed(s(&st, "sm_pub"))).unwrap();
    let allow: Vec<Group> =
        st["allow"].as_array().unwrap().iter().map(|g| Group::parse_allow(g.as_str().unwrap()).unwrap()).collect();
    let list: Option<Vec<String>> =
        st["supported"].as_array().map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect());
    let supported = |r: &Row| list.as_ref().is_none_or(|l| l.iter().any(|v| v == r.verb)) && !r.internal;
    let view = check::View {
        sm_kid: s(&st, "sm_kid"),
        sm_pub: &sm_pub,
        car: s(&st, "car"),
        vin_h: s(&st, "vin_h"),
        last_seq: u(&st, "last_seq"),
        clock: check::Clock { now_ms: u(&st, "now_ms"), synced: st["clock_synced"].as_bool().unwrap() },
        control_on: st["control_on"].as_bool().unwrap(),
        car_code_switch: st["car_code_switch"].as_bool().unwrap(),
        allow: &allow,
        supported: &supported,
    };
    let mut fake = Fake { l: lk, received: false };
    let d = match check::decide(&view, &mut fake, &bytes_of(&x["envelope"])) {
        Ok(d) => d,
        Err(e) => match e {},
    };
    let mut out = match d {
        check::Decision::Drop(r) => json!({"result": "drop", "check": r.as_str()}),
        check::Decision::Republish(_) => json!({"result": "republish_cached"}),
        check::Decision::Restarted { .. } => json!({"result": "final", "status": "failed", "code": "internal",
                                                   "msg": check::RESTART_MSG}),
        check::Decision::Refuse { status, code, .. } => json!({"result": "final", "status": status.as_str(), "code": code}),
        check::Decision::Accept { resolved, .. } => {
            json!({"result": "accept", "tier": resolved.tier, "pi_only": resolved.pi_only})
        }
    };
    out["persist_seq"] = json!(fake.received);
    out
}

// ---------------------------------------------------------------- pi-logs.json

/// `pi-logs.json`'s fixtures (the `fill` text of `files_answers`).
fn pi_logs_fixtures() -> &'static J {
    static F: std::sync::OnceLock<J> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vectors/pi-logs.json");
        let v: J = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
        v["fixtures"].clone()
    })
}

fn files_refused(e: files::Refused) -> J {
    match e {
        files::Refused::BadUpload(d) => json!({"result": "bad_upload", "detail": d}),
        r => json!({"result": r.code()}),
    }
}

fn strict_to_serde(o: &json::Obj) -> J {
    serde_json::from_slice(&o.to_bytes()).unwrap()
}

/// The bytes `from..to` of a generation in `files_answers`: `fill` over and over.
fn fill_bytes(from: u64, to: u64) -> Vec<u8> {
    let fill = s(pi_logs_fixtures(), "fill").as_bytes();
    (from..to).map(|i| fill[(i % fill.len() as u64) as usize]).collect()
}

fn pi_logs(op: &str, x: &J) -> J {
    match op {
        "files_name" => json!({"ok": files::name_ok(s(x, "text"))}),
        "files_seal" => {
            let payload = bytes_of(&x["payload"]);
            let line = files::seal(&key(s(x, "signer")), &payload);
            json!({
                "message_hex": encoding::hex_lower(&files::signed_message(&payload)),
                "envelope": String::from_utf8(line.clone()).unwrap(),
                "envelope_len": line.len(),
            })
        }
        "files_kid" => json!({"kid": files::kid_of(&bytes_of(&x["envelope"]))}),
        "files_body" => {
            let line = files::seal(&key(s(x, "signer")), &bytes_of(&x["payload"]));
            let packed: Vec<Vec<u8>> = x["packed"].as_array().unwrap().iter().map(|h| unhex(h.as_str().unwrap())).collect();
            // The given streams unpack to the fixture texts (a check of the reader).
            let texts = pi_logs_fixtures()["unpacked"].as_array().unwrap();
            for (p, t) in packed.iter().zip(texts) {
                let t = t.as_str().unwrap().as_bytes();
                assert_eq!(files::gunzip_exact(p, t.len() as u64).as_deref(), Some(t));
            }
            let refs: Vec<&[u8]> = packed.iter().map(Vec::as_slice).collect();
            let body = files::body(&line, &refs);
            json!({"body_hex": encoding::hex_lower(&body), "body_len": body.len(), "body_sha256": files::sha256_hex(&body)})
        }
        "files_open" => {
            let pinned = key(s(x, "pinned")).public();
            let pairings: Vec<(String, String)> = x["pairings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (s(p, "car").to_string(), s(p, "sm_kid").to_string()))
                .collect();
            match files::open(&bytes_of(&x["envelope"]), &pinned, &pairings) {
                Ok(up) => json!({"result": "ok", "upload": strict_to_serde(&up.to_view())}),
                Err(e) => files_refused(e),
            }
        }
        "files_payload" => {
            // Sealed with the Pi's key and opened with it, for whatever car it names.
            let payload = bytes_of(&x["payload"]);
            let line = files::seal(&key("pi"), &payload);
            match files::read_payload(&payload, line.len()) {
                Ok(_) => json!({"result": "ok"}),
                Err(e) => files_refused(e),
            }
        }
        "files_answers" => {
            let mut marks = files::sm::Marks::default();
            let mut answers = Vec::new();
            for up_in in x["uploads"].as_array().unwrap() {
                let mut parts = Vec::new();
                let mut packed = Vec::new();
                for f in up_in["files"].as_array().unwrap() {
                    let (from, to) = (u(f, "from"), u(f, "to"));
                    let bytes = fill_bytes(from, to);
                    let z = files::gzip(&bytes);
                    let bad = f.get("bad").is_some_and(|b| b.as_bool().unwrap());
                    let mut other = bytes.clone();
                    other[0] ^= 1;
                    parts.push(files::Part {
                        name: s(f, "name").into(),
                        kind: files::Kind::parse(s(f, "kind")).unwrap(),
                        gen_no: u(f, "gen"),
                        boot: None,
                        from,
                        to,
                        lost: f.get("lost").is_some_and(|b| b.as_bool().unwrap()),
                        sha256: files::sha256_hex(if bad { &other } else { &bytes }),
                        packed: z.len() as u64,
                    });
                    packed.push(z);
                }
                let up = files::Upload {
                    car: "c1".into(),
                    sm_kid: "56475aa75463474c".into(),
                    n: u(up_in, "n"),
                    at_ms: 0,
                    synced: true,
                    boot: "0f".repeat(16),
                    tz_min: 0,
                    more: false,
                    files: parts,
                };
                let refs: Vec<&[u8]> = packed.iter().map(Vec::as_slice).collect();
                answers.push(match marks.upload_body(&up, &refs) {
                    Ok(list) => {
                        let files: Vec<J> = list
                            .iter()
                            .map(|a| {
                                let mut e = json!({"name": a.name, "gen": a.gen_no, "confirmed": a.confirmed, "code": a.code.as_str()});
                                if let Some(g) = a.newest_gen {
                                    e["newest_gen"] = json!(g);
                                }
                                e
                            })
                            .collect();
                        json!({"status": 200, "n": up.n, "files": files})
                    }
                    Err(o) => json!({"status": 409, "code": "old_upload", "last_n": o.last_n, "gens": o.gens}),
                });
            }
            json!({"answers": answers})
        }
        _ => panic!("unknown op {op}"),
    }
}
