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

---

# Car control on the Pi: piece 2, the Sentry Mate link, status, system verbs and the local pages

Piece 2 connects the piece 1 library to Sentry Mate's broker and to the Pi's own web UI. It answers SM's
system verbs (`ping`, `cancel`, `log-sync`, `rotate-key`), publishes the signed status (D.7) and the D.8 log, and
gives the owner the local pages of B.2, B.3, B.5, B.6, B.7 and I.7. It **does not execute car verbs**: no
registry row other than the four system rows is "supported by this build", so every car verb is refused
`unknown_verb` by `check` (I.3) and the status `verbs` list holds only the system verbs. Piece 3 adds the BLE
executor and widens `supported`.

Spec sections used: B.2, B.3, B.5–B.7, C, D.3–D.9, G.5, G.6, I.1–I.3, I.7. New questions: Q43–Q55 in
`docs/car-control-questions.md`; code implementing them carries `// SPEC-Q<n>`.

Owner rules that shape everything below:

- **Off by default.** Nothing connects until the owner pairs on the Pi's local page. After pairing the link
  runs (B.2 step 4 needs it, SPEC-Q54), but the master switch "Accept commands from Sentry Mate" and every group
  are off, so only `ping`, `cancel` and `log-sync` can run (SPEC-Q23), none of which touches the car.
- **Keys only in the local UI.** No key, pairing record or car-code secret ever travels over MQTT. `rotate-key` is
  the one way the SM key changes remotely (B.3), signed by the current key, master on, car code when required.
- **Silent drops.** Bad signature, wrong car or VIN, a replayed or old `seq`: no reply, a counter, one local
  log line and one `dropped` log entry at most per minute (SPEC-Q50). (An expired deadline is not a drop: it gets a
  signed `expired`, I.3.)
- **Clock.** `check` gets `Clock { synced }` from the kernel NTP state; every envelope that reaches I.3's signed
  part is refused `clock_unsynced` until it is synced (D.4, SPEC-Q53).
- **Append-only log.** Every verified command gets its `cmd` entry (piece 1 order: reserve `n` → sign the final
  with `log_n` → `put_final` → append → publish). Pairing, unpairing, new Pi key, master off, car-code changes,
  rotations, drops and each start (`boot`) are logged too. The log survives unpair.

## P2.1 Layout

A module of `sentryusb-api` (like `winter_precondition`), not a new crate: it needs the config crate, the BLE
health helpers, the auth state and the router.

```
crates/api/src/mqtt_wire.rs        shared MQTT 3.1.1 codec + TLS open (moved out of sentry_mate_mqtt.rs)  [A]
crates/api/src/carlink/mod.rs      spawn(), Service (global), Paths, Env trait, link config persistence    [A]
crates/api/src/carlink/core.rs     Core: Store + CmdLog + PiKey; handle_req, system verbs, status, UI ops    [A]
crates/api/src/carlink/link.rs     the QoS 1 MQTT session, outbox, reconnect                                [A]
crates/api/src/carlink/env.rs      real Env: clock (adjtimex), VIN, gear, BLE state, version                [A]
crates/api/src/carlink/ui.rs       the facade types the routes use (View, requests, UiError)                [A]
crates/api/src/carlink/routes.rs   REST routes for the local page                                          [B]
crates/api/src/carlink/qr.rs       otpauth URI → SVG                                                        [B]
web/src/pages/settings/areas/CarlinkArea.tsx, carlink.rows.ts                                               [B]
web/src/components/settings/areas/carlink/*                                                                 [B]
```

`crates/sentryusb/src/main.rs`: `sentryusb_api::carlink::spawn();` inside the existing `if !args.dev { … }` block
next to `winter_precondition::spawn()`. In `--dev` the service is absent and every route answers 503
`not_running`.

New `sentryusb-api` dependencies, all already in `Cargo.lock`: `sentryusb-carlink` (path), `zeroize = "1"`,
`getrandom = "0.3"`, `webpki = { package = "rustls-webpki", version = "0.103", default-features = false,
features = ["alloc"] }` (SPKI of the leaf). Step B adds `qrcodegen = "1.8"` (new, no dependencies).

## P2.2 Where the state lives

Root: `format!("{}/sentry-mate-control", sentryusb_config::mutable_dir())` (production
`/mutable/sentry-mate-control`, mode 0700). `/mutable` is the Pi's writable partition, so `StateDir` gets no
pre-write hook (`None`); a missing `/mutable` makes `StateDir::new` fail and the service stays off (fail closed).

| Path (under the root) | Owner | Content |
|---|---|---|
| `state.json`, `pairing.json`, `settings.json`, `carcodes.json`, `results/`, `unpair.pending` | piece 1 `Store` | |
| `pi.key` | piece 1 `PiKey` | 32-byte seed, 0600 |
| `link.json` | piece 2 | `{"v":1,"url","user","pass","pin"}` (pin = 64 lowercase hex SPKI SHA-256 or absent), 0600, written with `fsutil::write_atomic` |
| `conn.json` | piece 2 | `{"v":1,"last_conn":"<16 chars>"}`: the `conn` of the latest connection whose first status the broker acknowledged, read as `prev_conn` (D.7, I.7, SPEC-Q57) |
| `unacked/<id>` | piece 2 | empty marker per cached final whose PUBACK has not arrived; re-published at start (SPEC-Q59) |
| `log/cmd.log`, `log/cmd.log.1` | piece 1 `CmdLog` | D.8 chain; never deleted by unpair |

The broker password is in `link.json`, not `sentryusb.conf`, because the config file is in every backup.

Exclusions (B.4, I.1), each with a test in step A:

- `backup.rs` collects a fixed list of files and never this folder: a test reads `include_str!("backup.rs")` and
  `include_str!("support.rs")` and asserts neither contains `sentry-mate-control`.
- `files.rs` serves `/mutable` in the web file manager: `is_path_allowed` returns `false` for the control root and
  everything under it, and `list_files` / `walk_dir` (zip download) skip that entry when listing `/mutable`. Tests:
  ls, download, zip of `/mutable`, mv/cp/delete into or out of the folder are all refused.

## P2.3 `Env`: what the service reads from the Pi

```rust
pub(crate) trait Env: Send + Sync + 'static {
    fn now_ms(&self) -> u64;                 // SystemTime, epoch ms
    fn clock_synced(&self) -> bool;          // D.4
    fn vin(&self) -> Option<String>;         // TESLA_BLE_VIN from sentryusb.conf, 17 chars, upper case
    fn car(&self, now_ms: u64) -> CarView;   // status inputs
    fn version(&self) -> String;             // ≤ 32 chars
}
pub(crate) struct CarView { pub ble: BleState, pub rssi: Option<i64>, pub vehicle: Vehicle }
```

Real `Env` (`env.rs`):

- **Clock synced:** `libc::ntp_adjtime` with `modes = 0` (read only): synced iff the call returns ≥ 0, the
  return is not `TIME_ERROR` (5) and `STA_UNSYNC` is clear in `status`. That is the value `timedatectl show -p
  NTPSynchronized` reports (timedated reads the same kernel state), without a process per envelope, and it goes
  false when something steps the clock (the telemetry daemon's `clock_sync` sets the time from the car), until NTP
  syncs again. It is read for every envelope and every status (SPEC-Q53). `/run/systemd/timesync/synchronized`
  is not used: it stays after a later step.
- **VIN:** `TESLA_BLE_VIN` (the VIN the Pi's BLE key is paired with; every authenticated BLE session is bound to
  it). Pairing is refused without one (SPEC-Q43).
- **Gear:** the telemetry daemon's gate file `/mutable/sentryusb-ble-gate.txt`, through the parser the Dashboard
  already uses (`ble.rs`: make `read_gate_status` and the age arithmetic of `fresh_gate_shift_state` `pub(crate)`,
  or add `pub(crate) fn gate_gear(now_s) -> Option<(String, i64 /*age s*/)>`). `P`/`R`/`N`/`D` → `vehicle.gear`
  with `gear_age_ms = age_s × 1000`; anything else (`unknown`, `absent`, no file) → gear absent. `asleep`,
  `user_present` and `bcs` are absent: nothing on the Pi caches them today (the body-controller read is held only
  in the daemon's memory); piece 3 fills them from its own reads (SPEC-Q49).
- **BLE:** `no_key` when `sentryusb_tesla_ble::keys::key_is_usable` is false; otherwise `connected` when the BLE
  health gate that guards the Pi's existing controls (`ble.rs`, `ble_health_allows_controls`, exposed as a
  `pub(crate)` blocking helper) passes, else `error`. `rssi` absent. `session` is `{vcsec:false,
  infotainment:false}`: this build opens no command session (SPEC-Q49).
- **Version:** `/opt/sentryusb/version`, else `/root/.sentryusb_version` (the reader in `support.rs`, made
  `pub(crate)`), trimmed and cut to 32 characters.

Tests use a `FakeEnv` with settable fields.

## P2.4 `Core` (synchronous, the only owner of the state)

```rust
pub(crate) struct Core { /* store: Store, log: CmdLog, key: Option<PiKey>, link: Option<LinkFile>,
                            conn: Option<ConnInfo>, drops: DropCounter, last_ping_ms, last_req_ms, ... */ }

pub(crate) enum Out {
    Res(Vec<u8>),                              // sealed t:"res"
    Log(Vec<u8>),                              // sealed t:"log" (one entry, or a log-sync batch)
    Status { epoch: u64, bytes: Vec<u8> },     // sealed t:"status" for that connection only
    LogSync { from_n: u64, upto_n: u64 },      // job for the async side (paced, P2.6)
}

impl Core {
    pub fn open(paths: &Paths, env: &dyn Env) -> Result<Core, CoreError>;
    pub fn link_config(&self) -> Option<LinkConfig>;          // None unless paired and link.json present
    pub fn begin_connection(&mut self, now_ms: u64) -> Result<ConnectPlan, CoreError>;
    pub fn handle_req(&mut self, bytes: &[u8], env: &dyn Env) -> Result<Vec<Out>, CoreError>;
    pub fn status(&mut self, env: &dyn Env) -> Result<Option<Out>, CoreError>; // None while not connected or not paired
    pub fn status_fingerprint(&self, env: &dyn Env) -> Vec<u8>;              // change detection (P2.6)
    pub fn flush_drops(&mut self, now_ms: u64) -> Result<Option<Out>, CoreError>;
    pub fn log_batch(&self, from_n: u64, upto_n: u64) -> Result<Option<Out>, CoreError>;
    // local UI operations: P2.8
}
```

`Core::open`: `StateDir::new(root, None)` → `Store::open(dir, now)` → `CmdLog::open(root/log)` →
`store.repair_log(&mut log)` (before any other append, piece 1 rule) → `PiKey::load(root/pi.key)` when paired
(an unreadable key is a `CoreError`; the service then shows it and never connects) → append `boot {version}`
while paired (an unpaired Pi has no one to publish it to).
Any error leaves the service in state `failed` with the message; nothing connects (fail closed).

`supported` for `check::Local` is `|row| row.is_system()` (`fn supported_this_build(row: &Row) -> bool`), and
the status `verbs` list is `registry::wire_verbs().filter(supported_this_build)` names, in registry order.
`Local { busy: false, sched_queue_full: false, supported: supported_this_build }`.

### `handle_req` (one inbound PUBLISH on `sentrymate-cmd/<car>/req`)

`check(bytes, &mut store, Clock { now_ms, synced }, &local)`, then:

| Outcome | What the Core does (in this order) |
|---|---|
| `Err(StateError)` | return `Err`: nothing is published and the link withholds PUBACK (P2.5, SPEC-Q47) |
| `Drop(r)` | `drops.count(r.as_str(), now)`; no output |
| `Cached { envelope }` | `[Out::Res(envelope)]` verbatim; nothing logged (D.8) |
| `RestartAnswer { head }` | final `failed`/`internal`, `msg = RESTART_MSG`, `fin` with `took_ms = 0`, `woke:false`, `attempts:0`, `before`/`after` `{}`; then the final sequence below |
| `Refuse { head, status, code, locked_slot }` | if `locked_slot`: append `car_code {what:"locked", slot}` and emit it; then the final sequence with that status/code |
| `Accept(a)` | sign `res accepted` (`at_ms` = now) → `store.put_accepted` → emit; run the system verb (below); then the final sequence |

**Final sequence** (piece 1's rule): `n = log.next_n()` → build `Res { status, code, msg, at_ms: now, fin:
Some(FinalInfo { took_ms: now − receipt, woke: false, attempts: 0, before: {}, after: {}, log_n: n }) }` →
`seal(Res)` → `store.put_final(id, env, &PendingCmd { log_n: n, at_ms, kind: Cmd {…} })` → `log.append(at_ms,
kind)` (must return entry `n`; anything else is an internal error and stops the service) → emit `Out::Res(final)`
then `Out::Log(batch of that one entry)`. Every appended entry is emitted as an `Out::Log` (I.7 "publish each
entry").

**System verbs** (no BLE, no Park gate, E.2):

- `ping {}` → `done`/`ok`; remember `last_ping_ms` for the page ("Sentry Mate checked this Pi N s ago").
- `cancel {ids}|{all}` → `done`/`ok`. Nothing runs in this build, so nothing is ended and no `kill` entry is
  written. Piece 3 plugs its executor's cancel in here (`Core::cancel_hook`).
- `log-sync {from_n}` → `done`/`ok`, then `Out::LogSync { from_n, upto_n: head n at this moment }`. The async
  side sends `batch_from(car, from, upto)` batches, ≤ 20 entries, ≤ 24 KiB, at most 1 per second (SPEC-Q29); a new
  `log-sync` replaces a running one (SPEC-Q51). From an `n` already rotated away, `batch_from` starts at the oldest
  kept entry (D.8).
- `rotate-key {new_pub,new_kid}` (T2; `check` already did master on, car code, caps): parse `new_pub` strictly; if
  it equals the pinned key → `done`/`already`; else `store.rotate_sm_key(new)` (**piece 2 adds this to
  `carlink::state`**: write `state.json` with `last_seq[new_kid] = 0` first, then `pairing.json` with the new
  `sm_pub`, then drop the old kid's `last_seq`; master switch, groups, car codes, `idem` and the id cache are kept,
  SPEC-Q52) → append `rotate {old_kid,new_kid,id}` → final `done`/`ok`. From the next envelope on, only the new
  key verifies; the status `sm_kid` is the new kid. A redelivery of the request (old key) is dropped at the `kid`
  check, so nothing is fetched by a repeat: a crash between the pin and the final gets the D.3 restart answer at
  the next start (SPEC-Q58), and an unacknowledged `done` is re-published at the next start (SPEC-Q59, SPEC-Q60).

### Drops

`DropCounter { from_ms, count, reasons: BTreeMap<&'static str, u64> }`. `flush_drops` (called every 60 s by the
service task) does nothing when `count == 0`; otherwise it writes one `tracing::warn!` line with the counts, appends
`dropped {count, from_ms, to_ms, reasons}`, emits it as `Out::Log`, and resets (SPEC-Q50). Envelope bytes are never
logged.

### Status (D.7)

Built from the Store, the log head, the current connection and `Env::car`:

```
car, vin_h            pairing
pi_kid                Pi key
sm_kid                pairing (the new one after a rotation)
conn, prev_conn, n    current ConnInfo; n starts at 1 per conn
pi_ms                 now
clock_synced          Env::clock_synced
control_on            settings.master_on
allow                 the switched-on groups, Group::SWITCHABLE order (SPEC-Q48)
ble, rssi, session    Env::car (session both false in this build)
vehicle               Env::car (gear + gear_age_ms only, see P2.3)
busy                  absent (no executor)
last_seq              store.last_seq(sm_kid)
access_used_hour      store.caps().used(Bucket::Opening, now)
car_code_slots        carcodes.slots().len(); car_code_required: carcodes.required
verbs                 system verbs only
warmup, sched_ver     absent (S not shipped, see the questions file intro)
version               Env::version
log_n                 log.head().n
```

`status_fingerprint` is the payload with `n`, `pi_ms` and `gear_age_ms` left out; the service publishes when it
differs from the last one sent on this connection (at most one per 2 s) and every 30 s regardless (C.1).

### Failures after the receipt and restarts (review fixes)

- Once `check` saved the receipt, any later error in `handle_req` is fatal (SPEC-Q62): the service stops (link off,
  outbox cleared) and the next open answers the id. `Core::open`, after `repair_log` and the `boot` entry,
  re-publishes the finals still marked in `unacked/` (DUP, SPEC-Q59) and gives every orphaned id its D.3 restart
  answer with its `cmd` entry (SPEC-Q58).
- The enrolment deadline uses `Env::mono_ms` (a clock that never steps), not the wall clock.

## P2.5 The carlink MQTT link (`link.rs`)

A separate connection from the telemetry client in `sentry_mate_mqtt.rs`, with its own login. Shared code moves to
`mqtt_wire.rs` (step A refactors; the telemetry client's tests must pass unchanged):

- `BrokerUrl`, `parse_broker_url`, `put_len`, `put_str`, `packet`, `pingreq_packet`, `puback_packet`,
  `connack_error`, `take_packet(buf, max)` (the limit becomes a parameter; it gains `Packet::PubAck { id }` and
  `Publish { dup, retain }` flags), `connect_packet(client_id, user, pass, keepalive, will: Option<Will>)` (the
  telemetry client passes `None`, so its bytes are unchanged), `subscribe_packet(id, topics, qos)`, new
  `publish_packet(topic, payload, qos, retain, dup, id)`, and `open(broker, verify: Verify)` with
  `enum Verify { WebPki, CertSha256([u8; 32]) /* telemetry */, SpkiSha256([u8; 32]) /* carlink */ }`.
- `SpkiSha256`: a `ServerCertVerifier` like `PinnedVerifier` that hashes
  `webpki::EndEntityCert::try_from(&der)?.subject_public_key_info()` (the full DER SEQUENCE). With a pin, only a
  leaf with that SPKI passes, whatever its name or issuer; the handshake signature is still checked. Without a pin:
  webpki roots plus the host name, as the telemetry client does ("system trust", I.2; SPEC-Q45). No ALPN (the
  telemetry client reaches SM's broker without it).

Connection (`LinkConfig { broker: BrokerUrl /* mqtts only */, user, pass: Zeroizing<String>, pin:
Option<[u8;32]>, car }`):

1. `ConnectPlan = Core::begin_connection(now)`: new `conn` (12 random bytes, base64url), `prev_conn` from
   `conn.json`; `n = 0`; `epoch += 1`; the will = `seal(Will { car, conn })` (≤ 512 B). `conn.json` is rewritten
   with the new `conn` once the broker acknowledged this connection's first status (`Core::first_status_acked`),
   so a connection that died before SM could learn its `conn` never becomes a `prev_conn` SM has not seen (C.2,
   SPEC-Q57).
2. TCP + TLS (15 s each), CONNECT: client id `smpi-<car>`, clean session, keepalive 30, user + password, will on
   `sentrymate-cmd/<car>/will`, will QoS 0, will retain 0 (C.1). CONNACK ≠ 0 → error text from `connack_error`.
3. SUBSCRIBE id 1, `sentrymate-cmd/<car>/req`, QoS 1, nothing else ever. SUBACK must grant `0x01`; anything else is
   an error ("The broker did not allow the command topic").
4. After SUBACK: the service publishes a status (n = 1), then the outbox is drained (step 6).
5. Inbound PUBLISH: topic must equal the req topic (another topic: PUBACK if QoS 1, ignore); QoS 2 → protocol
   error, close. The payload goes to the service, which runs `Core::handle_req` under `spawn_blocking` (timeout
   10 s); **PUBACK is sent only after it returned `Ok`**, i.e. after `check` persisted the receipt (D.3) and the
   results are in the outbox. On `Err` or timeout no PUBACK: the link closes the connection and backs off; the
   page shows "Could not save the command record" (SPEC-Q47). Requests are handled one at a time in arrival order.
   Inbound packets above 64 KiB close the connection (as today); envelope caps are `check`'s job.
6. Outbound: every `Out` goes into one `Outbox` (`Mutex<VecDeque<Msg>> + Notify`, shared with the service).
   `Msg { t: Topic, bytes, epoch: Option<u64>, dup: bool }`; topic `sentrymate-cmd/<car>/<t>`. All QoS 1, retain 0
   (no `sched` in this build; retain is set only for `t:"sched"` later). At most 16 in flight. Sending order: `res`
   first, then statuses, then `log`, with at most one `log` in flight, so a `log-sync` never delays an answer
   (I.3: `accepted` within 2 s) or a status. A status whose `epoch` is not the current connection's is discarded,
   never sent; one that waited more than 1 s is discarded and the service signs a fresh one (`LinkEvent::StatusStale`),
   so `pi_ms` is close to the moment it goes out (D.4 skew). Every write in the connected phase is bounded by the
   PUBACK limit (30 s), so a half-open uplink cannot stall the loop (ticks, the configuration channel); the socket
   also has TCP keepalive and `TCP_USER_TIMEOUT`. A final carries its id; its PUBACK clears its `unacked/` mark.
7. PUBACK clears the in-flight entry. No in-session resend: if a PUBACK is still missing after 30 s, the
   connection is treated as dead and closed. When a connection ends, its unacknowledged `res` and `log` messages
   go back to the front of the outbox, in order, marked `dup`; the next connection sends them with DUP = 1 and new
   packet ids. Unacknowledged statuses are dropped (each connection signs its own) (I.2, SPEC-Q46). SM keeps the
   first verified copy of each result (D.5) and the log is keyed by `n`, so a resend is harmless.
8. Outbox bound: 64 messages or 512 KiB. Over it, the oldest `log` message is dropped first (SM can `log-sync`),
   then the oldest `res`; the count is shown on the page. The outbox is in memory only. SM never re-publishes a
   `req`, so a lost final is never fetched by a duplicate id: finals whose PUBACK had not arrived before a Pi
   restart are re-published at the next start from the D.5 cache, with DUP = 1 (SPEC-Q59); log entries come back
   through `log-sync`. The paced `log-sync` hands over its next batch only when no `log` message is waiting.
9. Keepalive: PINGREQ every 25 s; 75 s without any packet from the broker closes the connection.
10. Reconnect: 1, 2, 4 … 60 s, plus a random 0–20 % of the step (at least 0–250 ms); back to 1 s after a
    connection that stayed subscribed for 60 s (`HEALTHY_AFTER`). Any uplink works: the link only needs outbound
    TCP. A new `LinkConfig` (or `None`) through a `watch` channel ends the current connection at once (DISCONNECT
    is sent first when the socket still works, so SM gets no will for an owner's change) and resets the backoff.
11. Never logged: the password, the will, envelope bytes. Errors are plain words for the page.

Link events to the service: `Off`, `Connecting`, `Up { epoch, broker }`, `Down { error, retry_in_ms }`,
`StatusStale { epoch }`. The TCP connect tries each resolved address in turn (IPv4 first) with its own share of the
15 s (at least 3 s), so a black-holed IPv6 route cannot use up the attempt.

## P2.6 The service (`mod.rs`)

```rust
pub fn spawn();                                        // reads Env::real(), opens Core, starts the tasks
pub(crate) fn service() -> Option<&'static Service>;   // set once by spawn(); None in --dev
pub(crate) struct Service { core: Mutex<Result<Core, String>>, env: Arc<dyn Env>, outbox: Arc<Outbox>,
                            link_cfg: watch::Sender<Option<LinkConfig>>, poke: Notify, conn: Mutex<ConnState>,
                            enrol: Mutex<Option<(String /*token*/, carcode::Pending, u64 /*expires_ms*/)>> }
#[cfg(test)] pub(crate) fn Service::for_tests(root: &Path, env: Arc<dyn Env>) -> &'static Service; // no tasks
```

Tasks (tokio): the link (`link::run(cfg_rx, host, outbox)`), and one service loop that `select!`s on: link
events; a 1 s tick (clock and gear changes are noticed by recomputing the status fingerprint; at most one status
per 2 s; a status every 30 s while up); `poke` (any UI change); a 60 s drop flush; the paced log-sync job. Every
`Core` call runs in `spawn_blocking` with the `std::sync::Mutex` held only inside it.

## P2.7 Pairing and the other local operations (`Core`, called through `Service`)

All are blocking and return the refreshed `View` (P2.9). Each mutation pokes the status. The link is reconfigured
where marked.

- **Preview** (no state change): `PublicKey::parse_pasted(text, SentryMate)` → `{fingerprint, kid}`; a `spk1:`
  text gives B.1's reverse wording "This is the Pi's key; paste the Sentry Mate key here".
- **Pair** (B.2 step 2), request `PairRequest { broker_url, user, pass, car, sm_key, spki_pin, fingerprint,
  confirm, replace_fingerprint, replace_confirm }`:
  1. `parse_broker_url(url, false)` (mqtts only); `user` 1..=128 printable ASCII; `pass` 1..=256 bytes; `car`
     matches the slug rule (SPEC-Q44: the page pre-fills it from a `carlink-<car>-<8 hex>` user name);
     `sm_key` by `parse_pasted`; `spki_pin` optional (P2.5 format, SPEC-Q45).
  2. `confirm` must be true **and** `fingerprint` must equal the computed fingerprint (the page sends back the one
     it showed, so a key edited after the preview cannot be saved under the old tick).
  3. Already paired: `replace_confirm` true and `replace_fingerprint` equal to the current SM fingerprint, else 409
     ("Replace the Sentry Mate this Pi trusts").
  4. `Env::vin()` → `keys::vin_h`; none → 409 "Set up Bluetooth with the car first (the Pi needs the car's VIN)".
  5. Link off (`link_cfg.send(None)`), outbox cleared (only once steps 1–4 passed: a form error leaves the link).
  6. `PiKey::load_or_create(root/pi.key)` (SPEC-Q55: an existing key is kept; New Pi key is the explicit action).
  7. Write `link.json.new`, forget the `unacked/` marks, delete `conn.json` (`prev_conn` absent on the first
     connection after pairing, D.7), `store.set_pairing(Some(Pairing { car, vin_h, sm_pub }))` (master and every
     group off, `last_seq` 0, SPEC-Q42, SPEC-Q63), then rename `link.json.new` to `link.json`. On a failure the
     `.new` file is removed; if the store already changed, `link.json` is removed too (no link: fail closed), so a
     pairing is never combined with another pairing's broker login.
  8. Append `pair {what:"paired", sm_kid, pi_kid}`.
  9. Link on with whatever `Core::link_config()` says now (also after a failure). The view now carries the `spk1:` text, its fingerprint and `vin_h` with "must
     match Sentry Mate".
- **Link update** (B.3 broker password rotation; also URL, user, pin): paired only; same checks as pair step 1;
  rewrite `link.json`; reconnect (outbox kept: same SM and keys).
- **Unpair** (I.1): link off (DISCONNECT), outbox cleared → `store.unpair()` (piece 1 wipe, SPEC-Q42; master
  and every group off, SPEC-Q63) → forget the `unacked/` marks → delete
  `link.json` and `conn.json` → append `pair {what:"unpaired", sm_kid}` (local only; nothing is published after
  unpair). The Pi key and the log stay.
- **New Pi key** (B.3): `PiKey::load_or_create(root/pi.key.new)` (fails if a stale `.new` is not a valid key file:
  it is removed first) → rename over `pi.key` → fsync the folder → append `pair {what:"pi_key_new", pi_kid}` →
  outbox cleared (it holds messages signed by the old key) → reconnect (the will is re-signed). Until the owner
  pastes the new `spk1:` into SM, SM marks the pairing `pi_key_mismatch`; the page says so.
  The link goes off first and back on with `Core::link_config()` afterwards, also when a write failed; the
  `unacked/` marks are forgotten (finals signed by the old key are never re-sent).
- **Reset** (SPEC-Q64): only while the state cannot be opened (otherwise 409, use Unpair); `confirm:true`. Link
  off, then `core::reset_state` removes `state.json`, `pairing.json`, `settings.json`, `carcodes.json`, the unpair
  marker, `link.json`, `conn.json`, `results/*` and `unacked/*`; `pi.key` and `log/` stay, each renamed aside
  (`*.broken-<ms>`) only if it cannot be read. The state is opened again (unpaired, all off) and the reset is logged
  as `pair {what:"unpaired"}`. The service also tries to open a failed state again by itself every 60 s.
- **Settings** (I.7): `master_on`, `groups` (only `Group::SWITCHABLE` names), `opening_per_h` 0..=3 through
  `store.set_settings`. Master on → off: append `kill {what:"master_off"}` (G.5; nothing to stop in this build).
  Status published at once (subject to the 2 s spacing).
- **Car codes** (B.5): begin `{label}` (1..=32 chars) → `begin_enrol(label, getrandom 4 bytes, getrandom 20
  bytes)`; the `Pending` is held in `Service.enrol` (one at a time, 10 min, zeroized when replaced or expired) and
  the answer is `{token, slot, uri, secret}` shown once. Finish `{token, code}` needs a synced clock (409
  `clock_unsynced` otherwise) → `store.enrol_finish` → append `car_code {what:"slot_added", slot}`. Remove → 
  `store.remove_slot` (the crate refuses the last slot while the switch is on: 409 "Turn off Require a car code
  first") → `car_code {slot_removed}`. Switch → `store.set_car_code_required` (needs a slot) → `car_code
  {switch_on|switch_off}`. Car codes work paired or not (Q42 keeps slots across pairings).
- **Log page**: newest first, `before_n` exclusive, `limit` ≤ 200: lines from `CmdLog::lines()` (both files),
  each with its parsed `n`, `at_ms`, `kind` and the raw line text; `more` when older entries exist.
  **Verify**: `CmdLog::verify()` → `{ok, entries}` or the break.

## P2.8 REST routes (`routes.rs`, step B)

All under `/api/carlink`, registered in `router.rs`. Every route:

- refuses with **403 `login_required`** when `!auth.auth_required()` (B.2: "if the Pi has no local login set,
  these pages are refused until one is set");
- requires a valid session cookie **even from loopback** (the BLE bridge relays requests to loopback; the
  integration access key is never accepted here): `auth.rs` gets `pub(crate) fn has_session(&AuthState,
  &Request) -> bool`; failure → 401;
- for POST/PUT/DELETE requires `Content-Type: application/json` (415 otherwise) and refuses a `Sec-Fetch-Site`
  of `cross-site` (403);
- runs the `Service` call in `spawn_blocking`; 503 `not_running` when `service()` is `None`;
- sets `Cache-Control: no-store`.

| Method and path | Body | Answer |
|---|---|---|
| `GET /api/carlink` | | `View` |
| `POST /api/carlink/pair/preview` | `{sm_key}` | `{fingerprint, kid, vin_h}` (`vin_h` null without a VIN) |
| `POST /api/carlink/pair` | `PairRequest` (P2.7) | `View` |
| `DELETE /api/carlink/pair` | `{confirm:true}` | `View` |
| `PUT /api/carlink/link` | `{broker_url?, user?, pass?, spki_pin?}` (`spki_pin:""` removes it) | `View` |
| `POST /api/carlink/pi-key` | `{confirm:true}` | `View` |
| `PUT /api/carlink/settings` | `{master_on?, groups?: {<name>: bool}, opening_per_h?}` | `View` |
| `POST /api/carlink/car-codes` | `{label}` | `{token, slot, uri, secret, qr_svg}` (`qr_svg` rendered by `qr.rs`) |
| `POST /api/carlink/car-codes/finish` | `{token, code}` | `View` |
| `DELETE /api/carlink/car-codes/{slot}` | | `View` |
| `PUT /api/carlink/car-codes/required` | `{on}` | `View` |
| `GET /api/carlink/log?before=<n>&limit=<k>` | | `{head_n, entries:[{n, at_ms, kind, line}], more}` |
| `GET /api/carlink/log/verify` | | `{ok, entries, error}` |

Errors: `{"error": "<plain words>", "code": "<code>"}` with 400 `bad_request`, 401, 403 `login_required`, 409
`conflict` / `clock_unsynced` / `not_paired`, 415, 500 `internal`, 503 `not_running`. Request bodies are parsed with
`serde_json` into structs with `deny_unknown_fields`.

As built (step B): the 401 is `unauthorized`, a cross-site change is 403 `cross_site`, a non-JSON change is 415
`unsupported_media_type`. A body may be empty where it has no fields (it reads as `{}`), but a change still needs the
JSON content type. `DELETE /car-codes/{slot}` takes `{}`. `GET /log` refuses any query key other than `before` and
`limit` (400); `limit` defaults to 50 and is clamped to 1..=200. The auth middleware's own 401 for a remote caller
without a session comes before these routes and carries no `code`. The routes are served by
`carlink::routes::routes()` (the running service) and `routes_from(Source::Fixed(..))` in tests.

## P2.9 `View` (the JSON the page reads)

```json
{"state":"ok","error":null,
 "paired":{"car":"c1","vin_h":"…","sm_kid":"…","sm_fingerprint":"XXXX-…","pi_key":"spk1:…","pi_kid":"…",
           "pi_fingerprint":"XXXX-…","vin_matches":true},
 "link":{"broker_url":"mqtts://…","user":"carlink-c1-…","spki_pin":"<hex>"},
 "connection":{"state":"connected","detail":"sm.example.com:443","since_ms":0,"retry_in_ms":null,
               "last_status_ms":0,"last_req_ms":0,"last_ping_ms":0,"outbox":0,"outbox_dropped":0},
 "clock_synced":true,"control_on":false,
 "groups":[{"name":"charging","on":false},"… the 9 of Group::SWITCHABLE, in that order"],
 "opening_per_h":3,
 "car_codes":{"required":false,"slots":[{"id":"cc-1a2b3c4d","label":"Anna","locked_until_ms":null}],"max":16},
 "verbs":["ping","cancel","log-sync","rotate-key"],
 "drops":{"count":0,"reasons":{}},
 "log":{"head_n":12},
 "vin_configured":true}
```

`state` is `"failed"` with `error` set when the service could not open its state; `paired`/`link` are `null` when
unpaired; `vin_matches` is `null` without a configured VIN and `false` when the configured VIN's `vin_h` differs
from the paired one (the page then says "The car's VIN changed since pairing. Pair again."). `connection.state` ∈
`off` | `connecting` | `connected` | `error`. Times are the Pi's epoch ms. The password and car-code secrets are
never in a `View`.

## P2.10 The page: Settings > Sentry Mate control (step B)

A tenth Settings area, id `sentry-mate-control`, name "Sentry Mate control" (listed after Integrations; its nav summary is empty, since its state is on its own routes; the page is
`pages/settings/areas/CarlinkArea.tsx`, the cards in `components/settings/areas/carlink/`; the spec has no combined
pairing text, so the form takes each value separately, SPEC-Q56) (`lib/settings/areas.ts`,
`registry.ts`, the area tests and the support `uiActions` list, which navigates only). It does **not** use the
config draft or the apply bar: each control calls its route and shows the returned `View`; the page polls `GET
/api/carlink` every 5 s while open.

Cards, top to bottom:

1. **Login required** (403 `login_required`): a callout "Set a web login first (Security & Privacy). Sentry Mate
   control can only be set up by someone signed in to this Sentry USB." with a link; nothing else is shown.
2. **Trust statement**: the whole B.6 statement, verbatim, and B.7's line ("To cut off the Pi completely: on the
   car's screen, Controls > Locks, remove the 'Sentry USB' key."). Above it, for this build: "This update answers
   only Sentry Mate's own checks (ping, cancel, log sync and key rotation). Car commands come in a later update."
3. **Pairing**. Unpaired: fields broker URL, user name, password, car (pre-filled from the user name), Sentry
   Mate key (`smk1:`), optional certificate pin. After the key is pasted the page calls preview and shows the
   fingerprint, the kid and a required checkbox "This matches the fingerprint Sentry Mate shows"; **Save** stays
   disabled until it is ticked. Paired: car, `vin_h` with "must match Sentry Mate", the Sentry Mate fingerprint,
   the Pi key `spk1:` text with Copy and its fingerprint ("Paste this into Sentry Mate's pairing dialog"), the
   connection line ("Connected to … since …" / "Connecting…" / the error and next retry), "Sentry Mate last checked
   this Pi …" (`last_ping_ms`), the clock ("Clock not synced yet: every command is refused until it is"), the
   outbox and drop counts. Buttons: **Change broker password** (URL, user, password, pin), **Pair again** (the
   form plus the old fingerprint and the second required checkbox "Replace the Sentry Mate this Pi trusts"),
   **New Pi key** (confirm dialog: "Sentry Mate will reject this Pi until you paste the new key there"), **Unpair**
   (confirm dialog: "Removes the pairing, the command records and every car code. The Pi's log stays.").
4. **Control** (shown when paired): the master switch "Accept commands from Sentry Mate" (default off; hint "Off
   stops any command at once. No code is needed to turn it off."), then one switch per group with the E.4 verb
   list as hint ("Charging: charge port, charging start and stop, charge limit and current", …; "Schedules: also
   shares the schedules with Sentry Mate, in a later update"), all default off, disabled while the master switch is
   off; "Opening commands per hour" segmented 0 / 1 / 2 / 3 ("Unlock, frunk, trunk, doors, tonneau, windows vent,
   sunroof, HomeLink and remote start. It can be lowered, never raised above 3."); and the line "The allow list is
   a policy, not a lock: the Pi's key in the car is a full key."
5. **Car codes**: the switch "Require a car code for risky commands" (default off; disabled with "Add a person
   first" while there is no slot), the warning from B.6 when off, the slot list (label, id to give Sentry Mate's
   admin, "Locked until …") with Remove (the last one while the switch is on shows "Turn off Require a car code
   first"), and **Add person**: label → the QR (`qr_svg` as an `<img src="data:image/svg+xml;base64,…">`, never as
   inner HTML) and the base32 secret, shown once, with "Scan this into an authenticator app, then type the code
   it shows" and a 6-digit field to finish. Closing the dialog drops the secret from memory.
6. **Pi log**: newest first, 50 per page with "Older", each line `n`, time, kind and its fields, the raw line on
   expand; **Check the chain** calls verify and shows "Chain intact (N entries)" or the break.

## P2.11 Build plan

### Step A: backend service, MQTT link, status, system verbs, log

1. `mqtt_wire.rs` extracted from `sentry_mate_mqtt.rs` with the additions of P2.5 (will, QoS 1 subscribe, publish,
   PUBACK parse, DUP/retain flags, packet limit parameter, `Verify::SpkiSha256`). Existing telemetry tests unchanged
   and passing.
2. `carlink::state`: add `Store::rotate_sm_key` (P2.4) with a crash-order test.
3. `carlink/{env.rs, core.rs, ui.rs}`: `Env` + real/fake implementations; `Core` (open with repair and `boot`,
   `handle_req`, system verbs, status, drops, log batches, every P2.7 operation); `ui.rs` types exactly as P2.8 and
   P2.9 (`serde::Serialize` / `Deserialize` with `deny_unknown_fields`) and `UiError { status: u16, code: &'static
   str, message: String }`.
4. `carlink/link.rs` and `carlink/mod.rs` (`spawn`, `service`, `Service` methods below, the service loop).
5. `main.rs` spawn; `files.rs` exclusion; `ble.rs` and `support.rs` helpers made `pub(crate)`.
6. Tests: Core with `FakeEnv` and fixed seeds (pair → signed status verifies with the Pi key, `verbs` = system,
   `control_on:false`, `allow:[]`; `ping` with master off → `accepted` then `done`, `log_n` = the `cmd` entry;
   duplicate id → cached final only; old seq, bad signature, wrong car → no output, counted, one `dropped` entry
   per flush; `lock` → only a final `refused`/`unknown_verb`, no caps counted; unsynced clock →
   `clock_unsynced`; `rotate-key` master off → `control_off`, master on → pinned, next envelope under the old key
   dropped, status `sm_kid` new; car-code switch on + `rotate-key` without `cc` → `car_code_needed`; `log-sync`
   batches; a received id without final + reopen → restart answer; unpair keeps the log and the Pi key). Link
   against a fake broker (the existing test harness): CONNECT flags, client id `smpi-c1`, keepalive 30, will
   topic/QoS 0/retain 0 and a will that verifies; SUBSCRIBE exactly the req topic at QoS 1; status first after
   SUBACK; PUBACK only after the host returned; no PUBACK and a reconnect when the host fails; unacked `res` re-sent
   with DUP=1 after a reconnect, statuses not; retain never set; SUBACK `0x00`/`0x80` → error and backoff; SPKI pin
   accepted and refused (rcgen); 30 s without PUBACK closes. Exclusion tests (P2.2). Clock: the `ntp_adjtime`
   decoding on given `timex` values.

Interface A provides to B (all blocking, call from `spawn_blocking`; `View` etc. from `ui.rs`):

```rust
pub(crate) fn service() -> Option<&'static Service>;
impl Service {
    pub fn view(&self) -> View;
    pub fn preview_sm_key(&self, sm_key: &str) -> Result<KeyPreview, UiError>;
    pub fn pair(&self, req: PairRequest) -> Result<View, UiError>;
    pub fn unpair(&self) -> Result<View, UiError>;
    pub fn set_link(&self, req: LinkUpdate) -> Result<View, UiError>;
    pub fn new_pi_key(&self) -> Result<View, UiError>;
    pub fn set_settings(&self, req: SettingsUpdate) -> Result<View, UiError>;
    pub fn cc_begin(&self, label: &str) -> Result<EnrolStart, UiError>;      // {token, slot, uri, secret}
    pub fn cc_finish(&self, token: &str, code: &str) -> Result<View, UiError>;
    pub fn cc_remove(&self, slot: &str) -> Result<View, UiError>;
    pub fn cc_required(&self, on: bool) -> Result<View, UiError>;
    pub fn log_page(&self, before_n: Option<u64>, limit: usize) -> Result<LogPage, UiError>;
    pub fn log_verify(&self) -> LogVerify;                                  // {ok, entries, error}
    #[cfg(test)] pub fn for_tests(root: &Path, env: Arc<dyn Env>) -> &'static Service;
}
pub(crate) fn has_session(auth: &AuthState, req: &Request) -> bool;         // auth.rs
```

`EnrolStart.uri` and `.secret` are `Zeroizing<String>` serialized once into the response.

### Step B: REST routes and the web page

1. `carlink/routes.rs` (P2.8) and `carlink/qr.rs` (`qrcodegen`, ECC medium, SVG with one `<path>`), routes in
   `router.rs`.
2. Route tests with `AuthState::for_tests` and `Service::for_tests` on a temp dir: no login set → 403
   `login_required`; loopback without a cookie → 401; pair without the tick or with a stale fingerprint → 400;
   re-pair without the replace tick → 409; settings round trip; car-code begin/finish with a TOTP computed from the
   returned secret; last slot removal while required → 409; finish while the clock is unsynced → 409; log page and
   verify; no response contains the password.
3. Web: `CarlinkArea.tsx`, `carlink.rows.ts`, `components/settings/areas/carlink/{api.ts, TrustStatement.tsx,
   PairingCard.tsx, ControlCard.tsx, CarCodesCard.tsx, PiLogCard.tsx}`; `api.ts` validates every field of `View`
   like `HomeAssistantConnections` does. Vitest: the login-required state; Save disabled until the fingerprint box
   is ticked; the replace box on a re-pair; the B.6 text present verbatim; group switches disabled while the master
   is off; the area list (now ten) and `uiActions` tests updated.
