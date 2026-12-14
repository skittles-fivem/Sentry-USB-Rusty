//! D.1 signed envelopes: `{"v":1,"t":…,"kid":…,"p":…,"sig":…}`.
//!
//! Signed message = `"sentrymate-cmd/v1/"` + `t` ‖ 0x00 ‖ the base64url-decoded
//! payload bytes. The verifier verifies the received bytes and then parses
//! only those bytes; nothing is re-serialised.

use crate::encoding::{b64url_decode, b64url_encode};
use crate::json::{self, Obj, ParseOptions, Value};
use crate::keys::{PiKey, PublicKey};

/// The six message types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Topic {
    Req,
    Res,
    Status,
    Log,
    Sched,
    Will,
}

impl Topic {
    pub const ALL: [Topic; 6] = [Topic::Req, Topic::Res, Topic::Status, Topic::Log, Topic::Sched, Topic::Will];

    pub fn as_str(self) -> &'static str {
        match self {
            Topic::Req => "req",
            Topic::Res => "res",
            Topic::Status => "status",
            Topic::Log => "log",
            Topic::Sched => "sched",
            Topic::Will => "will",
        }
    }

    pub fn parse(s: &str) -> Option<Topic> {
        Topic::ALL.into_iter().find(|t| t.as_str() == s)
    }

    /// D.1 cap on the whole MQTT payload (the outer envelope bytes).
    pub fn size_cap(self) -> usize {
        match self {
            Topic::Req => 4 * 1024,
            Topic::Res => 3 * 1024,
            Topic::Status => 6 * 1024,
            Topic::Log => 24 * 1024,
            Topic::Sched => 64 * 1024,
            Topic::Will => 512,
        }
    }
}

/// Why an envelope was not accepted (D.1, I.3). None of these produces a
/// reply. [`EnvelopeError::code`] and [`EnvelopeError::detail`] are the
/// vectors' words (`envelope.json` `open`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    #[error("envelope over the {0}-byte cap")]
    TooLarge(usize),
    /// Detail: `json`, `keys`, `v`, `type`, `p`, `sig` or `sig_length`.
    #[error("bad outer object ({0})")]
    BadOuter(&'static str),
    #[error("t is not the topic's type")]
    WrongType,
    #[error("kid is not the pinned signer's")]
    WrongKid,
    #[error("signature does not verify")]
    BadSignature,
    #[error("payload is not strict JSON: {0}")]
    BadPayload(json::JsonError),
    #[error("payload v is not 1")]
    BadVersion,
}

impl EnvelopeError {
    pub fn code(&self) -> &'static str {
        match self {
            EnvelopeError::TooLarge(_) => "too_large",
            EnvelopeError::BadOuter(_) => "bad_outer",
            EnvelopeError::WrongType => "wrong_type",
            EnvelopeError::WrongKid => "wrong_kid",
            EnvelopeError::BadSignature => "bad_signature",
            EnvelopeError::BadPayload(_) => "bad_payload",
            EnvelopeError::BadVersion => "bad_version",
        }
    }

    /// The finer reason: which outer rule, or the payload's JSON error code.
    pub fn detail(&self) -> &'static str {
        match self {
            EnvelopeError::BadOuter(w) => w,
            EnvelopeError::BadPayload(e) => e.code(),
            _ => "",
        }
    }
}

/// `"sentrymate-cmd/v1/" + t ‖ 0x00 ‖ payload`.
pub fn signed_message(t: Topic, payload: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(20 + t.as_str().len() + payload.len());
    m.extend_from_slice(b"sentrymate-cmd/v1/");
    m.extend_from_slice(t.as_str().as_bytes());
    m.push(0);
    m.extend_from_slice(payload);
    m
}

/// Sign `payload` as type `t` and build the outer envelope. The payload must
/// already pass the D.1 strict parse with `v` = 1; the result must fit `t`'s cap.
pub fn seal(key: &PiKey, t: Topic, payload: &[u8]) -> Result<Vec<u8>, EnvelopeError> {
    check_payload(payload)?;
    let sig = key.sign(&signed_message(t, payload));
    let out = outer(t, &key.public().kid(), payload, &sig);
    if out.len() > t.size_cap() {
        return Err(EnvelopeError::TooLarge(t.size_cap()));
    }
    Ok(out)
}

/// The outer bytes for an already made signature (also used by vectors).
pub fn outer(t: Topic, kid: &str, payload: &[u8], sig: &[u8; 64]) -> Vec<u8> {
    Obj::new()
        .with("v", Value::Int(1))
        .with("t", Value::Str(t.as_str().into()))
        .with("kid", Value::Str(kid.into()))
        .with("p", Value::Str(b64url_encode(payload)))
        .with("sig", Value::Str(b64url_encode(sig)))
        .to_bytes()
}

/// Length of the outer envelope `seal` makes for a payload of `payload_len`
/// bytes (kid is 16 characters, the signature 86 base64url characters).
pub fn outer_len(t: Topic, payload_len: usize) -> usize {
    let b64 = (4 * payload_len).div_ceil(3);
    r#"{"v":1,"t":"","kid":"","p":"","sig":""}"#.len() + t.as_str().len() + 16 + b64 + 86
}

fn check_payload(payload: &[u8]) -> Result<Obj, EnvelopeError> {
    let obj = json::parse_object(payload, &ParseOptions::PAYLOAD).map_err(EnvelopeError::BadPayload)?;
    if obj.get("v") != Some(&Value::Int(1)) {
        return Err(EnvelopeError::BadVersion);
    }
    Ok(obj)
}

/// A verified envelope: the exact payload bytes and their strict parse.
#[derive(Debug, Clone)]
pub struct Opened {
    pub t: Topic,
    pub kid: String,
    pub payload: Vec<u8>,
    pub body: Obj,
}

/// Open an envelope in the D.1 / I.3 order, the first failure answering:
/// the type's size cap; the outer object (strict JSON, exactly `v`, `t`, `kid`,
/// `p`, `sig`, `v` the integer 1, the others strings); `t` is the topic's type;
/// `kid` is the pinned signer's; strict base64url `p`, then `sig`, then `sig` is
/// 64 bytes; `verify_strict`; only then the payload's strict parse and its `v` == 1.
pub fn open(bytes: &[u8], expect_t: Topic, expect_kid: &str, key: &PublicKey) -> Result<Opened, EnvelopeError> {
    if bytes.len() > expect_t.size_cap() {
        return Err(EnvelopeError::TooLarge(expect_t.size_cap()));
    }
    let o = json::parse_object(bytes, &ParseOptions::PAYLOAD).map_err(|_| EnvelopeError::BadOuter("json"))?;
    if o.len() != 5 || o.only_keys(&["v", "t", "kid", "p", "sig"]).is_err() {
        return Err(EnvelopeError::BadOuter("keys"));
    }
    if o.get("v").and_then(Value::as_int) != Some(1) {
        return Err(EnvelopeError::BadOuter("v"));
    }
    let field = |k: &str| o.get(k).and_then(Value::as_str).ok_or(EnvelopeError::BadOuter("type"));
    let (t, kid, p, sig) = (field("t")?, field("kid")?, field("p")?, field("sig")?);
    if t != expect_t.as_str() {
        return Err(EnvelopeError::WrongType);
    }
    if kid.as_bytes() != expect_kid.as_bytes() {
        return Err(EnvelopeError::WrongKid);
    }
    let payload = b64url_decode(p).map_err(|_| EnvelopeError::BadOuter("p"))?;
    let sig = b64url_decode(sig).map_err(|_| EnvelopeError::BadOuter("sig"))?;
    let sig: [u8; 64] = sig.as_slice().try_into().map_err(|_| EnvelopeError::BadOuter("sig_length"))?;
    if !key.verify_strict(&signed_message(expect_t, &payload), &sig) {
        return Err(EnvelopeError::BadSignature);
    }
    let body = check_payload(&payload)?;
    Ok(Opened { t: expect_t, kid: kid.to_string(), payload, body })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> PiKey {
        PiKey::from_seed(&[2; 32])
    }

    #[test]
    fn seal_open_roundtrip_every_topic() {
        let k = key();
        let pubk = k.public();
        for t in Topic::ALL {
            let env = seal(&k, t, br#"{"v":1,"car":"c1"}"#).unwrap();
            assert_eq!(env.len(), outer_len(t, 18));
            let o = open(&env, t, &pubk.kid(), &pubk).unwrap();
            assert_eq!(o.payload, br#"{"v":1,"car":"c1"}"#);
            assert_eq!(o.body.get("car").unwrap().as_str(), Some("c1"));
        }
    }

    #[test]
    fn type_is_bound() {
        let k = key();
        let pubk = k.public();
        let env = seal(&k, Topic::Res, br#"{"v":1}"#).unwrap();
        assert_eq!(open(&env, Topic::Status, &pubk.kid(), &pubk).unwrap_err(), EnvelopeError::WrongType);
        // Re-labelled outer `t` with the same signature fails verification.
        let s = String::from_utf8(env).unwrap().replace("\"t\":\"res\"", "\"t\":\"status\"");
        assert_eq!(open(s.as_bytes(), Topic::Status, &pubk.kid(), &pubk).unwrap_err(), EnvelopeError::BadSignature);
    }

    #[test]
    fn outer_refusals() {
        let k = key();
        let pubk = k.public();
        let kid = pubk.kid();
        let env = String::from_utf8(seal(&k, Topic::Req, br#"{"v":1}"#).unwrap()).unwrap();
        let extra = env.replacen('{', "{\"x\":1,", 1);
        assert_eq!(open(extra.as_bytes(), Topic::Req, &kid, &pubk).unwrap_err(), EnvelopeError::BadOuter("keys"));
        let dup = env.replacen('{', "{\"v\":1,", 1);
        assert!(matches!(open(dup.as_bytes(), Topic::Req, &kid, &pubk).unwrap_err(), EnvelopeError::BadOuter("json")));
        let missing = env.replacen("\"v\":1,", "", 1);
        assert_eq!(open(missing.as_bytes(), Topic::Req, &kid, &pubk).unwrap_err(), EnvelopeError::BadOuter("keys"));
        let v2 = env.replacen("\"v\":1", "\"v\":2", 1);
        assert_eq!(open(v2.as_bytes(), Topic::Req, &kid, &pubk).unwrap_err(), EnvelopeError::BadOuter("v"));
        let vs = env.replacen("\"v\":1", "\"v\":\"1\"", 1);
        assert_eq!(open(vs.as_bytes(), Topic::Req, &kid, &pubk).unwrap_err(), EnvelopeError::BadOuter("v"));
        assert_eq!(open(env.as_bytes(), Topic::Req, "0000000000000000", &pubk).unwrap_err(), EnvelopeError::WrongKid);
        let other = PiKey::from_seed(&[3; 32]).public();
        assert_eq!(open(env.as_bytes(), Topic::Req, &kid, &other).unwrap_err(), EnvelopeError::BadSignature);
        let unk = env.replacen("\"t\":\"req\"", "\"t\":\"pair\"", 1);
        assert_eq!(open(unk.as_bytes(), Topic::Req, &kid, &pubk).unwrap_err(), EnvelopeError::WrongType);
    }

    #[test]
    fn payload_refusals_after_signature() {
        let k = key();
        let pubk = k.public();
        let kid = pubk.kid();
        for (bad, want) in [
            (&br#"{"v":1,"a":1,"a":2}"#[..], "dup"),
            (&b"\xEF\xBB\xBF{\"v\":1}"[..], "bom"),
            (&br#"{"v":1,"s":"\ud800"}"#[..], "surrogate"),
            (&br#"{"v":2}"#[..], "version"),
        ] {
            assert!(seal(&k, Topic::Req, bad).is_err(), "{want}");
            let sig = k.sign(&signed_message(Topic::Req, bad));
            let env = outer(Topic::Req, &kid, bad, &sig);
            let err = open(&env, Topic::Req, &kid, &pubk).unwrap_err();
            assert!(
                matches!(err, EnvelopeError::BadPayload(_) | EnvelopeError::BadVersion),
                "{want}: {err:?}"
            );
        }
    }

    #[test]
    fn size_caps() {
        let k = key();
        let pubk = k.public();
        for t in Topic::ALL {
            let cap = t.size_cap();
            let env = seal(&k, t, br#"{"v":1}"#).unwrap();
            // Outer whitespace is not signed: pad to exactly the cap, then one more.
            let mut at_cap = vec![b' '; cap - env.len()];
            at_cap.extend_from_slice(&env);
            assert_eq!(at_cap.len(), cap);
            assert!(open(&at_cap, t, &pubk.kid(), &pubk).is_ok(), "{t:?} at cap");
            let mut over = at_cap.clone();
            over.insert(0, b' ');
            assert_eq!(open(&over, t, &pubk.kid(), &pubk).unwrap_err(), EnvelopeError::TooLarge(cap));
        }
    }
}
