//! D.1 strict JSON: a small hand parser and a canonical writer.
//!
//! Inbound payloads are never parsed with serde_json: the D.1 rules (no
//! duplicate keys at any depth, integers only, no `-0`, ±(2^53−1), negatives
//! only under listed keys, no BOM, no unpaired surrogates) are enforced here,
//! each with its own error.

use std::collections::BTreeSet;

/// Largest integer magnitude D.1 allows: 2^53 − 1.
pub const MAX_SAFE: i64 = (1 << 53) - 1;

/// Keys whose value may be a negative integer (D.1).
// SPEC-Q21: the rule is applied to the value of an object member with one of these
// keys at any depth, never to array elements, and also refused under unknown keys.
pub const NEGATIVE_OK: &[&str] = &[
    "rssi",
    "lat",
    "lon",
    "delta",
    "below_dc",
    "stop_dc",
    "pack_min_dc",
    "pack_max_dc",
];

/// Maximum nesting of objects and arrays.
// SPEC-Q21: the spec sets no depth limit; every payload it defines is at most 4 deep.
pub const MAX_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JsonError {
    #[error("invalid UTF-8")]
    Utf8,
    #[error("byte-order mark")]
    Bom,
    #[error("unexpected end of input")]
    Eof,
    #[error("unexpected character at byte {0}")]
    Unexpected(usize),
    #[error("trailing data at byte {0}")]
    Trailing(usize),
    #[error("duplicate key {0:?}")]
    DuplicateKey(String),
    #[error("number with a fraction or exponent at byte {0}")]
    NotInteger(usize),
    #[error("number with a leading zero at byte {0}")]
    LeadingZero(usize),
    #[error("-0 at byte {0}")]
    NegativeZero(usize),
    #[error("integer outside ±(2^53−1) at byte {0}")]
    OutOfRange(usize),
    #[error("negative integer not allowed here at byte {0}")]
    Negative(usize),
    #[error("control character in string at byte {0}")]
    ControlInString(usize),
    #[error("bad escape at byte {0}")]
    BadEscape(usize),
    #[error("unpaired surrogate escape at byte {0}")]
    Surrogate(usize),
    #[error("nesting deeper than the limit")]
    TooDeep,
    #[error("expected a JSON object")]
    NotObject,
}

/// A parsed value. Numbers are integers only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<Value>),
    Obj(Obj),
}

impl Value {
    pub fn as_obj(&self) -> Option<&Obj> {
        match self {
            Value::Obj(o) => Some(o),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }
    /// A non-negative integer.
    pub fn as_u64(&self) -> Option<u64> {
        self.as_int().and_then(|i| u64::try_from(i).ok())
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_arr(&self) -> Option<&[Value]> {
        match self {
            Value::Arr(a) => Some(a),
            _ => None,
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Canonical bytes: members in stored order, no whitespace.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_value(&mut out, self);
        out
    }
}

/// An object with members in their order and unique keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Obj(Vec<(String, Value)>);

impl Obj {
    pub fn new() -> Self {
        Obj(Vec::new())
    }
    pub fn get(&self, k: &str) -> Option<&Value> {
        self.0.iter().find(|(key, _)| key == k).map(|(_, v)| v)
    }
    /// The member, with a JSON `null` treated as absent (D.1).
    pub fn get_opt(&self, k: &str) -> Option<&Value> {
        self.get(k).filter(|v| !v.is_null())
    }
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Refuse any key outside `allowed`; the error names the first one.
    pub fn only_keys(&self, allowed: &[&str]) -> Result<(), String> {
        match self.keys().find(|k| !allowed.contains(k)) {
            Some(k) => Err(k.to_string()),
            None => Ok(()),
        }
    }
    /// Append a member. Builders in this crate never repeat a key; a repeat
    /// replaces the earlier value so the output can never hold a duplicate.
    pub fn push(&mut self, k: &str, v: Value) {
        if let Some(slot) = self.0.iter_mut().find(|(key, _)| key == k) {
            slot.1 = v;
        } else {
            self.0.push((k.to_string(), v));
        }
    }
    pub fn with(mut self, k: &str, v: Value) -> Self {
        self.push(k, v);
        self
    }
    pub fn push_str(&mut self, k: &str, v: &str) {
        self.push(k, Value::Str(v.to_string()));
    }
    pub fn push_int(&mut self, k: &str, v: i64) {
        self.push(k, Value::Int(v));
    }
    pub fn push_u64(&mut self, k: &str, v: u64) {
        self.push(k, Value::Int(i64::try_from(v).unwrap_or(i64::MAX)));
    }
    pub fn push_bool(&mut self, k: &str, v: bool) {
        self.push(k, Value::Bool(v));
    }
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_obj(&mut out, self);
        out
    }
}

/// Parser settings.
#[derive(Debug, Clone, Copy)]
pub struct ParseOptions {
    pub negative_ok: &'static [&'static str],
    pub max_depth: usize,
}

impl ParseOptions {
    /// The D.1 payload rules.
    pub const PAYLOAD: ParseOptions = ParseOptions { negative_ok: NEGATIVE_OK, max_depth: MAX_DEPTH };
}

impl Default for ParseOptions {
    fn default() -> Self {
        ParseOptions::PAYLOAD
    }
}

/// Parse one JSON value under the D.1 rules.
pub fn parse(bytes: &[u8], opts: &ParseOptions) -> Result<Value, JsonError> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err(JsonError::Bom);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| JsonError::Utf8)?;
    let mut p = Parser { b: text.as_bytes(), i: 0, opts };
    p.ws();
    let v = p.value(0, false)?;
    p.ws();
    if p.i != p.b.len() {
        return Err(JsonError::Trailing(p.i));
    }
    Ok(v)
}

/// Parse, requiring a top-level object.
pub fn parse_object(bytes: &[u8], opts: &ParseOptions) -> Result<Obj, JsonError> {
    match parse(bytes, opts)? {
        Value::Obj(o) => Ok(o),
        _ => Err(JsonError::NotObject),
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    opts: &'a ParseOptions,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while let Some(&c) = self.b.get(self.i) {
            if matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Result<u8, JsonError> {
        self.b.get(self.i).copied().ok_or(JsonError::Eof)
    }

    fn lit(&mut self, word: &[u8], v: Value) -> Result<Value, JsonError> {
        if self.b.get(self.i..self.i + word.len()) == Some(word) {
            self.i += word.len();
            Ok(v)
        } else if self.i + word.len() > self.b.len() {
            Err(JsonError::Eof)
        } else {
            Err(JsonError::Unexpected(self.i))
        }
    }

    fn value(&mut self, depth: usize, neg_ok: bool) -> Result<Value, JsonError> {
        match self.peek()? {
            b'{' => self.object(depth + 1),
            b'[' => self.array(depth + 1),
            b'"' => Ok(Value::Str(self.string()?)),
            b't' => self.lit(b"true", Value::Bool(true)),
            b'f' => self.lit(b"false", Value::Bool(false)),
            b'n' => self.lit(b"null", Value::Null),
            b'-' | b'0'..=b'9' => self.number(neg_ok),
            _ => Err(JsonError::Unexpected(self.i)),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, JsonError> {
        if depth > self.opts.max_depth {
            return Err(JsonError::TooDeep);
        }
        self.i += 1; // '{'
        let mut obj = Obj::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        self.ws();
        if self.peek()? == b'}' {
            self.i += 1;
            return Ok(Value::Obj(obj));
        }
        loop {
            self.ws();
            if self.peek()? != b'"' {
                return Err(JsonError::Unexpected(self.i));
            }
            let key = self.string()?;
            if !seen.insert(key.clone()) {
                return Err(JsonError::DuplicateKey(key));
            }
            self.ws();
            if self.peek()? != b':' {
                return Err(JsonError::Unexpected(self.i));
            }
            self.i += 1;
            self.ws();
            let neg_ok = self.opts.negative_ok.contains(&key.as_str());
            let v = self.value(depth, neg_ok)?;
            obj.0.push((key, v));
            self.ws();
            match self.peek()? {
                b',' => self.i += 1,
                b'}' => {
                    self.i += 1;
                    return Ok(Value::Obj(obj));
                }
                _ => return Err(JsonError::Unexpected(self.i)),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, JsonError> {
        if depth > self.opts.max_depth {
            return Err(JsonError::TooDeep);
        }
        self.i += 1; // '['
        let mut out = Vec::new();
        self.ws();
        if self.peek()? == b']' {
            self.i += 1;
            return Ok(Value::Arr(out));
        }
        loop {
            self.ws();
            out.push(self.value(depth, false)?);
            self.ws();
            match self.peek()? {
                b',' => self.i += 1,
                b']' => {
                    self.i += 1;
                    return Ok(Value::Arr(out));
                }
                _ => return Err(JsonError::Unexpected(self.i)),
            }
        }
    }

    fn number(&mut self, neg_ok: bool) -> Result<Value, JsonError> {
        let start = self.i;
        let neg = self.peek()? == b'-';
        if neg {
            self.i += 1;
        }
        let first = self.peek()?;
        if !first.is_ascii_digit() {
            return Err(JsonError::Unexpected(self.i));
        }
        let digits_start = self.i;
        while self.b.get(self.i).is_some_and(u8::is_ascii_digit) {
            self.i += 1;
        }
        let digits = &self.b[digits_start..self.i];
        if matches!(self.b.get(self.i), Some(b'.' | b'e' | b'E')) {
            return Err(JsonError::NotInteger(start));
        }
        if digits.len() > 1 && digits[0] == b'0' {
            return Err(JsonError::LeadingZero(start));
        }
        if neg && digits == b"0" {
            return Err(JsonError::NegativeZero(start));
        }
        // 2^53−1 has 16 digits; anything longer is out of range.
        if digits.len() > 16 {
            return Err(JsonError::OutOfRange(start));
        }
        let mut n: i64 = 0;
        for d in digits {
            n = n * 10 + i64::from(d - b'0');
        }
        if n > MAX_SAFE {
            return Err(JsonError::OutOfRange(start));
        }
        if neg {
            if !neg_ok {
                return Err(JsonError::Negative(start));
            }
            n = -n;
        }
        Ok(Value::Int(n))
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        let s = self.b.get(self.i..self.i + 4).ok_or(JsonError::Eof)?;
        let mut v = 0u32;
        for &c in s {
            let d = (c as char).to_digit(16).ok_or(JsonError::BadEscape(self.i))?;
            v = v * 16 + d;
        }
        self.i += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            let start = self.i;
            // Copy a run of plain bytes (input is valid UTF-8 already).
            while let Some(&c) = self.b.get(self.i) {
                if c == b'"' || c == b'\\' || c < 0x20 {
                    break;
                }
                self.i += 1;
            }
            if self.i > start {
                let run = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| JsonError::Utf8)?;
                out.push_str(run);
            }
            let c = self.peek()?;
            match c {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    let esc_at = self.i;
                    self.i += 1;
                    let e = self.peek()?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                if self.b.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return Err(JsonError::Surrogate(esc_at));
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(JsonError::Surrogate(esc_at));
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&hi) {
                                return Err(JsonError::Surrogate(esc_at));
                            } else {
                                hi
                            };
                            out.push(char::from_u32(cp).ok_or(JsonError::BadEscape(esc_at))?);
                        }
                        _ => return Err(JsonError::BadEscape(esc_at)),
                    }
                }
                _ => return Err(JsonError::ControlInString(self.i)),
            }
        }
    }
}

// ---------------------------------------------------------------- writer

fn write_str(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    for c in s.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if (c as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes());
            }
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out.push(b'"');
}

fn write_obj(out: &mut Vec<u8>, o: &Obj) {
    out.push(b'{');
    for (i, (k, v)) in o.0.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_str(out, k);
        out.push(b':');
        write_value(out, v);
    }
    out.push(b'}');
}

fn write_value(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
        Value::Str(s) => write_str(out, s),
        Value::Arr(a) => {
            out.push(b'[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_value(out, x);
            }
            out.push(b']');
        }
        Value::Obj(o) => write_obj(out, o),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Value, JsonError> {
        parse(s.as_bytes(), &ParseOptions::PAYLOAD)
    }

    #[test]
    fn accepts_basic() {
        let v = p(r#" {"a":1,"b":[true,false,null],"c":"xé😀","d":{}} "#).unwrap();
        let o = v.as_obj().unwrap();
        assert_eq!(o.get("a"), Some(&Value::Int(1)));
        assert_eq!(o.get("c").unwrap().as_str(), Some("xé😀"));
        assert_eq!(o.keys().collect::<Vec<_>>(), vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn numbers() {
        assert!(matches!(p(r#"{"a":80.0}"#), Err(JsonError::NotInteger(_))));
        assert!(matches!(p(r#"{"a":8e1}"#), Err(JsonError::NotInteger(_))));
        assert!(matches!(p(r#"{"a":8E1}"#), Err(JsonError::NotInteger(_))));
        assert!(matches!(p(r#"{"a":080}"#), Err(JsonError::LeadingZero(_))));
        assert!(matches!(p(r#"{"rssi":-0}"#), Err(JsonError::NegativeZero(_))));
        assert!(matches!(p(r#"{"a":+1}"#), Err(JsonError::Unexpected(_))));
        assert_eq!(p(r#"{"a":9007199254740991}"#).unwrap().as_obj().unwrap().get("a"), Some(&Value::Int(MAX_SAFE)));
        assert!(matches!(p(r#"{"a":9007199254740992}"#), Err(JsonError::OutOfRange(_))));
        assert!(matches!(p(r#"{"a":99999999999999999999999}"#), Err(JsonError::OutOfRange(_))));
        assert_eq!(p(r#"{"lat":-9007199254740991}"#).unwrap().as_obj().unwrap().get("lat"), Some(&Value::Int(-MAX_SAFE)));
        assert!(matches!(p(r#"{"lat":-9007199254740992}"#), Err(JsonError::OutOfRange(_))));
        assert_eq!(p(r#"{"a":0}"#).unwrap().as_obj().unwrap().get("a"), Some(&Value::Int(0)));
    }

    #[test]
    fn negatives_only_under_listed_keys() {
        assert!(p(r#"{"rssi":-58}"#).is_ok());
        assert!(p(r#"{"x":{"y":{"below_dc":-50}}}"#).is_ok());
        assert!(matches!(p(r#"{"seq":-1}"#), Err(JsonError::Negative(_))));
        assert!(matches!(p(r#"{"unknown":-1}"#), Err(JsonError::Negative(_))));
        assert!(matches!(p(r#"{"lat":[-1]}"#), Err(JsonError::Negative(_))));
        assert!(matches!(p(r#"[-1]"#), Err(JsonError::Negative(_))));
    }

    #[test]
    fn duplicates_and_structure() {
        assert!(matches!(p(r#"{"a":1,"a":2}"#), Err(JsonError::DuplicateKey(_))));
        assert!(matches!(p(r#"{"a":1,"a":2}"#), Err(JsonError::DuplicateKey(_))));
        assert!(matches!(p(r#"{"x":{"a":1,"a":1}}"#), Err(JsonError::DuplicateKey(_))));
        assert!(matches!(p(r#"{"x":[{"a":1,"a":1}]}"#), Err(JsonError::DuplicateKey(_))));
        assert!(matches!(p(r#"{"a":1} x"#), Err(JsonError::Trailing(_))));
        assert!(matches!(p(r#"{"a":1,}"#), Err(JsonError::Unexpected(_))));
        assert!(matches!(p(r#"{"a":1"#), Err(JsonError::Eof)));
        assert!(matches!(p(r#"{'a':1}"#), Err(JsonError::Unexpected(_))));
        assert!(matches!(p(r#"{"a":tru}"#), Err(JsonError::Unexpected(_)) | Err(JsonError::Eof)));
    }

    #[test]
    fn encoding_rules() {
        assert_eq!(parse(b"\xEF\xBB\xBF{}", &ParseOptions::PAYLOAD), Err(JsonError::Bom));
        assert_eq!(parse(b"{\"a\":\"\xff\"}", &ParseOptions::PAYLOAD), Err(JsonError::Utf8));
        assert!(matches!(p(r#"{"a":"\ud800"}"#), Err(JsonError::Surrogate(_))));
        assert!(matches!(p(r#"{"a":"\udc00"}"#), Err(JsonError::Surrogate(_))));
        assert!(matches!(p(r#"{"a":"\ud800A"}"#), Err(JsonError::Surrogate(_))));
        assert!(matches!(p("{\"a\":\"\n\"}"), Err(JsonError::ControlInString(_))));
        assert!(matches!(p(r#"{"a":"\x"}"#), Err(JsonError::BadEscape(_))));
    }

    #[test]
    fn depth() {
        let ok = format!("{}{}", "[".repeat(16), "]".repeat(16));
        assert!(p(&ok).is_ok());
        let deep = format!("{}{}", "[".repeat(17), "]".repeat(17));
        assert_eq!(p(&deep), Err(JsonError::TooDeep));
        let deep_obj = format!("{}1{}", "{\"a\":".repeat(17), "}".repeat(17));
        assert_eq!(p(&deep_obj), Err(JsonError::TooDeep));
    }

    #[test]
    fn writer_roundtrip() {
        let o = Obj::new()
            .with("s", Value::Str("q\"\\\n\u{1}é😀".into()))
            .with("lat", Value::Int(-5))
            .with("n", Value::Null)
            .with("a", Value::Arr(vec![Value::Bool(true), Value::Int(MAX_SAFE)]));
        let bytes = o.to_bytes();
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            "{\"s\":\"q\\\"\\\\\\n\\u0001é😀\",\"lat\":-5,\"n\":null,\"a\":[true,9007199254740991]}"
        );
        assert_eq!(parse_object(&bytes, &ParseOptions::PAYLOAD).unwrap(), o);
    }

    #[test]
    fn push_never_duplicates() {
        let mut o = Obj::new();
        o.push_int("a", 1);
        o.push_int("a", 2);
        assert_eq!(o.to_bytes(), b"{\"a\":2}");
    }
}
