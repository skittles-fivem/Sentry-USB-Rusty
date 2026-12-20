//! The uploads of the Sentry USB's logs (`docs/sentry-usb-logs.md` v1.0,
//! vectors `pi-logs.json`): the signed list of an upload (type `files`), the
//! request body, the answers, and Sentry Mate's rules for its marks.
//!
//! - [`Upload`] / [`Part`]: the payload of section 2, built by the Pi
//!   ([`Upload::to_payload`]) and read back with every rule Sentry Mate checks
//!   ([`read_payload`], [`open`]), so the Pi never sends what is refused.
//! - [`seal`], [`kid_of`], [`body`]: the envelope line (`"sentrymate-cmd/v1/files"`
//!   ‖ 0x00 ‖ payload, Ed25519 by the Pi's key) and the whole body.
//! - [`gzip`] / [`gunzip_exact`]: one gzip member per part.
//! - [`read_answer`]: what an HTTP answer means for the Pi (section 3).
//! - [`sm::Marks`]: Sentry Mate's marks with nothing stored (the rules of
//!   sections 3 to 5), so the Pi can run the vectors' `files_answers` and test
//!   its uploader against the same answers.
//!
//! Pure: no clock, no network, no files.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};

use sha2::Digest as _;

use crate::encoding::{b64url_decode, b64url_encode, hex_lower, is_car_slug, is_hex_lower};
use crate::json::{self, Obj, ParseOptions, Value};
use crate::keys::{PiKey, PublicKey};

/// The contract string of the vectors (`pi-logs.json` `contract`).
pub const CONTRACT: &str = "docs/sentry-usb-logs.md v1.0 2026-12-19";
/// The message type.
pub const TYPE: &str = "files";
/// The envelope line, without its line feed.
pub const MAX_LINE: usize = 65_536;
/// The whole body (also the answer's default `max_body`).
pub const MAX_BODY: u64 = 2 * 1024 * 1024;
/// One part, unpacked.
pub const MAX_PART: u64 = 1024 * 1024;
/// All parts of an upload, unpacked.
pub const MAX_UNPACKED: u64 = 16 * 1024 * 1024;
/// Parts in one upload.
pub const MAX_PARTS: usize = 64;
/// Sentry Mate keeps the marks of this many newest generations of a name.
pub const KEPT_GENS: usize = 32;
/// Names one Pi key may ever use.
pub const MAX_NAMES: usize = 256;

// ---------------------------------------------------------------- names, kinds

/// `^[a-z0-9][a-z0-9._-]{0,63}$`, and no `..`.
pub fn name_ok(name: &str) -> bool {
    let small = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && small(b[0])
        && b.iter().all(|&c| small(c) || matches!(c, b'.' | b'_' | b'-'))
        && !name.contains("..")
}

/// A log that grows, or a small file written whole each time (section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Log,
    State,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Log => "log",
            Kind::State => "state",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "log" => Some(Kind::Log),
            "state" => Some(Kind::State),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------- the payload

/// One part: the bytes `from..to` of one generation of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub name: String,
    pub kind: Kind,
    pub gen_no: u64,
    /// The boot the bytes were written in (32 lowercase hex); `None`: can't tell.
    pub boot: Option<String>,
    pub from: u64,
    pub to: u64,
    /// The Pi no longer has unconfirmed bytes before this part.
    pub lost: bool,
    /// Of the unpacked bytes.
    pub sha256: String,
    /// The length of its gzip stream in the body.
    pub packed: u64,
}

/// The signed list (section 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    pub car: String,
    pub sm_kid: String,
    pub n: u64,
    pub at_ms: u64,
    pub synced: bool,
    pub boot: String,
    pub tz_min: i64,
    pub more: bool,
    pub files: Vec<Part>,
}

fn int(v: u64) -> Value {
    Value::Int(i64::try_from(v).unwrap_or(i64::MAX))
}

impl Part {
    fn to_obj(&self) -> Obj {
        let mut o = Obj::new();
        o.push("boot", self.boot.as_ref().map_or(Value::Null, |b| Value::Str(b.clone())));
        o.push("from", int(self.from));
        o.push("gen", int(self.gen_no));
        o.push_str("kind", self.kind.as_str());
        if self.lost {
            o.push_bool("lost", true);
        }
        o.push_str("name", &self.name);
        o.push("packed", int(self.packed));
        o.push_str("sha256", &self.sha256);
        o.push("to", int(self.to));
        o
    }

    /// The part as `files_open` shows it (`lost` always there).
    pub fn to_view(&self) -> Obj {
        let mut o = self.to_obj();
        o.push_bool("lost", self.lost);
        o
    }
}

impl Upload {
    /// The payload bytes (keys in a fixed order, `lost` only when true).
    pub fn to_payload(&self) -> Vec<u8> {
        let mut o = Obj::new();
        o.push("at_ms", int(self.at_ms));
        o.push_str("boot", &self.boot);
        o.push_str("car", &self.car);
        o.push("files", Value::Arr(self.files.iter().map(|p| Value::Obj(p.to_obj())).collect()));
        o.push_bool("more", self.more);
        o.push("n", int(self.n));
        o.push_str("sm_kid", &self.sm_kid);
        o.push_bool("synced", self.synced);
        o.push_int("tz_min", self.tz_min);
        o.push_int("v", 1);
        o.to_bytes()
    }

    /// The upload as `files_open` shows it (no `v`, unknown keys left out).
    pub fn to_view(&self) -> Obj {
        let mut o = Obj::new();
        o.push("at_ms", int(self.at_ms));
        o.push_str("boot", &self.boot);
        o.push_str("car", &self.car);
        o.push("files", Value::Arr(self.files.iter().map(|p| Value::Obj(p.to_view())).collect()));
        o.push_bool("more", self.more);
        o.push("n", int(self.n));
        o.push_str("sm_kid", &self.sm_kid);
        o.push_bool("synced", self.synced);
        o.push_int("tz_min", self.tz_min);
        o
    }

    /// Unpacked bytes of all parts.
    pub fn unpacked(&self) -> u64 {
        self.files.iter().fold(0u64, |a, p| a.saturating_add(p.to.saturating_sub(p.from)))
    }

    /// Packed bytes of all parts.
    pub fn packed(&self) -> u64 {
        self.files.iter().fold(0u64, |a, p| a.saturating_add(p.packed))
    }
}

/// Why Sentry Mate refuses an upload as a whole, from its list alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// `400 bad_upload`; the detail (informative) names the rule.
    BadUpload(&'static str),
    /// `401 not_paired`.
    NotPaired,
    /// `413 too_large`.
    TooLarge,
}

impl Refused {
    pub fn code(self) -> &'static str {
        match self {
            Refused::BadUpload(_) => "bad_upload",
            Refused::NotPaired => "not_paired",
            Refused::TooLarge => "too_large",
        }
    }
}

/// A member that is there: `null` is as if it were absent (D.1).
fn field<'a>(o: &'a Obj, k: &str) -> Option<&'a Value> {
    o.get_opt(k)
}

fn text(o: &Obj, k: &str, ok: impl Fn(&str) -> bool) -> Option<String> {
    field(o, k).and_then(Value::as_str).filter(|s| ok(s)).map(str::to_string)
}

fn uint(o: &Obj, k: &str) -> Option<u64> {
    field(o, k).and_then(Value::as_u64)
}

fn read_part(o: &Obj) -> Result<Part, &'static str> {
    let name = text(o, "name", name_ok).ok_or("files.name")?;
    let kind = field(o, "kind").and_then(Value::as_str).and_then(Kind::parse).ok_or("files.kind")?;
    let gen_no = uint(o, "gen").filter(|g| *g >= 1).ok_or("files.gen")?;
    let boot = match field(o, "boot") {
        None => None,
        Some(_) => Some(text(o, "boot", |s| is_hex_lower(s, 32)).ok_or("files.boot")?),
    };
    let from = uint(o, "from").ok_or("files.from")?;
    if kind == Kind::State && from != 0 {
        return Err("files.from");
    }
    let to = uint(o, "to").filter(|t| *t > from).ok_or("files.to")?;
    let lost = match field(o, "lost") {
        None => false,
        Some(v) => v.as_bool().filter(|l| !*l || kind == Kind::Log).ok_or("files.lost")?,
    };
    let sha256 = text(o, "sha256", |s| is_hex_lower(s, 64)).ok_or("files.sha256")?;
    let packed = uint(o, "packed").filter(|p| *p >= 1).ok_or("files.packed")?;
    Ok(Part { name, kind, gen_no, boot, from, to, lost, sha256, packed })
}

fn read_fields(o: &Obj) -> Result<Upload, &'static str> {
    if field(o, "v").and_then(Value::as_int) != Some(1) {
        return Err("v");
    }
    let car = text(o, "car", is_car_slug).ok_or("car")?;
    let sm_kid = text(o, "sm_kid", |s| is_hex_lower(s, 16)).ok_or("sm_kid")?;
    let n = uint(o, "n").filter(|n| *n >= 1).ok_or("n")?;
    let at_ms = uint(o, "at_ms").ok_or("at_ms")?;
    let synced = field(o, "synced").and_then(Value::as_bool).ok_or("synced")?;
    let boot = text(o, "boot", |s| is_hex_lower(s, 32)).ok_or("boot")?;
    let tz_min = field(o, "tz_min").and_then(Value::as_int).filter(|z| (-1440..=1440).contains(z)).ok_or("tz_min")?;
    let more = field(o, "more").and_then(Value::as_bool).ok_or("more")?;
    let list = field(o, "files").and_then(Value::as_arr).filter(|a| (1..=MAX_PARTS).contains(&a.len())).ok_or("files")?;
    let mut files = Vec::with_capacity(list.len());
    for p in list {
        files.push(read_part(p.as_obj().ok_or("files")?)?);
    }
    // A version of a state file comes whole, in one part.
    for (i, p) in files.iter().enumerate() {
        if p.kind == Kind::State && files.iter().skip(i + 1).any(|q| q.name == p.name && q.gen_no == p.gen_no) {
            return Err("files.gen");
        }
    }
    Ok(Upload { car, sm_kid, n, at_ms, synced, boot, tz_min, more, files })
}

/// The payload's rules (section 2) and the sizes it names, for an envelope
/// line of `line_len` bytes: strict JSON, then the fields, then `too_large`.
/// The car and Sentry Mate it names are not checked here.
pub fn read_payload(payload: &[u8], line_len: usize) -> Result<Upload, Refused> {
    let o = json::parse_object(payload, &ParseOptions::PAYLOAD).map_err(|e| Refused::BadUpload(e.code()))?;
    let up = read_fields(&o).map_err(Refused::BadUpload)?;
    let body = up.packed().saturating_add(line_len as u64 + 1);
    if up.files.iter().any(|p| p.to - p.from > MAX_PART) || up.unpacked() > MAX_UNPACKED || body > MAX_BODY {
        return Err(Refused::TooLarge);
    }
    Ok(up)
}

// ---------------------------------------------------------------- the envelope

/// `"sentrymate-cmd/v1/files"` ‖ 0x00 ‖ payload.
pub fn signed_message(payload: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(24 + payload.len());
    m.extend_from_slice(b"sentrymate-cmd/v1/files");
    m.push(0);
    m.extend_from_slice(payload);
    m
}

/// The envelope line (no line feed) of `payload`, signed by `key`.
pub fn seal(key: &PiKey, payload: &[u8]) -> Vec<u8> {
    let sig = key.sign(&signed_message(payload));
    Obj::new()
        .with("v", Value::Int(1))
        .with("t", Value::Str(TYPE.into()))
        .with("kid", Value::Str(key.public().kid()))
        .with("p", Value::Str(b64url_encode(payload)))
        .with("sig", Value::Str(b64url_encode(&sig)))
        .to_bytes()
}

/// The length of the line [`seal`] makes for a payload of `payload_len` bytes.
pub fn line_len(payload_len: usize) -> usize {
    r#"{"v":1,"t":"files","kid":"","p":"","sig":""}"#.len() + 16 + (4 * payload_len).div_ceil(3) + 86
}

struct Line {
    kid: String,
    payload: Vec<u8>,
    sig: [u8; 64],
}

fn read_line(line: &[u8]) -> Result<Line, Refused> {
    if line.len() > MAX_LINE {
        return Err(Refused::BadUpload("too_long"));
    }
    if line.contains(&b'\n') {
        return Err(Refused::BadUpload("line_feed"));
    }
    let o = json::parse_object(line, &ParseOptions::PAYLOAD).map_err(|_| Refused::BadUpload("json"))?;
    if o.len() != 5 || o.only_keys(&["v", "t", "kid", "p", "sig"]).is_err() {
        return Err(Refused::BadUpload("keys"));
    }
    if o.get("v").and_then(Value::as_int) != Some(1) {
        return Err(Refused::BadUpload("v"));
    }
    let s = |k: &str| o.get(k).and_then(Value::as_str).ok_or(Refused::BadUpload("type"));
    let (t, kid, p, sig) = (s("t")?, s("kid")?, s("p")?, s("sig")?);
    if t != TYPE {
        return Err(Refused::BadUpload("t"));
    }
    if !is_hex_lower(kid, 16) {
        return Err(Refused::BadUpload("kid"));
    }
    let payload = b64url_decode(p).map_err(|_| Refused::BadUpload("p"))?;
    let sig = b64url_decode(sig).ok().and_then(|s| <[u8; 64]>::try_from(s).ok()).ok_or(Refused::BadUpload("sig"))?;
    Ok(Line { kid: kid.to_string(), payload, sig })
}

/// The kid an envelope line names, before anything is verified; `None` when
/// the line is no envelope of type `files`.
pub fn kid_of(line: &[u8]) -> Option<String> {
    read_line(line).ok().map(|l| l.kid)
}

/// Sentry Mate's reading of an envelope line (`files_open`): its shape, the
/// kid and the signature (`verify_strict` with `pinned`), the payload and its
/// sizes, then whether one of `pairings` (`car`, `sm_kid`) is the one it names.
pub fn open(line: &[u8], pinned: &PublicKey, pairings: &[(String, String)]) -> Result<Upload, Refused> {
    let l = read_line(line)?;
    if l.kid != pinned.kid() || !pinned.verify_strict(&signed_message(&l.payload), &l.sig) {
        return Err(Refused::NotPaired);
    }
    let up = read_payload(&l.payload, line.len())?;
    if !pairings.iter().any(|(car, sm_kid)| *car == up.car && *sm_kid == up.sm_kid) {
        return Err(Refused::NotPaired);
    }
    Ok(up)
}

/// The request body: the line, a line feed, then the packed parts in order.
pub fn body(line: &[u8], packed: &[&[u8]]) -> Vec<u8> {
    let mut b = Vec::with_capacity(line.len() + 1 + packed.iter().map(|p| p.len()).sum::<usize>());
    b.extend_from_slice(line);
    b.push(b'\n');
    for p in packed {
        b.extend_from_slice(p);
    }
    b
}

// ---------------------------------------------------------------- bytes

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&sha2::Sha256::digest(bytes))
}

/// One gzip member of `bytes`.
pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::with_capacity(bytes.len() / 4 + 64), flate2::Compression::default());
    // Writing into a Vec cannot fail.
    let _ = e.write_all(bytes);
    e.finish().unwrap_or_default()
}

/// The bytes of a part as Sentry Mate reads them: one gzip member that unpacks
/// to exactly `len` bytes with nothing after it; `None` otherwise.
pub fn gunzip_exact(packed: &[u8], len: u64) -> Option<Vec<u8>> {
    let mut d = flate2::bufread::GzDecoder::new(packed);
    let mut out = Vec::new();
    (&mut d).take(len.saturating_add(1)).read_to_end(&mut out).ok()?;
    if out.len() as u64 != len {
        return None;
    }
    // Nothing after the member: the reader must have used every byte.
    let rest = d.into_inner();
    rest.is_empty().then_some(out)
}

// ---------------------------------------------------------------- answers

/// What Sentry Mate did with one part (`200`, section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    Ok,
    Duplicate,
    Gap,
    BadPart,
    OldGen,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::Ok => "ok",
            Code::Duplicate => "duplicate",
            Code::Gap => "gap",
            Code::BadPart => "bad_part",
            Code::OldGen => "old_gen",
        }
    }

    pub fn parse(s: &str) -> Option<Code> {
        [Code::Ok, Code::Duplicate, Code::Gap, Code::BadPart, Code::OldGen].into_iter().find(|c| c.as_str() == s)
    }
}

/// One entry of a `200`'s `files`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAnswer {
    pub name: String,
    pub gen_no: u64,
    pub confirmed: u64,
    pub code: Code,
    /// With `old_gen`.
    pub newest_gen: Option<u64>,
}

/// An answer that stored nothing (anything but a good `200`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Refusal {
    pub status: u16,
    /// The body's `error.code`, when the body is the API's error object.
    pub code: Option<String>,
    /// `Retry-After` in seconds.
    pub retry_after_s: Option<u64>,
    /// `409 old_upload`.
    pub last_n: Option<u64>,
    pub gens: BTreeMap<String, u64>,
    /// `413 too_large`.
    pub max_body: Option<u64>,
}

/// What an HTTP answer to an upload means for the Pi.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// A `200` as section 3 defines it: JSON, `ok: true`, the same `n`, one
    /// entry per part (in order: the same name and generation).
    Taken { max_body: Option<u64>, files: Vec<FileAnswer> },
    /// A status of the table of section 3: nothing was stored.
    Refused(Refusal),
    /// A captive portal, a proxy, a redirect, a failure: as a connection that broke.
    Broken,
}

/// The statuses of section 3's table; any other is a broken connection.
const KNOWN: &[u16] = &[400, 401, 403, 404, 405, 408, 409, 413, 415, 429, 503];

fn obj_of(body: &[u8]) -> Option<Obj> {
    json::parse_object(body, &ParseOptions::PAYLOAD).ok()
}

/// Reads an answer to `sent` (`retry_after` is the header's text).
pub fn read_answer(status: u16, retry_after: Option<&str>, body: &[u8], sent: &Upload) -> Answer {
    if status == 200 {
        return read_taken(body, sent).unwrap_or(Answer::Broken);
    }
    if !KNOWN.contains(&status) {
        return Answer::Broken;
    }
    let mut r = Refusal { status, ..Refusal::default() };
    r.retry_after_s = retry_after.and_then(|t| t.trim().parse::<u64>().ok());
    if let Some(o) = obj_of(body) {
        if let Some(e) = o.get_opt("error").and_then(Value::as_obj) {
            r.code = e.get_opt("code").and_then(Value::as_str).map(str::to_string);
        }
        r.last_n = o.get_opt("last_n").and_then(Value::as_u64);
        r.max_body = o.get_opt("max_body").and_then(Value::as_u64).filter(|m| *m > 0);
        if let Some(g) = o.get_opt("gens").and_then(Value::as_obj) {
            for (k, v) in g.iter() {
                if let Some(n) = v.as_u64() {
                    r.gens.insert(k.to_string(), n);
                }
            }
        }
    }
    Answer::Refused(r)
}

fn read_taken(body: &[u8], sent: &Upload) -> Option<Answer> {
    let o = obj_of(body)?;
    if o.get_opt("ok").and_then(Value::as_bool) != Some(true) || o.get_opt("n").and_then(Value::as_u64) != Some(sent.n) {
        return None;
    }
    let list = o.get_opt("files").and_then(Value::as_arr)?;
    if list.len() != sent.files.len() {
        return None;
    }
    let mut files = Vec::with_capacity(list.len());
    for (e, p) in list.iter().zip(&sent.files) {
        let e = e.as_obj()?;
        let name = e.get_opt("name").and_then(Value::as_str)?;
        let gen_no = e.get_opt("gen").and_then(Value::as_u64)?;
        if name != p.name || gen_no != p.gen_no {
            return None;
        }
        let code = Code::parse(e.get_opt("code").and_then(Value::as_str)?)?;
        let newest_gen = e.get_opt("newest_gen").and_then(Value::as_u64);
        if code == Code::OldGen && newest_gen.is_none() {
            return None;
        }
        files.push(FileAnswer {
            name: name.to_string(),
            gen_no,
            confirmed: e.get_opt("confirmed").and_then(Value::as_u64)?,
            code,
            newest_gen,
        });
    }
    let max_body = o.get_opt("max_body").and_then(Value::as_u64).filter(|m| *m > 0);
    Some(Answer::Taken { max_body, files })
}

// ---------------------------------------------------------------- Sentry Mate's marks

/// Sentry Mate's marks for one Pi key and one car, with nothing stored
/// (sections 3 to 5): the answers of `files_answers`, and the fake server of
/// the Pi's uploader tests.
pub mod sm {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FileMarks {
        kind: Kind,
        /// Generation → the end of the last byte taken.
        gens: BTreeMap<u64, u64>,
    }

    /// What one part became.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Verdict {
        Ok,
        Duplicate,
        Gap,
        BadPart,
        OldGen { newest: u64 },
    }

    impl Verdict {
        pub fn code(self) -> Code {
            match self {
                Verdict::Ok => Code::Ok,
                Verdict::Duplicate => Code::Duplicate,
                Verdict::Gap => Code::Gap,
                Verdict::BadPart => Code::BadPart,
                Verdict::OldGen { .. } => Code::OldGen,
            }
        }
    }

    /// `409 old_upload`'s extra fields.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OldUpload {
        pub last_n: u64,
        pub gens: BTreeMap<String, u64>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct Marks {
        last_n: u64,
        files: BTreeMap<String, FileMarks>,
    }

    impl Marks {
        /// Begins an upload that will be answered `200` (only that uses `n` up).
        pub fn begin(&mut self, n: u64) -> Result<(), OldUpload> {
            if n <= self.last_n {
                let gens = self
                    .files
                    .iter()
                    .filter_map(|(k, f)| f.gens.last_key_value().map(|(g, _)| (k.clone(), *g)))
                    .collect();
                return Err(OldUpload { last_n: self.last_n, gens });
            }
            self.last_n = n;
            // The marks of the previous upload's generations were told; now only the newest are kept.
            for f in self.files.values_mut() {
                while f.gens.len() > KEPT_GENS {
                    f.gens.pop_first();
                }
            }
            Ok(())
        }

        /// Takes one part; `bad`: its bytes are not what the list says.
        pub fn take(&mut self, p: &Part, bad: bool) -> Verdict {
            let file = self.files.get(&p.name);
            if file.is_some_and(|f| f.kind != p.kind) || (file.is_none() && self.files.len() >= MAX_NAMES) {
                return Verdict::BadPart;
            }
            let newest = file.and_then(|f| f.gens.last_key_value()).map(|(g, _)| *g);
            let held = file.and_then(|f| f.gens.get(&p.gen_no)).copied();
            if let (None, Some(newest)) = (held, newest)
                && p.gen_no < newest
            {
                return Verdict::OldGen { newest };
            }
            if bad {
                return Verdict::BadPart;
            }
            let mark = held.unwrap_or(0);
            if p.to <= mark {
                return Verdict::Duplicate;
            }
            if p.from > mark && !p.lost {
                return Verdict::Gap;
            }
            let f = self.files.entry(p.name.clone()).or_insert_with(|| FileMarks { kind: p.kind, gens: BTreeMap::new() });
            f.gens.insert(p.gen_no, p.to);
            Verdict::Ok
        }

        pub fn confirmed(&self, name: &str, gen_no: u64) -> u64 {
            self.files.get(name).and_then(|f| f.gens.get(&gen_no)).copied().unwrap_or(0)
        }

        /// A whole upload: `Err` is `409 old_upload`; `Ok` the `200`'s `files`.
        /// `bad[i]`: part `i`'s bytes are wrong.
        pub fn upload(&mut self, n: u64, parts: &[Part], bad: &[bool]) -> Result<Vec<FileAnswer>, OldUpload> {
            self.begin(n)?;
            let verdicts: Vec<Verdict> =
                parts.iter().enumerate().map(|(i, p)| self.take(p, bad.get(i).copied().unwrap_or(false))).collect();
            Ok(parts
                .iter()
                .zip(verdicts)
                .map(|(p, v)| FileAnswer {
                    name: p.name.clone(),
                    gen_no: p.gen_no,
                    confirmed: if matches!(v, Verdict::OldGen { .. }) { 0 } else { self.confirmed(&p.name, p.gen_no) },
                    code: v.code(),
                    newest_gen: match v {
                        Verdict::OldGen { newest } => Some(newest),
                        _ => None,
                    },
                })
                .collect())
        }

        /// A whole request body, as Sentry Mate reads it after the list (the
        /// list itself is not checked here): each part's bytes are checked.
        pub fn upload_body(&mut self, up: &Upload, packed: &[&[u8]]) -> Result<Vec<FileAnswer>, OldUpload> {
            let bad: Vec<bool> = up
                .files
                .iter()
                .zip(packed)
                .map(|(p, b)| gunzip_exact(b, p.to - p.from).is_none_or(|u| sha256_hex(&u) != p.sha256) || b.len() as u64 != p.packed)
                .collect();
            self.upload(up.n, &up.files, &bad)
        }
    }

    /// The `200` body Sentry Mate sends for these answers.
    pub fn taken_body(n: u64, files: &[FileAnswer]) -> Vec<u8> {
        let list = files
            .iter()
            .map(|f| {
                let mut o = Obj::new();
                o.push_str("name", &f.name);
                o.push("gen", int(f.gen_no));
                o.push("confirmed", int(f.confirmed));
                o.push_str("code", f.code.as_str());
                if let Some(g) = f.newest_gen {
                    o.push("newest_gen", int(g));
                }
                Value::Obj(o)
            })
            .collect();
        Obj::new()
            .with("ok", Value::Bool(true))
            .with("n", int(n))
            .with("max_body", int(MAX_BODY))
            .with("files", Value::Arr(list))
            .to_bytes()
    }

    /// The `409 old_upload` body.
    pub fn old_upload_body(o: &OldUpload) -> Vec<u8> {
        let mut gens = Obj::new();
        for (k, g) in &o.gens {
            gens.push(k, int(*g));
        }
        let mut err = Obj::new();
        err.push_str("code", "old_upload");
        err.push_str("message", "The upload's number is not above the last one.");
        Obj::new().with("error", Value::Obj(err)).with("last_n", int(o.last_n)).with("gens", Value::Obj(gens)).to_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(name: &str, gen_no: u64, from: u64, to: u64) -> Part {
        Part {
            name: name.into(),
            kind: Kind::Log,
            gen_no,
            boot: None,
            from,
            to,
            lost: false,
            sha256: "0".repeat(64),
            packed: 10,
        }
    }

    fn upload(parts: Vec<Part>) -> Upload {
        Upload {
            car: "c1".into(),
            sm_kid: "0011223344556677".into(),
            n: 3,
            at_ms: 1,
            synced: false,
            boot: "ab".repeat(16),
            tz_min: -360,
            more: false,
            files: parts,
        }
    }

    #[test]
    fn what_the_pi_builds_reads_back_and_opens() {
        let key = PiKey::from_seed(&[9; 32]);
        let up = upload(vec![part("archiveloop.log", 2, 0, 5)]);
        let payload = up.to_payload();
        assert_eq!(read_payload(&payload, line_len(payload.len())).unwrap(), up);
        let line = seal(&key, &payload);
        assert_eq!(line.len(), line_len(payload.len()));
        assert_eq!(kid_of(&line), Some(key.public().kid()));
        let pairing = [("c1".to_string(), "0011223344556677".to_string())];
        assert_eq!(open(&line, &key.public(), &pairing).unwrap(), up);
        assert_eq!(open(&line, &key.public(), &[("c2".into(), "0011223344556677".into())]), Err(Refused::NotPaired));
    }

    #[test]
    fn gzip_round_trip_and_the_exact_reader() {
        let text = b"2026-12-19T18:29:04-06:00 one more line\n".repeat(50);
        let z = gzip(&text);
        assert_eq!(gunzip_exact(&z, text.len() as u64).unwrap(), text);
        assert!(gunzip_exact(&z, text.len() as u64 - 1).is_none(), "more than the list says");
        assert!(gunzip_exact(&z, text.len() as u64 + 1).is_none(), "fewer");
        let mut two = z.clone();
        two.extend_from_slice(&z);
        assert!(gunzip_exact(&two, text.len() as u64).is_none(), "a second member");
        let mut tail = z.clone();
        tail.push(0);
        assert!(gunzip_exact(&tail, text.len() as u64).is_none(), "a byte after the member");
        assert!(gunzip_exact(&z[..z.len() - 3], text.len() as u64).is_none(), "cut");
    }

    #[test]
    fn answers_are_read_strictly() {
        let up = upload(vec![part("kernel.log", 1, 0, 100)]);
        let ok = br#"{"ok":true,"n":3,"max_body":2097152,"files":[{"name":"kernel.log","gen":1,"confirmed":100,"code":"ok"}]}"#;
        let Answer::Taken { max_body, files } = read_answer(200, None, ok, &up) else { panic!() };
        assert_eq!((max_body, files[0].confirmed, files[0].code), (Some(MAX_BODY), 100, Code::Ok));
        // A captive portal, another n, a list of another length: as a broken connection.
        assert_eq!(read_answer(200, None, b"<html>", &up), Answer::Broken);
        assert_eq!(read_answer(200, None, &String::from_utf8_lossy(ok).replace("\"n\":3", "\"n\":4").into_bytes(), &up), Answer::Broken);
        assert_eq!(read_answer(200, None, br#"{"ok":true,"n":3,"files":[]}"#, &up), Answer::Broken);
        assert_eq!(read_answer(302, None, b"", &up), Answer::Broken);
        assert_eq!(read_answer(500, None, b"", &up), Answer::Broken);
        let Answer::Refused(r) = read_answer(409, None, br#"{"error":{"code":"old_upload","message":"x"},"last_n":41,"gens":{"kernel.log":4}}"#, &up) else { panic!() };
        assert_eq!((r.code.as_deref(), r.last_n, r.gens.get("kernel.log")), (Some("old_upload"), Some(41), Some(&4)));
        let Answer::Refused(r) = read_answer(503, Some(" 7 "), b"busy", &up) else { panic!() };
        assert_eq!((r.status, r.code, r.retry_after_s), (503, None, Some(7)));
    }

    #[test]
    fn a_pi_key_has_256_names() {
        let mut m = sm::Marks::default();
        let parts: Vec<Part> = (0..MAX_NAMES).map(|i| part(&format!("f{i}.log"), 1, 0, 10)).collect();
        m.begin(1).unwrap();
        for p in &parts {
            assert_eq!(m.take(p, false), sm::Verdict::Ok);
        }
        assert_eq!(m.take(&part("one-more.log", 1, 0, 10), false), sm::Verdict::BadPart);
    }
}
