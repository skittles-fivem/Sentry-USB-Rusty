//! B.1a canonical encodings: base64url, hex, ULID, car slug, schedule item ids,
//! `actor` / `idem` shapes, deci-°C conversions and the name rules.
//!
//! Every function here is pure and total: bad input is an `Err` or `false`,
//! never a panic.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EncodingError {
    #[error("not canonical base64url (RFC 4648 §5, no padding)")]
    Base64,
    #[error("not lowercase hex of the expected length")]
    Hex,
    #[error("not an upper-case Crockford ULID")]
    Ulid,
    #[error("not a schedule item id")]
    ItemId,
    #[error("not a sched_id decimal")]
    SchedId,
    #[error("not a car slug")]
    CarSlug,
    #[error("not a VIN (17 ASCII letters and digits)")]
    Vin,
    #[error("not an Idempotency-Key (16..=64 of [A-Za-z0-9_-])")]
    IdempotencyKey,
    #[error("name is empty or too long")]
    NameLength,
    #[error("name contains a control, format or separator character")]
    NameChar,
    #[error("name is all whitespace")]
    NameBlank,
}

// ---------------------------------------------------------------- base64url

/// RFC 4648 §5 base64url without padding.
pub fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Strict decode: refuses `=`, whitespace, characters outside the alphabet and
/// non-zero trailing bits (the `base64` crate's default strict config).
pub fn b64url_decode(s: &str) -> Result<Vec<u8>, EncodingError> {
    URL_SAFE_NO_PAD.decode(s.as_bytes()).map_err(|_| EncodingError::Base64)
}

// ---------------------------------------------------------------- hex

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Lowercase hex.
pub fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[usize::from(b >> 4)] as char);
        s.push(HEX[usize::from(b & 0x0f)] as char);
    }
    s
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// Decode exactly `len` bytes of lowercase hex. Upper case is refused (B.1a).
pub fn parse_hex_lower(s: &str, len: usize) -> Result<Vec<u8>, EncodingError> {
    let b = s.as_bytes();
    if b.len() != len * 2 {
        return Err(EncodingError::Hex);
    }
    b.as_chunks::<2>()
        .0
        .iter()
        .map(|&[hi, lo]| match (hex_val(hi), hex_val(lo)) {
            (Some(h), Some(l)) => Ok((h << 4) | l),
            _ => Err(EncodingError::Hex),
        })
        .collect()
}

/// Strict hex of any length (B.1a): an even number of `0-9a-f` characters.
pub fn hex_decode(s: &str) -> Result<Vec<u8>, EncodingError> {
    if !s.len().is_multiple_of(2) {
        return Err(EncodingError::Hex);
    }
    parse_hex_lower(s, s.len() / 2)
}

/// `^[0-9a-f]{n}$`
pub fn is_hex_lower(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|c| hex_val(c).is_some())
}

// ---------------------------------------------------------------- ULID

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

fn is_crockford_upper(c: u8) -> bool {
    CROCKFORD.contains(&c)
}

/// A ULID in its canonical text form: 26 upper-case Crockford base32
/// characters, compared byte for byte.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ulid([u8; 26]);

impl Ulid {
    /// `^[0-9A-HJKMNP-TV-Z]{26}$`. Lower case is refused (B.1a).
    // SPEC-Q33: the first character is not range-checked (values above 2^128 pass).
    pub fn parse(s: &str) -> Result<Self, EncodingError> {
        let b = s.as_bytes();
        if b.len() != 26 || !b.iter().all(|&c| is_crockford_upper(c)) {
            return Err(EncodingError::Ulid);
        }
        let mut out = [0u8; 26];
        out.copy_from_slice(b);
        Ok(Ulid(out))
    }

    /// Standard ULID layout: 48-bit millisecond time, then 80 random bits.
    pub fn new(now_ms: u64, rand: [u8; 10]) -> Self {
        let mut v: u128 = u128::from(now_ms & 0xFFFF_FFFF_FFFF) << 80;
        for (i, b) in rand.iter().enumerate() {
            v |= u128::from(*b) << (72 - 8 * i);
        }
        let mut out = [0u8; 26];
        for (i, slot) in out.iter_mut().enumerate() {
            let shift = 5 * (25 - i);
            *slot = CROCKFORD[((v >> shift) & 0x1f) as usize];
        }
        Ulid(out)
    }

    pub fn as_str(&self) -> &str {
        // Only ASCII from CROCKFORD is ever stored.
        std::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl std::fmt::Debug for Ulid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Ulid({})", self.as_str())
    }
}

impl std::fmt::Display for Ulid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------- small shapes

/// `^[1-9][0-9]{0,max_tail}$` on bytes.
fn is_decimal_no_lead(b: &[u8], max_len: usize) -> bool {
    !b.is_empty() && b.len() <= max_len && b[0] != b'0' && b.iter().all(u8::is_ascii_digit)
}

/// Car slug: `^c[1-9][0-9]{0,9}$`.
pub fn is_car_slug(s: &str) -> bool {
    match s.as_bytes().split_first() {
        Some((b'c', rest)) => is_decimal_no_lead(rest, 10),
        _ => false,
    }
}

/// The car slug of an SM car id: `c` + the decimal id; `None` for 0 or more
/// than 10 digits.
pub fn car_slug(car_id: u64) -> Option<String> {
    (1..=9_999_999_999).contains(&car_id).then(|| format!("c{car_id}"))
}

/// The car slug in a carlink broker login name (B.1a, B.2):
/// `^carlink-(c[1-9][0-9]{0,9})-[0-9a-f]{8}$`. `None` for any other text.
pub fn login_car(name: &str) -> Option<&str> {
    let (car, hex) = name.strip_prefix("carlink-")?.rsplit_once('-')?;
    (is_car_slug(car) && is_hex_lower(hex, 8)).then_some(car)
}

/// A pasted TLS pin (B.2, I.2): the SHA-256 of the leaf's DER
/// SubjectPublicKeyInfo as 64 hex characters, after removing `:` and ASCII
/// whitespace; either case. Anything else (another length, base64) is refused.
pub fn parse_spki_pin(text: &str) -> Option<[u8; 32]> {
    let hex: String = text
        .chars()
        .filter(|c| *c != ':' && !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    parse_hex_lower(&hex, 32).ok()?.try_into().ok()
}

/// `actor` on the wire: `^(u-[0-9a-f]{12}|sched-[1-9][0-9]{0,19}|sys)$`.
pub fn is_actor(s: &str) -> bool {
    if s == "sys" {
        return true;
    }
    if let Some(rest) = s.strip_prefix("u-") {
        return is_hex_lower(rest, 12);
    }
    if let Some(rest) = s.strip_prefix("sched-") {
        return is_decimal_no_lead(rest.as_bytes(), 20);
    }
    false
}

/// `idem` on the wire: `^[0-9a-f]{32}$`.
pub fn is_idem(s: &str) -> bool {
    is_hex_lower(s, 32)
}

/// Car-code slot id: `^cc-[0-9a-f]{8}$`.
pub fn is_cc_slot(s: &str) -> bool {
    s.strip_prefix("cc-").is_some_and(|r| is_hex_lower(r, 8))
}

/// Car code: `^[0-9]{6}$`.
pub fn is_cc_code(s: &str) -> bool {
    s.len() == 6 && s.bytes().all(|c| c.is_ascii_digit())
}

/// HTTP `Idempotency-Key` (D.5): 16..=64 of `[A-Za-z0-9_-]`.
pub fn is_idempotency_key(s: &str) -> bool {
    (16..=64).contains(&s.len())
        && s
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// E.3 `sched_id`: `^(0|[1-9][0-9]{0,19})$` and ≤ u64::MAX. A string on the
/// wire because car ids can exceed 2^53. `"0"` ("new") only where `zero_ok`.
pub fn sched_id(s: &str, zero_ok: bool) -> Result<u64, EncodingError> {
    if s == "0" {
        return if zero_ok { Ok(0) } else { Err(EncodingError::SchedId) };
    }
    if !is_decimal_no_lead(s.as_bytes(), 20) {
        return Err(EncodingError::SchedId);
    }
    s.parse::<u64>().map_err(|_| EncodingError::SchedId)
}

/// [`sched_id`] with `"0"` allowed.
pub fn parse_sched_id(s: &str) -> Result<u64, EncodingError> {
    sched_id(s, true)
}

// ---------------------------------------------------------------- item ids

/// A schedule item id (B.1a, S.2). The variant order is the S.2 list order:
/// `ch-`, `pc-`, `lc`, `ld`, `bh-`, `wu` (ids numerically within a kind).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemId {
    /// `ch-<car id>`
    Charge(u64),
    /// `pc-<car id>`
    Precond(u64),
    /// `lc`
    LegacyCharge,
    /// `ld`
    LegacyDeparture,
    /// `bh-<u64>`: a battery-heat item on the Pi (v1.2, Q2: decimal, sorts numerically).
    BatteryHeat(u64),
    /// `wu`
    Warmup,
}

impl ItemId {
    /// `^(ch|pc|bh)-[1-9][0-9]{0,19}$|^(lc|ld|wu)$`, the decimal ≤ u64::MAX.
    pub fn parse(s: &str) -> Result<Self, EncodingError> {
        match s {
            "lc" => return Ok(ItemId::LegacyCharge),
            "ld" => return Ok(ItemId::LegacyDeparture),
            "wu" => return Ok(ItemId::Warmup),
            _ => {}
        }
        let car_id = |rest: &str| -> Result<u64, EncodingError> {
            if !is_decimal_no_lead(rest.as_bytes(), 20) {
                return Err(EncodingError::ItemId);
            }
            rest.parse::<u64>().map_err(|_| EncodingError::ItemId)
        };
        if let Some(rest) = s.strip_prefix("ch-") {
            return car_id(rest).map(ItemId::Charge);
        }
        if let Some(rest) = s.strip_prefix("pc-") {
            return car_id(rest).map(ItemId::Precond);
        }
        if let Some(rest) = s.strip_prefix("bh-") {
            return car_id(rest).map(ItemId::BatteryHeat);
        }
        Err(EncodingError::ItemId)
    }

    /// The S.2 item `type` this id belongs to.
    pub fn item_type(self) -> &'static str {
        match self {
            ItemId::Charge(_) => "charge",
            ItemId::Precond(_) => "precond",
            ItemId::LegacyCharge => "legacy_charge",
            ItemId::LegacyDeparture => "legacy_departure",
            ItemId::BatteryHeat(_) => "battery_heat",
            ItemId::Warmup => "warmup",
        }
    }

    /// Stored only on the Pi (no BLE): `bh-` and `wu`.
    pub fn pi_only(self) -> bool {
        matches!(self, ItemId::BatteryHeat(_) | ItemId::Warmup)
    }
}

impl std::fmt::Display for ItemId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ItemId::Charge(n) => write!(f, "ch-{n}"),
            ItemId::Precond(n) => write!(f, "pc-{n}"),
            ItemId::BatteryHeat(n) => write!(f, "bh-{n}"),
            ItemId::LegacyCharge => f.write_str("lc"),
            ItemId::LegacyDeparture => f.write_str("ld"),
            ItemId::Warmup => f.write_str("wu"),
        }
    }
}

// ---------------------------------------------------------------- VIN

/// B.1a VIN form: trimmed, upper case, 17 ASCII letters and digits.
pub fn canonical_vin(vin: &str) -> Result<String, EncodingError> {
    let v = vin.trim_matches(|c: char| c.is_ascii_whitespace()).to_ascii_uppercase();
    if v.len() != 17 || !v.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return Err(EncodingError::Vin);
    }
    Ok(v)
}

// ---------------------------------------------------------------- temperatures

/// `round_half_away(n / d)` in exact integer arithmetic (`d > 0`).
fn div_round_half_away(n: i64, d: i64) -> i64 {
    let q = n / d;
    let r = n % d;
    if 2 * r.abs() >= d {
        if n < 0 { q - 1 } else { q + 1 }
    } else {
        q
    }
}

/// Whole °F from deci-°C: `round_half_away(dc × 9 / 50 + 32)` (B.1a).
pub fn f_from_dc(dc: i32) -> i32 {
    // dc*9/50 + 32 == (dc*9 + 1600) / 50
    div_round_half_away(i64::from(dc) * 9 + 1600, 50) as i32
}

/// Deci-°C from whole °F: `round_half_away((°F − 32) × 50 / 9)` (B.1a).
pub fn dc_from_f(f: i32) -> i32 {
    div_round_half_away((i64::from(f) - 32) * 50, 9) as i32
}

// ---------------------------------------------------------------- names

/// Unicode general category Cf (format characters, bidi controls included),
/// Unicode 16.0, as a fixed list so both sides refuse exactly the same names
/// whatever Unicode version a library ships (B.1a "Names").
pub fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB
        | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001
        | 0xE0020..=0xE007F)
}

/// A character no name may hold: Cc, Cf, U+2028, U+2029.
fn refused_char(c: char) -> bool {
    c.is_control() || is_format_char(c) || matches!(c, '\u{2028}' | '\u{2029}')
}

/// The name rule of `set-vehicle-name` and schedule names (B.1a "Names"):
/// 1..=`max_scalars` Unicode scalar values counted as received (never
/// normalised; SM sends NFC), no Cc, Cf, U+2028 or U+2029, not all White_Space.
/// Leading and trailing spaces are allowed. Returns the name unchanged.
pub fn check_name(s: &str, max_scalars: usize) -> Result<String, EncodingError> {
    let count = s.chars().count();
    if count == 0 || count > max_scalars {
        return Err(EncodingError::NameLength);
    }
    if s.chars().any(refused_char) {
        return Err(EncodingError::NameChar);
    }
    if s.chars().all(char::is_whitespace) {
        return Err(EncodingError::NameBlank);
    }
    Ok(s.to_string())
}

/// S.2 "Car field values": the name the Pi publishes for a name read from the
/// car. Every Cc, Cf, U+2028 and U+2029 is removed, then the rest is cut to
/// `max_scalars`; `None` (no `name` key) when nothing or only White_Space is
/// left. The result always passes [`check_name`].
pub fn sanitise_name(s: &str, max_scalars: usize) -> Option<String> {
    let kept: String = s.chars().filter(|c| !refused_char(*c)).take(max_scalars).collect();
    (!kept.chars().all(char::is_whitespace)).then_some(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64_roundtrip_and_strict() {
        assert_eq!(b64url_encode(b"\xfb\xff"), "-_8");
        assert_eq!(b64url_decode("-_8").unwrap(), b"\xfb\xff");
        assert!(b64url_decode("-_8=").is_err());
        assert!(b64url_decode("-_9").is_err()); // non-zero trailing bits
        assert!(b64url_decode("+/8").is_err());
        assert!(b64url_decode("-_ 8").is_err());
        assert!(b64url_decode("A").is_err());
        assert_eq!(b64url_decode("").unwrap(), b"");
    }

    #[test]
    fn hex() {
        assert_eq!(hex_lower(&[0, 0xab, 0xff]), "00abff");
        assert_eq!(parse_hex_lower("00abff", 3).unwrap(), vec![0, 0xab, 0xff]);
        assert!(parse_hex_lower("00ABff", 3).is_err());
        assert!(parse_hex_lower("00abf", 3).is_err());
    }

    #[test]
    fn ulid() {
        let u = Ulid::parse("01JF3Q8V7Y5K2M9N4P6R8T0W2X").unwrap();
        assert_eq!(u.as_str(), "01JF3Q8V7Y5K2M9N4P6R8T0W2X");
        assert!(Ulid::parse("01jf3q8v7y5k2m9n4p6r8t0w2x").is_err());
        assert!(Ulid::parse("01JF3Q8V7Y5K2M9N4P6R8T0W2I").is_err());
        assert!(Ulid::parse("01JF3Q8V7Y5K2M9N4P6R8T0W2").is_err());
        assert_eq!(Ulid::new(0, [0; 10]).as_str(), "00000000000000000000000000");
        assert_eq!(Ulid::new(u64::MAX, [0xff; 10]).as_str(), "7ZZZZZZZZZZZZZZZZZZZZZZZZZ");
        // Spec example time 1765390000000 → 10 time chars.
        let t = Ulid::new(1_765_390_000_000, [0; 10]);
        assert_eq!(&t.as_str()[10..], "0000000000000000");
        assert!(Ulid::parse(t.as_str()).is_ok());
    }

    #[test]
    fn slugs_and_shapes() {
        assert!(is_car_slug("c1"));
        assert!(is_car_slug("c1234567890"));
        assert!(!is_car_slug("c12345678901"));
        assert!(!is_car_slug("c0"));
        assert!(!is_car_slug("c01"));
        assert!(!is_car_slug("C1"));
        assert!(!is_car_slug("c"));
        assert!(is_actor("u-3f9a0c1d2e4b"));
        assert!(is_actor("sched-1"));
        assert!(is_actor("sys"));
        assert!(!is_actor("u-3F9A0C1D2E4B"));
        assert!(!is_actor("sched-0"));
        assert!(!is_actor("sched-123456789012345678901"));
        assert!(!is_actor("system"));
        assert!(is_idem(&"a".repeat(32)));
        assert!(!is_idem(&"A".repeat(32)));
        assert!(is_cc_slot("cc-1a2b3c4d"));
        assert!(!is_cc_slot("cc-1A2B3C4D"));
        assert!(is_cc_code("012345"));
        assert!(!is_cc_code("12345"));
        assert!(is_idempotency_key("abcdefgh_-ABCD12"));
        assert!(!is_idempotency_key("short"));
    }

    #[test]
    fn sched_ids_and_items() {
        assert_eq!(parse_sched_id("0").unwrap(), 0);
        assert_eq!(parse_sched_id("18446744073709551615").unwrap(), u64::MAX);
        assert!(parse_sched_id("18446744073709551616").is_err());
        assert!(parse_sched_id("01").is_err());
        assert_eq!(parse_sched_id("9007199254740993").unwrap(), 9_007_199_254_740_993);
        for s in ["ch-1765300000", "pc-18446744073709551615", "lc", "ld", "wu", "bh-1765380000"] {
            assert_eq!(ItemId::parse(s).unwrap().to_string(), s);
        }
        for s in ["ch-0", "ch-01", "pc-18446744073709551616", "bh-1a2b3c4d", "bh-0", "xx", "ch-"] {
            assert!(ItemId::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn temperatures() {
        assert_eq!(dc_from_f(-40), -400);
        assert_eq!(dc_from_f(0), -178); // -177.77…
        assert_eq!(dc_from_f(32), 0);
        assert_eq!(f_from_dc(-400), -40);
        assert_eq!(f_from_dc(-178), 0); // -0.04
        assert_eq!(f_from_dc(25), 37); // 36.5 → 37
        assert_eq!(f_from_dc(-25), 28); // 27.5 → 28
        assert_eq!(f_from_dc(-475), -54); // -53.5 → -54
        assert_eq!(f_from_dc(-300), -22);
        assert_eq!(f_from_dc(250), 77);
    }

    #[test]
    fn names() {
        assert_eq!(check_name("Home", 32).unwrap(), "Home");
        // Counted as received, never normalised (v1.2).
        assert_eq!(check_name("e\u{301}", 1), Err(EncodingError::NameLength));
        assert_eq!(check_name(" Home ", 32).unwrap(), " Home ");
        assert_eq!(check_name("   ", 32), Err(EncodingError::NameBlank));
        assert_eq!(check_name("", 32), Err(EncodingError::NameLength));
        assert_eq!(check_name("a\u{202e}b", 32), Err(EncodingError::NameChar));
        assert_eq!(check_name("a\nb", 32), Err(EncodingError::NameChar));
        assert_eq!(check_name("a\u{2028}", 32), Err(EncodingError::NameChar));
        assert_eq!(check_name(&"x".repeat(33), 32), Err(EncodingError::NameLength));
        assert_eq!(sanitise_name("a\u{202e}b\ncd", 3).as_deref(), Some("abc"));
        assert_eq!(sanitise_name(" \u{200b} ", 40), None);
    }
}
