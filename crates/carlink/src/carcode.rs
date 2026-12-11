//! B.5 car codes: the Pi-held second factor. RFC 6238 TOTP (HMAC-SHA1, 6
//! digits, 30 s step, ±1 step), single use per slot and step, and the
//! per-slot lockout. Pure: time is passed in, randomness is passed in, and
//! persistence is done by [`crate::state`].

use std::collections::BTreeMap;

use zeroize::Zeroizing;

use crate::encoding::{self, b64url_decode, b64url_encode};
use crate::json::{Obj, Value};
use crate::keys::hmac_sha1;

pub const STEP_S: u64 = 30;
pub const DIGITS: usize = 6;
/// B.5: at most 16 slots.
pub const MAX_SLOTS: usize = 16;
/// B.5: 5 failures per slot in 15 min lock that slot for 15 min.
pub const FAIL_LIMIT: usize = 5;
pub const FAIL_WINDOW_MS: u64 = 15 * 60_000;
pub const LOCK_MS: u64 = 15 * 60_000;
/// B.5: a 160-bit secret.
pub const SECRET_LEN: usize = 20;
/// The local label (never sent anywhere). Not a spec value: the Pi UI's own limit.
pub const LABEL_MAX: usize = 32;

/// The TOTP step of a Pi time.
pub fn step_of(now_ms: u64) -> u64 {
    now_ms / 1000 / STEP_S
}

/// RFC 4226 HOTP over the step counter, 6 digits with leading zeros.
pub fn totp(secret: &[u8], step: u64) -> String {
    let mac = hmac_sha1(secret, &step.to_be_bytes());
    let off = usize::from(mac[19] & 0x0f);
    let bin = (u32::from(mac[off] & 0x7f) << 24)
        | (u32::from(mac[off + 1]) << 16)
        | (u32::from(mac[off + 2]) << 8)
        | u32::from(mac[off + 3]);
    format!("{:06}", bin % 1_000_000)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The steps a code may match at `now_ms`: the current one and ±1.
fn candidate_steps(now_ms: u64) -> impl Iterator<Item = u64> {
    let s = step_of(now_ms);
    [s.checked_sub(1), Some(s), s.checked_add(1)].into_iter().flatten()
}

/// One person's slot.
#[derive(Clone, PartialEq, Eq)]
pub struct Slot {
    /// `cc-<8 hex>`.
    pub id: String,
    secret: Zeroizing<[u8; SECRET_LEN]>,
    /// Local only.
    pub label: String,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Slot({})", self.id)
    }
}

impl Slot {
    /// A slot from stored parts (and for the vectors). `id` must match `^cc-[0-9a-f]{8}$`.
    pub fn new(id: &str, secret: [u8; SECRET_LEN], label: &str) -> Option<Slot> {
        encoding::is_cc_slot(id).then(|| Slot { id: id.to_string(), secret: Zeroizing::new(secret), label: label.to_string() })
    }

    pub fn secret(&self) -> &[u8; SECRET_LEN] {
        &self.secret
    }

    /// RFC 4648 base32 of the secret, no padding (shown once at enrolment).
    pub fn secret_base32(&self) -> Zeroizing<String> {
        Zeroizing::new(data_encoding::BASE32_NOPAD.encode(&self.secret[..]))
    }

    /// The `otpauth://totp/…` URI for the QR code (shown once).
    pub fn otpauth_uri(&self) -> Zeroizing<String> {
        Zeroizing::new(format!(
            "otpauth://totp/Sentry%20USB:{}?secret={}&issuer=Sentry%20USB&algorithm=SHA1&digits=6&period=30",
            self.id,
            self.secret_base32().as_str()
        ))
    }
}

/// Per-slot runtime state (persisted with the rest of the Pi's state).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotUse {
    /// The last step accepted for this slot (B.5 "accepted once per slot").
    pub last_step: Option<u64>,
    /// Failure times in the sliding window.
    pub fails: Vec<u64>,
    pub locked_until: Option<u64>,
}

impl SlotUse {
    /// The clock-step clamp (B.5 rule 4, I.4): a failure stamped more than its
    /// 15-min window after `now` is re-stamped to `now`, and a lock ending after
    /// `now + 15 min` is cut to that. `last_step` never moves back (that would
    /// allow a replay): the slot refuses codes until the clock reaches it again.
    fn clamp(&mut self, now_ms: u64) {
        for t in &mut self.fails {
            if *t > now_ms.saturating_add(FAIL_WINDOW_MS) {
                *t = now_ms;
            }
        }
        if let Some(u) = &mut self.locked_until {
            *u = (*u).min(now_ms.saturating_add(LOCK_MS));
        }
    }

    pub fn is_locked(&self, now_ms: u64) -> bool {
        self.locked_until.is_some_and(|u| u > now_ms)
    }

    pub fn to_obj(&self) -> Obj {
        let mut o = Obj::new();
        if let Some(s) = self.last_step {
            o.push_u64("last_step", s);
        }
        o.push("fails", Value::Arr(self.fails.iter().map(|&t| Value::Int(t as i64)).collect()));
        if let Some(u) = self.locked_until {
            o.push_u64("locked_until", u);
        }
        o
    }

    pub fn from_obj(o: &Obj) -> Option<SlotUse> {
        o.only_keys(&["last_step", "fails", "locked_until"]).ok()?;
        let opt = |k| match o.get_opt(k) {
            None => Some(None),
            Some(v) => v.as_u64().map(Some),
        };
        Some(SlotUse {
            last_step: opt("last_step")?,
            fails: o.get("fails")?.as_arr()?.iter().map(Value::as_u64).collect::<Option<_>>()?,
            locked_until: opt("locked_until")?,
        })
    }
}

/// What a `cc` check answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcOutcome {
    Ok { step: u64 },
    /// `car_code_wrong`.
    Wrong,
    /// `car_code_locked`.
    Locked,
}

impl CcOutcome {
    pub fn code(self) -> Option<&'static str> {
        match self {
            CcOutcome::Ok { .. } => None,
            CcOutcome::Wrong => Some("car_code_wrong"),
            CcOutcome::Locked => Some("car_code_locked"),
        }
    }
}

/// Verify `code` for `slot` at `now_ms`, updating `usage`. Returns the outcome
/// and whether this failure locked the slot (for the `car_code` log entry).
///
/// `slot == None` (an unknown slot) is `car_code_wrong` and is counted nowhere.
// SPEC-Q26: the matched step must be above the slot's last used step; a reused
// or older step is wrong and counts as a failure; a locked slot answers locked
// without checking the code; failures are a sliding 15 min window.
// SPEC-Q38: a success does not clear earlier failures.
pub fn verify(slot: Option<&Slot>, usage: &mut SlotUse, code: &str, now_ms: u64) -> (CcOutcome, bool) {
    let Some(slot) = slot else { return (CcOutcome::Wrong, false) };
    usage.clamp(now_ms);
    if usage.is_locked(now_ms) {
        return (CcOutcome::Locked, false);
    }
    // Every candidate is computed and compared in constant time with no early
    // exit; the greatest matching step above `last_step` wins (B.5).
    let well_formed = encoding::is_cc_code(code);
    let mut hit = None;
    for s in candidate_steps(now_ms) {
        let matches = ct_eq(totp(slot.secret(), s).as_bytes(), code.as_bytes());
        if matches && well_formed && usage.last_step.is_none_or(|l| s > l) {
            hit = Some(s);
        }
    }
    match hit {
        Some(step) => {
            usage.last_step = Some(step);
            (CcOutcome::Ok { step }, false)
        }
        None => {
            // A failure exactly 15 min old no longer counts.
            usage.fails.retain(|&t| t.saturating_add(FAIL_WINDOW_MS) > now_ms);
            usage.fails.push(now_ms);
            let newly = usage.fails.len() >= FAIL_LIMIT;
            if newly {
                usage.locked_until = Some(now_ms.saturating_add(LOCK_MS));
                usage.fails.clear();
            }
            (CcOutcome::Wrong, newly)
        }
    }
}

/// The D.2 `cc` presence rule (B.5): what to do about `cc` once the tier is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcRule {
    /// `cc` on a tier below 2: `bad_args`.
    BadArgs,
    /// Tier 2 with `cc`: verified, whatever the Pi's switch says.
    Verify,
    /// Tier 2 without `cc` while the Pi's switch is on: `car_code_needed`.
    Needed,
    /// No car code checked.
    None,
}

impl CcRule {
    pub fn word(self) -> &'static str {
        match self {
            CcRule::BadArgs => "bad_args",
            CcRule::Verify => "verify",
            CcRule::Needed => "car_code_needed",
            CcRule::None => "none",
        }
    }
}

pub fn cc_rule(tier: u8, cc_present: bool, switch_on: bool) -> CcRule {
    match (tier >= 2, cc_present, switch_on) {
        (false, true, _) => CcRule::BadArgs,
        (false, false, _) => CcRule::None,
        (true, true, _) => CcRule::Verify,
        (true, false, true) => CcRule::Needed,
        (true, false, false) => CcRule::None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CarCodeError {
    #[error("at most 16 car-code slots")]
    TooManySlots,
    #[error("no such slot")]
    NoSuchSlot,
    #[error("Turn off Require a car code first")]
    LastSlotWhileRequired,
    #[error("Add a person first")]
    SwitchNeedsSlot,
    #[error("the code does not match; try the current code")]
    EnrolCodeWrong,
    #[error("label: {0}")]
    Label(&'static str),
    #[error("car-code store is damaged")]
    Corrupt,
}

/// A slot being enrolled: shown once, saved only when the person types the code.
pub struct Pending {
    slot: Slot,
}

impl Pending {
    pub fn slot(&self) -> &Slot {
        &self.slot
    }
}

/// The Pi's car-code store (`carcodes.json`): the switch and the slots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CarCodes {
    /// "Require a car code for risky commands" (default off; local UI only).
    pub required: bool,
    slots: Vec<Slot>,
}

impl CarCodes {
    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    pub fn slot(&self, id: &str) -> Option<&Slot> {
        self.slots.iter().find(|s| s.id == id)
    }

    /// Start enrolment: `rand_id` names the slot, `secret` is 160 random bits.
    pub fn begin_enrol(&self, label: &str, rand_id: [u8; 4], secret: [u8; SECRET_LEN]) -> Result<Pending, CarCodeError> {
        if self.slots.len() >= MAX_SLOTS {
            return Err(CarCodeError::TooManySlots);
        }
        let label = encoding::check_name(label, LABEL_MAX).map_err(|_| CarCodeError::Label("1 to 32 characters, no control characters"))?;
        let id = format!("cc-{}", encoding::hex_lower(&rand_id));
        if self.slot(&id).is_some() {
            // A 32-bit collision: the caller draws again.
            return Err(CarCodeError::TooManySlots);
        }
        Ok(Pending { slot: Slot { id, secret: Zeroizing::new(secret), label } })
    }

    /// Finish enrolment with the code the person typed. Returns the slot's
    /// fresh usage (its `last_step` is the step just used, so that code cannot
    /// be used again).
    pub fn finish_enrol(&mut self, p: Pending, code: &str, now_ms: u64) -> Result<SlotUse, CarCodeError> {
        if self.slots.len() >= MAX_SLOTS {
            return Err(CarCodeError::TooManySlots);
        }
        let mut usage = SlotUse::default();
        match verify(Some(&p.slot), &mut usage, code, now_ms).0 {
            CcOutcome::Ok { step } => {
                self.slots.push(p.slot);
                Ok(SlotUse { last_step: Some(step), ..SlotUse::default() })
            }
            _ => Err(CarCodeError::EnrolCodeWrong),
        }
    }

    /// B.5: removing the last slot while the switch is on is refused.
    pub fn remove(&mut self, id: &str) -> Result<(), CarCodeError> {
        let i = self.slots.iter().position(|s| s.id == id).ok_or(CarCodeError::NoSuchSlot)?;
        if self.required && self.slots.len() == 1 {
            return Err(CarCodeError::LastSlotWhileRequired);
        }
        self.slots.remove(i);
        Ok(())
    }

    /// B.5: turning the switch on needs at least one slot.
    pub fn set_required(&mut self, on: bool) -> Result<(), CarCodeError> {
        if on && self.slots.is_empty() {
            return Err(CarCodeError::SwitchNeedsSlot);
        }
        self.required = on;
        Ok(())
    }

    pub fn to_bytes(&self) -> Zeroizing<Vec<u8>> {
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_bool("required", self.required);
        let slots = self
            .slots
            .iter()
            .map(|s| {
                Value::Obj(
                    Obj::new()
                        .with("id", Value::Str(s.id.clone()))
                        .with("secret", Value::Str(b64url_encode(&s.secret[..])))
                        .with("label", Value::Str(s.label.clone())),
                )
            })
            .collect();
        o.push("slots", Value::Arr(slots));
        Zeroizing::new(o.to_bytes())
    }

    pub fn from_obj(o: &Obj) -> Result<CarCodes, CarCodeError> {
        let bad = CarCodeError::Corrupt;
        o.only_keys(&["v", "required", "slots"]).map_err(|_| bad.clone())?;
        if o.get("v") != Some(&Value::Int(1)) {
            return Err(bad);
        }
        let required = o.get("required").and_then(Value::as_bool).ok_or(bad.clone())?;
        let mut slots = Vec::new();
        let mut seen = BTreeMap::new();
        for v in o.get("slots").and_then(Value::as_arr).ok_or(bad.clone())? {
            let s = v.as_obj().ok_or(bad.clone())?;
            s.only_keys(&["id", "secret", "label"]).map_err(|_| bad.clone())?;
            let id = s.get("id").and_then(Value::as_str).filter(|i| encoding::is_cc_slot(i)).ok_or(bad.clone())?;
            let raw = Zeroizing::new(b64url_decode(s.get("secret").and_then(Value::as_str).ok_or(bad.clone())?).map_err(|_| bad.clone())?);
            let secret: [u8; SECRET_LEN] = raw.as_slice().try_into().map_err(|_| bad.clone())?;
            let label = s.get("label").and_then(Value::as_str).ok_or(bad.clone())?;
            if seen.insert(id.to_string(), ()).is_some() {
                return Err(bad);
            }
            slots.push(Slot { id: id.to_string(), secret: Zeroizing::new(secret), label: label.to_string() });
        }
        if slots.len() > MAX_SLOTS || (required && slots.is_empty()) {
            return Err(bad);
        }
        Ok(CarCodes { required, slots })
    }

    #[cfg(test)]
    fn insert_for_test(&mut self, id: &str, secret: [u8; SECRET_LEN]) {
        self.slots.push(Slot::new(id, secret, "test").unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238 appendix B, SHA-1 (8-digit values; the 6-digit code is the low 6).
    #[test]
    fn rfc6238_sha1() {
        let secret = b"12345678901234567890";
        for (t, want8) in [
            (59u64, "94287082"),
            (1_111_111_109, "07081804"),
            (1_111_111_111, "14050471"),
            (1_234_567_890, "89005924"),
            (2_000_000_000, "69279037"),
            (20_000_000_000, "65353130"),
        ] {
            assert_eq!(totp(secret, t / 30), want8[2..], "t={t}");
        }
    }

    fn slot() -> Slot {
        Slot { id: "cc-1a2b3c4d".into(), secret: Zeroizing::new(*b"12345678901234567890"), label: "x".into() }
    }

    #[test]
    fn single_use_and_window() {
        let s = slot();
        let now = 1_111_111_111_000;
        let st = step_of(now);
        let mut u = SlotUse::default();
        assert_eq!(verify(Some(&s), &mut u, &totp(s.secret(), st), now).0, CcOutcome::Ok { step: st });
        // The same code again: the step is used.
        assert_eq!(verify(Some(&s), &mut u, &totp(s.secret(), st), now).0, CcOutcome::Wrong);
        // The previous step is older than the last used one.
        assert_eq!(verify(Some(&s), &mut u, &totp(s.secret(), st - 1), now).0, CcOutcome::Wrong);
        // The next step is within ±1 and newer.
        assert_eq!(verify(Some(&s), &mut u, &totp(s.secret(), st + 1), now).0, CcOutcome::Ok { step: st + 1 });
        // Two steps ahead is outside the window.
        let mut u = SlotUse::default();
        assert_eq!(verify(Some(&s), &mut u, &totp(s.secret(), st + 2), now).0, CcOutcome::Wrong);
        assert_eq!(u.fails, vec![now]);
        // Unknown slot: wrong, counted nowhere.
        let mut u = SlotUse::default();
        assert_eq!(verify(None, &mut u, "000000", now), (CcOutcome::Wrong, false));
        assert_eq!(u, SlotUse::default());
        // A malformed code is a failure, not a panic.
        assert_eq!(verify(Some(&s), &mut u, "12345", now).0, CcOutcome::Wrong);
    }

    #[test]
    fn lockout() {
        let s = slot();
        let mut now = 2_000_000_000_000;
        let mut u = SlotUse::default();
        for i in 0..4 {
            assert_eq!(verify(Some(&s), &mut u, "000000", now + i * 1000), (CcOutcome::Wrong, false));
        }
        now += 4000;
        assert_eq!(verify(Some(&s), &mut u, "000000", now), (CcOutcome::Wrong, true));
        // Locked: even the right code is refused, without being checked.
        let good = totp(s.secret(), step_of(now + 60_000));
        assert_eq!(verify(Some(&s), &mut u, &good, now + 60_000), (CcOutcome::Locked, false));
        assert_eq!(u.last_step, None);
        // 15 min after the fifth failure the slot works again.
        let later = now + LOCK_MS;
        let good = totp(s.secret(), step_of(later));
        assert_eq!(verify(Some(&s), &mut u, &good, later).0, CcOutcome::Ok { step: step_of(later) });
        // Failures older than 15 min fall out of the window.
        let mut u = SlotUse::default();
        for i in 0..4 {
            verify(Some(&s), &mut u, "000000", now + i);
        }
        assert_eq!(verify(Some(&s), &mut u, "000000", now + FAIL_WINDOW_MS + 10), (CcOutcome::Wrong, false));
    }

    /// SPEC-Q41: a lock and failures stamped by a clock far ahead last one lock
    /// or window from the step back, not until the clock catches up.
    #[test]
    fn clock_step_back_lock_is_bounded() {
        let s = slot();
        let future = 2_000_000_000_000;
        let mut u = SlotUse::default();
        for i in 0..5 {
            verify(Some(&s), &mut u, "000000", future + i);
        }
        assert!(u.is_locked(future + 10));
        let now = 1_765_390_000_000;
        let good = totp(s.secret(), step_of(now));
        assert_eq!(verify(Some(&s), &mut u, &good, now), (CcOutcome::Locked, false));
        let later = now + LOCK_MS;
        let good = totp(s.secret(), step_of(later));
        assert_eq!(verify(Some(&s), &mut u, &good, later).0, CcOutcome::Ok { step: step_of(later) });
    }

    #[test]
    fn store_rules() {
        let mut cc = CarCodes::default();
        assert_eq!(cc.set_required(true), Err(CarCodeError::SwitchNeedsSlot));
        let p = cc.begin_enrol("Anna", [0x1a, 0x2b, 0x3c, 0x4d], *b"12345678901234567890").unwrap();
        assert_eq!(p.slot().id, "cc-1a2b3c4d");
        assert_eq!(
            p.slot().otpauth_uri().as_str(),
            "otpauth://totp/Sentry%20USB:cc-1a2b3c4d?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Sentry%20USB&algorithm=SHA1&digits=6&period=30"
        );
        let now = 59_000;
        let use_ = cc.finish_enrol(p, "287082", now).unwrap();
        assert_eq!(use_.last_step, Some(1));
        cc.set_required(true).unwrap();
        assert_eq!(cc.remove("cc-1a2b3c4d"), Err(CarCodeError::LastSlotWhileRequired));
        let back = CarCodes::from_obj(&crate::json::parse_object(&cc.to_bytes(), &crate::json::ParseOptions::PAYLOAD).unwrap()).unwrap();
        assert_eq!(back, cc);
        cc.set_required(false).unwrap();
        cc.remove("cc-1a2b3c4d").unwrap();
        assert!(cc.slots().is_empty());
        let p = cc.begin_enrol("B", [0; 4], [7; 20]).unwrap();
        let st = step_of(now);
        let valid: Vec<String> = (st - 1..=st + 1).map(|x| totp(&[7; 20], x)).collect();
        let wrong = ["000000", "111111", "222222", "333333"].into_iter().find(|c| !valid.iter().any(|v| v == c)).unwrap();
        assert_eq!(cc.finish_enrol(p, wrong, now).err(), Some(CarCodeError::EnrolCodeWrong));
        for i in 0..MAX_SLOTS as u8 {
            cc.insert_for_test(&format!("cc-000000{i:02x}"), [i; 20]);
        }
        assert!(matches!(cc.begin_enrol("C", [9; 4], [1; 20]), Err(CarCodeError::TooManySlots)));
        assert!(matches!(cc.begin_enrol("\u{7}", [9; 4], [1; 20]), Err(CarCodeError::TooManySlots | CarCodeError::Label(_))));
    }
}
