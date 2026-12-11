# Car control on the Pi: piece 1, the `carlink` core library

Design for `crates/carlink`, the Pi's pure implementation of the Sentry Mate car-control contract
(`docs/spec/car-control.md`, SM commit `15f9e1f`). Open spec points are in `docs/car-control-questions.md`;
code that implements a provisional reading carries `// SPEC-Q<n>` with the question's number.

Scope of piece 1: a library plus persisted state. It never opens a socket, never talks to the car or to BLE, and
never reads the clock by itself (time is always passed in). Car control is off by default: an absent or empty
state directory means "not paired, master switch off". Later pieces (MQTT transport, BLE executor, Pi web pages,
schedule sync) call this crate.

## 1. Crate

- Path `crates/carlink`, package `sentryusb-carlink`, lib `sentryusb_carlink`, edition 2024,
  `[lints] workspace = true`. Add `"crates/carlink"` to `members` in the root `Cargo.toml`.
- No tokio, no async: every function is synchronous; the state functions do blocking file I/O and are called from
  `spawn_blocking` later.
- Errors: one `thiserror` enum per module (`EncodingError`, `JsonError`, `KeyError`, `EnvelopeError`,
  `StateError`), no `anyhow` in the public API. No `unwrap`/`expect`/panics on input data (release builds are
  `panic = "abort"`).
- Dependencies:

  | Crate | Version | Why |
  |---|---|---|
  | `ed25519-dalek` | 2, features `std`, `zeroize`, no `rand_core` feature | sign, `verify_strict` |
  | `sha2` | 0.11 (already in the lock) | SHA-256 |
  | `sha1` | 0.11 (already in the lock) | TOTP (HMAC-SHA1) |
  | `base64` | 0.23 (already used) | `URL_SAFE_NO_PAD` with strict decoding |
  | `data-encoding` | 2 (already in the lock) | base32 for fingerprints and TOTP secrets |
  | `getrandom` | 0.3 (already in the lock) | key seeds, ids, TOTP secrets |
  | `zeroize` | 1 | seeds and TOTP secrets in memory |
  | `unicode-normalization` | 0.1 | NFC for names (S.3, set-vehicle-name) |
  | `unicode-properties` (or `unicode-general-category`) | latest | Cc/Cf/Zl/Zp checks |
  | `thiserror` | workspace | |
  | `tempfile` | dev only | tests |

  Notes: ed25519-dalek 2 pulls `curve25519-dalek` 4 while x25519-dalek 3 already pulls 5; two copies in the
  binary is accepted (about 100 KB). HMAC is written by hand (about 20 lines, generic over the two digests) because
  `hmac` 0.12 in the lock pairs with `digest` 0.10, not with sha2/sha1 0.11; tested with RFC 4231 (SHA-256) and
  RFC 2202 (SHA-1) vectors. `serde_json` is **not** used for inbound payloads (see `json`); outbound payloads are
  written by the crate's own serializer so key order and number forms are fixed.

## 2. Modules and public API

Signatures are the contract for later pieces; private helpers are left out.

### `encoding` (B.1a)

```rust
pub fn b64url_encode(bytes: &[u8]) -> String;                 // no padding
pub fn b64url_decode(s: &str) -> Result<Vec<u8>, EncodingError>; // strict: alphabet, no '=', canonical last char
pub fn hex_lower(bytes: &[u8]) -> String;
pub fn parse_hex_lower(s: &str, len: usize) -> Result<Vec<u8>, EncodingError>; // refuses upper case

pub struct Ulid([u8; 26]);                 // uppercase Crockford text, compared as bytes
impl Ulid { pub fn parse(s: &str) -> Result<Self, EncodingError>;   // ^[0-9A-HJKMNP-TV-Z]{26}$ (SPEC-Q33)
            pub fn new(now_ms: u64, rand: [u8; 10]) -> Self; pub fn as_str(&self) -> &str; }

pub fn is_car_slug(s: &str) -> bool;       // ^c[1-9][0-9]{0,9}$
pub enum ItemId { Charge(u64), Precond(u64), BatteryHeat(BhId), LimitCharge, LimitDeparture, Warmup }
impl ItemId { pub fn parse(s: &str) -> Result<Self, EncodingError>; pub fn to_string(&self) -> String; }
// BhId is the spec's 8-hex form today; SPEC-Q2 may change it to decimal. Kept behind one type.
pub fn is_actor(s: &str) -> bool;          // ^(u-[0-9a-f]{12}|sched-[1-9][0-9]{0,19}|sys)$
pub fn is_idem(s: &str) -> bool;           // ^[0-9a-f]{32}$
pub fn dc_from_f(f: f64) -> i32;           // deci-°C, round half away from zero
pub fn f_from_dc(dc: i32) -> f64;
pub fn check_name(s: &str, max_scalars: usize) -> Result<String, EncodingError>; // NFC, Cc/Cf/Zl/Zp, not all ws
pub fn sanitise_name(s: &str, max_scalars: usize) -> String; // G.6/S.2 cut (used when mirroring the car)
pub const DAY_KEYS: [&str; 7];            // sun..sat, Sunday = bit 0
```

### `json` (D.1 strict inner JSON)

A small hand parser (about 400 lines) to an owned tree. Rules, each with a refusal test:

- UTF-8 only, no BOM, no trailing data except JSON whitespace, unpaired surrogate escapes refused.
- Objects keep member order; a repeated key anywhere is an error.
- Numbers: integers only, no fraction, exponent, leading zero, `-0` or `+`; range `-(2^53-1)..=2^53-1`.
- A negative integer only as the value of an object member whose key is in `NEGATIVE_OK`
  (`rssi`, `lat`, `lon`, `delta`, `below_dc`, `stop_dc`, `pack_min_dc`, `pack_max_dc`), at any depth, never an
  array element, also refused under unknown keys (SPEC-Q21). The set is a parameter so Q10's renames are one edit.
- Nesting depth ≤ 16 (SPEC-Q21).

```rust
pub enum Value { Null, Bool(bool), Int(i64), Str(String), Arr(Vec<Value>), Obj(Obj) }
pub struct Obj(Vec<(String, Value)>);      // ordered, unique keys
impl Obj { pub fn get(&self, k: &str) -> Option<&Value>; pub fn keys(&self) -> impl Iterator<Item=&str>;
           pub fn only_keys(&self, allowed: &[&str]) -> Result<(), String>; /* unknown-key refusal */ }
pub struct ParseOptions { pub negative_ok: &'static [&'static str], pub max_depth: usize }
pub fn parse(bytes: &[u8], opts: &ParseOptions) -> Result<Value, JsonError>;
pub struct Writer;                         // canonical output: given key order, ints, escaped strings
```

### `keys` (B.1, B.1a, B.3)

```rust
pub struct PiKey { /* SigningKey, zeroized on drop */ }
impl PiKey {
    pub fn generate() -> Result<Self, KeyError>;                 // getrandom seed
    pub fn load_or_create(path: &Path) -> Result<Self, KeyError>; // file = 32 raw seed bytes, mode 0600,
                                                                  // created with O_EXCL + fsync + dir fsync;
                                                                  // refuses a file that is not 0600 or not 32 bytes
    pub fn public(&self) -> PublicKey;
    pub fn sign(&self, msg: &[u8]) -> [u8; 64];
}
pub struct PublicKey([u8; 32]);
impl PublicKey {
    pub fn parse_text(s: &str, want: KeyRole) -> Result<Self, KeyError>; // "smk1:" SM key, "spk1:" Pi key;
                                                    // a wrong prefix is its own error ("this is the Pi's key")
    pub fn to_text(&self, role: KeyRole) -> String;
    pub fn kid(&self) -> String;                     // hex(SHA-256(pub)[..8])
    pub fn fingerprint(&self) -> String;             // base32(SHA-256("sentrymate-carlink-fp"||0||pub)[..20]),
                                                     // upper case, 8 groups of 4 joined by spaces
    pub fn verify_strict(&self, msg: &[u8], sig: &[u8; 64]) -> bool;
}
pub enum KeyRole { SentryMate, Pi }
pub fn vin_h(vin: &str) -> String;                   // hex SHA-256("sentrymate-vin"||0||VIN)
pub fn actor(secret: &[u8], acct: &str) -> String;   // "u-"+hex(HMAC-SHA256(...)[..6]); vectors only
pub fn idem(acct: &str, slug: &str, key: &str) -> String; // vectors only (SM computes these)
pub(crate) fn hmac<D: Digest + BlockSize>(key: &[u8], msg: &[u8]) -> Output<D>;
```

### `envelope` (D.1)

Signed message: `b"sentrymate-cmd/v1/" + t + [0x00] + p_bytes` where `p_bytes` is the base64url-decoded `p`.

```rust
pub enum Topic { Req, Res, Status, Log, Sched, Will }
impl Topic { pub fn as_str(self) -> &'static str; pub fn size_cap(self) -> usize; }
// caps on the outer envelope bytes: req 4096, res 3072, status 6144, log 24576, sched 65536, will 512
pub fn seal(key: &PiKey, t: Topic, payload: &[u8]) -> Result<Vec<u8>, EnvelopeError>;
       // {"v":1,"t":..,"kid":..,"p":..,"sig":..}, refuses if over the cap
pub struct Opened { pub t: Topic, pub kid: String, pub payload: Vec<u8> }
pub fn open(bytes: &[u8], expect_t: Topic, expect_kid: &str, key: &PublicKey)
        -> Result<Opened, EnvelopeError>;
       // order: size cap, outer strict parse with exactly v,t,kid,p,sig, v==1, t==expect_t,
       // kid==expect_kid, strict b64url p and sig (sig 64 bytes), verify_strict. Each failure is a distinct
       // variant so the drop counter can name it; none produces a reply.
```

### `payload` (D.2, D.4, D.7, D.8, S.2, will)

Typed structs plus `from_value` (strict: type checks, unknown-key policy per D.1, which is "ignore unknown
top-level keys" for every payload except `args`) and `to_bytes` (canonical writer).

```rust
pub struct Req { pub v: u8, pub id: Ulid, pub seq: u64, pub car: String, pub vin_h: String,
                 pub verb: String, pub args: Obj, pub tier: u8, pub issued_ms: u64,
                 pub exec_deadline_ms: u64, pub actor: String, pub idem: Option<String>,
                 pub cc: Option<CarCodeProof> }
pub enum ReqHead { Bad /* drop */, Ok { id: Ulid, seq: u64 } }
pub fn req_from_value(v: &Value, car: &str, vin_h: &str) -> Result<Req, ReqError>;
       // ReqError::Drop for v/car/vin_h/id/seq problems; ReqError::BadArgs(id, seq) otherwise (SPEC-Q22)
pub struct Res { pub id: Ulid, pub status: ResStatus, pub code: Option<String>, pub msg: Option<String>,
                 pub before: Option<Obj>, pub after: Option<Obj>, pub log_n: Option<u64>, /* D.4 rest */ }
pub enum ResStatus { Accepted, Done, Refused, Failed, Expired }
pub struct Status { /* D.7 fields: verbs list, groups, caps, access_used_hour, warmup (S.5), clock, ... */ }
pub struct LogEntry { pub n: u64, pub prev: String, pub at_ms: u64, pub kind: LogKind }
pub enum LogKind { Cmd{..}, Sched{..}, Dropped{..}, Kill{..}, Pair{..}, Rotate{..}, Relock{..},
                   CarCode{..}, Boot{..} }       // non-cmd fields per SPEC-Q28
pub struct LogBatch { pub lines: Vec<Vec<u8>> }  // ≤ 20 entries, each carried as base64url line bytes
pub struct Sched { /* S.2: n, ver, tz, shared, items, car_read */ }
pub struct Will  { /* offline marker */ }
```

Optional fields are omitted when empty; the writer never emits `null` (SPEC-Q28).

### `registry` (E.3, E.4, I.7)

The verb table is data: one `const ROWS: &[Row]` plus small functions for the arg-dependent columns.

```rust
pub enum Group { Comfort, Charging, Access, Security, Media, Schedules, System /* exact E.3 names */ }
pub enum Wake { None, IfAsleep, Always }
pub struct Row {
    pub verb: &'static str,
    pub group: fn(&Obj) -> Group,        // e.g. sched-* group from the item type
    pub tier: fn(&Obj) -> Result<u8, ()>, // tonneau, sunroof, climate-keeper, sched-edit enabled:false → T1,
                                          // sched-delete T1, warmup-set on:false → T1; Err = bad_args
    pub wake: fn(&Obj) -> Wake,          // sched-* by item type (car items wake, Pi items none)
    pub window_s: u16,                    // 25 / 40 / 60 / 75 / 90
    pub park_exempt: bool, pub pi_only: bool, pub admin_only: bool, pub opening: bool,
    pub honk_flash: bool, pub s_edit: bool, pub warmup_test: bool,
    pub args: fn(&Obj) -> Result<(), String>, // unknown key → Err, then type and range checks
    pub confirm: Option<&'static str>,        // CAN signal for "confirmed" (E.3 column)
}
pub enum Lookup { Row(&'static Row), Blocked, Internal, Reserved, Unknown }
pub fn lookup(verb: &str) -> Lookup;
pub const BLOCK: &[&str];      // erase-user-data, speed-limit-clear-pin-admin, pin-to-drive-reset-admin,
                               // key-remove-all, summon, smart-summon, come-to-me
pub const INTERNAL: &[&str];   // scheduled-charging, scheduled-departure, charge-schedule-*,
                               // precondition-schedule-* (never accepted from SM: unknown_verb)
pub const RESERVED: &[&str];   // navigation-share, boombox, calendar-sync
pub const SYSTEM: &[&str];     // ping, cancel, log-sync, rotate-key
pub fn supported(row: &Row, local: &LocalSettings) -> bool; // feeds status `verbs`; S verbs off until
                                                            // SPEC-Q2..Q18 are answered
```

`registry.json` vectors cover every row: group, tier, wake and window for representative args, plus refusals.

### `park` (E.2)

Pure decision over a gear reading; the executor supplies the reading.

```rust
pub struct GearReading { pub gear: Option<Gear>, pub read_at_ms: u64, pub source: GearSource }
pub enum ParkDecision { Go, Refuse(&'static str), NeedFreshRead }
pub fn park_gate(row: &Row, args: &Obj, gear: Option<&GearReading>, send_at_ms: u64) -> ParkDecision;
// fresh read ≤ 2 s before the send, P only; park_exempt rows skip it. Applies to envelope verbs and
// warmup-test-*; the Pi's own automation keeps its rules (SPEC-Q16).
```

### `totp` and `carcode` (B.5)

```rust
pub fn totp(secret: &[u8], step: u64) -> u32;           // RFC 6238 SHA-1, 6 digits, 30 s
pub struct Slot { pub id: String /* cc-<8hex> */, pub secret: Zeroizing<[u8; 20]>, pub name: String,
                  pub last_step: Option<u64>, pub fails: Vec<u64>, pub locked_until_ms: Option<u64> }
pub struct CarCodes { pub enabled: bool, pub slots: Vec<Slot> }   // ≤ 16 slots
pub enum CcOutcome { Ok { step: u64 }, Wrong, Locked }
impl CarCodes {
    pub fn add_slot(&mut self, name: &str) -> Result<(String, String /* otpauth URI */), StateError>;
    pub fn remove_slot(&mut self, id: &str) -> bool;
    pub fn check(&self, slot: &str, code: &str, now_ms: u64) -> CcOutcome;      // no mutation
    pub fn apply(&mut self, slot: &str, outcome: &CcOutcome, now_ms: u64);       // single use, lockout
}
// ±1 step; matched step must be > last_step; reuse/older counts as a failure; 5 failures in a sliding
// 15 min lock for 15 min; locked answers car_code_locked without checking (SPEC-Q26).
```

### `caps` (I.4)

```rust
pub struct Caps { /* sliding windows of accept times, per bucket */ }
pub enum Bucket { All, Wake, HonkFlash, Opening, Tier2, SEdit, WarmupTest }
pub struct CapLimits { pub opening_per_h: u8 /* 0..=3, owner setting */ }
impl Caps {
    pub fn check(&self, buckets: &[Bucket], now_ms: u64, lim: &CapLimits) -> Result<(), Bucket>;
    pub fn record(&mut self, buckets: &[Bucket], now_ms: u64);
    pub fn used(&self, b: Bucket, now_ms: u64) -> u32;   // access_used_hour = used(Opening)
}
// All 10/min (every accepted envelope, system verbs included, SPEC-Q27), Wake 2/min,
// HonkFlash 4/10 min, Opening 0..=3/h, Tier2 6/h, SEdit 30/h, WarmupTest 6/h.
pub fn buckets(row: &Row, args: &Obj, tier: u8) -> Vec<Bucket>;
```

### `state` (D.3, D.5, I.3 persistence)

```rust
pub struct StateDir { root: PathBuf, pre_write: Option<Box<dyn Fn() -> io::Result<()> + Send + Sync>> }
impl StateDir {
    pub fn open(root: &Path) -> Result<Self, StateError>;   // creates 0700; does not create keys
    pub fn with_pre_write(self, f: impl Fn() -> io::Result<()> + Send + Sync + 'static) -> Self;
                                                           // later: /root/bin/remountfs_rw
    pub fn write_atomic(&self, name: &str, bytes: &[u8], mode: u32) -> Result<(), StateError>;
           // tmp in same dir (O_EXCL, mode) → write → fsync → rename → fsync dir
    pub fn load_pairing(&self) -> Result<Option<Pairing>, StateError>;
    pub fn load_state(&self) -> Result<PersistedState, StateError>;  // missing = fresh
    pub fn commit(&self, st: &PersistedState, delta: &Delta) -> Result<(), StateError>;
    pub fn put_result(&self, id: &Ulid, accepted: &[u8], final_: Option<&[u8]>) -> Result<(), StateError>;
    pub fn get_result(&self, id: &Ulid) -> Result<Option<CachedResult>, StateError>;
}
pub struct Pairing { pub car: String, pub vin_h: String, pub sm_key: PublicKey, pub sm_kid: String,
                     pub master_on: bool, pub groups: BTreeMap<Group, bool>, pub caps: CapLimits,
                     pub verified: bool }
pub struct PersistedState {
    pub last_seq: BTreeMap<String /* sm_kid */, u64>,
    pub ids: BTreeMap<Ulid, IdEntry>,     // seq, recv_ms, has_final, orphaned
    pub idem: BTreeMap<String, (Ulid, u64 /* recv_ms */)>, // 10 min, recorded on accept only (SPEC-Q24)
    pub caps: Caps,
    pub log_next_n: u64, pub log_head: String,
}
pub struct Delta { /* last_seq + received id, cache entries, idem insert, caps record, slot changes */ }
pub fn on_start(st: &mut PersistedState) -> Delta;  // marks received-without-final as orphaned (SPEC-Q30)
pub fn evict(st: &mut PersistedState, now_ms: u64); // keep newest 512 OR < 24 h; never evict non-final
                                                    // (SPEC-Q35, hard cap 4096)
```

Directory layout (default root configured by the caller; production `/mutable/sentry-mate-control`):

| File | Mode | Content |
|---|---|---|
| `pi.key` | 0600 | 32-byte Ed25519 seed |
| `pairing.json` | 0600 | `Pairing` |
| `state.json` | 0600 | `PersistedState` (small; rewritten whole) |
| `results/<ULID>` | 0600 | the signed `accepted` and `final` envelopes, length-prefixed |
| `carcodes.json` | 0600 | slots with secrets |
| `log/cmd.log`, `log/cmd.log.1` | 0600 | D.8 chain |

The directory must **never** be added to `crates/api/src/backup.rs`'s allow-list or the support bundle
(`crates/api/src/support.rs`); a test in piece 2 asserts both. Writes call the `pre_write` hook first (the Pi's
root filesystem may be read-only; `/mutable` is the writable partition, but the hook keeps the Pi's convention).

### `check` (I.3 pipeline)

Two phases so the caller can fsync the D.3 receipt before deciding anything that depends on it.

```rust
pub struct Clock { pub now_ms: u64, pub synced: bool }
pub struct LocalSettings { pub supported: fn(&Row) -> bool, /* firmware/feature flags, S verbs on/off */ }
pub struct Runtime { pub busy: bool, pub running: Option<Ulid> }

pub enum Admit {
    Drop(DropReason),                     // counted in status, logged as `dropped` in aggregate
    Cached(Vec<Vec<u8>>),                 // re-send the stored signed envelopes, nothing else
    RestartAnswer(Ulid),                  // received before a restart without final: failed/internal (D.3)
    Fresh { req: Req, delta: Delta },     // caller commits delta (last_seq + received) in one fsync
    BadReq { id: Ulid, seq: u64, delta: Delta }, // signed bad_args after the commit (SPEC-Q22)
}
pub fn admit(bytes: &[u8], pairing: &Pairing, st: &PersistedState, now_ms: u64) -> Admit;
// order: size, outer, t==req, kid==sm_kid, verify_strict, inner strict parse, v==1, car, vin_h,
// id cache hit → Cached / RestartAnswer, seq ≤ last_seq → Drop, else Fresh.

pub enum Verdict { Refuse { code: String, msg: Option<String> }, Expired, Accept(Plan) }
pub struct Plan { pub row: &'static Row, pub wake: Wake, pub window_s: u16, pub buckets: Vec<Bucket>,
                  pub cc_step: Option<(String, u64)> }
pub fn evaluate(req: &Req, pairing: &Pairing, st: &PersistedState, cc: &CarCodes, clock: Clock,
                local: &LocalSettings, rt: &Runtime) -> (Verdict, Delta);
// order: clock_unsynced; clock_skew (issued_ms > now+5 s); expired (now > exec_deadline_ms);
// blocked_verb; unknown_verb (unknown / internal / reserved / unsupported); window (deadline − issued >
// row window → bad_args); actor / idem presence (SPEC-Q25) / args with unknown-key refusal → bad_args;
// tier (below row tier → tier_too_low, above 2 → bad_args); cc only with tier 2 (else bad_args);
// control_off (ping/cancel/log-sync exempt, SPEC-Q23); group_off; car code (car_code_wrong /
// car_code_locked / car_code_required); Pi caps → rate_limited; idem → duplicate_of:<ULID>;
// busy. Accept records idem, caps and the slot step in the Delta.

pub enum Outcome { Drop, Cached, Refuse(String), Accept }
pub fn check(bytes: &[u8], ...) -> Outcome;  // admit+evaluate composed, for tests and vectors only
```

Ordering on the Pi for a fresh request: commit admit's delta → evaluate → commit evaluate's delta and the cached
signed `accepted` (or the signed refusal as final) → publish. For a final: reserve `log_n` → sign the `res`
with it → `put_result` → append the log entry → publish. On start, a cached final whose log entry is missing gets
its entry appended (repair), so the chain and the cache always agree.

### `log` (D.8)

```rust
pub struct CmdLog { dir: PathBuf, max_bytes: u64 /* 10 MiB */, keep: usize /* 2 files */ }
impl CmdLog {
    pub fn open(dir: &Path) -> Result<Self, StateError>;  // reads the tail, verifies the last line's hash
    pub fn append(&mut self, at_ms: u64, kind: LogKind) -> Result<LogEntry, StateError>;
           // n = last+1, prev = hex SHA-256(previous line bytes) (64 zeros for n=1), line + '\n', fsync;
           // rotates cmd.log → cmd.log.1 at 10 MiB (the old .1 is deleted)
    pub fn batch_from(&self, from_n: u64) -> Result<Vec<LogBatch>, StateError>; // ≤20 entries, ≤24 KiB
    pub fn verify(&self) -> Result<u64, ChainBreak>;      // for the support page and tests
}
```

## 3. Vectors

Written by us from the spec text (SPEC-Q1) in `crates/carlink/vectors/`: `fp.json`, `hash.json`,
`encoding.json`, `envelope.json`, `registry.json`, `park.json`, `cc.json`, `sched.json`, `log.json`. Each has
`"source":"pi-provisional"`. Seeds are fixed bytes (`[1;32]`, `[2;32]`, ...). A test in `tests/vectors.rs`
loads all of them through `include_str!` (it may use `serde_json` as a dev-dependency to read the vector files;
the code under test never does). Cases must include, at least: every D.1 number and duplicate-key refusal, a
negative under an unknown key, BOM, each size cap at cap and cap+1, a `t` mismatch, a non-canonical base64url
last character, a high-S / small-order signature refused by `verify_strict`, each I.3 refusal code in order
(one envelope that fails two checks proves the order), TOTP at steps −2..+2 and reuse, lockout and unlock, log
rotation with the chain continuing across files.

## 4. What a builder must know

- Never read the clock or the network inside this crate; tests run with fixed times.
- Never log or print seeds, TOTP secrets or the SM key text; `Debug` for key types prints only the kid.
- File modes are enforced on load as well as on create (a key file that is not 0600 is refused, not fixed).
- All persistent writes go through `StateDir::write_atomic`; never `std::fs::write` in this crate.
- `verify_strict`, never `verify`.
- Comparing ids, kids and `vin_h`: byte equality on the canonical text (lowercase hex, uppercase ULID).
- Every provisional rule carries `// SPEC-Q<n>`; when Sentry Mate answers a question, search for the tag.
- The S verbs (`sched-*`, `warmup-*`) are implemented as rows but reported unsupported until Q2–Q18 are settled.
- CI runs `cargo clippy --workspace --all-targets --locked -- -D warnings` and `cargo test --workspace --locked`,
  so new dependencies must be added to `Cargo.lock` in the same change.
