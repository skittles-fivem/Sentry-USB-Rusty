//! Typed payloads for every `t`: `req` (D.2), `res` (D.6), `status` (D.7,
//! S.5), `log` (D.8), `sched` (S.2) and `will` (C.1).
//!
//! Outbound payloads are written by the crate's own writer, so key order and
//! number forms are fixed. Empty optional fields are omitted, never `null`
//! (D.1); the one place `null` is written is a value inside result
//! `before`/`after` ("tried and could not read", D.6). Inbound parsing ignores
//! unknown top-level keys (D.1); `args` is kept as an object for the registry.

use crate::encoding::{self, ItemId, Ulid, b64url_decode, b64url_encode};
use crate::json::{self, MAX_SAFE, Obj, ParseOptions, Value};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PayloadError {
    #[error("payload is not strict JSON: {0}")]
    Json(#[from] json::JsonError),
    #[error("field {0}: missing or wrong type")]
    Field(&'static str),
    #[error("field {0}: value out of range")]
    Range(&'static str),
    #[error("{0}")]
    Rule(&'static str),
}

use PayloadError::{Field, Range, Rule};

// ---------------------------------------------------------------- field access

struct F<'a>(&'a Obj);

impl<'a> F<'a> {
    fn opt(&self, k: &str) -> Option<&'a Value> {
        self.0.get_opt(k)
    }
    fn str(&self, k: &'static str) -> Result<&'a str, PayloadError> {
        self.opt(k).and_then(Value::as_str).ok_or(Field(k))
    }
    fn opt_str(&self, k: &'static str) -> Result<Option<&'a str>, PayloadError> {
        self.opt(k).map(|v| v.as_str().ok_or(Field(k))).transpose()
    }
    fn u64(&self, k: &'static str) -> Result<u64, PayloadError> {
        self.opt(k).and_then(Value::as_u64).ok_or(Field(k))
    }
    fn opt_u64(&self, k: &'static str) -> Result<Option<u64>, PayloadError> {
        self.opt(k).map(|v| v.as_u64().ok_or(Field(k))).transpose()
    }
    fn i64(&self, k: &'static str) -> Result<i64, PayloadError> {
        self.opt(k).and_then(Value::as_int).ok_or(Field(k))
    }
    fn opt_i64(&self, k: &'static str) -> Result<Option<i64>, PayloadError> {
        self.opt(k).map(|v| v.as_int().ok_or(Field(k))).transpose()
    }
    fn bool(&self, k: &'static str) -> Result<bool, PayloadError> {
        self.opt(k).and_then(Value::as_bool).ok_or(Field(k))
    }
    fn opt_bool(&self, k: &'static str) -> Result<Option<bool>, PayloadError> {
        self.opt(k).map(|v| v.as_bool().ok_or(Field(k))).transpose()
    }
    fn obj(&self, k: &'static str) -> Result<&'a Obj, PayloadError> {
        self.opt(k).and_then(Value::as_obj).ok_or(Field(k))
    }
    fn opt_obj(&self, k: &'static str) -> Result<Option<&'a Obj>, PayloadError> {
        self.opt(k).map(|v| v.as_obj().ok_or(Field(k))).transpose()
    }
    fn arr(&self, k: &'static str) -> Result<&'a [Value], PayloadError> {
        self.opt(k).and_then(Value::as_arr).ok_or(Field(k))
    }
    fn strs(&self, k: &'static str) -> Result<Vec<String>, PayloadError> {
        self.arr(k)?
            .iter()
            .map(|v| v.as_str().map(str::to_string).ok_or(Field(k)))
            .collect()
    }
    fn v1(&self) -> Result<(), PayloadError> {
        if self.0.get("v") == Some(&Value::Int(1)) { Ok(()) } else { Err(Field("v")) }
    }
    fn ulid(&self, k: &'static str) -> Result<Ulid, PayloadError> {
        Ulid::parse(self.str(k)?).map_err(|_| Field(k))
    }
    fn hex16(&self, k: &'static str) -> Result<String, PayloadError> {
        let s = self.str(k)?;
        if encoding::is_hex_lower(s, 16) { Ok(s.to_string()) } else { Err(Field(k)) }
    }
    fn car(&self) -> Result<String, PayloadError> {
        let s = self.str("car")?;
        if encoding::is_car_slug(s) { Ok(s.to_string()) } else { Err(Field("car")) }
    }
}

fn parse_body(bytes: &[u8]) -> Result<Obj, PayloadError> {
    Ok(json::parse_object(bytes, &ParseOptions::PAYLOAD)?)
}

fn in_range(v: i64, lo: i64, hi: i64, k: &'static str) -> Result<i64, PayloadError> {
    if (lo..=hi).contains(&v) { Ok(v) } else { Err(Range(k)) }
}

fn safe_u64(v: u64, k: &'static str) -> Result<i64, PayloadError> {
    i64::try_from(v).ok().filter(|v| *v <= MAX_SAFE).ok_or(Range(k))
}

fn str_arr(v: &[String]) -> Value {
    Value::Arr(v.iter().map(|s| Value::Str(s.clone())).collect())
}

/// `conn` (B.1a): base64url of 12 random bytes, 16 characters.
pub fn is_conn(s: &str) -> bool {
    s.len() == 16 && b64url_decode(s).is_ok_and(|b| b.len() == 12)
}

/// A short enum string as D.6 allows in `before`/`after`: `^[a-z0-9_]{1,16}$`.
pub fn is_short_enum(s: &str) -> bool {
    (1..=16).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

// ================================================================= req (D.2)

/// The D.2 `cc` object, kept raw: its shape is checked by the I.3 pipeline.
#[derive(Clone, PartialEq, Eq)]
pub struct CarCodeProof {
    pub slot: String,
    pub code: String,
}

impl std::fmt::Debug for CarCodeProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The code is a secret; never print it.
        write!(f, "CarCodeProof {{ slot: {:?}, code: <redacted> }}", self.slot)
    }
}

/// A command (`t:"req"`). Fields whose format is checked later in the I.3
/// order (`verb`, `args`, `tier`, `actor`, `idem`, `cc`) are kept raw here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Req {
    pub car: String,
    pub vin_h: String,
    pub id: Ulid,
    pub seq: u64,
    pub verb: String,
    pub args: Obj,
    pub tier: u64,
    pub issued_ms: u64,
    pub exec_deadline_ms: u64,
    pub actor: String,
    pub idem: Option<String>,
    pub cc: Option<CarCodeProof>,
    /// The first missing or mistyped field among `args`, `tier`, `actor`,
    /// `idem` and `cc` (those then hold a placeholder). It is answered
    /// `bad_args` at its own I.3 position (after the verb and window checks),
    /// not on parse. Never serialised.
    // SPEC-Q22
    pub late_error: Option<PayloadError>,
}

/// Why a verified `req` body was not usable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReqError {
    /// Silent drop: no `id`/`seq` to answer, or the body is not for this car.
    #[error("drop: {0}")]
    Drop(PayloadError),
    /// Answerable: a signed `refused`/`bad_args` for this id.
    #[error("bad_args for {id}: {why}")]
    BadArgs { id: Ulid, seq: u64, why: PayloadError },
}

impl Req {
    /// Parse a verified payload.
    // SPEC-Q22: a missing or invalid `v`, `car`, `vin_h`, `id` or `seq` is a silent
    // drop; any other missing or mistyped field is `bad_args` for that id.
    pub fn from_bytes(bytes: &[u8]) -> Result<Req, ReqError> {
        let o = parse_body(bytes).map_err(ReqError::Drop)?;
        Self::from_obj(&o)
    }

    pub fn from_obj(o: &Obj) -> Result<Req, ReqError> {
        let f = F(o);
        let drop = ReqError::Drop;
        f.v1().map_err(drop)?;
        let car = f.car().map_err(drop)?;
        let vin_h = f.hex16("vin_h").map_err(drop)?;
        let id = f.ulid("id").map_err(drop)?;
        let seq = f.u64("seq").map_err(drop)?;
        if seq == 0 {
            return Err(drop(Range("seq")));
        }
        // SPEC-Q22: only the fields the checks before the verb lookup need
        // (`issued_ms`, `exec_deadline_ms`) and `verb` itself answer early.
        let bad = |why| ReqError::BadArgs { id, seq, why };
        let verb = f.str("verb").map_err(bad)?.to_string();
        let issued_ms = f.u64("issued_ms").map_err(bad)?;
        let exec_deadline_ms = f.u64("exec_deadline_ms").map_err(bad)?;
        let mut late: Option<PayloadError> = None;
        let mut keep = |r: Result<(), PayloadError>| {
            if let Err(e) = r {
                late.get_or_insert(e);
            }
        };
        let mut args = Obj::new();
        keep(f.obj("args").map(|a| args = a.clone()));
        let mut tier = 0;
        keep(f.u64("tier").map(|t| tier = t));
        let mut actor = String::new();
        keep(f.str("actor").map(|a| actor = a.to_string()));
        let mut idem = None;
        keep(f.opt_str("idem").map(|i| idem = i.map(str::to_string)));
        let mut cc = None;
        keep(f.opt_obj("cc").and_then(|c| {
            if let Some(c) = c {
                let c = F(c);
                cc = Some(CarCodeProof { slot: c.str("slot")?.to_string(), code: c.str("code")?.to_string() });
            }
            Ok(())
        }));
        Ok(Req {
            car,
            vin_h,
            id,
            seq,
            verb,
            args,
            tier,
            issued_ms,
            exec_deadline_ms,
            actor,
            idem,
            cc,
            late_error: late,
        })
    }

    /// SM's serialisation (tests and vectors; the Pi never sends a `req`).
    pub fn to_obj(&self) -> Obj {
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_str("car", &self.car);
        o.push_str("vin_h", &self.vin_h);
        o.push_str("id", self.id.as_str());
        o.push_u64("seq", self.seq);
        o.push_str("verb", &self.verb);
        o.push("args", Value::Obj(self.args.clone()));
        o.push_u64("tier", self.tier);
        o.push_u64("issued_ms", self.issued_ms);
        o.push_u64("exec_deadline_ms", self.exec_deadline_ms);
        o.push_str("actor", &self.actor);
        if let Some(i) = &self.idem {
            o.push_str("idem", i);
        }
        if let Some(cc) = &self.cc {
            o.push("cc", Value::Obj(Obj::new().with("slot", Value::Str(cc.slot.clone())).with("code", Value::Str(cc.code.clone()))));
        }
        o
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.to_obj().to_bytes()
    }
}

// ================================================================= res (D.6)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResStatus {
    Accepted,
    Done,
    Refused,
    Failed,
    Expired,
    Cancelled,
}

impl ResStatus {
    pub const ALL: [ResStatus; 6] = [
        ResStatus::Accepted,
        ResStatus::Done,
        ResStatus::Refused,
        ResStatus::Failed,
        ResStatus::Expired,
        ResStatus::Cancelled,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            ResStatus::Accepted => "accepted",
            ResStatus::Done => "done",
            ResStatus::Refused => "refused",
            ResStatus::Failed => "failed",
            ResStatus::Expired => "expired",
            ResStatus::Cancelled => "cancelled",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|x| x.as_str() == s)
    }
    pub fn is_final(self) -> bool {
        self != ResStatus::Accepted
    }
}

/// D.6 refusal codes other than `duplicate_of:<id>`.
pub const REFUSED_CODES: &[&str] = &[
    "control_off",
    "group_off",
    "blocked_verb",
    "unknown_verb",
    "bad_args",
    "tier_too_low",
    "car_code_needed",
    "car_code_wrong",
    "car_code_locked",
    "rate_limited",
    "busy",
    "not_in_park",
    "gear_unknown",
    "precondition",
    "car_refused",
    "clock_unsynced",
    "clock_skew",
    "changed_on_pi",
];

/// D.6 failure codes.
pub const FAILED_CODES: &[&str] = &["ble_down", "no_session", "wake_failed", "timeout", "ble_error", "internal"];

/// Whether `code` is in D.6's closed set for `status`.
pub fn code_allowed(status: ResStatus, code: &str) -> bool {
    match status {
        ResStatus::Accepted => code == "ok",
        ResStatus::Done => code == "ok" || code == "already",
        ResStatus::Refused => {
            REFUSED_CODES.contains(&code)
                || code.strip_prefix("duplicate_of:").is_some_and(|u| Ulid::parse(u).is_ok())
        }
        ResStatus::Failed => FAILED_CODES.contains(&code),
        ResStatus::Expired => code == "expired",
        ResStatus::Cancelled => code == "cancelled",
    }
}

/// D.6 `sched` on results of S verbs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResSched {
    pub ver: u64,
    pub item: ItemId,
    /// `true` writes `"read_back":false` (a car-item `done` whose read-back failed).
    pub read_back_failed: bool,
}

/// Fields present on finals only (D.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalInfo {
    pub took_ms: u64,
    pub woke: bool,
    pub attempts: u64,
    /// State keys from the verb's whitelist; a `Null` value means "could not read".
    pub before: Obj,
    pub after: Obj,
    pub log_n: u64,
}

/// A result (`t:"res"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Res {
    pub car: String,
    pub id: Ulid,
    pub seq: u64,
    pub status: ResStatus,
    pub code: String,
    pub msg: Option<String>,
    pub at_ms: u64,
    /// `Some` exactly when `status` is a final.
    pub fin: Option<FinalInfo>,
    pub sched: Option<ResSched>,
}

/// Largest `msg` in Unicode scalar values (D.6).
pub const MSG_MAX: usize = 200;

fn check_state_obj(o: &Obj, k: &'static str) -> Result<(), PayloadError> {
    for (_, v) in o.iter() {
        let ok = match v {
            Value::Null | Value::Bool(_) => true,
            Value::Int(i) => i.abs() <= MAX_SAFE,
            Value::Str(s) => is_short_enum(s),
            _ => false,
        };
        if !ok {
            return Err(Field(k));
        }
    }
    Ok(())
}

impl Res {
    pub fn validate(&self) -> Result<(), PayloadError> {
        if !encoding::is_car_slug(&self.car) {
            return Err(Field("car"));
        }
        if self.seq == 0 {
            return Err(Range("seq"));
        }
        safe_u64(self.seq, "seq")?;
        safe_u64(self.at_ms, "at_ms")?;
        if !code_allowed(self.status, &self.code) {
            return Err(Field("code"));
        }
        if let Some(m) = &self.msg {
            if m.chars().count() > MSG_MAX {
                return Err(Range("msg"));
            }
        }
        match (&self.fin, self.status.is_final()) {
            (Some(fi), true) => {
                safe_u64(fi.took_ms, "took_ms")?;
                safe_u64(fi.attempts, "attempts")?;
                safe_u64(fi.log_n, "log_n")?;
                if fi.log_n == 0 {
                    return Err(Range("log_n"));
                }
                check_state_obj(&fi.before, "before")?;
                check_state_obj(&fi.after, "after")?;
            }
            (None, false) => {}
            _ => return Err(Rule("final fields must be present exactly on finals")),
        }
        if let Some(s) = &self.sched {
            safe_u64(s.ver, "sched.ver")?;
            let ok = match self.status {
                ResStatus::Done => true,
                ResStatus::Refused => self.code == "changed_on_pi" && !s.read_back_failed,
                _ => false,
            };
            if !ok {
                return Err(Rule("sched only on done or refused/changed_on_pi"));
            }
        }
        Ok(())
    }

    pub fn to_obj(&self) -> Result<Obj, PayloadError> {
        self.validate()?;
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_str("car", &self.car);
        o.push_str("id", self.id.as_str());
        o.push_u64("seq", self.seq);
        o.push_str("status", self.status.as_str());
        o.push_str("code", &self.code);
        if let Some(m) = self.msg.as_deref().filter(|m| !m.is_empty()) {
            o.push_str("msg", m);
        }
        o.push_u64("at_ms", self.at_ms);
        if let Some(fi) = &self.fin {
            o.push_u64("took_ms", fi.took_ms);
            o.push_bool("woke", fi.woke);
            o.push_u64("attempts", fi.attempts);
            o.push("before", Value::Obj(fi.before.clone()));
            o.push("after", Value::Obj(fi.after.clone()));
            o.push_u64("log_n", fi.log_n);
        }
        if let Some(s) = &self.sched {
            let mut so = Obj::new();
            so.push_u64("ver", s.ver);
            so.push_str("item", &s.item.to_string());
            if s.read_back_failed {
                so.push_bool("read_back", false);
            }
            o.push("sched", Value::Obj(so));
        }
        Ok(o)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, PayloadError> {
        Ok(self.to_obj()?.to_bytes())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Res, PayloadError> {
        Self::from_obj(&parse_body(bytes)?)
    }

    pub fn from_obj(o: &Obj) -> Result<Res, PayloadError> {
        let f = F(o);
        f.v1()?;
        let status = ResStatus::parse(f.str("status")?).ok_or(Field("status"))?;
        let fin = if status.is_final() {
            Some(FinalInfo {
                took_ms: f.u64("took_ms")?,
                woke: f.bool("woke")?,
                attempts: f.u64("attempts")?,
                // D.6: `null` inside before/after is meaningful, so read the raw member.
                before: o.get("before").and_then(Value::as_obj).ok_or(Field("before"))?.clone(),
                after: o.get("after").and_then(Value::as_obj).ok_or(Field("after"))?.clone(),
                log_n: f.u64("log_n")?,
            })
        } else {
            None
        };
        let sched = match f.opt_obj("sched")? {
            None => None,
            Some(s) => {
                let s = F(s);
                let rb = s.opt_bool("read_back")?;
                if rb == Some(true) {
                    return Err(Field("sched.read_back"));
                }
                Some(ResSched {
                    ver: s.u64("ver")?,
                    item: ItemId::parse(s.str("item")?).map_err(|_| Field("sched.item"))?,
                    read_back_failed: rb == Some(false),
                })
            }
        };
        let r = Res {
            car: f.car()?,
            id: f.ulid("id")?,
            seq: f.u64("seq")?,
            status,
            code: f.str("code")?.to_string(),
            msg: f.opt_str("msg")?.filter(|m| !m.is_empty()).map(str::to_string),
            at_ms: f.u64("at_ms")?,
            fin,
            sched,
        };
        r.validate()?;
        Ok(r)
    }
}

// ================================================================= status (D.7, S.5)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gear {
    P,
    R,
    N,
    D,
    Sna,
}

impl Gear {
    pub fn as_str(self) -> &'static str {
        match self {
            Gear::P => "P",
            Gear::R => "R",
            Gear::N => "N",
            Gear::D => "D",
            Gear::Sna => "SNA",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [Gear::P, Gear::R, Gear::N, Gear::D, Gear::Sna].into_iter().find(|g| g.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BleState {
    Connected,
    Connecting,
    NoKey,
    AdapterOff,
    Error,
}

impl BleState {
    pub fn as_str(self) -> &'static str {
        match self {
            BleState::Connected => "connected",
            BleState::Connecting => "connecting",
            BleState::NoKey => "no_key",
            BleState::AdapterOff => "adapter_off",
            BleState::Error => "error",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [BleState::Connected, BleState::Connecting, BleState::NoKey, BleState::AdapterOff, BleState::Error]
            .into_iter()
            .find(|g| g.as_str() == s)
    }
}

/// `ble_why`: why `ble` is `error`, when the Pi knows (optional, top level).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BleWhy {
    /// Bluetooth telemetry is switched off on the Pi.
    TelemetryOff,
    /// The Pi has no answer from the car on record (an answer to a pairing
    /// check alone is forgotten at a restart).
    NoAnswerYet,
    /// The car no longer accepts the Pi's key.
    RepairRequired,
    /// Keep-awake or archiving holds the radio.
    Paused,
    /// The car could not be reached or the link dropped; the Pi is retrying.
    Reconnecting,
}

impl BleWhy {
    pub const ALL: [BleWhy; 5] =
        [BleWhy::TelemetryOff, BleWhy::NoAnswerYet, BleWhy::RepairRequired, BleWhy::Paused, BleWhy::Reconnecting];
    pub fn as_str(self) -> &'static str {
        match self {
            BleWhy::TelemetryOff => "telemetry_off",
            BleWhy::NoAnswerYet => "no_answer_yet",
            BleWhy::RepairRequired => "repair_required",
            BleWhy::Paused => "paused",
            BleWhy::Reconnecting => "reconnecting",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.as_str() == s)
    }
}

/// `sched_off`: why `schedules` is missing from `allow` although its switch is
/// on (optional, top level).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedOff {
    /// The Pi cannot name its time zone.
    TzUnknown,
}

impl SchedOff {
    pub fn as_str(self) -> &'static str {
        match self {
            SchedOff::TzUnknown => "tz_unknown",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [SchedOff::TzUnknown].into_iter().find(|w| w.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bcs {
    pub locked: bool,
    /// Bit 0 fl, 1 fr, 2 rl, 3 rr.
    pub doors_open: u8,
    pub frunk_open: bool,
    pub trunk_open: bool,
    pub charge_port_open: bool,
    pub age_ms: u64,
}

/// What a `vehicle.state` key holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateKind {
    Bool,
    Int,
    Words(&'static [&'static str]),
}

/// The keys a Bluetooth read gives, with the type of each. `guest_on`,
/// `keep_acc`, `low_power` and `p2d_on` are not here: no read carries them
/// (E.3), so this build can neither send nor read them.
const STATE_KEYS: [(&str, StateKind); 28] = [
    ("locked", StateKind::Bool),
    ("doors_open", StateKind::Int),
    ("frunk_open", StateKind::Bool),
    ("trunk_open", StateKind::Bool),
    ("charge_port_open", StateKind::Bool),
    ("tonneau_open", StateKind::Bool),
    ("cable_latched", StateKind::Bool),
    ("charging", StateKind::Bool),
    ("limit_pct", StateKind::Int),
    ("amps", StateKind::Int),
    ("precond_on", StateKind::Bool),
    ("hvac_on", StateKind::Bool),
    ("defrost_on", StateKind::Bool),
    ("wheel_heat", StateKind::Bool),
    ("bioweapon", StateKind::Bool),
    ("set_dc", StateKind::Int),
    ("keeper", StateKind::Words(&["off", "keep", "dog", "camp"])),
    ("cop", StateKind::Words(&["off", "on", "fan_only"])),
    ("cop_level", StateKind::Words(&["low", "medium", "high"])),
    ("windows_open", StateKind::Bool),
    ("sunroof_pct", StateKind::Int),
    ("sentry_on", StateKind::Bool),
    ("valet_on", StateKind::Bool),
    ("limit_on", StateKind::Bool),
    ("limit_mph", StateKind::Int),
    ("drive_enabled", StateKind::Bool),
    ("volume", StateKind::Int),
    ("update_state", StateKind::Words(&["none", "available", "scheduled", "wifi_wait", "downloading", "installing"])),
];

/// A `vehicle.state` value: never `null`, never negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateVal {
    Bool(bool),
    Int(u64),
    Word(&'static str),
}

/// One key of `vehicle.state`: its value and how long ago the car was read.
/// Only [`StateItem::new`] makes one, so the key is always known and the value
/// always of that key's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateItem {
    key: &'static str,
    v: StateVal,
    pub age_ms: u64,
}

impl StateItem {
    /// `None` for an unknown key, `null`, a negative number, or a value not of
    /// the key's type: such a key is left out.
    pub fn new(key: &str, v: &Value, age_ms: u64) -> Option<StateItem> {
        let (key, kind) = STATE_KEYS.iter().find(|(k, _)| *k == key)?;
        let v = match kind {
            StateKind::Bool => StateVal::Bool(v.as_bool()?),
            StateKind::Int => StateVal::Int(v.as_u64().filter(|n| *n <= MAX_SAFE as u64)?),
            StateKind::Words(w) => StateVal::Word(w.iter().find(|w| Some(**w) == v.as_str())?),
        };
        Some(StateItem { key, v, age_ms })
    }
    pub fn key(&self) -> &'static str {
        self.key
    }
    pub fn v(&self) -> StateVal {
        self.v
    }
    /// One member of a received `state`. `None` for a key or type this build
    /// does not know: it is skipped and the rest is kept.
    fn from_member(key: &str, m: &Value) -> Option<StateItem> {
        let m = m.as_obj()?;
        StateItem::new(key, m.get("v")?, m.get("age_ms")?.as_u64()?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Vehicle {
    pub asleep: Option<bool>,
    pub user_present: Option<bool>,
    /// `None` = unknown (the key is omitted, D.1; see SPEC-Q36).
    pub gear: Option<Gear>,
    /// Written only when `gear` is known.
    pub gear_age_ms: Option<u64>,
    pub bcs: Option<Bcs>,
    /// The newest value of every key some read gave, each with its own age
    /// (optional; empty: the key is omitted).
    pub state: Vec<StateItem>,
}

/// The warm-up's heating method (S.3 `how`): manual battery preconditioning,
/// cabin climate, or Max preconditioning (v1.2, Q11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Manual,
    Climate,
    Max,
}

impl How {
    pub fn as_str(self) -> &'static str {
        match self {
            How::Manual => "manual",
            How::Climate => "climate",
            How::Max => "max",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [How::Manual, How::Climate, How::Max].into_iter().find(|h| h.as_str() == s)
    }
}

/// S.5 `warmup.state` (v1.2, Q13: the Pi's 11 states).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmupState {
    Off,
    NotConfigured,
    NoData,
    Unplugged,
    NotInPark,
    OutsideWindow,
    Waiting,
    Heating,
    Cooldown,
    Done,
    Error,
}

impl WarmupState {
    pub const ALL: [WarmupState; 11] = [
        WarmupState::Off,
        WarmupState::NotConfigured,
        WarmupState::NoData,
        WarmupState::Unplugged,
        WarmupState::NotInPark,
        WarmupState::OutsideWindow,
        WarmupState::Waiting,
        WarmupState::Heating,
        WarmupState::Cooldown,
        WarmupState::Done,
        WarmupState::Error,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            WarmupState::Off => "off",
            WarmupState::NotConfigured => "not_configured",
            WarmupState::NoData => "no_data",
            WarmupState::Unplugged => "unplugged",
            WarmupState::NotInPark => "not_in_park",
            WarmupState::OutsideWindow => "outside_window",
            WarmupState::Waiting => "waiting",
            WarmupState::Heating => "heating",
            WarmupState::Cooldown => "cooldown",
            WarmupState::Done => "done",
            WarmupState::Error => "error",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.as_str() == s)
    }
}

/// S.5 live warm-up status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmupLive {
    pub state: WarmupState,
    pub test: bool,
    /// Required while heating, absent otherwise.
    pub how: Option<How>,
    /// The error text (≤ 200 scalar values), only with `state` `error`.
    pub msg: Option<String>,
    pub pack_min_dc: Option<i32>,
    pub pack_max_dc: Option<i32>,
    pub in_window: bool,
    pub plugged_in: Option<bool>,
    /// S.5 v1.3 (Q111): a Stop holds automatic heating back until the next
    /// window. Sent only while true (absent, or `false`/`null`, otherwise).
    pub held: bool,
    pub since_ms: u64,
    pub age_ms: Option<u64>,
}

/// The executor's current car command (`busy`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Busy {
    pub id: Ulid,
    pub verb: String,
}

/// The owner's I.4 limits as the status says them; `None` is "No limit".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusLimits {
    pub opening_per_h: Option<u64>,
    pub risky_per_h: Option<u64>,
    pub all_per_min: Option<u64>,
}

impl From<&crate::caps::Limits> for StatusLimits {
    fn from(l: &crate::caps::Limits) -> Self {
        StatusLimits {
            opening_per_h: l.opening_per_h.map(u64::from),
            risky_per_h: l.risky_per_h.map(u64::from),
            all_per_min: l.all_per_min.map(u64::from),
        }
    }
}

impl StatusLimits {
    fn members(&self) -> [(&'static str, Option<u64>); 3] {
        [("opening_per_h", self.opening_per_h), ("risky_per_h", self.risky_per_h), ("all_per_min", self.all_per_min)]
    }
}

/// A status (`t:"status"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub car: String,
    pub vin_h: String,
    pub pi_kid: String,
    pub sm_kid: String,
    pub conn: String,
    pub prev_conn: Option<String>,
    pub n: u64,
    pub pi_ms: u64,
    pub clock_synced: bool,
    pub control_on: bool,
    pub allow: Vec<String>,
    pub ble: BleState,
    pub rssi: Option<i64>,
    pub session_vcsec: bool,
    pub session_infotainment: bool,
    pub vehicle: Vehicle,
    /// `None` is written as an absent key, not `null` (SPEC-Q36).
    pub busy: Option<Busy>,
    pub last_seq: u64,
    pub access_used_hour: u64,
    pub car_code_slots: u64,
    pub car_code_required: bool,
    pub verbs: Vec<String>,
    pub warmup: Option<WarmupLive>,
    pub sched_ver: Option<u64>,
    pub version: String,
    pub log_n: u64,
    /// The auto-relock delay in seconds (30..=300), when the Pi relocks (D.7).
    pub relock_s: Option<u64>,
    /// Only with `ble` `error`. A word this build does not know reads as `None`.
    pub ble_why: Option<BleWhy>,
    /// Only while `allow` has no `schedules`. Unknown words read as `None`.
    pub sched_off: Option<SchedOff>,
    /// The limits in force (D.7). This build always sends them, `{}` with none
    /// set; `None` is a status of an older build.
    // SPEC-Q126
    pub limits: Option<StatusLimits>,
}

impl Status {
    pub fn validate(&self) -> Result<(), PayloadError> {
        if !encoding::is_car_slug(&self.car) {
            return Err(Field("car"));
        }
        for (k, v) in [("vin_h", &self.vin_h), ("pi_kid", &self.pi_kid), ("sm_kid", &self.sm_kid)] {
            if !encoding::is_hex_lower(v, 16) {
                return Err(Field(k));
            }
        }
        if !is_conn(&self.conn) {
            return Err(Field("conn"));
        }
        if self.prev_conn.as_deref().is_some_and(|c| !is_conn(c)) {
            return Err(Field("prev_conn"));
        }
        if self.n == 0 {
            return Err(Range("n"));
        }
        for (k, v) in [
            ("n", self.n),
            ("pi_ms", self.pi_ms),
            ("last_seq", self.last_seq),
            ("access_used_hour", self.access_used_hour),
            ("log_n", self.log_n),
        ] {
            safe_u64(v, k)?;
        }
        for (k, v) in self.limits.iter().flat_map(StatusLimits::members) {
            safe_u64(v.unwrap_or(0), k)?;
        }
        if self.car_code_slots > 16 {
            return Err(Range("car_code_slots"));
        }
        if self.version.chars().count() > 32 {
            return Err(Range("version"));
        }
        if self.rssi.is_some_and(|r| r.abs() > MAX_SAFE) {
            return Err(Range("rssi"));
        }
        if let Some(b) = &self.vehicle.bcs {
            if b.doors_open > 15 {
                return Err(Range("doors_open"));
            }
            safe_u64(b.age_ms, "bcs.age_ms")?;
        }
        for i in &self.vehicle.state {
            safe_u64(i.age_ms, "state.age_ms")?;
        }
        if self.vehicle.gear.is_none() && self.vehicle.gear_age_ms.is_some() {
            return Err(Rule("gear_age_ms only with a gear"));
        }
        if let Some(w) = &self.warmup {
            if w.how.is_some() != (w.state == WarmupState::Heating) {
                return Err(Rule("warmup.how only while heating"));
            }
            if w.msg.is_some() && w.state != WarmupState::Error {
                return Err(Rule("warmup.msg only with error"));
            }
            if w.msg.as_deref().is_some_and(|m| m.chars().count() > MSG_MAX) {
                return Err(Range("warmup.msg"));
            }
        }
        if self.relock_s.is_some_and(|r| !(30..=300).contains(&r)) {
            return Err(Range("relock_s"));
        }
        if self.ble_why.is_some() && self.ble != BleState::Error {
            return Err(Rule("ble_why only with ble error"));
        }
        if self.sched_off.is_some() && self.allow.iter().any(|g| g == "schedules") {
            return Err(Rule("sched_off only without schedules in allow"));
        }
        if self.busy.as_ref().is_some_and(|b| b.verb.is_empty()) {
            return Err(Field("busy.verb"));
        }
        Ok(())
    }

    pub fn to_obj(&self) -> Result<Obj, PayloadError> {
        self.validate()?;
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_str("car", &self.car);
        o.push_str("vin_h", &self.vin_h);
        o.push_str("pi_kid", &self.pi_kid);
        o.push_str("sm_kid", &self.sm_kid);
        o.push_str("conn", &self.conn);
        if let Some(p) = &self.prev_conn {
            o.push_str("prev_conn", p);
        }
        o.push_u64("n", self.n);
        o.push_u64("pi_ms", self.pi_ms);
        o.push_bool("clock_synced", self.clock_synced);
        o.push_bool("control_on", self.control_on);
        o.push("allow", str_arr(&self.allow));
        o.push_str("ble", self.ble.as_str());
        if let Some(r) = self.rssi {
            o.push_int("rssi", r);
        }
        o.push(
            "session",
            Value::Obj(
                Obj::new()
                    .with("vcsec", Value::Bool(self.session_vcsec))
                    .with("infotainment", Value::Bool(self.session_infotainment)),
            ),
        );
        let mut veh = Obj::new();
        if let Some(a) = self.vehicle.asleep {
            veh.push_bool("asleep", a);
        }
        if let Some(u) = self.vehicle.user_present {
            veh.push_bool("user_present", u);
        }
        if let Some(g) = self.vehicle.gear {
            veh.push_str("gear", g.as_str());
            if let Some(a) = self.vehicle.gear_age_ms {
                veh.push_u64("gear_age_ms", a);
            }
        }
        if let Some(b) = &self.vehicle.bcs {
            let mut bo = Obj::new();
            bo.push_bool("locked", b.locked);
            bo.push_int("doors_open", i64::from(b.doors_open));
            bo.push_bool("frunk_open", b.frunk_open);
            bo.push_bool("trunk_open", b.trunk_open);
            bo.push_bool("charge_port_open", b.charge_port_open);
            bo.push_u64("age_ms", b.age_ms);
            veh.push("bcs", Value::Obj(bo));
        }
        if !self.vehicle.state.is_empty() {
            let mut so = Obj::new();
            for i in &self.vehicle.state {
                let mut io = Obj::new();
                match i.v {
                    StateVal::Bool(b) => io.push_bool("v", b),
                    StateVal::Int(n) => io.push_u64("v", n),
                    StateVal::Word(w) => io.push_str("v", w),
                }
                io.push_u64("age_ms", i.age_ms);
                so.push(i.key, Value::Obj(io));
            }
            veh.push("state", Value::Obj(so));
        }
        o.push("vehicle", Value::Obj(veh));
        if let Some(b) = &self.busy {
            o.push(
                "busy",
                Value::Obj(Obj::new().with("id", Value::Str(b.id.to_string())).with("verb", Value::Str(b.verb.clone()))),
            );
        }
        o.push_u64("last_seq", self.last_seq);
        o.push_u64("access_used_hour", self.access_used_hour);
        o.push_u64("car_code_slots", self.car_code_slots);
        o.push_bool("car_code_required", self.car_code_required);
        o.push("verbs", str_arr(&self.verbs));
        if let Some(w) = &self.warmup {
            let mut wo = Obj::new();
            wo.push_str("state", w.state.as_str());
            wo.push_bool("test", w.test);
            if let Some(h) = w.how {
                wo.push_str("how", h.as_str());
            }
            if let Some(m) = &w.msg {
                wo.push_str("msg", m);
            }
            if let Some(t) = w.pack_min_dc {
                wo.push_int("pack_min_dc", i64::from(t));
            }
            if let Some(t) = w.pack_max_dc {
                wo.push_int("pack_max_dc", i64::from(t));
            }
            wo.push_bool("in_window", w.in_window);
            if let Some(p) = w.plugged_in {
                wo.push_bool("plugged_in", p);
            }
            if w.held {
                wo.push_bool("held", true);
            }
            wo.push_u64("since_ms", w.since_ms);
            if let Some(a) = w.age_ms {
                wo.push_u64("age_ms", a);
            }
            o.push("warmup", Value::Obj(wo));
        }
        if let Some(s) = self.sched_ver {
            o.push_u64("sched_ver", s);
        }
        o.push_str("version", &self.version);
        o.push_u64("log_n", self.log_n);
        if let Some(r) = self.relock_s {
            o.push_u64("relock_s", r);
        }
        if let Some(w) = self.ble_why {
            o.push_str("ble_why", w.as_str());
        }
        if let Some(w) = self.sched_off {
            o.push_str("sched_off", w.as_str());
        }
        if let Some(l) = &self.limits {
            let mut lo = Obj::new();
            for (k, v) in l.members() {
                if let Some(n) = v {
                    lo.push_u64(k, n);
                }
            }
            o.push("limits", Value::Obj(lo));
        }
        Ok(o)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, PayloadError> {
        Ok(self.to_obj()?.to_bytes())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Status, PayloadError> {
        Self::from_obj(&parse_body(bytes)?)
    }

    pub fn from_obj(o: &Obj) -> Result<Status, PayloadError> {
        let f = F(o);
        f.v1()?;
        let session = F(f.obj("session")?);
        let veh = F(f.obj("vehicle")?);
        let bcs = match veh.opt_obj("bcs")? {
            None => None,
            Some(b) => {
                let b = F(b);
                Some(Bcs {
                    locked: b.bool("locked")?,
                    doors_open: u8::try_from(b.u64("doors_open")?).map_err(|_| Range("doors_open"))?,
                    frunk_open: b.bool("frunk_open")?,
                    trunk_open: b.bool("trunk_open")?,
                    charge_port_open: b.bool("charge_port_open")?,
                    age_ms: b.u64("age_ms")?,
                })
            }
        };
        let state = match veh.opt_obj("state")? {
            None => Vec::new(),
            Some(s) => s.iter().filter_map(|(k, v)| StateItem::from_member(k, v)).collect(),
        };
        let gear = veh.opt_str("gear")?.map(|g| Gear::parse(g).ok_or(Field("gear"))).transpose()?;
        let busy = match f.opt_obj("busy")? {
            None => None,
            Some(b) => {
                let b = F(b);
                Some(Busy { id: b.ulid("id")?, verb: b.str("verb")?.to_string() })
            }
        };
        let warmup = match f.opt_obj("warmup")? {
            None => None,
            Some(w) => {
                let w = F(w);
                let dc = |k| -> Result<Option<i32>, PayloadError> {
                    w.opt_i64(k)?.map(|v| i32::try_from(v).map_err(|_| Range(k))).transpose()
                };
                Some(WarmupLive {
                    state: WarmupState::parse(w.str("state")?).ok_or(Field("warmup.state"))?,
                    test: w.bool("test")?,
                    how: w.opt_str("how")?.map(|h| How::parse(h).ok_or(Field("warmup.how"))).transpose()?,
                    msg: w.opt_str("msg")?.map(str::to_string),
                    pack_min_dc: dc("pack_min_dc")?,
                    pack_max_dc: dc("pack_max_dc")?,
                    in_window: w.bool("in_window")?,
                    plugged_in: w.opt_bool("plugged_in")?,
                    held: w.opt_bool("held")?.unwrap_or(false),
                    since_ms: w.u64("since_ms")?,
                    age_ms: w.opt_u64("age_ms")?,
                })
            }
        };
        let limits = match f.opt_obj("limits")? {
            None => None,
            Some(l) => {
                let l = F(l);
                Some(StatusLimits {
                    opening_per_h: l.opt_u64("opening_per_h")?,
                    risky_per_h: l.opt_u64("risky_per_h")?,
                    all_per_min: l.opt_u64("all_per_min")?,
                })
            }
        };
        let s = Status {
            car: f.car()?,
            vin_h: f.hex16("vin_h")?,
            pi_kid: f.hex16("pi_kid")?,
            sm_kid: f.hex16("sm_kid")?,
            conn: f.str("conn")?.to_string(),
            prev_conn: f.opt_str("prev_conn")?.map(str::to_string),
            n: f.u64("n")?,
            pi_ms: f.u64("pi_ms")?,
            clock_synced: f.bool("clock_synced")?,
            control_on: f.bool("control_on")?,
            allow: f.strs("allow")?,
            ble: BleState::parse(f.str("ble")?).ok_or(Field("ble"))?,
            rssi: f.opt_i64("rssi")?,
            session_vcsec: session.bool("vcsec")?,
            session_infotainment: session.bool("infotainment")?,
            vehicle: Vehicle {
                asleep: veh.opt_bool("asleep")?,
                user_present: veh.opt_bool("user_present")?,
                gear,
                gear_age_ms: if gear.is_some() { veh.opt_u64("gear_age_ms")? } else { None },
                bcs,
                state,
            },
            busy,
            last_seq: f.u64("last_seq")?,
            access_used_hour: f.u64("access_used_hour")?,
            car_code_slots: f.u64("car_code_slots")?,
            car_code_required: f.bool("car_code_required")?,
            verbs: f.strs("verbs")?,
            warmup,
            sched_ver: f.opt_u64("sched_ver")?,
            version: f.str("version")?.to_string(),
            log_n: f.u64("log_n")?,
            relock_s: f.opt_u64("relock_s")?,
            ble_why: f.opt_str("ble_why")?.and_then(BleWhy::parse),
            sched_off: f.opt_str("sched_off")?.and_then(SchedOff::parse),
            limits,
        };
        s.validate()?;
        Ok(s)
    }
}

// ================================================================= log (D.8)

/// The D.8 `log` payload: consecutive entries from `first_n`, each the exact
/// line bytes without the newline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogBatch {
    pub car: String,
    pub first_n: u64,
    pub entries: Vec<Vec<u8>>,
}

/// At most this many entries in one `log` message (D.8).
pub const LOG_BATCH_MAX: usize = 20;

impl LogBatch {
    pub fn to_obj(&self) -> Result<Obj, PayloadError> {
        if !encoding::is_car_slug(&self.car) {
            return Err(Field("car"));
        }
        if self.entries.is_empty() || self.entries.len() > LOG_BATCH_MAX {
            return Err(Range("entries"));
        }
        if self.first_n == 0 {
            return Err(Range("first_n"));
        }
        safe_u64(self.first_n, "first_n")?;
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_str("car", &self.car);
        o.push_u64("first_n", self.first_n);
        o.push("entries", Value::Arr(self.entries.iter().map(|e| Value::Str(b64url_encode(e))).collect()));
        Ok(o)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, PayloadError> {
        Ok(self.to_obj()?.to_bytes())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<LogBatch, PayloadError> {
        let o = parse_body(bytes)?;
        let f = F(&o);
        f.v1()?;
        let entries = f
            .arr("entries")?
            .iter()
            .map(|v| v.as_str().and_then(|s| b64url_decode(s).ok()).ok_or(Field("entries")))
            .collect::<Result<Vec<_>, _>>()?;
        if entries.is_empty() || entries.len() > LOG_BATCH_MAX {
            return Err(Range("entries"));
        }
        Ok(LogBatch { car: f.car()?, first_n: f.u64("first_n")?, entries })
    }
}

/// Who made a schedule change (S.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Pi,
    Car,
    App,
    Sm,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Pi => "pi",
            Origin::Car => "car",
            Origin::App => "app",
            Origin::Sm => "sm",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [Origin::Pi, Origin::Car, Origin::App, Origin::Sm].into_iter().find(|o| o.as_str() == s)
    }
}

/// `kill` entry reasons.
// SPEC-Q28: field sets of the non-`cmd` kinds are the Pi's proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillWhat {
    MasterOff,
    QueueDropped,
    Cancel,
    Unpaired,
}

impl KillWhat {
    pub fn as_str(self) -> &'static str {
        match self {
            KillWhat::MasterOff => "master_off",
            KillWhat::QueueDropped => "queue_dropped",
            KillWhat::Cancel => "cancel",
            KillWhat::Unpaired => "unpaired",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        [KillWhat::MasterOff, KillWhat::QueueDropped, KillWhat::Cancel, KillWhat::Unpaired]
            .into_iter()
            .find(|x| x.as_str() == s)
    }
}

/// `kill` lists at most this many ids; the rest are counted in `more` (D.8).
pub const KILL_IDS_MAX: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairWhat {
    Paired,
    Unpaired,
    PiKeyNew,
    /// The I.1 local reset.
    Reset,
}

impl PairWhat {
    pub fn as_str(self) -> &'static str {
        match self {
            PairWhat::Paired => "paired",
            PairWhat::Unpaired => "unpaired",
            PairWhat::PiKeyNew => "pi_key_new",
            PairWhat::Reset => "reset",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        [PairWhat::Paired, PairWhat::Unpaired, PairWhat::PiKeyNew, PairWhat::Reset].into_iter().find(|x| x.as_str() == s)
    }
}

/// Why an auto-relock watch ran (D.8 `relock` `why`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelockWhy {
    /// After an `unlock` when no door opened.
    NoDoor,
    /// After a `remote-start` nobody drove.
    RemoteStart,
}

impl RelockWhy {
    pub fn as_str(self) -> &'static str {
        match self {
            RelockWhy::NoDoor => "no_door",
            RelockWhy::RemoteStart => "remote_start",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        [RelockWhy::NoDoor, RelockWhy::RemoteStart].into_iter().find(|x| x.as_str() == s)
    }
}

/// Why a relock watch ended without locking (D.8 `relock` `dropped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelockDropped {
    MasterOff,
    Unpaired,
    Restart,
}

impl RelockDropped {
    pub fn as_str(self) -> &'static str {
        match self {
            RelockDropped::MasterOff => "master_off",
            RelockDropped::Unpaired => "unpaired",
            RelockDropped::Restart => "restart",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        [RelockDropped::MasterOff, RelockDropped::Unpaired, RelockDropped::Restart].into_iter().find(|x| x.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarCodeWhat {
    SlotAdded,
    SlotRemoved,
    Locked,
    SwitchOn,
    SwitchOff,
}

impl CarCodeWhat {
    pub fn as_str(self) -> &'static str {
        match self {
            CarCodeWhat::SlotAdded => "slot_added",
            CarCodeWhat::SlotRemoved => "slot_removed",
            CarCodeWhat::Locked => "locked",
            CarCodeWhat::SwitchOn => "switch_on",
            CarCodeWhat::SwitchOff => "switch_off",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        [CarCodeWhat::SlotAdded, CarCodeWhat::SlotRemoved, CarCodeWhat::Locked, CarCodeWhat::SwitchOn, CarCodeWhat::SwitchOff]
            .into_iter()
            .find(|x| x.as_str() == s)
    }
}

/// The kind-specific part of a D.8 entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogKind {
    /// One per verified command id, written when its final is decided.
    Cmd {
        id: Ulid,
        /// Omitted when the signed `req` had no usable verb (a `bad_args`
        /// refusal) or for a D.3 restart answer whose verb was not kept.
        // SPEC-Q28
        verb: Option<String>,
        /// Omitted when the signed `actor` was missing or malformed (SPEC-Q28).
        actor: Option<String>,
        seq: u64,
        status: ResStatus,
        code: String,
        /// Omitted when no car code was used (D.1; the D.8 example's `null`, SPEC-Q28).
        cc_slot: Option<String>,
    },
    /// One per new schedule version.
    // SPEC-Q28: `items_changed` lists added, changed and removed ids.
    Sched { ver: u64, origin: Origin, items_changed: Vec<String> },
    Dropped { count: u64, from_ms: u64, to_ms: u64, reasons: Vec<(String, u64)> },
    /// `ids` at most [`KILL_IDS_MAX`]; `more` (≥ 1) counts the ones not listed.
    Kill { what: KillWhat, ids: Vec<Ulid>, more: u64 },
    Pair { what: PairWhat, sm_kid: Option<String>, pi_kid: Option<String> },
    Rotate { old_kid: String, new_kid: String, id: Ulid },
    /// `dropped` only on a `failed` entry for a watch that ended without locking.
    Relock { id: Ulid, why: RelockWhy, status: ResStatus, code: String, attempts: u64, dropped: Option<RelockDropped> },
    CarCode { what: CarCodeWhat, slot: Option<String> },
    Boot { version: String },
}

impl LogKind {
    pub fn name(&self) -> &'static str {
        match self {
            LogKind::Cmd { .. } => "cmd",
            LogKind::Sched { .. } => "sched",
            LogKind::Dropped { .. } => "dropped",
            LogKind::Kill { .. } => "kill",
            LogKind::Pair { .. } => "pair",
            LogKind::Rotate { .. } => "rotate",
            LogKind::Relock { .. } => "relock",
            LogKind::CarCode { .. } => "car_code",
            LogKind::Boot { .. } => "boot",
        }
    }

    fn write(&self, o: &mut Obj) {
        match self {
            LogKind::Cmd { id, verb, actor, seq, status, code, cc_slot } => {
                o.push_str("id", id.as_str());
                if let Some(v) = verb {
                    o.push_str("verb", v);
                }
                if let Some(a) = actor {
                    o.push_str("actor", a);
                }
                o.push_u64("seq", *seq);
                o.push_str("status", status.as_str());
                o.push_str("code", code);
                if let Some(s) = cc_slot {
                    o.push_str("cc_slot", s);
                }
            }
            LogKind::Sched { ver, origin, items_changed } => {
                o.push_u64("ver", *ver);
                o.push_str("origin", origin.as_str());
                o.push("items_changed", str_arr(items_changed));
            }
            LogKind::Dropped { count, from_ms, to_ms, reasons } => {
                o.push_u64("count", *count);
                o.push_u64("from_ms", *from_ms);
                o.push_u64("to_ms", *to_ms);
                let mut r = Obj::new();
                for (k, v) in reasons {
                    r.push_u64(k, *v);
                }
                o.push("reasons", Value::Obj(r));
            }
            LogKind::Kill { what, ids, more } => {
                o.push_str("what", what.as_str());
                if !ids.is_empty() {
                    o.push("ids", Value::Arr(ids.iter().map(|i| Value::Str(i.to_string())).collect()));
                }
                if *more > 0 {
                    o.push_u64("more", *more);
                }
            }
            LogKind::Pair { what, sm_kid, pi_kid } => {
                o.push_str("what", what.as_str());
                if let Some(k) = sm_kid {
                    o.push_str("sm_kid", k);
                }
                if let Some(k) = pi_kid {
                    o.push_str("pi_kid", k);
                }
            }
            LogKind::Rotate { old_kid, new_kid, id } => {
                o.push_str("old_kid", old_kid);
                o.push_str("new_kid", new_kid);
                o.push_str("id", id.as_str());
            }
            LogKind::Relock { id, why, status, code, attempts, dropped } => {
                o.push_str("id", id.as_str());
                o.push_str("why", why.as_str());
                o.push_str("status", status.as_str());
                o.push_str("code", code);
                o.push_u64("attempts", *attempts);
                if let Some(d) = dropped {
                    o.push_str("dropped", d.as_str());
                }
            }
            LogKind::CarCode { what, slot } => {
                o.push_str("what", what.as_str());
                if let Some(s) = slot {
                    o.push_str("slot", s);
                }
            }
            LogKind::Boot { version } => o.push_str("version", version),
        }
    }

    fn read(kind: &str, f: &F<'_>) -> Result<LogKind, PayloadError> {
        let status = |k| ResStatus::parse(f.str(k)?).ok_or(Field(k));
        let ids = |k| -> Result<Vec<Ulid>, PayloadError> {
            match f.opt(k) {
                None => Ok(Vec::new()),
                Some(v) => v
                    .as_arr()
                    .ok_or(Field(k))?
                    .iter()
                    .map(|x| x.as_str().and_then(|s| Ulid::parse(s).ok()).ok_or(Field(k)))
                    .collect(),
            }
        };
        Ok(match kind {
            "cmd" => LogKind::Cmd {
                id: f.ulid("id")?,
                verb: f.opt_str("verb")?.map(str::to_string),
                actor: f.opt_str("actor")?.map(str::to_string),
                seq: f.u64("seq")?,
                status: status("status")?,
                code: f.str("code")?.to_string(),
                cc_slot: f.opt_str("cc_slot")?.map(str::to_string),
            },
            "sched" => LogKind::Sched {
                ver: f.u64("ver")?,
                origin: Origin::parse(f.str("origin")?).ok_or(Field("origin"))?,
                items_changed: f.strs("items_changed")?,
            },
            "dropped" => LogKind::Dropped {
                count: f.u64("count")?,
                from_ms: f.u64("from_ms")?,
                to_ms: f.u64("to_ms")?,
                reasons: f
                    .obj("reasons")?
                    .iter()
                    .map(|(k, v)| v.as_u64().map(|n| (k.to_string(), n)).ok_or(Field("reasons")))
                    .collect::<Result<_, _>>()?,
            },
            "kill" => LogKind::Kill {
                what: KillWhat::parse(f.str("what")?).ok_or(Field("what"))?,
                ids: ids("ids")?,
                more: f.opt_u64("more")?.unwrap_or(0),
            },
            "pair" => LogKind::Pair {
                what: PairWhat::parse(f.str("what")?).ok_or(Field("what"))?,
                sm_kid: f.opt_str("sm_kid")?.map(str::to_string),
                pi_kid: f.opt_str("pi_kid")?.map(str::to_string),
            },
            "rotate" => LogKind::Rotate {
                old_kid: f.str("old_kid")?.to_string(),
                new_kid: f.str("new_kid")?.to_string(),
                id: f.ulid("id")?,
            },
            "relock" => LogKind::Relock {
                id: f.ulid("id")?,
                why: RelockWhy::parse(f.str("why")?).ok_or(Field("why"))?,
                status: status("status")?,
                code: f.str("code")?.to_string(),
                attempts: f.u64("attempts")?,
                dropped: f.opt_str("dropped")?.map(|d| RelockDropped::parse(d).ok_or(Field("dropped"))).transpose()?,
            },
            "car_code" => LogKind::CarCode {
                what: CarCodeWhat::parse(f.str("what")?).ok_or(Field("what"))?,
                slot: f.opt_str("slot")?.map(str::to_string),
            },
            "boot" => LogKind::Boot { version: f.str("version")?.to_string() },
            _ => return Err(Field("kind")),
        })
    }
}

/// One D.8 entry line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub n: u64,
    /// Lowercase hex SHA-256 of entry `n − 1` (64 zeros for entry 1).
    pub prev: String,
    pub at_ms: u64,
    pub kind: LogKind,
}

/// Largest entry line in bytes.
// SPEC-Q28: the spec sets no per-entry limit; 2 KiB keeps 20 entries in a 24 KiB batch.
pub const LOG_ENTRY_MAX: usize = 2048;

impl LogEntry {
    /// The exact line bytes (without the newline).
    pub fn to_line(&self) -> Result<Vec<u8>, PayloadError> {
        if self.n == 0 {
            return Err(Range("n"));
        }
        safe_u64(self.n, "n")?;
        safe_u64(self.at_ms, "at_ms")?;
        if !encoding::is_hex_lower(&self.prev, 64) {
            return Err(Field("prev"));
        }
        let mut o = Obj::new();
        o.push_u64("n", self.n);
        o.push_str("prev", &self.prev);
        o.push_u64("at_ms", self.at_ms);
        o.push_str("kind", self.kind.name());
        self.kind.write(&mut o);
        let line = o.to_bytes();
        if line.len() > LOG_ENTRY_MAX {
            return Err(Range("entry"));
        }
        // Lines never contain a raw newline: the writer escapes control characters.
        Ok(line)
    }

    /// Parse a line with the D.1 strict parser (no `v` rule for entries).
    pub fn from_line(line: &[u8]) -> Result<LogEntry, PayloadError> {
        let o = parse_body(line)?;
        let f = F(&o);
        let prev = f.str("prev")?;
        if !encoding::is_hex_lower(prev, 64) {
            return Err(Field("prev"));
        }
        Ok(LogEntry {
            n: f.u64("n")?,
            prev: prev.to_string(),
            at_ms: f.u64("at_ms")?,
            kind: LogKind::read(f.str("kind")?, &f)?,
        })
    }
}

// ================================================================= sched (S.2)

/// `car_read.state` (S.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarReadState {
    Ok,
    Asleep,
    NoBle,
    Failed,
    Never,
}

impl CarReadState {
    pub fn as_str(self) -> &'static str {
        match self {
            CarReadState::Ok => "ok",
            CarReadState::Asleep => "asleep",
            CarReadState::NoBle => "no_ble",
            CarReadState::Failed => "failed",
            CarReadState::Never => "never",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [CarReadState::Ok, CarReadState::Asleep, CarReadState::NoBle, CarReadState::Failed, CarReadState::Never]
            .into_iter()
            .find(|x| x.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarRead {
    pub state: CarReadState,
    /// Absent exactly when `state` is `never`.
    pub ok_ms: Option<u64>,
    /// Absent when 0.
    pub unaddressable: u64,
    pub truncated: bool,
}

/// `precond` / `off_peak` of `scheduled-departure` (E.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepartureMode {
    Off,
    All,
    Weekdays,
}

impl DepartureMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DepartureMode::Off => "off",
            DepartureMode::All => "all",
            DepartureMode::Weekdays => "weekdays",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [DepartureMode::Off, DepartureMode::All, DepartureMode::Weekdays].into_iter().find(|x| x.as_str() == s)
    }
}

/// The type-specific fields of a schedule item (S.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemBody {
    Charge {
        name: Option<String>,
        days: u8,
        start: Option<u16>,
        end: Option<u16>,
        one_time: bool,
        enabled: bool,
        lat: i64,
        lon: i64,
    },
    Precond {
        name: Option<String>,
        days: u8,
        precondition_time: u16,
        one_time: bool,
        enabled: bool,
        lat: i64,
        lon: i64,
    },
    LegacyCharge {
        enabled: bool,
        minutes: u16,
    },
    LegacyDeparture {
        enabled: bool,
        minutes: u16,
        precond: DepartureMode,
        off_peak: DepartureMode,
        off_peak_end: u16,
    },
    /// S.3 v1.2 (Q2..Q8, the Pi's model): a start time, optionally capped by
    /// `max_minutes`, optional per-day `times`, optional pack temperatures.
    BatteryHeat {
        name: Option<String>,
        days: u8,
        start: u16,
        max_minutes: Option<u16>,
        one_time: bool,
        /// Per-day start times, Sunday first; `None` = no `times` key.
        times: Option<[Option<u16>; 7]>,
        target_dc: Option<i32>,
        start_below_dc: Option<i32>,
        enabled: bool,
    },
    /// S.3 v1.2 (Q9..Q11): all three temperatures are kept whatever the mode.
    Warmup {
        on: bool,
        mode: WarmupMode,
        low_dc: i32,
        high_dc: i32,
        target_dc: i32,
        how: How,
        start: u16,
        end: u16,
        days: u8,
    },
}

/// The warm-up's mode (S.3): keep the pack in a range, or warm it once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmupMode {
    Range,
    Once,
}

impl WarmupMode {
    pub fn as_str(self) -> &'static str {
        match self {
            WarmupMode::Range => "range",
            WarmupMode::Once => "once",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [WarmupMode::Range, WarmupMode::Once].into_iter().find(|x| x.as_str() == s)
    }
}

/// `days` bit names, bit 0 = Sunday (S.3 `times` keys).
pub const DAY_NAMES: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// Largest schedule name in scalar values (B.1a "Names", v1.2).
pub const NAME_MAX: usize = 40;
/// Most items in one `sched` message (S.2).
pub const SCHED_ITEMS_MAX: usize = 64;
/// Most `battery_heat` items (S.2, v1.2).
pub const BATTERY_HEAT_MAX: usize = 20;

const MINUTE_MAX: i64 = 1439;

impl ItemBody {
    pub fn type_name(&self) -> &'static str {
        match self {
            ItemBody::Charge { .. } => "charge",
            ItemBody::Precond { .. } => "precond",
            ItemBody::LegacyCharge { .. } => "legacy_charge",
            ItemBody::LegacyDeparture { .. } => "legacy_departure",
            ItemBody::BatteryHeat { .. } => "battery_heat",
            ItemBody::Warmup { .. } => "warmup",
        }
    }

    /// S.2 order of types.
    fn type_rank(&self) -> u8 {
        match self {
            ItemBody::Charge { .. } => 0,
            ItemBody::Precond { .. } => 1,
            ItemBody::LegacyCharge { .. } => 2,
            ItemBody::LegacyDeparture { .. } => 3,
            ItemBody::BatteryHeat { .. } => 4,
            ItemBody::Warmup { .. } => 5,
        }
    }

    /// Whether `id` names an item of this type.
    pub fn matches_id(&self, id: &ItemId) -> bool {
        matches!(
            (self, id),
            (ItemBody::Charge { .. }, ItemId::Charge(_))
                | (ItemBody::Precond { .. }, ItemId::Precond(_))
                | (ItemBody::LegacyCharge { .. }, ItemId::LegacyCharge)
                | (ItemBody::LegacyDeparture { .. }, ItemId::LegacyDeparture)
                | (ItemBody::BatteryHeat { .. }, ItemId::BatteryHeat(_))
                | (ItemBody::Warmup { .. }, ItemId::Warmup)
        )
    }

    /// The S.3 rules of a body (the same rules as
    /// [`crate::registry::validate_item_fields`], on the typed form).
    pub fn validate(&self) -> Result<(), PayloadError> {
        crate::registry::validate_item_fields(self.type_name(), &self.to_fields(), &[]).map_err(|e| Rule(e.why()))
    }

    /// The type's fields as an object (the S.3 keys, no `id`/`type`/…).
    pub fn to_fields(&self) -> Obj {
        let mut o = Obj::new();
        self.write(&mut o);
        o
    }

    fn write(&self, o: &mut Obj) {
        let name = |o: &mut Obj, n: &Option<String>| {
            if let Some(n) = n.as_deref().filter(|n| !n.is_empty()) {
                o.push_str("name", n);
            }
        };
        match self {
            ItemBody::Charge { name: n, days, start, end, one_time, enabled, lat, lon } => {
                name(o, n);
                o.push_int("days", i64::from(*days));
                if let Some(s) = start {
                    o.push_int("start", i64::from(*s));
                }
                if let Some(e) = end {
                    o.push_int("end", i64::from(*e));
                }
                o.push_bool("one_time", *one_time);
                o.push_bool("enabled", *enabled);
                o.push_int("lat", *lat);
                o.push_int("lon", *lon);
            }
            ItemBody::Precond { name: n, days, precondition_time, one_time, enabled, lat, lon } => {
                name(o, n);
                o.push_int("days", i64::from(*days));
                o.push_int("precondition_time", i64::from(*precondition_time));
                o.push_bool("one_time", *one_time);
                o.push_bool("enabled", *enabled);
                o.push_int("lat", *lat);
                o.push_int("lon", *lon);
            }
            ItemBody::LegacyCharge { enabled, minutes } => {
                o.push_bool("enabled", *enabled);
                o.push_int("minutes", i64::from(*minutes));
            }
            ItemBody::LegacyDeparture { enabled, minutes, precond, off_peak, off_peak_end } => {
                o.push_bool("enabled", *enabled);
                o.push_int("minutes", i64::from(*minutes));
                o.push_str("precond", precond.as_str());
                o.push_str("off_peak", off_peak.as_str());
                o.push_int("off_peak_end", i64::from(*off_peak_end));
            }
            ItemBody::BatteryHeat { name: n, days, start, max_minutes, one_time, times, target_dc, start_below_dc, enabled } => {
                name(o, n);
                o.push_int("days", i64::from(*days));
                o.push_int("start", i64::from(*start));
                if let Some(m) = max_minutes {
                    o.push_int("max_minutes", i64::from(*m));
                }
                o.push_bool("one_time", *one_time);
                if let Some(t) = times {
                    let mut to = Obj::new();
                    for (d, v) in DAY_NAMES.iter().zip(t) {
                        if let Some(v) = v {
                            to.push_int(d, i64::from(*v));
                        }
                    }
                    o.push("times", Value::Obj(to));
                }
                if let Some(t) = target_dc {
                    o.push_int("target_dc", i64::from(*t));
                }
                if let Some(t) = start_below_dc {
                    o.push_int("start_below_dc", i64::from(*t));
                }
                o.push_bool("enabled", *enabled);
            }
            ItemBody::Warmup { on, mode, low_dc, high_dc, target_dc, how, start, end, days } => {
                o.push_bool("on", *on);
                o.push_str("mode", mode.as_str());
                o.push_int("low_dc", i64::from(*low_dc));
                o.push_int("high_dc", i64::from(*high_dc));
                o.push_int("target_dc", i64::from(*target_dc));
                o.push_str("how", how.as_str());
                o.push_int("start", i64::from(*start));
                o.push_int("end", i64::from(*end));
                o.push_int("days", i64::from(*days));
            }
        }
    }

    /// The typed body of a type's fields ([`ItemBody::to_fields`]): the S.3
    /// field check, then the typed form (the Pi's stores read their saved
    /// items back with it).
    pub fn from_fields(type_name: &str, o: &Obj) -> Result<ItemBody, PayloadError> {
        crate::registry::validate_item_fields(type_name, o, &[]).map_err(|e| Rule(e.why()))?;
        Self::read(type_name, o)
    }

    /// The typed body of an object whose fields passed
    /// [`crate::registry::validate_item_fields`] for `type_name`.
    pub(crate) fn read(type_name: &str, o: &Obj) -> Result<ItemBody, PayloadError> {
        let f = F(o);
        let minute = |k: &'static str| -> Result<u16, PayloadError> {
            u16::try_from(in_range(f.i64(k)?, 0, MINUTE_MAX, k)?).map_err(|_| Range(k))
        };
        let opt_minute = |k: &'static str| -> Result<Option<u16>, PayloadError> {
            if f.opt(k).is_some() { minute(k).map(Some) } else { Ok(None) }
        };
        let days = || -> Result<u8, PayloadError> { u8::try_from(in_range(f.i64("days")?, 0, 127, "days")?).map_err(|_| Range("days")) };
        let name = || -> Result<Option<String>, PayloadError> { Ok(f.opt_str("name")?.map(str::to_string)) };
        let how = || How::parse(f.str("how")?).ok_or(Field("how"));
        let mode = |k| DepartureMode::parse(f.str(k)?).ok_or(Field(k));
        let dc = |k| -> Result<i32, PayloadError> { i32::try_from(f.i64(k)?).map_err(|_| Range(k)) };
        let opt_dc = |k| -> Result<Option<i32>, PayloadError> { f.opt_i64(k)?.map(|v| i32::try_from(v).map_err(|_| Range(k))).transpose() };
        let body = match type_name {
            "charge" => ItemBody::Charge {
                name: name()?,
                days: days()?,
                start: opt_minute("start")?,
                end: opt_minute("end")?,
                one_time: f.bool("one_time")?,
                enabled: f.bool("enabled")?,
                lat: f.i64("lat")?,
                lon: f.i64("lon")?,
            },
            "precond" => ItemBody::Precond {
                name: name()?,
                days: days()?,
                precondition_time: minute("precondition_time")?,
                one_time: f.bool("one_time")?,
                enabled: f.bool("enabled")?,
                lat: f.i64("lat")?,
                lon: f.i64("lon")?,
            },
            "legacy_charge" => ItemBody::LegacyCharge { enabled: f.bool("enabled")?, minutes: minute("minutes")? },
            "legacy_departure" => ItemBody::LegacyDeparture {
                enabled: f.bool("enabled")?,
                minutes: minute("minutes")?,
                precond: mode("precond")?,
                off_peak: mode("off_peak")?,
                off_peak_end: minute("off_peak_end")?,
            },
            "battery_heat" => {
                let times = match f.opt_obj("times")? {
                    None => None,
                    Some(t) => {
                        let mut out = [None; 7];
                        for (k, v) in t.iter() {
                            let d = DAY_NAMES.iter().position(|x| *x == k).ok_or(Field("times"))?;
                            let m = v.as_int().filter(|m| (0..=MINUTE_MAX).contains(m)).ok_or(Range("times"))?;
                            out[d] = Some(m as u16);
                        }
                        Some(out)
                    }
                };
                ItemBody::BatteryHeat {
                    name: name()?,
                    days: days()?,
                    start: minute("start")?,
                    max_minutes: opt_minute("max_minutes")?,
                    one_time: f.bool("one_time")?,
                    times,
                    target_dc: opt_dc("target_dc")?,
                    start_below_dc: opt_dc("start_below_dc")?,
                    enabled: f.bool("enabled")?,
                }
            }
            "warmup" => ItemBody::Warmup {
                on: f.bool("on")?,
                mode: WarmupMode::parse(f.str("mode")?).ok_or(Field("mode"))?,
                low_dc: dc("low_dc")?,
                high_dc: dc("high_dc")?,
                target_dc: dc("target_dc")?,
                how: how()?,
                start: minute("start")?,
                end: minute("end")?,
                days: days()?,
            },
            _ => return Err(Field("type")),
        };
        body.validate()?;
        Ok(body)
    }
}

/// One item of the `sched` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedItem {
    pub id: ItemId,
    pub ver: u64,
    pub origin: Origin,
    pub at_ms: u64,
    pub body: ItemBody,
}

/// The Pi's schedule state (`t:"sched"`, S.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sched {
    pub car: String,
    pub vin_h: String,
    pub pi_kid: String,
    pub n: u64,
    pub ver: u64,
    pub pi_ms: u64,
    pub origin: Origin,
    pub at_ms: u64,
    pub shared: bool,
    /// Always present (v1.2, Q32).
    pub tz: String,
    pub car_read: Option<CarRead>,
    pub items: Vec<SchedItem>,
    /// S.2 v1.3 (Q108): how many of the Pi's own battery-heat schedules fail
    /// S.3 and were left out of `items`. 0 is sent as absent; it must be 0
    /// while not shared.
    pub pi_invalid: u64,
}

/// S.2 `tz`: `^[A-Za-z0-9_+/-]{1,64}$`.
pub fn is_tz(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'/' | b'-'))
}

impl Sched {
    pub fn validate(&self) -> Result<(), PayloadError> {
        if !encoding::is_car_slug(&self.car) {
            return Err(Field("car"));
        }
        if !encoding::is_hex_lower(&self.vin_h, 16) {
            return Err(Field("vin_h"));
        }
        if !encoding::is_hex_lower(&self.pi_kid, 16) {
            return Err(Field("pi_kid"));
        }
        if self.n == 0 || self.ver == 0 {
            return Err(Range("n/ver"));
        }
        for (k, v) in [("n", self.n), ("ver", self.ver), ("pi_ms", self.pi_ms), ("at_ms", self.at_ms)] {
            safe_u64(v, k)?;
        }
        if !is_tz(&self.tz) {
            return Err(Field("tz"));
        }
        if let Some(cr) = &self.car_read {
            if (cr.state == CarReadState::Never) != cr.ok_ms.is_none() {
                return Err(Rule("car_read.ok_ms absent exactly when never"));
            }
        }
        if !self.shared {
            if !self.items.is_empty() || self.car_read.is_some() || self.pi_invalid > 0 {
                return Err(Rule("shared:false carries no items, no car_read and no pi_invalid"));
            }
            return Ok(());
        }
        if self.items.len() > SCHED_ITEMS_MAX {
            return Err(Range("items"));
        }
        let bh = self.items.iter().filter(|i| matches!(i.body, ItemBody::BatteryHeat { .. })).count();
        if bh > BATTERY_HEAT_MAX {
            return Err(Range("battery_heat items"));
        }
        if self.items.iter().filter(|i| i.id == ItemId::Warmup).count() != 1 {
            return Err(Rule("wu must be present exactly once while shared"));
        }
        let mut prev: Option<(u8, &ItemId)> = None;
        for it in &self.items {
            if !it.body.matches_id(&it.id) {
                return Err(Rule("item id does not match its type"));
            }
            if it.ver == 0 || it.ver > self.ver {
                return Err(Rule("item ver must be 1..=list ver"));
            }
            safe_u64(it.at_ms, "item.at_ms")?;
            it.body.validate()?;
            let key = (it.body.type_rank(), &it.id);
            // Within a type, ItemId's derived order is numeric (ch-, pc-, bh-).
            if prev.is_some_and(|p| p >= key) {
                return Err(Rule("items out of S.2 order"));
            }
            prev = Some(key);
        }
        Ok(())
    }

    pub fn to_obj(&self) -> Result<Obj, PayloadError> {
        self.validate()?;
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_str("car", &self.car);
        o.push_str("vin_h", &self.vin_h);
        o.push_str("pi_kid", &self.pi_kid);
        o.push_u64("n", self.n);
        o.push_u64("ver", self.ver);
        o.push_u64("pi_ms", self.pi_ms);
        o.push_str("origin", self.origin.as_str());
        o.push_u64("at_ms", self.at_ms);
        o.push_bool("shared", self.shared);
        o.push_str("tz", &self.tz);
        if self.pi_invalid > 0 {
            o.push_u64("pi_invalid", self.pi_invalid);
        }
        if let Some(cr) = &self.car_read {
            let mut c = Obj::new();
            c.push_str("state", cr.state.as_str());
            if let Some(ms) = cr.ok_ms {
                c.push_u64("ok_ms", ms);
            }
            if cr.unaddressable > 0 {
                c.push_u64("unaddressable", cr.unaddressable);
            }
            if cr.truncated {
                c.push_bool("truncated", true);
            }
            o.push("car_read", Value::Obj(c));
        }
        let items = self
            .items
            .iter()
            .map(|it| {
                let mut io = Obj::new();
                io.push_str("id", &it.id.to_string());
                io.push_str("type", it.body.type_name());
                io.push_u64("ver", it.ver);
                io.push_str("origin", it.origin.as_str());
                io.push_u64("at_ms", it.at_ms);
                it.body.write(&mut io);
                Value::Obj(io)
            })
            .collect();
        o.push("items", Value::Arr(items));
        Ok(o)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, PayloadError> {
        Ok(self.to_obj()?.to_bytes())
    }

    /// Parse a `sched` payload: the receiver's S.2 check
    /// ([`crate::schema::check_sched`]) first, then the typed form.
    pub fn from_bytes(bytes: &[u8]) -> Result<Sched, PayloadError> {
        let o = parse_body(bytes)?;
        let f = F(&o);
        f.v1()?;
        crate::schema::check_sched(&o).map_err(|_| Rule("sched schema"))?;
        let car_read = match f.opt_obj("car_read")? {
            None => None,
            Some(c) => {
                let c = F(c);
                Some(CarRead {
                    state: CarReadState::parse(c.str("state")?).ok_or(Field("car_read.state"))?,
                    ok_ms: c.opt_u64("ok_ms")?,
                    unaddressable: c.opt_u64("unaddressable")?.unwrap_or(0),
                    truncated: c.opt_bool("truncated")?.unwrap_or(false),
                })
            }
        };
        let items = f
            .arr("items")?
            .iter()
            .map(|v| {
                let io = v.as_obj().ok_or(Field("items"))?;
                let i = F(io);
                Ok(SchedItem {
                    id: ItemId::parse(i.str("id")?).map_err(|_| Field("id"))?,
                    ver: i.u64("ver")?,
                    origin: Origin::parse(i.str("origin")?).ok_or(Field("origin"))?,
                    at_ms: i.u64("at_ms")?,
                    body: ItemBody::read(i.str("type")?, io)?,
                })
            })
            .collect::<Result<Vec<_>, PayloadError>>()?;
        let s = Sched {
            car: f.car()?,
            vin_h: f.hex16("vin_h")?,
            pi_kid: f.hex16("pi_kid")?,
            n: f.u64("n")?,
            ver: f.u64("ver")?,
            pi_ms: f.u64("pi_ms")?,
            origin: Origin::parse(f.str("origin")?).ok_or(Field("origin"))?,
            at_ms: f.u64("at_ms")?,
            shared: f.bool("shared")?,
            tz: f.str("tz")?.to_string(),
            car_read,
            items,
            pi_invalid: f.opt_u64("pi_invalid")?.unwrap_or(0),
        };
        s.validate()?;
        Ok(s)
    }
}

// ================================================================= will (C.1)

/// The connection's last will (`t:"will"`): `{v, car, conn, online:false}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Will {
    pub car: String,
    pub conn: String,
}

impl Will {
    pub fn to_bytes(&self) -> Result<Vec<u8>, PayloadError> {
        if !encoding::is_car_slug(&self.car) {
            return Err(Field("car"));
        }
        if !is_conn(&self.conn) {
            return Err(Field("conn"));
        }
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_str("car", &self.car);
        o.push_str("conn", &self.conn);
        o.push_bool("online", false);
        Ok(o.to_bytes())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Will, PayloadError> {
        let o = parse_body(bytes)?;
        let f = F(&o);
        f.v1()?;
        if f.bool("online")? {
            return Err(Field("online"));
        }
        let conn = f.str("conn")?;
        if !is_conn(conn) {
            return Err(Field("conn"));
        }
        Ok(Will { car: f.car()?, conn: conn.to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const ID: &str = "01JF3Q8V7Y5K2M9N4P6R8T0W2X";

    fn req() -> Req {
        Req {
            car: "c1".into(),
            vin_h: "9be1c2d3a4f50617".into(),
            id: Ulid::parse(ID).unwrap(),
            seq: 1043,
            verb: "set-charge-limit".into(),
            args: Obj::new().with("pct", Value::Int(80)),
            tier: 0,
            issued_ms: 1_765_390_000_000,
            exec_deadline_ms: 1_765_390_025_000,
            actor: "u-3f9a0c1d2e4b".into(),
            idem: Some("5c0e".repeat(8)),
            cc: None,
            late_error: None,
        }
    }

    #[test]
    fn req_roundtrip_and_drop_vs_bad_args() {
        let r = req();
        let b = r.to_bytes();
        assert_eq!(Req::from_bytes(&b).unwrap(), r);
        // null idem == absent.
        let s = String::from_utf8(b.clone()).unwrap();
        let null_idem = s.replace(&format!("\"idem\":\"{}\"", "5c0e".repeat(8)), "\"idem\":null");
        assert_eq!(Req::from_bytes(null_idem.as_bytes()).unwrap().idem, None);
        // Unknown top-level keys are ignored.
        let extra = s.replacen('{', "{\"future\":true,", 1);
        assert!(Req::from_bytes(extra.as_bytes()).is_ok());
        // Drop cases.
        for (from, to) in [
            ("\"v\":1", "\"v\":2"),
            ("\"car\":\"c1\"", "\"car\":\"c01\""),
            (&format!("\"id\":\"{ID}\""), "\"id\":\"01jf3q8v7y5k2m9n4p6r8t0w2x\""),
            ("\"seq\":1043", "\"seq\":0"),
            ("\"seq\":1043", "\"seq\":\"1043\""),
        ] {
            let bad = s.replacen(from, to, 1);
            assert!(matches!(Req::from_bytes(bad.as_bytes()), Err(ReqError::Drop(_))), "{to}");
        }
        // bad_args on parse: only the fields the checks before the verb lookup need (SPEC-Q22).
        for (from, to) in [
            ("\"verb\":\"set-charge-limit\"", "\"verb\":5"),
            ("\"exec_deadline_ms\":1765390025000", "\"exec_deadline_ms\":\"x\""),
            ("\"issued_ms\":1765390000000,", ""),
        ] {
            let bad = s.replacen(from, to, 1);
            assert!(matches!(Req::from_bytes(bad.as_bytes()), Err(ReqError::BadArgs { seq: 1043, .. })), "{to}");
        }
        // Later fields: parsed, with the error kept for their own I.3 step.
        for (from, to) in [
            ("\"tier\":0", "\"tier\":\"0\""),
            ("\"args\":{\"pct\":80}", "\"args\":[]"),
            ("\"actor\":\"u-3f9a0c1d2e4b\"", "\"actor\":7"),
            (&format!("\"idem\":\"{}\"", "5c0e".repeat(8)), "\"idem\":1"),
            ("\"tier\":0", "\"tier\":0,\"cc\":\"x\""),
        ] {
            let bad = s.replacen(from, to, 1);
            let r = Req::from_bytes(bad.as_bytes()).expect(to);
            assert!(r.late_error.is_some(), "{to}");
        }
        assert!(Req::from_bytes(&b).unwrap().late_error.is_none());
    }

    #[test]
    fn cc_debug_redacts() {
        let c = CarCodeProof { slot: "cc-1a2b3c4d".into(), code: "123456".into() };
        assert!(!format!("{c:?}").contains("123456"));
    }

    fn done() -> Res {
        Res {
            car: "c1".into(),
            id: Ulid::parse(ID).unwrap(),
            seq: 1043,
            status: ResStatus::Done,
            code: "ok".into(),
            msg: None,
            at_ms: 1_765_390_003_100,
            fin: Some(FinalInfo {
                took_ms: 3100,
                woke: false,
                attempts: 1,
                before: Obj::new().with("locked", Value::Bool(false)),
                after: Obj::new().with("locked", Value::Bool(true)).with("x", Value::Null),
                log_n: 5512,
            }),
            sched: None,
        }
    }

    #[test]
    fn res_roundtrip_and_rules() {
        let r = done();
        let b = r.to_bytes().unwrap();
        assert_eq!(
            std::str::from_utf8(&b).unwrap(),
            r#"{"v":1,"car":"c1","id":"01JF3Q8V7Y5K2M9N4P6R8T0W2X","seq":1043,"status":"done","code":"ok","at_ms":1765390003100,"took_ms":3100,"woke":false,"attempts":1,"before":{"locked":false},"after":{"locked":true,"x":null},"log_n":5512}"#
        );
        assert_eq!(Res::from_bytes(&b).unwrap(), r);

        let mut acc = r.clone();
        acc.status = ResStatus::Accepted;
        assert!(acc.to_bytes().is_err()); // final fields on accepted
        acc.fin = None;
        assert!(acc.to_bytes().is_ok());

        let mut bad = r.clone();
        bad.code = "nope".into();
        assert!(bad.to_bytes().is_err());
        bad.status = ResStatus::Refused;
        bad.code = format!("duplicate_of:{ID}");
        assert!(bad.to_bytes().is_ok());
        bad.code = "duplicate_of:xyz".into();
        assert!(bad.to_bytes().is_err());

        let mut long = r.clone();
        long.msg = Some("é".repeat(201));
        assert!(long.to_bytes().is_err());
        long.msg = Some("é".repeat(200));
        assert!(long.to_bytes().is_ok());

        let mut s = r.clone();
        s.sched = Some(ResSched { ver: 413, item: ItemId::parse("ch-1765300000").unwrap(), read_back_failed: true });
        let b = s.to_bytes().unwrap();
        assert!(std::str::from_utf8(&b).unwrap().ends_with(r#""sched":{"ver":413,"item":"ch-1765300000","read_back":false}}"#));
        assert_eq!(Res::from_bytes(&b).unwrap(), s);

        let mut st = r.clone();
        st.fin.as_mut().unwrap().after.push("s", Value::Str("Has Caps".into()));
        assert!(st.to_bytes().is_err());
    }

    pub(crate) fn status() -> Status {
        Status {
            car: "c1".into(),
            vin_h: "9be1c2d3a4f50617".into(),
            pi_kid: "0123456789abcdef".into(),
            sm_kid: "3f9a0c1d2e4b5a69".into(),
            conn: b64url_encode(&[1; 12]),
            prev_conn: Some(b64url_encode(&[2; 12])),
            n: 88,
            pi_ms: 1_765_390_000_000,
            clock_synced: true,
            control_on: true,
            allow: vec!["charging".into(), "comfort".into(), "security".into()],
            ble: BleState::Connected,
            rssi: Some(-58),
            session_vcsec: true,
            session_infotainment: false,
            vehicle: Vehicle {
                asleep: Some(true),
                user_present: Some(false),
                gear: Some(Gear::P),
                gear_age_ms: Some(42_000),
                bcs: Some(Bcs {
                    locked: true,
                    doors_open: 0,
                    frunk_open: false,
                    trunk_open: false,
                    charge_port_open: false,
                    age_ms: 4000,
                }),
                state: Vec::new(),
            },
            busy: None,
            last_seq: 1043,
            access_used_hour: 0,
            car_code_slots: 2,
            car_code_required: false,
            verbs: vec!["wake".into(), "lock".into()],
            warmup: Some(WarmupLive {
                state: WarmupState::Heating,
                test: false,
                how: Some(How::Manual),
                msg: None,
                pack_min_dc: Some(-82),
                pack_max_dc: Some(-40),
                in_window: true,
                plugged_in: Some(true),
                held: false,
                since_ms: 1_765_389_000_000,
                age_ms: Some(12_000),
            }),
            sched_ver: Some(412),
            version: "x.y.z".into(),
            log_n: 5512,
            relock_s: Some(60),
            ble_why: None,
            sched_off: None,
            limits: None,
        }
    }

    /// D.7 `limits`: always an object from this build, absent from an older one.
    #[test]
    fn status_limits() {
        let read = |b: &[u8]| (Status::from_bytes(b), crate::schema::check_status(&parse_body(b).unwrap()));
        let old = status();
        let old_text = String::from_utf8(old.to_bytes().unwrap()).unwrap();
        assert!(!old_text.contains("limits"));
        assert_eq!(read(old_text.as_bytes()), (Ok(old.clone()), Ok(())));
        let all = StatusLimits { opening_per_h: Some(0), risky_per_h: Some(100), all_per_min: Some(7) };
        for (l, want) in [
            (StatusLimits::default(), "{}"),
            (StatusLimits { risky_per_h: Some(6), ..Default::default() }, r#"{"risky_per_h":6}"#),
            (all, r#"{"opening_per_h":0,"risky_per_h":100,"all_per_min":7}"#),
        ] {
            let s = Status { limits: Some(l), ..old.clone() };
            let b = s.to_bytes().unwrap();
            assert!(String::from_utf8_lossy(&b).ends_with(&format!(r#","limits":{want}}}"#)));
            assert_eq!(read(&b), (Ok(s), Ok(())));
        }
        let with = |l: &str| format!(r#"{},"limits":{l}}}"#, &old_text[..old_text.len() - 1]);
        // A member this build does not know is skipped, as everywhere in a status.
        let (s, schema) = read(with(r#"{"all_per_min":500,"later":"x"}"#).as_bytes());
        assert_eq!(s.unwrap().limits, Some(StatusLimits { all_per_min: Some(500), ..Default::default() }));
        schema.unwrap();
        for bad in ["[]", "3", r#""none""#, r#"{"opening_per_h":"3"}"#, r#"{"risky_per_h":-1}"#, r#"{"all_per_min":true}"#] {
            let (s, schema) = read(with(bad).as_bytes());
            assert!(s.is_err() && schema.is_err(), "{bad}");
        }
    }

    #[test]
    fn status_reasons_are_optional_top_level_words() {
        let s = status();
        let plain = String::from_utf8(s.to_bytes().unwrap()).unwrap();
        assert!(!plain.contains("ble_why") && !plain.contains("sched_off"));
        for (w, word) in BleWhy::ALL.into_iter().zip(["telemetry_off", "no_answer_yet", "repair_required", "paused", "reconnecting"]) {
            let e = Status { ble: BleState::Error, ble_why: Some(w), sched_off: Some(SchedOff::TzUnknown), ..s.clone() };
            let b = e.to_bytes().unwrap();
            let text = String::from_utf8(b.clone()).unwrap();
            assert!(text.contains(r#""ble":"error""#));
            assert!(text.ends_with(&format!(r#","ble_why":"{word}","sched_off":"tz_unknown"}}"#)), "{text}");
            assert_eq!(Status::from_bytes(&b).unwrap(), e);
            crate::schema::check_status(&e.to_obj().unwrap()).unwrap();
            // A later build's word, and `null`, read as nothing said.
            for other in ["\"later_word\"", "null"] {
                let t = text.replace(&format!("\"{word}\""), other).replace("\"tz_unknown\"", other);
                let want = Status { ble_why: None, sched_off: None, ..e.clone() };
                assert_eq!(Status::from_bytes(t.as_bytes()).unwrap(), want);
                crate::schema::check_status(&parse_body(t.as_bytes()).unwrap()).unwrap();
            }
            // Not a string.
            for (k, v) in [("ble_why", word), ("sched_off", "tz_unknown")] {
                let t = text.replace(&format!("\"{k}\":\"{v}\""), &format!("\"{k}\":1"));
                assert!(Status::from_bytes(t.as_bytes()).is_err());
                assert_eq!(crate::schema::check_status(&parse_body(t.as_bytes()).unwrap()).unwrap_err().field, k);
            }
        }
        // Each only with the state it explains.
        let mut bad = Status { ble_why: Some(BleWhy::Paused), ..s.clone() };
        assert!(bad.to_bytes().is_err());
        bad.ble_why = None;
        bad.sched_off = Some(SchedOff::TzUnknown);
        bad.allow.push("schedules".into());
        assert!(bad.to_bytes().is_err());
    }

    #[test]
    fn status_roundtrip() {
        let s = status();
        let b = s.to_bytes().unwrap();
        assert!(!b.windows(4).any(|w| w == b"null"));
        assert_eq!(Status::from_bytes(&b).unwrap(), s);
        let mut s2 = s.clone();
        s2.vehicle.gear = None;
        assert!(s2.to_bytes().is_err()); // gear_age_ms without gear
        s2.vehicle.gear_age_ms = None;
        s2.busy = Some(Busy { id: Ulid::parse(ID).unwrap(), verb: "lock".into() });
        s2.warmup = None;
        let b2 = s2.to_bytes().unwrap();
        assert_eq!(Status::from_bytes(&b2).unwrap(), s2);
        // Explicit nulls from another sender are accepted as absent.
        let with_null = String::from_utf8(b2).unwrap().replace("\"vehicle\":{", "\"vehicle\":{\"gear\":null,");
        assert_eq!(Status::from_bytes(with_null.as_bytes()).unwrap(), s2);
        // S.5 v1.3 (Q111): `held` is sent only while true.
        assert!(!String::from_utf8(b.clone()).unwrap().contains("\"held\""));
        let mut s3 = s.clone();
        s3.warmup.as_mut().unwrap().held = true;
        let b3 = s3.to_bytes().unwrap();
        assert!(String::from_utf8(b3.clone()).unwrap().contains("\"held\":true"));
        assert_eq!(Status::from_bytes(&b3).unwrap(), s3);
        crate::schema::check_status(&s3.to_obj().unwrap()).unwrap();
    }

    #[test]
    fn vehicle_state_roundtrip_and_strict_values() {
        let item = |k, v, age| StateItem::new(k, &v, age).unwrap();
        let mut s = status();
        let without = s.to_bytes().unwrap();
        assert!(!String::from_utf8(without.clone()).unwrap().contains("state\":{"), "no empty object");
        assert!(Status::from_bytes(&without).unwrap().vehicle.state.is_empty());
        s.vehicle.state = vec![
            item("locked", Value::Bool(true), 9000),
            item("set_dc", Value::Int(215), 41_000),
            item("update_state", Value::Str("none".into()), 5_400_000),
        ];
        let b = s.to_bytes().unwrap();
        let text = String::from_utf8(b.clone()).unwrap();
        assert!(
            text.contains(concat!(
                r#""age_ms":4000},"state":{"locked":{"v":true,"age_ms":9000},"set_dc":{"v":215,"age_ms":41000},"#,
                r#""update_state":{"v":"none","age_ms":5400000}}}"#
            )),
            "{text}"
        );
        assert_eq!(Status::from_bytes(&b).unwrap(), s);
        crate::schema::check_status(&s.to_obj().unwrap()).unwrap();

        // Never null, negative, of the wrong type, or a key with no read.
        for (k, v) in [
            ("locked", Value::Null),
            ("locked", Value::Int(1)),
            ("limit_pct", Value::Int(-1)),
            ("limit_pct", Value::Int(MAX_SAFE + 1)),
            ("limit_pct", Value::Bool(true)),
            ("keeper", Value::Str("party".into())),
            ("guest_on", Value::Bool(true)),
            ("keep_acc", Value::Bool(true)),
            ("low_power", Value::Bool(true)),
            ("p2d_on", Value::Bool(true)),
            ("seat_level", Value::Int(1)),
        ] {
            assert_eq!(StateItem::new(k, &v, 0), None, "{k} {v:?}");
        }
        // A reader skips what it does not know and keeps the rest.
        let odd = text.replace(r#""state":{"#, r#""state":{"new_key":{"v":[1],"age_ms":1},"amps":{"v":"x","age_ms":1},"charging":7,"#);
        assert_eq!(Status::from_bytes(odd.as_bytes()).unwrap(), s);
        // An age that is no JSON integer is refused, as `bcs.age_ms`.
        s.vehicle.state[0].age_ms = u64::MAX;
        assert!(s.to_bytes().is_err());
    }

    #[test]
    fn log_entry_and_batch() {
        let e = LogEntry {
            n: 1,
            prev: "0".repeat(64),
            at_ms: 5,
            kind: LogKind::Cmd {
                id: Ulid::parse(ID).unwrap(),
                verb: Some("lock".into()),
                actor: Some("u-3f9a0c1d2e4b".into()),
                seq: 1043,
                status: ResStatus::Done,
                code: "ok".into(),
                cc_slot: None,
            },
        };
        let line = e.to_line().unwrap();
        assert_eq!(
            std::str::from_utf8(&line).unwrap(),
            format!(r#"{{"n":1,"prev":"{}","at_ms":5,"kind":"cmd","id":"{ID}","verb":"lock","actor":"u-3f9a0c1d2e4b","seq":1043,"status":"done","code":"ok"}}"#, "0".repeat(64))
        );
        assert_eq!(LogEntry::from_line(&line).unwrap(), e);
        // A bad_args refusal with no usable verb or actor still has its cmd entry (SPEC-Q28).
        let bare = LogEntry {
            kind: LogKind::Cmd {
                id: Ulid::parse(ID).unwrap(),
                verb: None,
                actor: None,
                seq: 1043,
                status: ResStatus::Refused,
                code: "bad_args".into(),
                cc_slot: None,
            },
            ..e.clone()
        };
        let line = bare.to_line().unwrap();
        assert!(!std::str::from_utf8(&line).unwrap().contains("verb"));
        assert_eq!(LogEntry::from_line(&line).unwrap(), bare);
        let kinds = vec![
            LogKind::Sched { ver: 412, origin: Origin::Pi, items_changed: vec!["bh-1765380000".into()] },
            LogKind::Dropped { count: 3, from_ms: 1, to_ms: 2, reasons: vec![("bad_signature".into(), 3)] },
            LogKind::Kill { what: KillWhat::Cancel, ids: vec![Ulid::parse(ID).unwrap()], more: 0 },
            LogKind::Kill { what: KillWhat::Unpaired, ids: vec![Ulid::parse(ID).unwrap()], more: 3 },
            LogKind::Pair { what: PairWhat::Reset, sm_kid: None, pi_kid: Some("0123456789abcdef".into()) },
            LogKind::Pair { what: PairWhat::Paired, sm_kid: Some("3f9a0c1d2e4b5a69".into()), pi_kid: None },
            LogKind::Rotate { old_kid: "a".repeat(16), new_kid: "b".repeat(16), id: Ulid::parse(ID).unwrap() },
            LogKind::Relock {
                id: Ulid::parse(ID).unwrap(),
                why: RelockWhy::NoDoor,
                status: ResStatus::Done,
                code: "ok".into(),
                attempts: 1,
                dropped: None,
            },
            LogKind::Relock {
                id: Ulid::parse(ID).unwrap(),
                why: RelockWhy::RemoteStart,
                status: ResStatus::Failed,
                code: "internal".into(),
                attempts: 0,
                dropped: Some(RelockDropped::Restart),
            },
            LogKind::CarCode { what: CarCodeWhat::Locked, slot: Some("cc-1a2b3c4d".into()) },
            LogKind::Boot { version: "1.2.3".into() },
        ];
        for k in kinds {
            let e = LogEntry { n: 2, prev: "a".repeat(64), at_ms: 9, kind: k };
            assert_eq!(LogEntry::from_line(&e.to_line().unwrap()).unwrap(), e);
        }
        let batch = LogBatch { car: "c1".into(), first_n: 1, entries: vec![line.clone()] };
        let b = batch.to_bytes().unwrap();
        assert_eq!(LogBatch::from_bytes(&b).unwrap(), batch);
        assert!(LogBatch { car: "c1".into(), first_n: 1, entries: vec![line; 21] }.to_bytes().is_err());
    }

    pub(crate) fn sched() -> Sched {
        let it = |id: &str, ver, origin, body| SchedItem { id: ItemId::parse(id).unwrap(), ver, origin, at_ms: 1_765_389_990_000, body };
        Sched {
            car: "c1".into(),
            vin_h: "9be1c2d3a4f50617".into(),
            pi_kid: "0123456789abcdef".into(),
            n: 231,
            ver: 412,
            pi_ms: 1_765_390_000_000,
            origin: Origin::Car,
            at_ms: 1_765_389_990_000,
            shared: true,
            tz: "Europe/Amsterdam".into(),
            car_read: Some(CarRead { state: CarReadState::Asleep, ok_ms: Some(1_765_386_400_000), unaddressable: 0, truncated: false }),
            items: vec![
                it("ch-1765300000", 410, Origin::Car, ItemBody::Charge {
                    name: Some("Home".into()), days: 62, start: Some(120), end: Some(360), one_time: false, enabled: true,
                    lat: 52_370_216, lon: 4_895_168,
                }),
                it("pc-1765300500", 398, Origin::Sm, ItemBody::Precond {
                    name: None, days: 62, precondition_time: 450, one_time: false, enabled: true, lat: -33_868_820, lon: 151_209_296,
                }),
                it("ld", 12, Origin::Car, ItemBody::LegacyDeparture {
                    enabled: false, minutes: 420, precond: DepartureMode::Off, off_peak: DepartureMode::Off, off_peak_end: 360,
                }),
                it("bh-1765380000", 405, Origin::Pi, ItemBody::BatteryHeat {
                    name: Some("Night".into()), days: 127, start: 1380, max_minutes: Some(60), one_time: false,
                    times: Some([Some(420), None, None, None, None, None, Some(420)]), target_dc: Some(100),
                    start_below_dc: Some(0), enabled: true,
                }),
                it("wu", 412, Origin::Pi, warmup(-50, 50)),
            ],
            pi_invalid: 0,
        }
    }

    fn warmup(low_dc: i32, high_dc: i32) -> ItemBody {
        ItemBody::Warmup {
            on: true,
            mode: WarmupMode::Range,
            low_dc,
            high_dc,
            target_dc: 156,
            how: How::Manual,
            start: 240,
            end: 420,
            days: 127,
        }
    }

    #[test]
    fn sched_roundtrip_and_rules() {
        let s = sched();
        let b = s.to_bytes().unwrap();
        assert_eq!(Sched::from_bytes(&b).unwrap(), s);

        let mut order = s.clone();
        order.items.swap(0, 1);
        assert!(order.to_bytes().is_err());

        let mut newer = s.clone();
        newer.items[0].ver = 413;
        assert!(newer.to_bytes().is_err());

        let mut no_wu = s.clone();
        no_wu.items.pop();
        assert!(no_wu.to_bytes().is_err());

        let off = Sched { shared: false, car_read: None, items: vec![], ..s.clone() };
        assert!(off.to_bytes().is_ok());
        let off_items = Sched { shared: false, car_read: None, ..s.clone() };
        assert!(off_items.to_bytes().is_err());

        // pi_invalid (v1.3, Q108): absent when 0, sent and read back when set,
        // never while not shared.
        assert!(!String::from_utf8(b.clone()).unwrap().contains("pi_invalid"));
        let hidden = Sched { pi_invalid: 2, ..s.clone() };
        let hb = hidden.to_bytes().unwrap();
        assert!(String::from_utf8(hb.clone()).unwrap().contains("\"pi_invalid\":2"));
        assert_eq!(Sched::from_bytes(&hb).unwrap(), hidden);
        let off_hidden = Sched { shared: false, car_read: None, items: vec![], pi_invalid: 1, ..s.clone() };
        assert!(off_hidden.to_bytes().is_err());

        let mut gap = s.clone();
        gap.items[4].body = warmup(-50, -24);
        assert!(gap.to_bytes().is_err());
        gap.items[4].body = warmup(-50, -23);
        assert!(gap.to_bytes().is_ok());

        let mut nm = s.clone();
        nm.items[0].body = ItemBody::Charge { name: Some("a\u{202e}".into()), days: 62, start: Some(1), end: None, one_time: false, enabled: true, lat: 0, lon: 0 };
        assert!(nm.to_bytes().is_err());

        // Too many items.
        let mut many = s.clone();
        many.items.clear();
        for i in 0..64u64 {
            many.items.push(SchedItem { id: ItemId::Charge(i + 1), ver: 1, origin: Origin::Car, at_ms: 0, body: s.items[0].body.clone() });
        }
        many.items.push(s.items[4].clone());
        assert!(many.to_bytes().is_err());
        many.items.remove(0);
        assert!(many.to_bytes().is_ok());
    }

    #[test]
    fn will_roundtrip() {
        let w = Will { car: "c1".into(), conn: b64url_encode(&[9; 12]) };
        let b = w.to_bytes().unwrap();
        assert_eq!(Will::from_bytes(&b).unwrap(), w);
        assert!(Will { car: "c1".into(), conn: "short".into() }.to_bytes().is_err());
    }
}
