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
pub enum Bucket { All, Opening, Tier2 }
pub struct Limits { pub opening_per_h: Option<u32>, pub risky_per_h: Option<u32>, pub all_per_min: Option<u32> }
                                                         // the owner's, None (no limit) by default (SPEC-Q126)
impl Caps {
    pub fn full(&self, buckets: &[Bucket], now_ms: u64, limits: &Limits) -> Option<Bucket>;
    pub fn record(&mut self, buckets: &[Bucket], now_ms: u64);
    pub fn used(&self, b: Bucket, now_ms: u64) -> usize;   // access_used_hour = used(Opening)
}
// All per minute (every accepted envelope but the seven exempt commands, SPEC-Q126: ping, cancel, log-sync, lock,
// trunk-stop, tonneau stop, warmup-test-stop), Opening and Tier2 per hour. Empty for the exempt ones.
pub fn buckets(r: &Resolved) -> Vec<Bucket>;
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
| `state.json`, `pairing.json`, `settings.json`, `limits.json`, `carcodes.json`, `results/`, `unpair.pending` | piece 1 `Store` | |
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
limits                settings.limits, always sent; a limit that is not set is left out (Q126)
car_code_slots        carcodes.slots().len(); car_code_required: carcodes.required
verbs                 system verbs only
warmup, sched_ver     absent (S not shipped, see the questions file intro)
version               Env::version
log_n                 log.head().n
```

`status_fingerprint` is the payload with `n`, `pi_ms` and the readings' ages left out; the service publishes when it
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
  off, then `core::reset_state` removes `state.json`, `pairing.json`, `settings.json`, `limits.json`, `carcodes.json`, the unpair
  marker, `link.json`, `conn.json`, `results/*` and `unacked/*`; `pi.key` and `log/` stay, each renamed aside
  (`*.broken-<ms>`) only if it cannot be read. The state is opened again (unpaired, all off) and the reset is logged
  as `pair {what:"unpaired"}`. The service also tries to open a failed state again by itself every 60 s.
- **Settings** (I.7): `master_on`, `groups` (only `Group::SWITCHABLE` names), `limits` (`opening_per_h` and `risky_per_h`
  0..=100, `all_per_min` 1..=100; a name left out stays, `null` is "No limit"; Q126) and `relock_s` 30..=300, through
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
| `PUT /api/carlink/settings` | `{master_on?, groups?: {<name>: bool}, limits?: {opening_per_h?, risky_per_h?, all_per_min?}, relock_s?, settings_rev?}` | `View` (see "The settings revision") |
| `POST /api/carlink/car-codes` | `{label}` | `{token, slot, uri, secret, qr_svg}` (`qr_svg` rendered by `qr.rs`) |
| `POST /api/carlink/car-codes/finish` | `{token, code}` | `View` |
| `DELETE /api/carlink/car-codes/{slot}` | | `View` |
| `PUT /api/carlink/car-codes/required` | `{on}` | `View` |
| `GET /api/carlink/log?before=<n>&limit=<k>` | | `{head_n, entries:[{n, at_ms, kind, line}], more}` |
| `GET /api/carlink/log/verify` | | `{ok, entries, error}` |

Errors: `{"error": "<plain words>", "code": "<code>"}` with 400 `bad_request`, 401, 403 `login_required`, 409
`conflict` / `clock_unsynced` / `not_paired` / `stale`, 415, 500 `internal`, 503 `not_running`. Request bodies are parsed with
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
 "limits":{"opening_per_h":null,"risky_per_h":null,"all_per_min":null},
 "car_codes":{"required":false,"slots":[{"id":"cc-1a2b3c4d","label":"Anna","locked_until_ms":null}],"max":16},
 "verbs":["ping","cancel","log-sync","rotate-key"],
 "drops":{"count":0,"reasons":{}},
 "log":{"head_n":12},
 "vin_configured":true,
 "settings_rev":"<32 hex>-4"}
```

`state` is `"failed"` with `error` set when the service could not open its state; `paired`/`link` are `null` when
unpaired; `vin_matches` is `null` without a configured VIN and `false` when the configured VIN's `vin_h` differs
from the paired one (the page then says "The car's VIN changed since pairing. Pair again."). `connection.state` ∈
`off` | `connecting` | `connected` | `error`. Times are the Pi's epoch ms. The password and car-code secrets are
never in a `View`.

### The settings revision

So that an "on" that comes late never undoes a newer "off", the view carries `settings_rev`, the revision of the master
switch, the groups, the limits and `relock_s`. It is null while the state is `failed`.

- **What needs it.** `PUT /api/carlink/settings` sends back the `settings_rev` of the view the change was made on. With any
  other value the Pi answers 409 `stale` "The settings changed in the meantime. Check what this page shows now, then try
  again" and saves nothing. This holds for every change but a request that only turns the master switch or groups off: that
  is always taken, with an old revision or none. A request that mixes an "off" with anything else needs the revision.
- **A page without it** (test.61 and the builds before the revision): its "off" works; the rest gets 409 `stale` "This page is
  from an older version. Reload it, then try again". To let it work as before would keep the late "on".
- **What moves it** (`Core::settings_moved`): every accepted settings change, an "off" that changes nothing too (so an "on"
  sent before it is stale), pairing, pairing again and unpair. It moves before the first write, so a change that fails half
  way moved it as well. A refused request does not move it. Sentry Mate cannot change these settings: `rotate-key` keeps
  them, so it moves nothing.
- **Where it lives.** Only in memory, in `Core`: 128 random bits drawn at every open of the state, then a counter that only
  goes up. A restart, the reset, a reopen after a failure, and a downgrade and back all open the state again, so they start
  from a new random value and no value an old page still holds can come back. Nothing is written, so a file that is
  restored, deleted or older cannot repeat one either.
- **The answer** of a settings change is made under the lock that made the change, so it carries the change's own revision
  and never that of a newer "off" from another page. It also carries `settings_rev_was`, the revision the change was made on
  top of (only this answer has it). An "off" is taken on any revision, so without it a page could not see that another page
  changed something in between, and would send an "on" from before that with the new revision.

The page (`useChanges.ts`) sends its changes one after the other, each with the revision of the state shown at the press,
moved on over the page's own changes only: from `settings_rev_was` to `settings_rev` of each answer, in whatever order the
answers come. With another page's change in between the steps do not join, so the change gets the 409. A read is not used
while a change waits. Master off goes out at once and takes back every
"on" from before it; leaving the area takes back an "on" that was not sent. An "off" is sent a second time only when the
first got no answer at all and nothing was switched since. After a failed change the page reads the state again; it never
sends an "on" again by itself. To an older Pi, whose view has no `settings_rev`, it sends none.

Tests: `an_on_that_comes_after_a_newer_off_is_refused`, `with_two_tabs_only_an_off_passes_on_old_settings`,
`the_answer_to_a_change_names_the_revision_it_was_made_on_top_of`,
`a_page_without_a_revision_can_only_turn_things_off`, `unpair_and_a_new_pairing_make_an_on_stale`,
`a_restart_makes_every_old_page_stale_and_never_repeats_a_revision`, `an_answer_never_carries_the_revision_of_a_newer_off`,
`a_change_that_fails_half_way_moves_the_revision_and_a_refused_one_does_not`, `a_reopened_or_reset_state_has_a_new_revision`,
and the races in `CarlinkArea.test.tsx`.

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
   off; the line "The allow list is
   a policy, not a lock: the Pi's key in the car is a full key."; and a part **Limits** with "Opening commands per
   hour", "Risky commands per hour" and "All commands per minute", each "No limit" or a number (Q126).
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

---

# Car control on the Pi: piece 3, the BLE executor and the car verbs

Piece 3 makes the Pi run Sentry Mate's car verbs: every E.3 row except the S rows (`sched-*`, `warmup-*`, piece 4)
and the four system rows (piece 2). It adds typed command builders and reads to `crates/tesla_ble` (build step
**B1**) and the serial executor, the Park gate, the result fields and the I.6 side effects to
`crates/api/src/carlink` (build step **B2**).

Spec sections used: D.3 (deadline, `est_ms`), D.6 (`before`, `after`, `attempts`, `woke`, `took_ms`, codes), E (all),
G.5 (local switch off), I.4 to I.6, K.1 (Park gate). New questions: Q65 to Q85 in `docs/car-control-questions.md`;
code that implements them carries `// SPEC-Q<n>`.

Owner rules that shape everything below (none may be weakened by an implementation choice):

- **Park, fresh.** Every verb except `wake` runs only when the E.2 gate passes on reads made for this command:
  the BCS read (and the GVD.Drive read when the car is awake) finished at most 2 s before **each** BLE action send,
  the GVD read started after `accepted`, and the gate runs again before every retry. Never cached data: not the
  telemetry gate file, not the status cache, not a read from an earlier attempt that has gone stale.
- **Deadline.** No BLE send (the wake, the action, any retry) starts unless `now + est_ms ≤ exec_deadline_ms`
  (3000 VCSEC, 5000 infotainment). The check is repeated inside the BLE session task right before the frame is
  written, so a slow reconnect or handshake cannot carry a send past it.
- **The car's answer decides.** Every send's reply is decoded and classified; a refusal is `refused`/`car_refused`
  with the car's own reason. Nothing is reported `done` without an OK reply.
- **Closures** are explicit OPEN(3), CLOSE(4) or STOP(2). There is no way to build MOVE(1).
- **BLOCK verbs are unreachable**: not in the registry (piece 1), and no builder exists for their messages
  (`EraseUserDataAction` VA#72, VA#79, VA#89, `removeAllImpermanentKeys` WL.16, ROLE_OWNER/ROLE_FM key adds, MOVE).
  The IPC protocol carries a typed command, never raw protobuf bytes, so the daemon cannot be asked for them either.
- **Auto-relock** 60 s after `unlock` (owner setting 30..=300 s); **remote-start re-lock** after 120 s without D.
- **Sentry hold**: a remote `sentry-off` writes a persistent hold that keep-awake's `sentry-ensure`, the daemon's
  in-band hold and `run/awake_start` respect.
- **Off by default.** Nothing changes for an owner who has not paired, turned the master switch on and turned a
  group on. The relock and the hold only ever follow a command the owner allowed.

## P3.1 Where it runs

The BLE adapter, the radio lock and the warm `PersistentSession` belong to the telemetry daemon. Every existing
command reaches the car the same way: the API runs `/root/bin/sentryusb-ble-action <verb>`, which sends one line to
the daemon's socket `/tmp/sentryusb-telemetry.sock` (fast path) or, when no daemon listens, opens its own
`PersistentSession` (direct fallback). Piece 3 keeps that route and that ownership:

```
SM ──MQTT──▶ api: carlink Service ─▶ Core (check, sign, log)        state, signing, log, timers: api process
                     │ Out::Run(job)
                     ▼
              exec::run (tokio task, serial, depth 1)  ── Park gate (sentryusb_carlink::park), deadline,
                     │ CarPort (JSON lines)                retries, before/after, side effects
                     ▼
   /root/bin/sentryusb-ble-action carlink-lease   (child process, stdin/stdout)
          │ socket up?  yes ─▶ "carlink-lease\n" on /tmp/sentryusb-telemetry.sock ─▶ daemon main loop
          │             no  ─▶ own PersistentSession (direct, same code)
          ▼
   tesla_ble::carlink::lease::serve_op(session, op)   ◀── the only code that touches BLE for carlink
```

**Why a lease.** The gate read and the send must be at most 2 s apart. The daemon serves the socket from its main
`select!`, between sampler ticks that can last many seconds, so a gate read and a send made as two separate IPC
requests could have a whole tick between them. A **lease** is one IPC connection during which the daemon's main loop
serves only that connection's operations, one after another, and runs no tick; it ends on `bye`, on EOF, after 10 s
without an operation, or after 150 s in all. The executor holds one lease for a whole command (before read, wake,
gate reads, sends, after read). The gate decision itself stays in the API (`sentryusb_carlink::park::gate`, the code
the piece 1 vectors test); the daemon never decides whether a command may run, it only reads and sends.

The session task makes the last check: the `send` and `wake` operations carry `not_after` (absolute
`CLOCK_MONOTONIC` ms) and the lease's cancel flag, and `PersistentSession` refuses to write the frame when either says
no (P3.3). The executor sets `not_after = min(gate_finished + 2000, deadline_mono − est_ms)`, so neither the
freshness rule nor the deadline can be broken by a reconnect, a handshake or a queued keepalive.

A lease holds the telemetry loop for at most a command's window plus its after-read (≤ 105 s for the 90 s rows, in
practice a few seconds). The relock watcher uses short leases (one BCS read, or one read plus one send) so telemetry
runs between its polls.

## P3.2 The verb map

Legend. **Dom**: V = VCSEC (`Domain::VehicleSecurity`, `est_ms` 3000, works asleep), I = infotainment
(`Domain::Infotainment`, `est_ms` 5000). **Message**: VA#n = `CarServer.VehicleAction` oneof field n in
`proto/car_server.proto`; RKE n = `VCSEC.RKEAction_E` value in `UnsignedMessage.RKEAction` (field 2); CMR.f=m =
`VCSEC.ClosureMoveRequest` field f set to `ClosureMoveType_E` m in `UnsignedMessage.closureMoveRequest` (field 4); WL.f =
`VCSEC.WhitelistOperation` oneof field f in `UnsignedMessage.WhitelistOperation` (field 16). VCSEC actions are sent
signed (as `wake_vehicle` is today). **Src**: where `before`/`after` come from (BCS = VCSEC `VehicleStatus`,
unauthenticated, no wake; C/Cl/Clo/Loc/M/SW = GVD `charge_state`/`climate_state`/`closures_state`/`location_state`/
`media_state`/`software_update_state`, from `GetVehicleData` fields 2/3/8/7/15/17). **Target**: the state that makes
the result `already` (P3.4 step 9). **Rep**: S = safe to resend after an ambiguous outcome, 1 = never resent after
one (P3.4). **Proto**: whether every message and field is in this repo's protos (all from `vehicle-command`, already
vendored in `crates/tesla_ble/proto/`).

| verb | Dom | message and fields | Src → state keys | target | Rep | Proto |
|---|---|---|---|---|---|---|
| `wake` | V | RKE 30 (existing `wake_vehicle`) | BCS → `asleep` | asleep=false | S | yes |
| `lock` | V | RKE 1 (`RKE_ACTION_LOCK`) | BCS → `locked` | true | S | yes |
| `unlock` | V | RKE 0 (`RKE_ACTION_UNLOCK`) | BCS → `locked` | false | S | yes |
| `auto-secure` | V | RKE 29 (`RKE_ACTION_AUTO_SECURE_VEHICLE`); Model X only (Q77) | BCS → `locked`, `doors_open` | locked=true, doors_open=0 | 1 | yes |
| `remote-start` | V | RKE 20 (`RKE_ACTION_REMOTE_DRIVE`) | Clo → `drive_enabled` (`remote_start` 116) | — | 1 | yes |
| `frunk-open` | V | CMR.6 (`frontTrunk`)=OPEN | BCS → `frunk_open` | true | S | yes |
| `trunk-open` | V | CMR.5 (`rearTrunk`)=OPEN | BCS → `trunk_open` | true | S | yes |
| `trunk-close` | V | CMR.5=CLOSE | BCS → `trunk_open` | false | S | yes |
| `trunk-stop` | V | CMR.5=STOP | BCS → `trunk_open` | — | S | yes |
| `door-open` / `door-close` | V | CMR.1..4 =OPEN/CLOSE | BCS → `doors_open` | — | S | yes, but **unsupported in this build** (Q72) |
| `tonneau` | V | CMR.8 (`tonneau`)=OPEN/CLOSE/STOP by `action` | BCS → `tonneau_open` | open→true, close→false | S | yes |
| `charge-port-open` | I | VA#62 `ChargePortDoorOpen{}` (existing) | BCS `chargePort` → `charge_port_open` | true | S | yes |
| `charge-port-close` | I | VA#61 `ChargePortDoorClose{}` (existing) | BCS → `charge_port_open` | false | S | yes |
| `charge-cable-unlatch` | I | VA#62 `ChargePortDoorOpen{}`; precondition plugged in (Q71) | C `charge_port_latch` → `cable_latched` | false | S | yes (no dedicated message, Q71) |
| `charge-start` / `-stop` | I | VA#6 `ChargingStartStopAction{start}` / `{stop}` (existing) | C `charging_state` → `charging` | true / false | S | yes |
| `set-charge-limit` | I | VA#5 `ChargingSetLimitAction{percent=pct}` (existing) | C `charge_limit_soc` → `limit_pct` | pct | S | yes |
| `set-charging-amps` | I | VA#43 `SetChargingAmpsAction{charging_amps=amps}` (existing) | C `charge_current_request` → `amps` | amps | S | yes |
| `nearby-chargers` | I | VA#23 `GetNearbyChargingSites{radius,count}` | — | — | S | yes, but **unsupported in this build** (Q76) |
| `climate-on` / `-off` | I | VA#10 `HvacAutoAction{power_on, manual_override=false}` (existing) | Cl `is_climate_on` → `hvac_on` | on | S | yes |
| `climate-set-temp` | I | VA#14 `HvacTemperatureAdjustmentAction{driver_temp_celsius=driver_dc/10, passenger_temp_celsius=(passenger_dc or driver_dc)/10, level=TEMP_MAX}` (existing builder, two values) | Cl `driver_temp_setting` → `set_dc` | driver_dc | S | yes |
| `defrost-max` | I | VA#12 `HvacSetPreconditioningMaxAction{on, manual_override=false}` (existing) | Cl `defrost_mode` → `defrost_on` | on | S | yes |
| `battery-precondition` | I | VA#731429 `ManualPreconditioningAction{start}` / `{stop}` (existing, Q78) | C `manual_precon_status` → `precond_on` | on | S | yes |
| `seat-heater` | I | VA#36 `HvacSeatHeaterActions{[ {level, position} ]}`: level 0..3 → `SEAT_HEATER_OFF/LOW/MED/HIGH`; seat fl,fr,rl,rc,rr,3l,3r → `CAR_SEAT_FRONT_LEFT/FRONT_RIGHT/REAR_LEFT/REAR_CENTER/REAR_RIGHT/THIRD_ROW_LEFT/THIRD_ROW_RIGHT` | Cl `seat_heater_<seat>` → `seat_level` | level | S | yes |
| `seat-cooler` | I | VA#49 `HvacSeatCoolerActions{[ {seat_cooler_level, seat_position} ]}`: level 0..3 → `Off(1)/Low(2)/Med(3)/High(4)`; fl→`FrontLeft(1)`, fr→`FrontRight(2)` | Cl `seat_fan_front_left/right` → `seat_cool` | level | S | yes |
| `auto-seat-climate` | I | VA#48 `AutoSeatClimateAction{carseat:[{on, seat_position FrontLeft(1)/FrontRight(2)}]}` | Cl `auto_seat_climate_left/right` → `auto_seat` | on | S | yes |
| `steering-heater` | I | VA#13 `HvacSteeringWheelHeaterAction{power_on=on}` | Cl `steering_wheel_heater` → `wheel_heat` | on | S | yes |
| `climate-keeper` | I | VA#44 `HvacClimateKeeperAction{ClimateKeeperAction off→Off(0), keep→On(1), dog→Dog(2), camp→Camp(3); manual_override=false}` (Q80) | Cl `climate_keeper_mode` → `keeper` | mode | S | yes |
| `bioweapon-mode` | I | VA#35 `HvacBioweaponModeAction{on, manual_override=false}` | Cl `bioweapon_mode_on` → `bioweapon` | on | S | yes |
| `cabin-overheat` | I | VA#50 `SetCabinOverheatProtectionAction{on, fan_only}` | Cl `cabin_overheat_protection` → `cop` | off / on / fan_only | S | yes |
| `cop-temp` | I | VA#66 `SetCopTempAction{copActivationTemp low→Low(1), medium→Medium(2), high→High(3)}` | Cl `cop_activation_temperature` → `cop_level` | level | S | yes |
| `windows-vent` | I | VA#34 `VehicleControlWindowAction{vent}` | Clo `window_open_*` → `windows_open` | — | S | yes |
| `windows-close` | I | VA#34 `VehicleControlWindowAction{close}` | Clo → `windows_open` | false | S | yes |
| `sunroof` | I | VA#32 `VehicleControlSunroofOpenCloseAction{vent / open / close}` (no level field set) | Clo `sun_roof_percent_open` → `sunroof_pct` | close→0 | S | yes |
| `sentry-on` / `-off` | I | VA#30 `VehicleControlSetSentryModeAction{on}` (existing) | Clo `sentry_mode_state` → `sentry_on` | on | S | yes |
| `honk` | I | VA#27 `VehicleControlHonkHornAction{}` | — | — | 1 | yes |
| `flash` | I | VA#26 `VehicleControlFlashLightsAction{}` | — | — | 1 | yes |
| `homelink` | I | VA#33 `VehicleControlTriggerHomelinkAction{location: LatLong{latitude, longitude} from a GVD.Location read made for this command; token unset}` | — | — | 1 | yes |
| `media-toggle` | I | VA#15 `MediaPlayAction{}` | — | — | 1 | yes |
| `media-next` / `-prev` | I | VA#19 `MediaNextTrack{}` / VA#20 `MediaPreviousTrack{}` | — | — | 1 | yes |
| `media-fav-next` / `-prev` | I | VA#17 `MediaNextFavorite{}` / VA#18 `MediaPreviousFavorite{}` | — | — | 1 | yes |
| `volume` | I | VA#16 `MediaUpdateVolume{volume_absolute_float = abs_x10/10}` or `{volume_delta = delta}` | M `audio_volume` → `volume` | abs_x10 (absolute only) | abs S, delta 1 | yes |
| `guest-mode` | I | VA#65 `VehicleState.GuestMode{GuestModeActive=on}` | none readable → `guest_on: null` (Q79) | — | S | yes (no state read: `VehicleData` has no `VehicleState`) |
| `keep-accessory` | I | VA#138 `SetKeepAccessoryPowerModeAction{keep_accessory_power_mode=on}` (existing) | none → `keep_acc: null` | — | S | yes (no state field) |
| `low-power-mode` | I | VA#130 `SetLowPowerModeAction{low_power_mode=on}` | none → `low_power: null` | — | S | yes (no state field) |
| `speed-limit-set` | I | VA#8 `DrivingSetSpeedLimitAction{limit_mph=mph}` | Clo `speed_limit_mode.current_limit_mph` → `limit_mph` | mph | S | yes |
| `speed-limit-activate` / `-deactivate` | I | VA#9 `DrivingSpeedLimitAction{activate=true/false, pin}` | Clo `speed_limit_mode.active` → `limit_on` | true / false | 1 | yes |
| `speed-limit-clear-pin` | I | VA#7 `DrivingClearSpeedLimitPinAction{pin}` (never VA#79) | — | — | 1 | yes |
| `valet-mode` | I | VA#31 `VehicleControlSetValetModeAction{on, password=pin or ""}` | Clo `valet_mode` → `valet_on` | on | 1 | yes |
| `valet-reset-pin` | I | VA#28 `VehicleControlResetValetPinAction{}` | — | — | 1 | yes |
| `pin-to-drive` | I | VA#77 `VehicleControlSetPinToDriveAction{on, password=pin}` | none → `p2d_on: null` | — | 1 | yes (no state field) |
| `pin-to-drive-reset` | I | VA#78 `VehicleControlResetPinToDriveAction{}` (never VA#89) | none → `p2d_on: null` | — | 1 | yes |
| `sw-update-schedule` | I | VA#29 `VehicleControlScheduleSoftwareUpdateAction{offset_sec=offset_s}` | SW `status` → `update_state` | — | 1 | yes |
| `sw-update-cancel` | I | VA#25 `VehicleControlCancelSoftwareUpdateAction{}` | SW → `update_state` | — | S | yes |
| `set-vehicle-name` | I | VA#54 `SetVehicleNameAction{vehicleName=name (NFC)}` | — | — | S | yes |
| `key-add` | V | WL.5 `addKeyToWhitelistAndAddPermissions{PermissionChange{key, keyRole}}` + `metadataForKey` | — | — | — | messages yes; **unsupported in this build** (Q73) |
| `key-remove` | V | WL.2 `removePublicKeyFromWhitelist{PublicKeyRaw=pub}`; precondition from the car's whitelist (Q75) | — | — | S | yes |
| `key-temporary` | V | WL.8 `addImpermanentKey{PermissionChange{key, secondsToBeActive, keyRole}}` | — | — | — | messages yes; **unsupported in this build** (Q74) |

Not a single field number above is new: every message is in `crates/tesla_ble/proto/` today (the infotainment ones
in `car_server.proto` / `vehicle.proto` / `common.proto`, the VCSEC ones in `vcsec.proto`, roles in `keys.proto`).
B1 only adds the `GetVehicleData` selectors 15 (`getMediaState`) and 17 (`getSoftwareUpdateState`) to
`state_query::VehicleDataState`; both fields exist in `car_server.proto`.

**Unsupported in this build** (absent from the status `verbs`, refused `unknown_verb` by I.3, each with a question):
`door-open`, `door-close` (Q72), `nearby-chargers` (Q76), `key-add` (Q73), `key-temporary` (Q74), and `auto-secure`
on a car whose VIN is not a Model X (Q77). `supported_this_build` becomes:

```rust
pub(crate) fn supported_this_build(row: &Row, car: &CarFacts) -> bool {
    !row.internal && row.phase != Phase::PS                    // S verbs: piece 4
        && !UNSUPPORTED_THIS_BUILD.contains(&row.verb)          // SPEC-Q72, Q73, Q74, Q76
        && (row.verb != "auto-secure" || car.model_x)           // SPEC-Q77
}
```

`check::Local::supported` changes from `fn(&Row) -> bool` to `&dyn Fn(&Row) -> bool` (piece 1, one line) so the
VIN can be captured; `CarFacts { model_x: bool }` is computed once from `Env::vin()` at `Core::open` and after
pairing.

**State values** (D.6: bool, integer, short enum or `null` = could not read). A read that failed, or a field the car
did not send, gives `null` for every key from it.

| key | value |
|---|---|
| `asleep` | BCS `vehicleSleepStatus` ASLEEP → true, AWAKE → false, UNKNOWN → null |
| `locked` | BCS `vehicleLockState` LOCKED, INTERNAL_LOCKED → true; UNLOCKED, SELECTIVE_UNLOCKED → false |
| `frunk_open`, `trunk_open`, `tonneau_open`, `charge_port_open` | BCS `closureStatuses.frontTrunk/rearTrunk/tonneau/chargePort`: CLOSED → false; OPEN, AJAR, OPENING, CLOSING → true; UNKNOWN, FAILED_UNLATCH → null (Q79) |
| `doors_open` | bitmask over BCS `frontDriverDoor` (bit 0), `frontPassengerDoor` (1), `rearDriverDoor` (2), `rearPassengerDoor` (3), each open as above; null if any door is null (SPEC-Q72) |
| `drive_enabled` | Clo `remote_start` |
| `cable_latched` | C `charge_port_latch` Engaged → true, Disengaged → false, SNA/Blocking/absent → null |
| `charging` | C `charging_state` Starting, Charging → true; Disconnected, NoPower, Complete, Stopped, Calibrating → false; Unknown/absent → null |
| `limit_pct`, `amps` | C `charge_limit_soc`, `charge_current_request` |
| `precond_on` | C `manual_precon_status` Heating, KeepHot → true; Idle → false; else null |
| `hvac_on`, `bioweapon`, `wheel_heat` | Cl `is_climate_on`, `bioweapon_mode_on`, `steering_wheel_heater` |
| `set_dc` | round(Cl `driver_temp_setting` × 10) |
| `defrost_on` | Cl `defrost_mode` Max → true; Off, Normal → false (Q79) |
| `seat_level` | Cl `seat_heater_left/right/rear_left/rear_center/rear_right/third_row_left/third_row_right` for the `seat` arg (0..=3) |
| `seat_cool`, `auto_seat` | Cl `seat_fan_front_left/right` (0..=3), `auto_seat_climate_left/right` for the `seat` arg |
| `keeper` | Cl `climate_keeper_mode` Off → "off", On → "keep", Dog → "dog", Party → "camp" (Q79), Unknown → null |
| `cop` | Cl `cabin_overheat_protection` → "off" / "on" / "fan_only" |
| `cop_level` | Cl `cop_activation_temperature` → "low" / "medium" / "high"; Unspecified → null |
| `windows_open` | Clo any `window_open_*` true → true; all four present and false → false; else null |
| `sunroof_pct` | Clo `sun_roof_percent_open`, clamped 0..=100 |
| `sentry_on` | Clo `sentry_mode_state`: Off → false, any other variant → true (`responses::sentry_mode_token`) |
| `valet_on`, `limit_on` | Clo `valet_mode`, `speed_limit_mode.active` |
| `limit_mph` | round(Clo `speed_limit_mode.current_limit_mph`) when finite and 0..=200 |
| `volume` | round(M `audio_volume` × 10) when finite and 0..=200 |
| `update_state` | SW `status`: Installing → "installing", Scheduled → "scheduled", Available → "available", DownloadingWifiWait → "wifi_wait", Downloading → "downloading", Unknown/absent → null |
| `guest_on`, `keep_acc`, `low_power`, `p2d_on` | always null: no BLE read carries them (SPEC-Q79) |

## P3.3 B1: `crates/tesla_ble` additions

New module `tesla_ble::carlink` with three files; nothing existing changes behaviour for its current callers
(the keep-awake path, Home Assistant, the Charging and Climate pages keep `send_checked` / `run_action`).

### `carlink::cmd`: the typed commands

```rust
#[derive(Clone, PartialEq, Serialize, Deserialize)]          // Debug redacts pin, name and key bytes
#[serde(tag = "c", rename_all = "snake_case", deny_unknown_fields)]
pub enum CarCmd {
    Wake, Lock, Unlock, AutoSecure, RemoteDrive,
    Closure { part: ClosurePart, mv: ClosureMove },          // ClosurePart: Frunk, Trunk, Tonneau
                                                             // (doors: none in this build, Q72)
                                                             // ClosureMove: Open, Close, Stop. No Move variant.
    ChargePortOpen, ChargePortClose, ChargeStart, ChargeStop,
    SetChargeLimit { pct: u8 }, SetChargingAmps { amps: u8 },
    Climate { on: bool }, ClimateTemp { driver_dc: u16, passenger_dc: u16 },
    DefrostMax { on: bool }, BatteryPrecondition { on: bool },
    SeatHeater { seat: HeatSeat, level: u8 }, SeatCooler { seat: FrontSeat, level: u8 },
    AutoSeatClimate { seat: FrontSeat, on: bool }, SteeringHeater { on: bool },
    ClimateKeeper { mode: KeeperMode }, Bioweapon { on: bool },
    CabinOverheat { on: bool, fan_only: bool }, CopTemp { level: CopLevel },
    Windows { mv: WindowMove /* Vent, Close */ }, Sunroof { mv: SunroofMove /* Vent, Open, Close */ },
    Sentry { on: bool }, Honk, Flash, Homelink { lat: f32, lon: f32 },
    MediaToggle, MediaNext, MediaPrev, MediaFavNext, MediaFavPrev,
    VolumeAbs { x10: u8 }, VolumeDelta { delta: i8 },
    GuestMode { on: bool }, KeepAccessory { on: bool }, LowPower { on: bool },
    SpeedLimitSet { mph: u8 }, SpeedLimit { activate: bool, pin: Pin4 }, SpeedLimitClearPin { pin: Pin4 },
    Valet { on: bool, pin: Option<Pin4> }, ValetResetPin,
    PinToDrive { on: bool, pin: Pin4 }, PinToDriveReset,
    SwUpdateSchedule { offset_s: u32 }, SwUpdateCancel, SetVehicleName { name: String },
    KeyRemove { pub65: Pub65 },
}
pub enum Repeat { Safe, Once }
impl CarCmd {
    pub fn build(&self) -> Result<ActionPayload, BuildError>; // validates every range again (E.3), returns
                                                              // the domain and the inner bytes
    pub fn domain(&self) -> Domain;
    pub fn est_ms(&self) -> u64;                              // 3000 VCSEC, 5000 infotainment (D.3)
    pub fn repeat(&self) -> Repeat;                           // the Rep column of P3.2
}
```

`Pin4` (exactly 4 ASCII digits), `Pub65` (65 bytes, 0x04 first, on P-256) and the name rules are checked again in
`build`, so a bad value from any caller is a `BuildError`, never a frame. Builders reuse the existing ones in
`actions.rs` where they exist (sentry, charge port, charging, climate, climate temp with two values, defrost,
manual preconditioning, keep accessory, wake). New VCSEC builders: `rke(action: RkeAction)` for LOCK 1, UNLOCK 0,
REMOTE_DRIVE 20, AUTO_SECURE 29 (an enum of exactly those four plus WAKE 30; RKE values not in `vcsec.proto` cannot
be named) and `closure_move(part, mv)` writing one `ClosureMoveRequest` field with 2, 3 or 4.

### `carlink::read`: typed readings

```rust
pub struct Bcs { pub sleep: Sleep /* Awake, Asleep, Unknown */, pub user_present: Option<bool>,
                 pub lock: LockState, pub closures: Closures /* fl, fr, rl, rr, trunk, frunk, charge_port,
                 tonneau: ClosureState */, pub tonneau_pct: Option<u32> }
pub struct DriveSnap { pub shift: Option<ShiftFull>,          // P, R, N, D, Sna, Invalid (not collapsed)
                       pub speed: Option<i64> }               // field 102, else field 106 rounded away from 0
                                                              // (a moving car never reads as 0, SPEC-Q70)
pub struct ChargeSnap { charging_state, limit_soc, current_request, latch, precon_status, plugged: Option<bool> }
pub struct ClimateSnap { /* the Cl fields of P3.2 */ }
pub struct ClosuresSnap { /* windows, sunroof pct, sentry, valet, speed limit mode, remote_start */ }
pub struct LocationSnap { pub lat: Option<f32>, pub lon: Option<f32> }
pub struct MediaSnap { pub volume: Option<f32> }
pub struct SwUpdateSnap { pub status: Option<SwStatus> }
pub struct WhitelistEntry { pub pub65: Vec<u8>, pub role: i32, pub slot: u32 }
```

Serde (they cross the IPC line), built from the existing decoders (`body_controller`, `responses::parse_*`). `plugged`
is `Some(true)` for `charging_state` NoPower, Starting, Charging, Complete, Stopped, Calibrating, `Some(false)` for
Disconnected, `None` otherwise (SPEC-Q71). `WhitelistEntry` comes from two new unauthenticated VCSEC
`InformationRequest`s sent like `body_controller::query`: GET_WHITELIST_INFO (5) for the `slotMask`, then
GET_WHITELIST_ENTRY_INFO (6) with `key.slot` per set bit (`WhitelistEntryInfo.publicKey`, `.keyRole`).

### `PersistentSession`: one guarded send, no hidden resend

```rust
pub struct SendGuard { pub not_after: Instant, pub cancel: Arc<AtomicBool> }
pub enum SendOutcome {
    /// Nothing of the action was written.
    NotSent(NotSent),                  // Guard, Cancelled, Connect(String), Handshake(String)
    /// The car answered.
    Replied(Reply),                    // Ok, Already(String), Refused(String)
    /// The car answered that it did not run it: a SessionInfo refresh, OPERATIONSTATUS_WAIT, or a
    /// MessageFault of BUSY 1, TIMEOUT 2, INVALID_SIGNATURE 5, INVALID_TOKEN_OR_COUNTER 6, INTERNAL 11,
    /// INCORRECT_EPOCH 15, TIME_EXPIRED 17, REPEATED_COUNTER 26 (SPEC-Q66).
    NotExecuted(String),
    /// Written, no usable answer: no reply in 15 s, a transport error during or after the write, a reply that
    /// could not be decrypted or decoded, or RESPONSE_MTU_EXCEEDED 25. The car may have run it.
    Unknown { why: UnknownWhy /* Timeout, Transport, Unreadable */, msg: String },
}
impl PersistentSession {
    pub async fn send_once(&self, action: ActionPayload, guard: SendGuard) -> SendOutcome;
    pub async fn domain_sessions(&self) -> (bool /*vcsec*/, bool /*infotainment*/); // no BLE traffic
    pub async fn whitelist(&self) -> Result<Vec<WhitelistEntry>>;
}
```

`send_once` is a new `Command::SignedOnce`. It runs `ensure_connected` (error → `NotSent::Connect`) and
`ensure_domain_session` (error → `NotSent::Handshake`), then checks the guard **immediately before**
`conn.round_trip` writes the frame (`Instant::now() > not_after` → `NotSent::Guard`; `cancel` set →
`NotSent::Cancelled`), and makes exactly one write. It never loops: a SessionInfo refresh is applied to the session
state (as today) and returned as `NotExecuted`; a stale-session decrypt failure drops the cached domain session (as
today) and returns `Unknown::Unreadable`. Every other fault code is `Replied(Refused("fault <n>: <name>"))` with the
`MESSAGEFAULT_*` name from `universal_message.proto` (`INSUFFICIENT_PRIVILEGES`, `COMMAND_REQUIRES_ACCOUNT_CREDENTIALS`,
…). The reply bytes go through a new `responses::classify_reply(domain, bytes) -> Reply`, which is
`check_action_reply` without hiding the "already" reasons (`is_already_done` → `Already(reason)`); `check_action_reply`
keeps its current behaviour for the old callers. A VCSEC `WhitelistOperation_status` with ERROR becomes
`Refused("vehicle security: <WhitelistOperation_information_E name>")`.

### `carlink::lease`: the JSON-lines protocol

One JSON object per line, UTF-8, at most 16 KiB. Times are absolute `CLOCK_MONOTONIC` ms (`lease::mono_ms()`,
`libc::clock_gettime`), the same clock in the API, the helper and the daemon.

```
→ {"n":1,"op":"hello"}                     ← {"n":1,"t0":..,"t1":..,"r":{"hello":{"via":"daemon","vcsec":true,"infotainment":false}}}
→ {"n":2,"op":"bcs"}                       ← {"n":2,"t0":..,"t1":..,"r":{"bcs":{…Bcs}}}
→ {"n":3,"op":"read","what":"drive"}       ← {"n":3,"t0":..,"t1":..,"r":{"drive":{…}}}   (drive|charge|climate|
                                                                                          closures|location|media|sw_update)
→ {"n":4,"op":"whitelist"}                 ← {"n":4,…,"r":{"whitelist":[…]}}
→ {"n":5,"op":"wake","not_after":123456}   ← {"n":5,…,"r":{"send":{…SendOutcome}}}
→ {"n":6,"op":"send","cmd":{"c":"lock"},"not_after":123460}  ← {"n":6,…,"r":{"send":{…}}}
→ {"op":"cancel"}                          (no reply; sets the lease's cancel flag at once, even while an op runs)
→ {"n":7,"op":"bye"}                       ← {"n":7,…,"r":"bye"} and the lease ends
   any op                                  ← {"n":k,…,"r":{"err":{"kind":"connect|handshake|timeout|refused|unreadable|other","msg":"…"}}}
```

`t0`/`t1` are taken around the BLE round trip in the server, so the executor's gate sees when the read started and
finished. `serve_op<C: LeaseCar>(car: &C, op: Op, cancel: &Arc<AtomicBool>) -> Reply` is generic over a small trait
(`bcs`, `read`, `whitelist`, `send_once`, `domain_sessions`) that `PersistentSession` implements and the tests fake.
`serve_lines(reader, writer, car)` drives a whole lease; both the daemon and the helper call it.

**Daemon** (`tesla_telemetry`): `action_socket::process` recognises the first line `carlink-lease`. It replies
`{"lease":"ok","via":"daemon"}` or `{"lease":"err","kind":"ble_off|no_vin|no_key|radio_busy","msg":…}` (the same
gates `handle_action_request` applies today: BLE enabled, VIN set, session started, radio lock), then forwards each
op line to the main loop through a new `ActionRequest::Lease { ops: mpsc::Receiver<(Op, oneshot<Reply>)>, cancel }`
variant. The main loop's arm runs `serve` until `bye`, EOF, 10 s idle or 150 s total, with no tick in between. A
`cancel` line is handled in the socket task itself (sets the `AtomicBool`), so it takes effect while an op waits on
the car. End of input with no `bye` (the caller is gone) sets it too, except for a heating stop already asked for: that
one still goes out within its `not_after`. The existing one-line verbs are unchanged, except that one arriving while a
lease runs is answered at
once with `ERR busy: Sentry Mate car control is using the car, try again shortly` (the client reads it as
`DaemonRejected` and does not go to direct BLE); it is never queued to run after the lease, when its client has
already given up.

**Helper** (`sentryusb-ble-action carlink-lease`): stdin/stdout. If the socket accepts, it sends `carlink-lease\n` and
copies lines both ways (the daemon's first line is passed on). If no daemon listens, it opens its own
`PersistentSession` (the direct path of `run()`) and serves the ops itself, first line
`{"lease":"ok","via":"direct"}`. Every direct path of the helper (the one-line verbs that fall back to direct BLE,
keep-awake's `sentry-ensure` among them, and the direct lease) holds an exclusive `flock` on
`/tmp/sentryusb-ble-direct.lock` while its session runs, so two direct sessions never share the adapter: a direct
verb waits up to 60 s for it, the direct lease up to 20 s and then answers
`{"lease":"err","kind":"radio_busy",…}`. A daemon that answers `{"lease":"err",…}` is not bypassed (as for the existing verbs:
the same failure would follow on the direct path).

**Sentry hold path** (shared with B2): `tesla_ble::carlink::sentry_hold_path() -> PathBuf` =
`<mutable_dir>/sentry-mate-control/sentry-hold` and `carlink_sentry_hold_active() -> bool` (the file exists and
parses). `command::run_keep_awake_verb(SENTRY_ENSURE)` checks it first and again right before its `sentry-on`; while
it is active it sends nothing (no wake either) and prints `HeldOff`.

## P3.4 B2: the executor (`crates/api/src/carlink/exec.rs`)

### Interfaces inside the API

```rust
// port.rs
pub(crate) trait CarPort: Send + Sync {                       // HelperPort in production, SimCar in tests
    fn lease(&self) -> BoxFut<'_, Result<Box<dyn Lease>, PortError>>;
}
pub(crate) trait Lease: Send {
    fn op(&mut self, op: Op) -> BoxFut<'_, Result<OpReply, PortError>>; // OpReply { t0, t1, r: Reply }
    fn cancel(&self);                                         // writes {"op":"cancel"} out of band
    fn bye(self: Box<Self>) -> BoxFut<'static, ()>;
}
pub(crate) enum PortError { Spawn(String), Lease { kind: String, msg: String }, Io(String), OpTimeout }
// HelperPort: tokio::process::Command::new(BLE_ACTION).arg("carlink-lease"), kill_on_drop, stdin/stdout piped;
// each op has a client timeout of 25 s (15 s session reply + margin); a timeout kills the helper (ends the lease).

// verbs.rs (pure)
pub(crate) struct VerbPlan {
    pub cmd: CmdPlan,               // a CarCmd, or Homelink/KeyRemove that need a pre-read to finish
    pub src: Option<Src>,           // where before/after come from (P3.2), None for no state keys
    pub keys: &'static [&'static str], // = row.state_keys
    pub target: Option<Obj>,        // P3.2 target column
    pub pre: Pre,                   // None, PluggedIn, Location, RemoteStart, KeyRemove, NotAsleep
    pub repeat: Repeat,
}
pub(crate) fn plan(resolved: &Resolved, args: &Obj) -> VerbPlan;  // infallible for a verb check() accepted
pub(crate) fn state(src: Src, keys: &[&str], snap: &Snap, args: &Obj) -> Obj; // P3.2 value table

// exec.rs
pub(crate) struct Job { pub head: Head, pub resolved: Resolved, pub args: Obj,
                        pub receipt_ms: u64, pub deadline_ms: u64, pub accepted_mono: u64,
                        pub cancel: Arc<Cancel> }   // made by Core under its lock when it accepts
                                                     // (cancel, master off, unpair set it there too)
pub(crate) struct CarResult { pub status: ResStatus, pub code: String, pub msg: Option<String>,
                              pub woke: bool, pub attempts: u64, pub before: Obj, pub after: Obj }
pub(crate) async fn run(job: &Job, port: &dyn CarPort, env: &dyn Env, ctl: &RunCtl, fx: &dyn SideFx) -> CarResult;
pub(crate) struct RunCtl { pub cancel: Arc<AtomicBool> }    // set by cancel, master off, unpair
pub(crate) trait SideFx: Send + Sync {
    fn before_first_send(&self, job: &Job) -> Result<(), String>; // sentry-off: write the hold;
                                                              // unlock/remote-start: save the watch record;
                                                              // Err → failed/internal, nothing sent
    fn observed(&self, r: &Observed);                         // every BCS/drive reading: status cache,
                                                              // hold clearing on R/N/D
}
```

### The exact order for one car verb

Times: wall `now` (`Env::now_ms`) only for the D.3 deadline; everything the gate compares uses `CLOCK_MONOTONIC`
(`Env::mono_ms`, which B2 switches to `lease::mono_ms()`); `deadline_mono = mono_now + (deadline_ms − now)` is
recomputed before each send. `accepted_mono` is taken when `Core` signs `accepted`, before `run` starts.

0. **Before anything.** `cancel` set → `cancelled`. `now > deadline_ms` → `expired`. `Env::car().ble`: `no_key` →
   `failed`/`no_session` ("the Pi has no paired BLE key"); `error`/`adapter_off` (the relaxed BLE health gate the
   Pi's wake-capable controls use, `ble::wake_controls_health_is_ok`: "delayed" and "idle" pass, faults, re-pair and
   radio pauses do not) → `failed`/`ble_down` (SPEC-Q85). Open a lease (`hello`); failure → `failed`/`ble_down` with the
   helper's words.
1. **BCS** (`bcs`). Failed → `refused`/`gear_unknown` (E.2 step 3: no wake is decided on a missing read).
2. **Wake rule.**
   - `IsWake` (the `wake` verb): `before.asleep` from step 1. Awake → `done`/`already`, `attempts` 0, nothing sent
     (SPEC-Q67). Asleep → the wake send of step 6 with the gate skipped (exempt), then poll as below.
   - `NoneRefuseAsleep` (media rows): asleep → `refused`/`precondition` ("the car is asleep").
   - `IfAsleep` and BCS asleep: check `now + max(3000, est_ms(verb)) ≤ deadline` (the car is not woken for an
     action that could no longer be sent, SPEC-Q94), else `expired` with `woke:false`; `wake` op with
     `not_after = deadline_mono − 3000`; `NotSent::Guard` → `expired`; a refusal → `refused`/`car_refused`;
     `NotSent::Connect`/`Handshake` → `failed`/`ble_down`/`no_session`; otherwise `woke = true` and poll `bcs` every
     1 s until AWAKE, at most 20 s and never past `deadline_mono − est_ms(verb)`. Not awake: past that bound because of
     the deadline → `expired` (woke true); else `failed`/`wake_failed`.
   - `None`: never wakes; an asleep car stays asleep and gets the VCSEC send (E.2 step 1).
3. **Pre-reads** (only the rows that need them; each is a read, never a send): `PluggedIn` (GVD charge;
   `plugged != Some(true)` → `refused`/`precondition`), `Location` (GVD location; no lat/lon → `refused`/`precondition`
   "could not read the car's location", E.3 homelink), `KeyRemove` (`whitelist`; the target is the Pi's own
   BLE key, its role is not DRIVER, VEHICLE_MONITOR, CHARGING_MANAGER or GUEST (OWNER, FM, SERVICE, NONE or an
   unknown role), it is not on the list, or the list cannot be read → `refused`/`precondition`, SPEC-Q75, SPEC-Q93).
4. **`before`** read from `src` (BCS reuses step 1 or the latest poll; GVD sources one `read`), mapped by `state()`;
   a failed read gives `null` for its keys; no `src` gives `{}` (D.6). It comes before the gate so the gate's reads
   stay the newest ones at the send (SPEC-Q84).
5. **Gate** (`park::gate` with `GateInput { accepted_ms: accepted_mono, send_ms: mono_now + 300, bcs, drive }`,
   300 ms being the allowance for the op to reach the session task):
   - `Need(Bcs)` → `bcs` op; `Need(Drive)` → `read drive` (it always starts after `accepted_mono`). A drive read that
     fails with `connect`/`timeout` within 5 s of a wake is read once more after 1 s if the deadline allows (SPEC-Q69);
     any other failure is `Read::Failed`. Ask again until the gate answers.
   - `Refuse(NotInPark)` → `refused`/`not_in_park`; `Refuse(GearUnknown)` → `refused`/`gear_unknown` (with
     `attempts` = sends made so far, E.2).
   - `Exempt` (only `wake`), `PassAsleep`, `Pass` → go on. `remote-start`: also `park::remote_start_ok(bcs)` on this
     same BCS read, else `refused`/`precondition`.
   - Every reading goes to `fx.observed` (status cache; an R/N/D drive reading clears the Sentry hold, P3.5).
6. **Send** (`attempt` = 0 before the first):
   - `cancel` set → `cancelled`. `now + est_ms > deadline_ms` → `expired` (D.3). `attempt == 0` →
     `fx.before_first_send` (the Sentry hold for `sentry-off`, the watch record for `unlock`/`remote-start`, P3.5);
     an error there → `failed`/`internal` with nothing sent.
   - `send` op with `cmd` and `not_after = min(gate_finished_mono + 2000, deadline_mono − est_ms)`, where
     `gate_finished_mono` is the **older** of the gate's BCS and drive `t1` (BCS only after `PassAsleep`).
   - Outcome:
     - `Replied(Ok)` → `done`/`ok` (or `already`, step 9). `Replied(Already(r))` → `done`/`already` with `msg` = `r`
       only when `r` fits the verb (any "already…"; `is_charging` for `charge-start`; `not_charging` for
       `charge-stop`), else `refused`/`car_refused` (SPEC-Q95). A VCSEC `NominalError` is a `Refused` reply.
       `Replied(Refused(r))` → `refused`/`car_refused`, `msg` = `r` (cleaned and cut to 200 chars, D.6). No retry.
     - `NotSent(Guard)`: nothing was sent and the gate read is too old or the deadline is near: back to step 5 with
       fresh reads (not an attempt; at most 3 such loops, then `failed`/`ble_error`).
     - `NotSent(Cancelled)` → `cancelled`. `NotSent(Connect)` / `NotSent(Handshake)`: not an attempt; retried as below
       (they become `ble_down` / `no_session` if they end the command).
     - `NotExecuted(r)`: `attempt += 1`; retried as below.
     - `Unknown { why }`: `attempt += 1`; retried only when `repeat == Safe`; for `Once` the command ends `failed`
       with `timeout` (Timeout) or `ble_error` (Transport, Unreadable), `msg` "no usable reply from the car; it may
       have happened" (SPEC-Q66).
   - **Retry:** only while `attempt < 3` (SPEC-Q66) and `now + 1000 + est_ms ≤ deadline_ms`; wait 1 s (400 ms after a
     WAIT), then **back to step 5** (cancel check, fresh BCS, fresh drive read, gate, deadline, guard). A retry the
     deadline no longer allows ends `expired` (`woke` and `attempts` as they are, D.3); one stopped by the cap ends
     `failed` with the last outcome's code (`ble_down`, `no_session`, `timeout`, `ble_error`).
7. **`after`** read, when at least one send was made (`attempts > 0`, or the `wake` verb's send), whatever the
   outcome: same `src` as `before`; the `wake` verb's `after` is the last poll. A failed read gives `null`s. The
   after read is a read: it is made even past the deadline (bounded by the op timeout).
8. **Bye** (the lease ends; telemetry resumes).
9. **Code.** `done` with `ok` becomes `already` when `before` equals `target` on every target key (all non-null)
   (D.6 "before was the target"). The car's OK still decides `done`; `already` never skips the send (SPEC-Q67).
10. **Final.** `took_ms = now − receipt_ms`, `woke`, `attempts` (action sends written: `Replied`, `NotExecuted`,
    `Unknown`; the auto-wake is not counted, the `wake` verb's wake is, SPEC-Q65), `before`, `after` (keys only from
    `row.state_keys`), through `Core::finish_car` (P3.6). After a `done`, as `integration/control.rs` does today:
    `ble::invalidate_latest_sample()`, `charging::invalidate_latest_charge()` and `SIGUSR1` to the daemon.
    The daemon holds that full poll (and any tick that comes due) back for 8 s after a lease that set the trunk or the
    tonneau in motion, so a stop's lease is served at once; a stop that worked ends the hold.

`cancel` while the action's send is already on the wire, or after it was answered OK, does not rewrite the outcome:
a command the car ran ends `done` (SPEC-Q68); `cancelled` means no further send was made.

### Code map (D.6 closed set)

| situation | status / code |
|---|---|
| gate refuses | `refused` / `not_in_park`, `gear_unknown` |
| remote-start not locked or someone present; media asleep; unplugged; no location; key-remove target | `refused` / `precondition` |
| the car said no (ActionStatus ERROR, VCSEC ERROR, a non-transient MessageFault) | `refused` / `car_refused`, msg = car's reason |
| no lease, BLE health gate, connect failures | `failed` / `ble_down` |
| no BLE key, handshake failed (not on the whitelist, …) | `failed` / `no_session` |
| wake sent, car not awake in time (deadline not the cause) | `failed` / `wake_failed` |
| sent, no reply (Once verb, or retries used up) | `failed` / `timeout` |
| sent, reply unusable or transport broke | `failed` / `ble_error` |
| a step that should not happen (a `plan` error, a lease protocol error) | `failed` / `internal` |
| D.3 deadline before a send | `expired` / `expired` (with `woke` and `attempts` as they are) |
| cancel flag before a send | `cancelled` / `cancelled` |

## P3.5 Side effects (`crates/api/src/carlink/sidefx.rs`)

All three run in the API service, take the same BLE mutex as the executor (one lease at a time, P3.6), and are
stopped by the local master switch going off, unpair, and `cancel` (P3.6). They never wake the car: BCS is VCSEC and
answers asleep; GVD reads are made only when the last BCS said awake.

### Auto-relock (I.6)

- **Start:** a final `unlock` `done` (`ok` or `already`), or one that is not `done` but may have run (a written try
  with no usable answer, `CarResult::may_have_run`). Replaces any running relock watch. `window =
  settings.relock_s` (new field in `carlink::state::Settings`, default 60, owner-adjustable 30..=300 on the Pi page,
  validated on load; not in SM's status).
- **Every 5 s** until `t0 + window` (one short lease per poll): `bcs`; when BCS says awake, `read drive` in the same
  lease. **Ends without a send** when: any door, the trunk or the frunk reads open (P3.2 mapping: OPEN, AJAR, OPENING,
  CLOSING); BCS `user_present = true`; a drive reading or the telemetry gate file (age ≤ 10 s, and read after the
  watch started, SPEC-Q92) shows R, N or D; a `lock` from Sentry Mate ends `done` (SPEC-Q97); BCS reads locked
  (someone locked it); `cancel` names the unlock's id or `all`; master off; unpair. A failed poll changes nothing.
  The watch's stop flag is registered in `Core` under its lock, which refuses a new watch while the master switch is
  off or the Pi is unpaired (G.5).
- **At `t0 + window`, and before every retry:** one more `bcs` (+ drive when awake) on the same lease as the send,
  with the same end conditions (SPEC-Q92), then the send: `lock`
  (RKE 1) with `not_after = mono_now + 5000` and the lease cancel flag, **no Park gate** (I.6, the one exception),
  reply checked. `NotExecuted`/`Unknown`/`NotSent(Connect)` are retried (lock is `Safe`) every 2 s for at most 30 s
  (SPEC-Q81). A BCS that cannot be read at this point does not stop the lock (locking is always safe, SPEC-Q81).
- **Log:** one `relock {id: <unlock id>, status, code}` entry (D.8) when a lock was sent: `done`/`ok`, `refused`/
  `car_refused`, or `failed`/`<code>`. A watch that ends without a send writes nothing (the cancel or master-off has
  its own `kill` entry).
- **Persisted** (SPEC-Q98): `relock-unlock.json` / `relock-remote-start.json` in the control folder
  (`{"v":1,"id":…,"end_wall_ms":…}`), written by `before_first_send` (no end yet), given its end when the watch
  starts, removed when the watch ends or when the command ends without starting one. At service start a record
  resumes its watch for what is left of the window (a whole window when the end is not known), only while the master
  switch is on and the Pi is paired.

### Remote-start re-lock (I.6)

- **Start:** a final `remote-start` `done`, or one that may have run (as the auto-relock), also when a `cancel` naming it arrived after the car ran it
  (SPEC-Q96). **Every 5 s for 120 s:** `bcs` + `read drive` (car is awake after remote
  start) and the gate file; any reading of D ends the watch. **At 120 s** without D: `lock` exactly as the relock
  above (no gate, reply checked, same retry rule) and a `relock {id: <remote-start id>, …}` entry. Ends early on
  master off, unpair or a `cancel` naming it (SPEC-Q82).

### Sentry hold (I.6)

- **File:** `<control root>/sentry-hold` (`tesla_ble::carlink::sentry_hold_path()`; a test asserts it equals
  `state_root().join("sentry-hold")`), JSON `{"v":1,"set_ms":…,"id":"<ULID>"}`, mode 0600, written with
  `fsutil::write_atomic`. In the control folder, so it survives reboots and is never in a backup or the file manager
  (P2.2).
- **Set:** by the executor's `before_first_send` for `sentry-off` (after the gate passed, before the first send, so
  keep-awake cannot turn Sentry back on between the send and the reply); the existing `/tmp/keep_awake_sentry_hold`
  flag is removed at the same moment (`command::release_sentry_hold_at`, as every `sentry-off` does today). A hold
  that is already there is kept as it is (its id and `set_ms`). If the command then ends with nothing sent or
  `car_refused`, the hold file is removed again only when its id is this command's; any other outcome keeps it
  (SPEC-Q83, SPEC-Q91). A hold that cannot be written ends the command `failed`/`internal` with nothing sent.
- **Cleared:** by a `sentry-on` from Sentry Mate ending `done`; by the Pi page ("Release the Sentry hold", login only,
  route `POST /api/carlink/sentry-hold/release`); and when any reading shows the car left P (`fx.observed` drive
  readings R/N/D, or the telemetry gate file R/N/D with age ≤ 30 s and read after `set_ms`, checked on the service's
  1 s tick, SPEC-Q92). A clear is a
  `tracing::info!` line; D.8 has no kind for it (SPEC-Q83).
- **Respected by** (all read the file through `carlink_sentry_hold_active()`):
  - `command::run_keep_awake_verb(SENTRY_ENSURE)` (the bash `sentry_hold_loop` and the IPC verb): sends nothing,
    prints `HeldOff`.
  - `tesla_telemetry::keep_awake::mode(…, hold_flag, carlink_hold)`: with the carlink hold, `SentryHold` is never
    chosen (the mode is `AwakeOnly`), so the in-band hold never plans `EnableSentry`; `refresh_sentry_hold` is not
    called.
  - `run/awake_start`: when `/mutable/sentry-mate-control/sentry-hold` exists, it neither touches
    `$SENTRY_HOLD_FLAG` nor sends `sentry-on`; it logs "Sentry Mode stays off: Sentry Mate hold" and continues as
    SENTRY_CASE 3 (SPEC-Q83).
- **Page:** the View gains `sentry_hold: Option<{since_ms}>`; the status is unchanged.

## P3.6 Core and Service changes

- `Core::handle_req` → `check` with `Local { busy: self.running.is_some(), sched_queue_full: false,
  supported: &|r| supported_this_build(r, &self.facts) }`. On `Accept` of a car verb (not system, not Pi-only):
  sign and cache `accepted` (piece 2), set `self.running = Some(Running { id, verb })`, record
  `accepted_mono = env.mono_ms()`, and return `Out::Run(Job)` instead of a final. `ping`, `cancel`, `log-sync` keep
  running while busy (I.3/I.5 order is piece 1's); a second car verb gets `busy`.
- `Core::finish_car(&Job, CarResult, env) -> Vec<Out>`: piece 2's final sequence with the executor's `FinalInfo`
  (`woke`, `attempts`, `before`, `after`, filtered to `row.state_keys` once more), then `running = None`.
  `Core::relock_log(id, status, code)` appends the `relock` entry. `Core::set_sentry_hold` / `clear_sentry_hold`
  write the hold file.
- `cancel {ids}|{all}`: `Core` answers `done`/`ok` as now and adds `Out::Cancel(scope)`. The service sets the running
  job's `RunCtl.cancel` and calls `Lease::cancel` when the scope names it (or `all`), and ends relock/remote-start
  watches it names; when something was stopped, `Core` appends `kill {what:"cancel", ids}`.
- **Master off** (local page) and **unpair**: the same, with `kill {what:"master_off"}` (G.5 "stops the current action
  before its next BLE send").
- `Service` gains `exec: tokio::sync::Mutex<()>` (the BLE mutex: executor, relock polls and sends take it),
  `running: Mutex<Option<(Ulid, String, Arc<AtomicBool>)>>`, `watches: Mutex<Watches>`, `car_cache: Mutex<CarCache>`,
  `port: Arc<dyn CarPort>`. `dispatch` spawns `exec::run` for `Out::Run`, then `with_core(|c| c.finish_car(...))`.
  A Core failure there is fatal (piece 2 rule: the next start answers the id with the D.3 restart answer).
- **Status** (D.7): `busy: {"id","verb"}` while running; `verbs` from `supported_this_build`; `vehicle.asleep`,
  `user_present`, `bcs {locked, doors_open, frunk_open, trunk_open, charge_port_open, age_ms}` from `CarCache` (the
  newest BCS any lease made, kept 10 min), `gear`/`gear_age_ms` from the newer of the cache's drive reading and the
  gate file; `session {vcsec, infotainment}` from the last lease's `hello` (false when older than 5 min). Fills SPEC-Q49.
- **`vehicle.state`** (optional, for D.7): `{"<key>":{"v":…,"age_ms":…}}`, one member per key some read gave.
  `CarCache` keeps the newest reading of each kind, from a lease (`Observed`) or from the telemetry daemon's file
  (`tesla_ble::carlink::readings`, loaded before each status check, without the core's lock); an older one never
  replaces a newer one and a time later than now is ignored. The values are `verbs::state`'s, every `null` left out;
  `tonneau_open` only for a Cybertruck (VIN position 4 is `C`). Ages are true ones from `Env::mono_ms`, with no
  10 minute cut. Unpair and another VIN on the BLE key empty the cache, and no `state` goes out while that VIN is not
  the paired car's. A status over the 6 KB cap is sealed again without `state` (logged once); the largest one, with
  every key, is 5959 bytes. Agreed with Sentry Mate (Q124).
- **`ble_why`, `sched_off`** (optional, top level, for D.7; Q124): one word each, left out when there is nothing to
  say. `ble_why` goes out only with `ble` `error`: `telemetry_off` (Bluetooth telemetry is switched off on the Pi),
  `no_answer_yet` (no answer from the car on record), `repair_required` (the car no longer accepts the Pi's key; it wins over the others),
  `paused` (keep-awake or archiving holds the radio), `reconnecting` (the car could not be reached or the link
  dropped; the Pi is retrying). It comes from the same answer of the health gate as `ble`, and is left out for a fault
  that none of the words names. `sched_off` is `tz_unknown` while the Schedules switch is on but the Pi cannot name its
  time zone, so only while `allow` has no `schedules`. `Status` refuses to be written otherwise; a word the reader
  does not know is read as absent.
- **Settings page:** "Lock again after unlock if no door opens within [60] s" (30..=300), and the Sentry hold line
  with its Release button.

## P3.7 Tests

**B1 (`crates/tesla_ble`)**

- Every `CarCmd` variant: `build()` decodes back (prost) to exactly the P3.2 message, field values and domain;
  `est_ms` 3000/5000; `repeat` per the table. Exact inner bytes for `lock` (`UnsignedMessage{RKEAction=1}` =
  `10 01`), `unlock` (`10 00`: a oneof member is written even at 0), `trunk-open` (`22 02 28 03`), `tonneau` stop (`22 02 40 02`).
- No builder emits `ClosureMoveType` 1, `EraseUserDataAction`, VA#79, VA#89, `removeAllImpermanentKeys`, or a key role
  OWNER/FM: a test builds every variant with every enum value and checks the decoded oneof against a deny list.
- `BuildError` for every out-of-range value (pct 49/101, dc 149/281, amps 0/81, mph 49/121, pin "123"/"12a4", name
  21 chars, a key not on P-256).
- `classify_reply`: OK, ERROR with reason, "already" reasons, VCSEC CommandStatus OK/WAIT/ERROR,
  WhitelistOperation ERROR; the MessageFault classes of `SendOutcome`.
- `SignedOnce`: the session task has no transport seam to script, so the two decisions are pure functions called
  from it and tested directly: `guard_check(now, &guard) -> Result<(), NotSent>` (called on the line before
  `round_trip`; past `not_after` → `Guard`, cancel set → `Cancelled`) and `once_outcome(result) -> SendOutcome`
  (every `QueryOutcome`, fault code and error marker mapped as above; a SessionInfo refresh is `NotExecuted`, never a
  second write). A code-review check: `send_once` contains exactly one `round_trip` call and no loop.
- Lease: serde round trip of every op and reply; `serve_lines` with a fake `LeaseCar` (ordering, `cancel` mid-op,
  `bye`, idle end, oversize line refused); the helper's proxy mode against an in-process fake socket.
- `run_keep_awake_verb(SENTRY_ENSURE)` with the carlink hold present: nothing sent, `HeldOff` (pure decision fn).
- `tesla_telemetry`: `keep_awake::mode` with `carlink_hold` → never `SentryHold`; the lease arm runs no tick while
  open (fake tick counter).

**B2 (`crates/api/src/carlink`, a simulated car)**

`SimCar` implements `CarPort`; its state is a script (`asleep`, `user_present`, `locked`, closures, gear, speed,
charge/climate/closures fields, per-op latency, per-send outcome queue, a wake that makes the car AWAKE after N s) on
`tokio::time::pause` with `FakeEnv` wall and mono clocks advanced by the same amounts. It records an event log
(`op`, `t0`, `t1`, `not_after`, guard result). One assertion helper runs on **every** test's log: each action send was
preceded by a BCS read finished ≤ 2 s before it (and a drive read started after `accepted` and finished ≤ 2 s before,
unless the gate passed on asleep), each send started with `now + est_ms ≤ deadline`, and no send followed a set
cancel flag.

- K.1/E.2 Park cases (the `park.json` vectors replayed through the executor): asleep + `lock` (VCSEC only, no GVD
  read, no wake); asleep + `climate-on` (wake, poll, drive read, send, `woke:true`); awake P; D → `not_in_park`,
  `attempts:0`; SNA speed 0 nobody present → pass; SNA speed 3 → `gear_unknown`; Invalid + user present →
  `gear_unknown`; BCS read fails → `gear_unknown`; drive read fails twice → `gear_unknown`.
- Freshness: a slow `before` read forces a new gate read; a session reconnect longer than 2 s makes the sim return
  `NotSent(Guard)` and the executor re-reads, not resends; a gate read made before `accepted_mono` is never used.
- Retry re-runs the gate: `NotExecuted` on attempt 1, gear switched to D before attempt 2 → `refused`/`not_in_park`,
  `attempts:1`.
- Deadline: first send not allowed (`expired`, `attempts:0`); a wake that uses the window (`expired`, `woke:true`);
  retries stop at the deadline (`expired`, `attempts:2`); no send after the deadline in any test.
- Cancel: before the first send (`cancelled`, `attempts:0`); mid-retry (`cancelled`, `attempts:1`); during a wake;
  after a successful send (stays `done`).
- Replies: refusal → `car_refused` with the reason; "already_set" → `done`/`already`; `before` equal to target →
  `already` (and the send still happened).
- Unknown outcomes: `honk` timeout → `failed`/`timeout`, one send only; `lock` timeout then OK → `done`, `attempts:2`;
  three `NotExecuted` → `failed`, `attempts:3`.
- Preconditions: remote-start unlocked or user present → `precondition`; media asleep; cable-unlatch unplugged;
  homelink without location; key-remove of the Pi's own key, of an OWNER key, of a missing key.
- Results: `before`/`after` keys exactly the row's `state_keys`; `null` on a failed read; `{}` for keyless verbs;
  `took_ms` from receipt; `wake` verb awake → `already`, `attempts:0`; asleep → `attempts:1`, `woke:true`; never awake →
  `wake_failed`.
- Busy: a second car verb while one runs → `busy`; `ping`, `cancel`, `log-sync` answered meanwhile; status `busy`.
- Restart: a process "crash" (drop the executor future) after `accepted` → next `Core::open` gives the D.3 restart
  answer (piece 2 path).
- Auto-relock: no door opens → LOCK at 60 s with the car in D in the sim (no gate) and one `relock` entry; door opens
  at 20 s → no send; a `lock` command accepted → watch ends; user present; R/N/D; locked by someone else; master off;
  cancel all; `relock_s` 30 and 300; a failed final BCS still locks; a refused relock is logged `refused`.
- Remote-start: no D in 120 s → lock + entry; D at 30 s → nothing.
- Sentry hold: `sentry-off` done → file present and `/tmp` flag gone; refused → file removed; nothing sent → removed;
  timeout → kept; `sentry-on` done → cleared; drive D reading → cleared; page release → cleared; the path equality
  test.
- Supported list: every supported verb maps to a `CarCmd` (`plan` never fails for an accepted verb); the five
  unsupported verbs and non-X `auto-secure` are refused `unknown_verb` and absent from `verbs`; BLOCK names stay
  `blocked_verb` (piece 1).
- Piece 2 tests that expect car verbs to be `unknown_verb` are changed to use an unsupported verb (`door-open`).
- `HelperPort` against a fake helper (a test binary that speaks the protocol from a script): op timeouts kill it,
  a `{"lease":"err"}` first line maps to `ble_down`.

## P3.8 Build plan

### B1: `tesla_ble` builders, reads, guarded send, lease (with the daemon and helper wiring)

1. `proto` unchanged. `state_query::VehicleDataState` gains `Media = 15`, `SoftwareUpdate = 17`; `responses` gains
   `parse_media`, `parse_sw_update`, `shift_state_full`, `classify_reply` (+ `Reply`).
2. `carlink/cmd.rs` (`CarCmd`, `Repeat`, `BuildError`, `Pin4`, `Pub65`, new VCSEC builders), `carlink/read.rs`
   (snapshot types and converters, whitelist requests), `carlink/lease.rs` (`Op`, `OpReply`, `Reply`, `LeaseCar`,
   `serve_op`, `serve_lines`, `mono_ms`), `carlink/mod.rs` (`sentry_hold_path`, `carlink_sentry_hold_active`).
3. `manager.rs`: `Command::SignedOnce`, `send_once`, `SendGuard`, `SendOutcome`, `domain_sessions`, `whitelist`.
4. `command.rs`: the carlink hold check in `SENTRY_ENSURE`.
5. `bin/sentryusb_ble_action.rs`: `carlink-lease` (proxy or direct).
6. `tesla_telemetry`: `action_socket` lease handshake and `ActionRequest::Lease`; the main-loop arm; `keep_awake::mode`
   gains `carlink_hold`.
7. Tests of P3.7 B1. No API change is visible to users after B1 (nothing calls the lease yet).

### B2: executor, gate, side effects in `crates/api/src/carlink`

1. `carlink` crate: `check::Local::supported` as `&dyn Fn`; `state::Settings.relock_s` (default 60, 30..=300,
   SPEC-Q81).
2. `api/src/carlink/port.rs` (`CarPort`, `Lease`, `HelperPort`), `verbs.rs`, `exec.rs`, `sidefx.rs`, `#[cfg(test)]
   sim.rs`; `core.rs` (`Out::Run`, `Out::Cancel`, `running`, `finish_car`, `relock_log`, hold file, `supported_this_build`
   with `CarFacts`); `mod.rs` (BLE mutex, dispatch, watches, car cache, tick clearing the hold); `env.rs`
   (`mono_ms` = `CLOCK_MONOTONIC`); `ui.rs`/`routes.rs` (relock seconds, hold release).
3. `run/awake_start`: the hold check.
4. Web: the two new settings rows (`CarlinkArea`), with the Vitest updates.
5. Tests of P3.7 B2; `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`.

### The interface between B1 and B2 (exact)

B2 uses only these items from `sentryusb_tesla_ble`:

```rust
carlink::cmd::{CarCmd, ClosurePart, ClosureMove, HeatSeat, FrontSeat, KeeperMode, CopLevel, WindowMove,
               SunroofMove, Pin4, Pub65, Repeat, BuildError}          // CarCmd::{est_ms, repeat, domain}
carlink::read::{Bcs, Sleep, LockState, Closures, ClosureState, DriveSnap, ShiftFull, ChargeSnap, ClimateSnap,
                ClosuresSnap, LocationSnap, MediaSnap, SwUpdateSnap, WhitelistEntry, ChargingState,
                LatchState, PreconStatus, KeeperState, CopState, SwStatus}
carlink::lease::{Op, ReadWhat, OpReply /* n, t0, t1, r */, Reply /* Hello, Bcs, Read(Snap), Whitelist, Send,
                 Err{kind, msg}, Bye */, SendOutcome, NotSent, UnknownWhy, CarReply /* Ok, Already, Refused */,
                 LeaseStart /* {"lease":"ok"|"err",…} */, mono_ms, LINE_MAX /* 16384 */}
carlink::{sentry_hold_path, carlink_sentry_hold_active}
command::release_sentry_hold_at, command::SENTRY_HOLD_FLAG
keys::KeyPair (the Pi's own public key for the key-remove precondition)
```

and the helper contract: `/root/bin/sentryusb-ble-action carlink-lease`, JSON lines on stdin/stdout, first line a
`LeaseStart`, ops answered in order, `{"op":"cancel"}` honoured at any time, EOF ends the lease. B2's `SimCar`
implements `CarPort` directly over these types; it never needs the helper.

---

# v1.2 conformance (pieces 1 to 3)

The change list that brings pieces 1 to 3 to contract v1.2 (`docs/spec/car-control.md` v1.2, answers in
`docs/spec/car-control-answers.md`, vectors from Sentry Mate `f2ad7d8` in `crates/carlink/vectors/`). Each item names
the file and function, then the answer (Q) and spec section it comes from. Where a vector and the prose differ, the
vector wins. New questions: Q99 (copy check), Q100 (`verb` keys that only describe SM). Every `// SPEC-Q<n>` comment
whose answer is now settled is rewritten as a plain spec citation (`grep -rn SPEC-Q crates/`), and the crate's doc
line in `lib.rs` names the v1.2 contract and `f2ad7d8`.

## A. `crates/carlink` and the vector runner

**A0. Vector runner (`tests/vectors.rs`, rewrite).** (Q1, I.8, B.1a, README "Ops")
- One generic loader: each file is `{file, contract, sections, about, fixtures, cases}`; every case `{name, op, in,
  out}` goes to `run_op(file, fixtures, op, in) -> serde_json::Value` and is compared to `out` as a whole object
  (key order ignored). Unknown op: fail. Byte inputs `{text}`/`{hex}`. Count the cases per file and assert the
  totals (cc 38, checks 111, encoding 228, envelope 89, fp 74, hash 16, log 25, park 79, registry 584, sched 125 =
  1,369), so a dropped case fails.
- Compare everything except the informative keys the README names (`message`, `field`/`why`, `hashed_hex`,
  `hmac_msg_hex`, `legacy_verify_accepts`, `detail` only where it is informative) and, until Q100 is answered, the
  `verb` op's `can`, `evidence`, `was`, `args[].rule`. Hex, base64 and envelope strings always exactly.
- Op adapters (each calls the crate's public function, no logic in the test): `key_text`, `parse_key_text`,
  `check_public` (keys.rs); `vin_h`, `actor`, `idem` + `key_format_ok` (keys.rs, encoding::is_idempotency_key);
  `b64url_*`, `hex_decode`, `ulid`, `car_slug`, `car_slug_of_id`, `item_id`, `sched_id`, `login_car`, `spki_pin`,
  `json`, `schema`, `res_kept` (encoding.rs, json.rs, payload.rs); `seal`, `open` (envelope.rs); `verb`, `name`,
  `args`, `cable_check` (registry.rs); `park`, `fresh`, `heat_stop` (park.rs); `totp`, `car_code`, `cc_rule`
  (carcode.rs); `sched_message`, `days_active`, `days_to_protocol`, `f_from_dc`, `dc_from_f`, `micro_degrees`,
  `latlon_equal`, `mirror`, `car_name` (payload.rs, sched.rs, encoding.rs); `entry_hash`, `log_batch` (log.rs);
  `i3` (check.rs, through the seam of A9).
- Runs `vectors/pi-extra/*.json` with the same runner (A0c).
- Drop the stand-in runner and its file shapes (`json_err`, `env_err`, `key_err` string maps go; the crate's
  error types get `code()` methods instead, A2 to A4).

**A0b. Copy check (new test `vectors_match_source`, file `tests/vectors.sha256`).** (Q1, I.8; Q99)
- `tests/vectors.sha256`, outside the copied folder: line 1 `source <40-hex commit>`, then `<sha256>  <path>` for
  `README.md` and the 10 `.json` files. The test: `SOURCE` (trimmed, one line) equals the manifest's commit; the set
  of files under `vectors/` minus `SOURCE` and `pi-extra/**` equals the manifest's set; each SHA-256 matches (`sha2`
  is already a dependency). The manifest is written only by an `#[ignore]` test run with `CARLINK_VECTORS_MANIFEST=1`
  while re-copying, so editing a copied file fails CI. Q99 asks SM for a `SHA256SUMS` in the folder to check against.

**A0c. `vectors/pi-extra/` (new files).** (Q1, I.8, pi-extra/README)
- Rewrite the stand-ins (read-only copy in the scratchpad) into the shared case format and op names, one file per
  topic (`park.json`, `registry.json`, `sched.json`, `encoding.json`, `envelope.json`, `cc.json`, `log.json`), with the
  fixture VIN `XP7YGCEK0RB000042` and the README seeds. Keep only cases that add something: drop any whose `in`
  equals a shared case, drop the decomposed-é name case (Q1), and rewrite (not keep) cases v1.2 changed (doors
  `fl`/`fr`, `bh-<8 hex>` ids, `below_dc`/`stop_dc`, 32-scalar names, depth 16, negatives as a parser rule, Pi
  error words). Stale-read timing cases go to `fresh`; anything needing Pi-only inputs (read timings beyond `fresh`)
  stays in the crate's unit tests (pi-extra README).
- After commit: a questions-file entry asking for the SM PR that copies `pi-extra/`, naming the Pi commit; any case
  SM answers differently becomes a new question (neither side changes until answered).

**A1. Registry (`src/registry.rs`).** (Q66, Q71 to Q76, Q34, E.3, E.4, D.3, `registry.json`)
- `Wake`: rename to the wire words `is_wake`, `none`, `none_refused_if_asleep`, `if_asleep`, `not_applicable`; add
  `NoneAlreadyIfAsleep` (`none_already_if_asleep`). `sentry-off` row: wake `NoneAlreadyIfAsleep` (Q34; today
  `IfAsleep`). Pi-only cases (`warmup-set`, `sched-*` on `bh-`) resolve to wake `none` (not `NoCar`); system verbs
  `not_applicable`.
- Add `Resolved::resend()` (`Safe`/`Once`) exactly as E.3 "Resend class": `once` for `auto-secure`, `remote-start`,
  `honk`, `flash`, `homelink`, the five `media-*`, `volume` with `delta`, `speed-limit-activate`/`-deactivate`/
  `-clear-pin`, `valet-mode`, `valet-reset-pin`, `pin-to-drive`, `pin-to-drive-reset`, `sw-update-schedule`,
  `key-add`, `key-temporary`, and every powered motion: `trunk-open`, `trunk-close`, `door-open`, `door-close`,
  `tonneau` open/close, `sunroof` (all actions), `windows-vent`, `windows-close`, `charge-port-close`. Everything else
  `safe` (Q66, I.5, change list 31).
- Add `Resolved::est_ms() -> Option<u64>`: `None` for Pi-only and system; 3000 for `is_wake`/`none`; 5000 for
  `if_asleep`, `none_refused_if_asleep`, `none_already_if_asleep` (D.3, README reading 22).
- Add `pub fn cable_check(verb, charging_state: Option<&str>) -> Result<(), Precondition>` with `CABLE_PLUGGED` =
  NoPower, Starting, Charging, Complete, Stopped, Calibrating; `charge-port-open` only on exactly `Disconnected`,
  `charge-cable-unlatch` only on a plugged state, other verbs ok (Q71, E.3, `cable_check`).
- Rows: `door-open`/`door-close` arg `door` ∈ `driver_front`, `passenger_front`, `driver_rear`, `passenger_rear`
  (Q72); `key-add` args `pub`, `role`, `form` ∈ `ios_device`/`android_device`/`cloud_key` (Q73); `key-temporary`
  args `pub`, `seconds`, `role`, `form`, window 90 s (Q74); `charge-cable-unlatch` phase P2; remove `nearby-chargers`
  (row and `nearby_chargers`) and add it to `RESERVED` (Q76).
- Internal add rows: `charge_schedule_add` and `precondition_schedule_add` take the S.3 field set of their type plus
  `sched_id` (never `"0"`) and `name`; `precondition-schedule-add` refuses `start`/`end` (Q20, E.3 notes).
- `sched_add`/`sched_edit`/`warmup_set` validators to v1.2 S.3: `battery_heat` = `start`, optional `max_minutes`
  5..=120, `one_time`, optional `times` (keys `sun`..`sat`, 0..=1439, canonical in args else `bad_args`),
  optional `target_dc`/`start_below_dc` 0..=378 with `target_dc ≥ start_below_dc`, `name` 1..=40, `days`,
  `enabled`; `end`/`how` refused. `wu`/`warmup-set`: `mode` `range`/`once`, `low_dc` −289..=267, `high_dc` ≤ 378 and
  ≥ `low_dc` + 27, `target_dc` 0..=378, `how` `manual`/`climate`/`max`, `start ≠ end`. Charge/precond `days` 0..=127,
  0 only with `one_time`; names 1..=40 (Q3 to Q11, Q19, S.3). Delete `supported_v1`'s S exclusion comment (the
  exclusion itself stays until piece 4 ships the S store).
- The `verb` op needs per row: `s_verb`, `backend`, the row tier as the highest its args can give (tonneau,
  sunroof, keeper, sched-edit, warmup-set report 1 or 2), and arg names with `required`. Keep the row's lowest tier
  internally if convenient, but export `max_tier()` for the vector.
- `ArgError` keeps its informative field; details `unknown_field`, `unknown_day`, `not_normalized` are text only,
  never codes (Q3, Q5, S.3).

**A2. JSON (`src/json.rs`).** (Q1, Q21, D.1, `encoding.json` `json`)
- `MAX_DEPTH` 127 with the top object as level 1 (128 and 129 `too_deep`).
- Remove `NEGATIVE_OK` and `JsonError::Negative`: the parser accepts any integer in ±(2^53−1). Negatives become a
  per-field schema rule (A5).
- `JsonError::code()` with SM's words: `bom`, `bad_utf8`, `bad_json` (EOF, unexpected, trailing, control in string,
  bad escape, `+1`, NaN), `duplicate_key`, `bad_number` (fraction, exponent, leading zero, `-0`, `-0.0`),
  `number_out_of_range`, `lone_surrogate`, `too_deep`, `not_object`.

**A3. Keys (`src/keys.rs`).** (Q1, B.1, `fp.json`, `hash.json`)
- `KeyError::code()`: `is_sm_key`, `is_pi_key`, `bad_prefix`, `bad_base64`, `bad_length`, `not_a_point`,
  `non_canonical_key`, `weak_key`; check order `not_a_point`, `non_canonical_key`, `weak_key` (the identity is
  `weak_key`, identity with sign bit `non_canonical_key`). `vin_h` refusal word `bad_vin`.

**A4. Envelope (`src/envelope.rs`).** (Q1, D.1, `envelope.json` `open`)
- `EnvelopeError::code()/detail()`: `too_large`; `bad_outer` + `json`/`keys`/`v`/`type`; `wrong_type`; `wrong_kid`;
  `bad_outer` + `p`/`sig`/`sig_length`; `bad_signature`; `bad_payload` + the A2 json code; `bad_version`. Check the
  open order matches README steps 1 to 8 (base64 and sig length after `wrong_kid`).

**A5. Payload schemas (`src/payload.rs`).** (Q21, Q36, Q48, Q49, Q81, Q13, D.1, D.6 to D.9, S.2, S.3, S.5)
- Negatives allowed only at: status `rssi`; `lat`/`lon` in charge/precond args, internal add rows and `sched` items;
  `volume.delta`; `low_dc`/`high_dc` in `warmup-set` args and the `wu` item; status `warmup.pack_min_dc`/
  `pack_max_dc`. Every other integer reader refuses a negative (`out_of_range`). Result `before`/`after`: never a
  schema refusal; a negative is dropped by the filter (A6).
- `Status`: add optional `relock_s` 30..=300; omit `busy` and `gear` when empty and read `null` as absent;
  `allow` is a set (duplicates ok) of the 9 switchable names only; a build without the executor may send only system
  verbs (Q49); `version` ≤ 32 characters; `doors_open` ≤ 15.
- `WarmupState`: the 11 states `off`, `not_configured`, `no_data`, `unplugged`, `not_in_park`, `outside_window`,
  `waiting`, `heating`, `cooldown`, `done`, `error`; `how` required exactly while `heating`; `msg` (≤ 200 scalars)
  only with `error`. `How` = `manual`, `climate`, `max` (Q11, Q13, S.5).
- `ItemBody::BatteryHeat` and `::Warmup` to the v1.2 fields (A1 list); `NAME_MAX` 40; `BATTERY_HEAT_MAX` 20; charge/
  precond `days` 0 only with `one_time`; `Sched.tz` always required (Q32); `car_read.unaddressable` absent rather
  than 0; S.2 ordering with `bh-` ids sorted numerically; refusal `why` words as `sched.json`.
- `Res`: an `accepted` with any final-only key is refused whole; a final needs `took_ms`, `woke`, `attempts`,
  `log_n ≥ 1`, `before`/`after` objects; `sched` checked only on `done` and `refused`/`changed_on_pi`, ignored
  elsewhere (D.6).
- Log kinds (`LogKind`, Q28, Q50, Q64, Q90, D.8): `Relock { id, why: no_door|remote_start, status: done|failed,
  code, attempts, dropped: Option<master_off|unpaired|restart> }`; `Kill { what: master_off|queue_dropped|cancel|
  unpaired, ids (≤ 32), more: Option<u64> }`; `PairWhat::Reset`; `pair` carries `sm_kid` only for
  paired/unpaired; optional fields omitted, never `null`; entry line ≤ 2048 bytes (oversize is `bad_entry`).
  `Dropped.reasons` keys are the `checks.json` drop words (A9).

**A6. New pure helpers for vector ops.** (D.6, D.7, `encoding.json`)
- `encoding::login_car(text) -> Option<String>` (`^carlink-(c[1-9][0-9]{0,9})-[0-9a-f]{8}$`, Q44) and
  `encoding::spki_pin(text) -> Option<String>` (strip `:` and ASCII whitespace, either case, 64 lowercase hex, Q45);
  move the parsing in `crates/api/src/carlink/core.rs` `parse_pin` and the web's `carFromUser` onto these rules.
- `payload::res_kept(verb, &Res) -> (Option<ResSched>, before, after)`: SM's D.6 filter (whitelist, value types,
  negatives dropped). The Pi uses it in a self-check that its own finals survive SM's filter.

**A7. Park (`src/park.rs`).** (Q16, Q37, Q70, E.2, `park.json`)
- Split the gate: `gate(verb: &Resolved, bcs: &Read<Bcs>, drive: &Read<Drive>) -> Gate` (pure, as `park`: `exempt`,
  `pass_asleep`, `pass`, `not_in_park`, `gear_unknown`, `precondition`) and `fresh(accepted_ms, send_ms,
  bcs_finished_ms, drive: Option<(started, finished)>) -> Fresh` (`ok`/`need_bcs`/`need_drive`, exactly 2000 passes,
  drive started strictly after accepted). The executor calls both (A7 keeps today's "read again" loop).
- Into the gate: media (`none_refused_if_asleep`) while asleep → `precondition`; step 1 passes for `none` and
  `none_already_if_asleep`; a failed or not-taken BCS read → `gear_unknown` (not "need"); `remote-start` `locked`/
  `user_present` check after a pass → `precondition` (move `remote_start_ok` in).
- `DriveRead.speed: Option<f64>` = max(|speed|, |speed_float|) of the fields present; only exactly 0 is still;
  NaN/inf moving (Q70).
- (v1.3 and v1.3.4 changed this rule; see those sections below.)
  New `heat_stop(how, bcs, drive) -> HeatStop { Send, Release }`: `manual` always `send`; `climate`/`max` only when
  BCS asleep or GVD.Drive `P`, else `release` (Q16, E.2 stop rule).
- All times monotonic (`CLOCK_BOOTTIME`) in the doc comments and callers (Q37).

**A8. Car codes and caps (`src/carcode.rs`, `src/caps.rs`, `src/state.rs`).** (Q26, Q27, Q38, Q41, B.5, I.4, `cc.json`)
- `carcode::verify`: the clock-step clamp first (a failure stamped > 900 s ahead re-stamped to now, a lock cut to
  ≤ now + 900 s, `last_step` never back); expose a `car_code(slot, code, now) -> slot_after` shape for the vector.
  `cc_rule(tier, cc, pi_switch)` helper for the `cc_rule` op.
- Caps: counted only at accept, for every accepted envelope but the seven exempt commands (`ping`, `cancel`,
  `log-sync`, `lock`, `trunk-stop`, `tonneau` `stop`, `warmup-test-stop`), which no limit refuses; no limit by default
  (Q126);
  `access_used_hour` = accepted opening envelopes; I.4 clamp for cap stamps, `idem` records and id-cache `recv_ms`.

**A9. I.3 (`src/check.rs`).** (Q22, Q23, Q25, Q26, Q27, Q39, Q43, I.3, `checks.json`)
- Seam for the `i3` op: put the lookups behind a trait (`I3Env`: `id_state`, `car_code_check`, `caps_ok`,
  `idem_earlier`, `executor_busy`, `store_queue_full`, plus the state fields) implemented by `Store` + `Local` and by
  the test from `fixtures.state`/`lookups`. Return `persist_seq` (true once past the replay check).
- Drop words = `checks.json` names: `too_large`, `bad_outer`, `wrong_type`, `wrong_kid`, `bad_signature`,
  `bad_payload`, `bad_version`, `wrong_car`, `wrong_vin_h`, `bad_id`, `bad_seq`, `in_progress`, `old_seq`
  (`DropReason::as_str`; replace `Unanswerable` by `BadId`/`BadSeq`, `WrongVin` → `wrong_vin_h`; these are the D.8
  `dropped` reason keys, Q50).
- Order after the replay check (persist `last_seq` + received first): 6 `clock_unsynced`; 7 `issued_ms` missing or
  not an integer → `bad_args`, then `clock_skew`; 8 `exec_deadline_ms` missing → `bad_args`, then `expired`; 9 `verb`
  not a string → `bad_args`, then `blocked_verb`/`unknown_verb`; 10 window; 11 actor; 12 idem; 13 args; 14 tier
  (missing, not 0..=2 or above → `bad_args`, below → `tier_too_low`); **14a** actor binding (new: `ping`/`cancel`/
  `log-sync` need `sys`, `sys` with any other verb refused, `rotate-key` needs `u-`, a `sched-` actor refused with a
  system verb, an S verb or tier 2); **15** `cc` malformed or on tier < 2 → `bad_args` (move it here: today the cc
  format is checked before args and tier); 16 `control_off` (ping/cancel/log-sync exempt) **and** while the BLE
  key's VIN does not match the paired `vin_h` (new `Local.vin_mismatch`, Q43); 17 `group_off`; 18 car code (verify
  whenever `cc` is present, used up even if a later step refuses; `car_code_needed` only with the switch on); 19 caps
  (never the seven exempt commands, Q126); 20 `duplicate_of`; 21 `busy`. Today a malformed field anywhere answers `bad_args` before
  `clock_unsynced`/`expired`; `Req::from_obj` must keep the parsed fields and the first bad one with its step.
- A malformed `cc` counts nowhere (no failure, no lock; Q26). An `idem` is recorded only on accept (Q24).

**A10. Schedules helpers (`src/sched.rs`, `src/encoding.rs`).** (Q2, Q5, Q19, S.2, S.3, B.1a, `sched.json`)
- `ItemId::BatteryHeat(u64)` for `bh-<decimal>` (no leading zero, not 0, ≤ u64::MAX; numeric order).
- `days_to_protocol`: 0..=127 (0 with `one_time` only, checked by the caller), still the identity (README reading
  27: confirmed against `crates/tesla_ble/src/schedules.rs`, Sunday = bit 0; say so in the questions file).
- `car_name(name) -> Option<String>`: remove Cc/Cf/U+2028/U+2029, cut to 40 scalars, all-whitespace or empty →
  `None`, leading/trailing spaces kept (check `sanitise_name` against the 12 cases).
- `days_active` = `in_window`; `mirror` unchanged; `f_from_dc`/`dc_from_f` half away from zero.
- `bh` id high-water mark rules (Q2) are store logic: piece 4 (E).

**A11. Log (`src/log.rs`).** (Q29, Q64, D.8)
- `batch_from`: batches of 1..=20 entries whose whole MQTT payload is ≤ 24576 bytes (not a fixed count).
- A log replaced after a local reset starts at `n` = 1, `prev` = 64 zeros, first entry `pair`/`reset`.

## B. `crates/tesla_ble` and `crates/tesla_telemetry`

- **B1. Resend class from the registry** (`carlink/cmd.rs` `CarCmd::repeat`). (Q66) Mark `Once` the powered motions:
  `Closure{Trunk, Open|Close}`, `Closure{Tonneau, Open|Close}`, doors, `Windows{..}`, `Sunroof{..}`,
  `ChargePortClose`, `KeyAdd`, `KeyTemporary`. Better: the executor uses `Resolved::resend()` (A1) and `repeat()`
  stays only as a test cross-check against it for every args case in `registry.json`.
- **B2. "No usable answer"** (`manager.rs` `fault_not_executed`, `once_outcome`). (Q66, I.5) Drop MessageFault
  TIMEOUT (2) and INTERNAL (11) from the "not run" list; map them to `SendOutcome::Unknown` (code `ble_error`, msg
  `fault <n>: <name>`). Update `every_send_result_maps_to_one_outcome`.
- **B3. Doors** (`carlink/cmd.rs`). (Q72, E.3) Add `ClosurePart::Door(DoorPos)` with `DoorPos` `DriverFront`,
  `PassengerFront`, `DriverRear`, `PassengerRear` → `ClosureMoveRequest.front_driver_door` /
  `front_passenger_door` / `rear_driver_door` / `rear_passenger_door`, OPEN or CLOSE only (never MOVE, no STOP verb).
  Remove the "doors not movable" refusal (cmd.rs ~1185). `read.rs` `doors_open` bit order stays driver/passenger.
- **B4. Key adds** (`carlink/cmd.rs`, `carlink/lease.rs`, `carlink/read.rs`). (Q73, Q74, Q86, E.3, I.5)
  `CarCmd::KeyAdd { pub65, role: AddableRole, form: KeyForm }` as the unsigned
  `WhitelistOperation.addKeyToWhitelistAndAddPermissions` (with `KeyMetadata.keyFormFactor` 6/7/9) and
  `CarCmd::KeyTemporary { pub65, role, form, seconds }` as `addImpermanentKey` through the same tap flow (never
  `…AndRemoveExisting`). A VCSEC WAIT for these two is `SendOutcome::WaitingForTap` (not "no usable answer"), and the
  lease gets a whitelist poll op used every 5 s until the deadline. Finals: listed with the role → `done`/`ok`;
  another role → `failed`/`internal`; never appeared → `failed`/`timeout`; car refusal → `car_refused`. If the car
  does not accept the impermanent add through the tap flow, `key-temporary` stays unbuilt (E.3).
- **B5. Speed** (`carlink/read.rs` `DriveSnap::from_proto`). (Q70) `speed: Option<f64>` = max(|field 102|,
  |field 106|) over the fields present (today field 102 alone wins, so `speed:0, speed_float:0.4` reads still);
  delete `speed_from_float`'s rounding.
- **B6. Charge state names** (`carlink/read.rs` `ChargingState`). (Q71) `as_car_name()` giving the car's spelling
  (`Disconnected`, `NoPower`, …) for `registry::cable_check`; `None` for an absent field or failed read.
- **B7. `update_state` `none`** (`read.rs` SwUpdate). (Q79) A read with no update reports `none`; unreadable `null`.
- **B8. Clock** (`crates/tesla_telemetry/src/clock_sync.rs` `maybe_set_clock_from_vehicle`, `run/archiveloop`
  `set_time`). (Q53, Q61, D.4) Step the clock from the car only while not synced now (systemd's rule: `adjtimex`
  ok and `maxerror` < 16 s; share `ntp_synced` from `crates/api/src/carlink/env.rs`); `set_time` skips its
  `ntpdig -S`/`sntp -S` step while `NTPSynchronized=yes`.
- **B9. Sentry hold readers** (`keep_awake.rs`, `lock.rs`, `carlink/mod.rs` `carlink_sentry_hold_active`). (Q83,
  Q87, I.6) Unchanged rules (presence is the hold); add a test that the asleep `sentry-off` hold is honoured.

## C. `crates/api/src/carlink` (executor, status, log, I.3 wiring)

- **C1. Verb support** (`verbs.rs` `UNSUPPORTED_THIS_BUILD`, `supported_this_build`, `plan`). (Q72 to Q77) Remove
  `nearby-chargers` (now reserved). Add `door-open`/`door-close` (`plan` → B3, `before`/`after` source
  GVD.Closures `doors_open`; no D.6 target, so `already` only from the car). Add `key-add` once B4 is built and
  field-tested (SM keeps it behind its own car flag, E.3 notes); `key-temporary` stays unsupported until its tap
  flow is verified on a car. `auto-secure` stays
  Model X only by the trimmed, upper-cased VIN's 4th character (Q77).
- **C2. Cable check** (`verbs.rs` `plan`, `exec.rs` `after_wake` `Pre`). (Q71, I.5, `cable_check`) `charge-port-open`
  gets `Pre::Cable` (today `Pre::None`): a GVD.Charge pre-read, then `registry::cable_check`; anything but
  `Disconnected` → `refused`/`precondition` "a charge cable is plugged in; use Release cable" (or "the charge state
  could not be read"), nothing sent. `charge-cable-unlatch`'s `Pre::PluggedIn` uses the same function.
- **C3. Resend and cancel finals** (`exec.rs` `send_loop`). (Q66, Q68, I.5) Use `job.resolved.resend()`; a `once`
  verb after "no usable answer" ends `failed` (`timeout` if nothing came back, else `ble_error`) with
  "no usable reply from the car; it may have happened". Track `last_unknown`: a cancel seen after a send with no
  usable answer (at the retry wait or the gate loop) ends `failed` with that send's code and "cancelled after a send
  with no reply; it may have happened", not `cancelled`; `done` if a written frame was answered OK.
- **C4. `sentry-off` while asleep** (`exec.rs` `after_wake`, `mod.rs` `job_done`). (Q34, Q83, Q91, E.1, D.6, I.6)
  Wake `none_already_if_asleep`: BCS asleep → run `fx.before_first_send` (write the hold), then `done`/`already`,
  `attempts:0`, `before`/`after` `{sentry_on:false}`, nothing sent, `woke:false`. Awake → infotainment send, est 5000.
  `job_done`: undo the hold only for this command's own hold, only when the final is **not** `done` and nothing
  was written or every written frame was "not run" or refused (today: `attempts == 0 || car_refused`, which would
  drop the asleep `done` hold).
- **C5. Drive re-read after a wake** (`exec.rs` `read_drive`). (Q69, E.2 step 3) Deadline check
  `now + 1000 + est_ms(verb) ≤ exec_deadline_ms` (today `deadline_allows(WAKE_POLL_MS, 0)`), not cancelled, only
  within 5000 ms after AWAKE following this command's own wake.
- **C6. Gate wiring** (`exec.rs` `send_loop`). (Q37, A7) Call the split `park::gate` + `park::fresh` on monotonic read
  times; `accepted_sent_ms` is when the `accepted` publish call returned; remove the separate `remote_start_ok`
  call (now in the gate). Media verbs asleep stay `precondition` before any wake.
- **C7. VIN mismatch gate** (`core.rs` `handle_req`, `status_payload`, `view`). (Q43, I.1, I.3 step 16) Pass
  `vin_mismatch` (current BLE VIN's `vin_h` ≠ paired) into `Local`; refuse with msg "The Pi's car key is for a
  different car; pair again"; status `control_on:false` while mismatched (keeps the paired `vin_h`). Add a test.
- **C8. Slug check at pairing** (`core.rs` `pair_check`). (Q44, B.2) When the user name matches the B.1a login
  format, refuse a typed slug that differs: "The car does not match the user name" (A6 `login_car`).
- **C9. Repeat pairing = unpair then pair** (`core.rs` `pair_commit`, `state.rs` `set_pairing`). (Q42, Q63, I.1,
  B.2) Run the full unpair wipe first (car-code slots and switch, id cache, unacked marks, `idem`, `prev_conn`,
  watches dropped with entries, `kill unpaired`); keep the Pi key, caps, opening cap, log.
- **C10. Unpair and master off** (`core.rs` `unpair`, `set_settings`; `mod.rs` `unpair`, `stop`). (Q81, Q90, I.1,
  I.6, D.8, G.5) Unpair: `kill` `what:"unpaired"` with the ended ids (not `master_off`), then one `relock` entry per
  dropped watch `failed`, `dropped:"unpaired"`, code = last lock try's or `internal`, written **before** the
  `pair`/`unpaired` entry. Master off: `kill master_off`, then per watch `relock` `dropped:"master_off"` right after.
  `kill.ids` lists commands stopped, queued Pi-only edits dropped and SM test runs ended, never watches; > 32 ids →
  `more`. The page shows "auto-relock dropped; the car may be unlocked".
- **C11. Cancel never ends a watch** (`core.rs` `cancel`, `stop_flags`, `stoppable`). (Q81, Q96, I.5, I.6) `cancel`
  stops only the running command (and, in piece 4, queued Pi-only edits and SM test runs); `stop_flags` for a cancel
  leaves watches alone; only master off and unpair stop watches. The D.3 stop flag (storage failure) does not end a
  watch (Q62).
- **C12. Relock start and outcome** (`mod.rs` `job_done`, `start_watch`; `sidefx.rs` `watch`). (Q81, Q82, Q90, Q92,
  Q96, Q97, I.6) Start the unlock watch after `done` (`ok` or `already`) **also when a cancel arrived first** (today
  `done && !cancelled`). Remote-start watch: end on R, N or D (not only D), ignore `user_present`. `sidefx::watch`
  returns `(status, code, attempts)` and the entry carries `why` (`no_door`/`remote_start`) and `attempts`; "locked
  before any lock was written" writes no entry; the car's "already locked" → `done`/`already`. Window, polls and
  retries on the monotonic clock (today `end_wall`).
- **C13. Relock across a restart** (`mod.rs` `resume_watches`, `sidefx.rs` records). (Q98, I.6) Record
  `{id, why, saved_ms}` (wall) before the send, `window_end` as monotonic remaining + wall for display. At start:
  resume only with master on and paired, and only after NTP sync; the age check `now − saved_ms ≤ 15 min` on the
  synced clock right before resuming; wait for sync at most 15 min of monotonic time after service start. Dropped
  record → `relock` `failed`/`internal`, `dropped:"restart"` (today: a warning only).
- **C14. Status** (`core.rs` `status_payload`). (Q36, Q48, Q57, Q81, D.7) Add `relock_s`; omit empty `busy`/`gear`;
  `access_used_hour` = accepted opening envelopes (A8); `prev_conn` as today. Warm-up states (A5) are used by piece 4
  (`warmup` stays absent while schedules are not shared).
- **C15. Log entries** (`core.rs` `note_reset`, `flush_drops`, `relock_log`, `cancel`). (Q28, Q50, Q64, D.8)
  `note_reset` writes `pair` `what:"reset"` (today `unpaired`), as entry 1 of a replaced log; `dropped` reasons with
  the A9 words, at most one per 60 s; `relock` per C12/C13; `kill` per C10; `cmd.cc_slot` only when the car-code
  step ran.
- **C16. `log-sync`** (`core.rs` `answer` → `Out::LogSync`, `mod.rs` `log_sync_step`). (Q29, Q51, D.8) `upto_n` =
  min(max(`from_n`, oldest kept) + 199, `log_n` at request); batches by A11 (≤ 24576 bytes), 1 per second; a newer
  `log-sync` replaces the owed range; each gets its own `done`/`ok` at once.
- **C17. Re-publish on every connection** (`core.rs` `begin_connection`/`subscribed`, `unacked_finals`; `link.rs`).
  (Q46, Q59, I.2) On every new connection (not only at start) queue, in order, the latest cached result of every
  marked id (the final, else `accepted`; today only `Final` marks are kept) then the unacked `log` messages, as new
  PUBLISHes. Marks are dropped when the id leaves the D.5 cache, at unpair, pairing, New Pi key and reset.
- **C18. Restart answer** (`core.rs` `open_with`). (Q58, D.3) Clamp `took_ms ≥ 0` (receipt from a clock that later
  stepped back).
- **C19. Reset** (`core.rs` `reset_state`, `RESET_FILES`). (Q64, I.1) Check it also removes `conn`/`prev_conn` and
  the I.4 counters; a renamed-aside log is replaced by a new one starting at `n` = 1 (C15).
- **C20. Storage failure** (`core.rs` `handle_req` fatal path, `mod.rs`). (Q47, Q62, D.3) Under the stop flag the
  running relock lock still goes out (C11); nothing else is sent except E.2 heating stops (piece 4).
- **C21. Tests** (`tests.rs`, `tests_exec.rs`, `sim.rs`). (I.8) Add: `charge-port-open` plugged or unreadable →
  `precondition`, nothing sent; asleep `sentry-off` keeps its hold, `attempts:0`; `cancel {all}` during a relock
  watch leaves it running and it locks; master off/unpair drop watches with `dropped` entries; a relock record
  restored before NTP sync is age-checked after sync; a clock step between the gear read and the send does not make
  it fresh; a `once` motion with a TIMEOUT fault is not resent; cancel after an unknown send → `failed`; VIN mismatch
  → `control_off`; repeat pairing wipes slots; `log-sync` stops at 200.

## D. Web UI (`web/src/components/settings/areas/carlink/`)

- **D1. `PiLogCard.tsx`.** (Q28, Q64, Q90, D.8, H.5) Readable lines per kind: `relock` with `dropped` in red
  ("Auto-relock dropped; the car may be unlocked", with the reason), `why`, `attempts`; `kill` `unpaired`; `pair`
  `reset`; `dropped` with the new reason words; never a raw `null`.
- **D2. `ControlCard.tsx`.** (Q81, I.6, I.7) Master-off and Unpair confirmations say a running auto-relock is
  dropped and the car may stay unlocked; show the "auto-relock dropped" notice from the view after either. Relock
  window text unchanged (30..=300, now also in status).
- **D3. `PairingCard.tsx` / `api.ts`.** (Q42, Q43, Q44, Q45, B.2, I.1) Repeat pairing warns that car-code slots are
  wiped and everyone enrols again; refuse Save when the typed slug differs from the login name's ("The car does not
  match the user name"); VIN mismatch callout uses "The Pi's car key is for a different car; pair again" and shows
  control as off; the pin field accepts `:`/spaces/either case (A6 rule).
- **D4. `CarCodesCard.tsx`.** (Q38, B.5, H.2) "Wait for a new code" after a code was used by a refused command.
- **D5. Tests** (`CarlinkArea.test.tsx`): the D1 to D3 texts.

## E. Piece 4 (listed only; the crate helpers above come first)

- `bh` id high-water mark (persisted, rebuilt from the store at load, kept at unpair) and the in-use skip (Q2).
- Battery-heat store migration: `start`/`max_minutes`/`one_time`/`times`, `_F` → dc one-time migration (re-run while
  only `_F` keys exist), name cleanup, load-time `times` re-normalisation (Q3 to Q8, Q10).
- Warm-up: `mode`, dc fields, defaults, `on:true`/`start_below_dc` need the broker URL (`precondition`), Pi page dc
  checks (`high_dc ≥ low_dc + 27`, not `high_f ≥ low_f + 5.0`) (Q9, Q10, Q12, `web/src/lib/schedules.ts` and the
  warm-up page).
- Status `warmup` with the 11 states (hyphens → underscores), only while sharing (Q13, S.5).
- Tracked test runs (`warmup-test-start`/`-stop`), joins, 30-min end, ends on unplug/leaving P/master off/unpair/
  cancel/stop flag (Q14, Q17); all S verbs listed in `verbs` only once shipped.
- Heating gate for every automation start with the no-wake-loop rule (one wake per 10 min per occurrence), and
  `park::heat_stop` for every stop (`climate`/`max` released out of P, tried again when the gear can't be read) in `winter_precondition.rs` and
  `battery_heat.rs` (Q16; safety-relevant, worth doing as soon as piece 4 starts).
- Edits that end a battery-heat run (not a rename) (Q15); data/snapshot write order (Q18); car-name normalisation
  and `unaddressable` in the read path (Q19); internal add rows' name write rule (Q20); `sched` `n`/`ver` resets
  (Q31); `tz` required, no IANA name → sharing off (Q32); sharing needs master **and** `schedules` (Q54); queue in
  memory, dropped entries `cancelled` (Q30).

## Groups B to D: what was built (v1.2)

Behaviour that changed in `tesla_ble`, `tesla_telemetry`, `crates/api/src/carlink` and the web page. Tests named in
brackets.

**BLE (`crates/tesla_ble`).**
- Resend class: `CarCmd::repeat()` marks every powered motion `Once` (closures other than frunk and stops, windows,
  sunroof, `charge-port-close`, key adds); the executor takes the registry's `Resolved::resend` as well, and a test
  checks the two never disagree over every `registry.json` args case
  [`the_registry_resend_class_matches_the_commands_own`].
- MessageFault `TIMEOUT` (2) and `INTERNAL` (11) are "no usable answer" (`Unknown{Unreadable}`), never "not run".
- Doors: `ClosurePart::{Driver,Passenger}{Front,Rear}Door`, OPEN and CLOSE only (`BuildError::DoorMove` for anything
  else).
- `key-add` / `key-temporary`: `CarCmd::KeyAdd`/`KeyTemporary` with `role` and `form`; `build()` refuses them
  (`TapOnly`), `tap_request()` gives the unsigned VCSEC whitelist request, sent by `PersistentSession::send_tap_once`
  (one write, `SendOutcome::WaitingForTap`, trust untouched). The executor then polls `Whitelist` every 5 s until the
  key shows (done/ok), shows with another role (failed/internal) or the deadline (failed/timeout).
- `DriveSnap.speed` is `Option<f64>` = `park::drive_speed` (max of `|speed|` and `|speed_float|`), so `speed 0` with
  `speed_float 0.4` is moving. `ChargingState::as_car_name()` feeds `registry::cable_check`.
- Clock: `clock_sync::maybe_set_clock_from_vehicle` and `run/archiveloop` `set_time` step the clock only while it is
  not NTP-synced [`test/archiveloop-set-time.test.sh`].

**Executor and service (`crates/api/src/carlink`).**
- Verbs: `door-open`/`door-close` supported (BCS read, no target); `nearby-chargers` gone (reserved);
  `key-add`/`key-temporary` built but still refused `unknown_verb` until field-tested (`UNSUPPORTED_THIS_BUILD`);
  `auto-secure` only for a Model X VIN.
- `charge-port-open` and `charge-cable-unlatch` read GVD.Charge first and run `registry::cable_check`; anything but its
  answer is `precondition` with nothing sent [`charge_port_open_needs_a_disconnected_cable`].
- A `once` verb is never resent after a send with no usable answer; a cancel after such a send ends `failed`
  ("…it may have happened"), not `cancelled` [`a_powered_motion_with_no_usable_answer_is_never_resent`,
  `a_cancel_after_a_send_with_no_answer_is_failed`].
- After any send with no usable answer, every final that is not `done` ends its `msg` with "it may have happened"; its
  status and code stay, and a later try that was not run or not sent does not clear it
  [`the_last_try_after_a_send_with_no_answer_says_it_may_have_happened` and the three tests after it].
- `sentry-off` while asleep: `done`/`already`, `before`/`after` `{sentry_on:false}`, nothing sent, hold kept; the hold
  is removed only when the command ended not done **and** nothing may have run
  [`sentry_off_while_asleep_is_already_with_nothing_sent`, `sentry_hold_set_kept_cleared`].
- Gate: freshness on the monotonic clock; the drive read must start after the `accepted` publish returned
  (`SentMark` set by the link when the PUBLISH was written); the post-wake re-read checks `est_ms` against the
  deadline [`a_wall_clock_step_does_not_make_a_stale_read_fresh`,
  `the_drive_read_must_start_after_accepted_was_published`].
- VIN mismatch: while the BLE key's VIN (none counts) gives another `vin_h`, `Local.control_on` is false: every verb
  but ping/cancel/log-sync is `control_off` with "The Pi's car key is for a different car; pair again", and status
  says `control_on:false` (the page keeps the switch as set and shows the mismatch)
  [`a_ble_key_for_another_car_turns_control_off`].
- Pairing: a login name in Sentry Mate's format must name the typed car ("The car does not match the user name"); a
  repeat pairing runs the whole unpair wipe first (car-code slots included); the SPKI pin is 64 hex digits, `:` and
  spaces ignored, either case, base64 refused [`a_slug_that_differs_from_the_login_name_is_refused`,
  `a_repeat_pairing_runs_the_full_unpair_wipe`, `pins_parse_as_hex_with_colons_spaces_and_either_case`].
- Watches: a cancel never ends a watch, and an unlock that ends done after a cancel still starts one; master off
  writes the `kill` entry then one `relock` `failed` `dropped:"master_off"` per watch; unpair writes `kill`
  `unpaired` (if a command ran), the `dropped:"unpaired"` entries, then `pair` `unpaired`; `kill` lists only the
  running command (at most 32 ids, the rest in `more`); the remote-start watch ends on R, N or D and ignores
  `user_present`; "already locked" is `done`/`already`; a restored record waits for NTP sync (at most 15 min of
  monotonic time) and is age-checked on the synced clock, else dropped with `dropped:"restart"`; a running relock
  still locks after a storage failure [`a_cancel_never_ends_a_relock_watch`,
  `master_off_and_unpair_drop_the_watches_with_entries`,
  `a_relock_record_restored_before_ntp_sync_is_age_checked_after_sync`,
  `a_fatal_core_error_stops_the_command_but_the_relock_still_locks`,
  `master_off_kill_entry_lists_only_the_running_command`].
- Status: `relock_s`; `busy`/`gear` omitted when empty. The page's view adds `relock_watches`.
- Local reset logs `pair` `what:"reset"` (with `pi_kid`) and removes the broker login, results, unacked marks, conn
  and every switch, keeping the log and the Pi key [`the_local_reset_logs_pair_reset_and_removes_what_i1_lists`].
- `log-sync` covers at most 200 entries from `max(from_n, oldest)` [`log_sync_covers_at_most_200_entries`].
- Every connection re-publishes the unacknowledged results, `accepted`-only ones included (PUBACK key `<id>.a`, which
  clears the mark only while no final exists); entries already in the outbox are not queued twice
  [`an_unacknowledged_accepted_goes_again_on_every_connection`].
- `took_ms` ≥ 0 on the restart answer.

**Web page.** `PiLogCard` shows a dropped relock in red ("Auto-relock dropped; the car may be unlocked (<reason>)"),
the `kill`/`pair` `what` words, `attempts` as lock tries and `more`, and never a null (helpers in `logText.ts`).
`ControlCard` asks before master off while a relock runs and shows the VIN-mismatch callout; `PairingCard` warns that
a repeat pairing wipes car codes and drops a running relock, blocks Save on a slug mismatch, uses the VIN-mismatch
text, and the unpair confirm names a running relock; `CarCodesCard` says "Wait for a new code". Tests in
`CarlinkArea.test.tsx`.

New question: Q102 (`update_state` for the car's `Unknown`).

### Review fixes (v1.2)

- **`accepted` must be published before the drive read (E.2, Q37).** While the link has not written the `accepted`
  PUBLISH (`SentMark` unset), the gate does not read GVD.Drive; it waits in 50 ms steps, bounded by the deadline and
  the cancel flag, and never falls back to the hand-off time. A command whose `accepted` is never published expires
  with nothing sent. The running command keeps its mark in the core, so a re-publish at the next connection (after
  the first copy was lost with the outbox) marks it and the command goes on
  [`the_drive_read_must_start_after_accepted_was_published`, `an_accepted_that_is_never_published_sends_nothing`,
  `a_lost_accepted_is_waited_for_until_its_re_publish`]. Service tests have no broker, so there an `accepted` counts
  as published when queued (test-only `hold_publish` turns that off).
- **"May have run" is never cleared (I.6).** A later try's refusal no longer resets it, so a `sentry-off` whose first
  try got no usable answer keeps its Sentry hold [`a_refusal_after_a_send_with_no_answer_keeps_the_sentry_hold`].
- **No BLE car key.** The page's `vin_matches` now follows the gate (false with no BLE VIN), with `ble_key` telling
  the two cases apart; the refusal and the page say "The Pi has no BLE car key; set one up for this car" (Q103).
- **`pi-extra/` outs carry the informative keys** and are compared exactly on the Pi, as Sentry Mate compares them;
  all 727 pass on Sentry Mate's crate at `f2ad7d8` too. `dump_pi_extra_outputs` (ignored) writes the Pi's output for
  regenerating them.
- **Key-card refusal** not read yet: Q104; `key-add`/`key-temporary` stay unsupported.

New questions: Q103, Q104.

# Car control on the Pi: piece 4

Piece 4 is section S on the Pi. It gives the Pi one schedule store, with the list version `ver` and the publish
counter `n`. The car's schedules (read over BLE), the Pi's battery-heat schedules and the battery warm-up settings
all become S.3 items in that store. The Pi publishes them as a signed, retained `t:"sched"` message. It applies
Sentry Mate's six S verbs (`sched-add`, `sched-edit`, `sched-delete`, `warmup-set`, `warmup-test-start`,
`warmup-test-stop`) and sends the status `warmup` block and `sched_ver`. It also routes every heating start and
stop that the warm-up and battery-heat runners send through the E.2 gate and `park::heat_stop`.

Contract: `docs/spec/car-control.md` v1.2, sections S.1 to S.7, D.6 `sched`, D.7 `warmup`/`sched_ver`, D.8 `sched`,
D.9, E.1 "Pi-only", E.2 ("Pi-only edits while driving", the heat start/stop rules), E.3 S rows and notes, I.4, I.5
(the schedule-store queue), I.7, I.8 (Schedules) and I.9. Answers Q2 to Q20, Q30 to Q32 and Q54 in
`docs/spec/car-control-answers.md`. Vectors: `sched.json`, `park.json` `heat_stop` and `fresh`, and `registry.json`
S rows (already passing through the crate helpers). New questions: Q105 to Q111 (P4.15).

Owner rules that shape this piece (none may be weakened by an implementation choice):

- **Off by default.** Nothing is published and no S verb runs until the owner pairs, turns on the master switch and
  turns on the `schedules` group (and, for the two test verbs, `comfort`). The S verbs go through the normal I.3
  pipeline: only Sentry-Mate-signed envelopes, silent drops, a duplicate id gets the cached result, refused until
  NTP-synced, and the owner's I.4 limits (none by default, Q126).
- **The Pi's existing features keep working unchanged** for an owner who never pairs: the Schedules page, Winter
  battery warm-up (Sentry Mate MQTT pack temperature, time window, keep in range / warm once, manual battery
  preconditioning by default, never falls back to Climate, stops on unplug or out of Park, 2 h cap, Test now) and
  battery-heat schedules (Run now, Stop, one-time, per-day times, start-below, target). Two changes are
  deliberate, because the spec now requires them for every heating start and stop the Pi sends, paired or not:
  unknown gear never starts heating, and Climate or Max that the Pi started is released instead of stopped when a
  good read shows that the car is not in Park (P4.11; a read that fails is tried again, v1.3.4).
- **Car items:** Park gate on a fresh read, no BLE send started or retried after `exec_deadline_ms`, the car's
  reply decides the result, and the Pi never writes a car list it has not just read.
- **Pi-only items** (`battery_heat`, `wu`): no BLE, any gear (driving included), applied in FIFO order from the
  schedule-store queue.
- **Warm-up:** never heats unplugged, stops on unplug or out of Park (`heat_stop`), never falls back to Climate on
  its own, and never wakes the car just to read a temperature.
- **Append-only log:** one `sched` entry for each new `ver` while paired, written before that `ver` is published.

## P4.1 Layout

| File | New / changed | What |
|---|---|---|
| `crates/carlink/src/sched.rs` | changed | Pure helpers: ids, order, diff, car normalisation, float °F migration (P4.3, P4.4) |
| `crates/carlink/vectors/pi-extra/sched.json`, `park.json` | changed | Pi-only cases (P4.13); the copied files are never edited |
| `crates/tesla_ble/src/carlink/read.rs` | changed | `ReadWhat::ChargeSched`, `ReadWhat::PrecondSched`; legacy and manual-precondition fields in `ChargeSnap` |
| `crates/tesla_ble/src/carlink/cmd.rs` | changed | Schedule builders (internal E.3 rows) |
| `crates/tesla_ble/src/schedules.rs` | changed | `from_proto` raw values kept for the normaliser; no change to the JSON the page sees |
| `crates/api/src/carlink/sched/mod.rs` | new | `SchedStore`: `sync.json`, the lock, `ver`/`n`, item meta, snapshot, `bh` mark, reconcile, `sched` build |
| `crates/api/src/carlink/sched/car.rs` | new | Car reads, normalisation, diff, write + read-back, unconfirmed write |
| `crates/api/src/carlink/sched/verbs.rs` | new | The S edit verbs (Pi-only and car items), conflict rule, results |
| `crates/api/src/carlink/sched/queue.rs` | new | The schedule-store queue (FIFO, depth 8, in memory) and its applier task |
| `crates/api/src/carlink/sched/tz.rs` | new | The Pi's IANA zone name, watched for changes |
| `crates/api/src/carlink/heat.rs` | new | The heating gate (start) and `heat_stop` (stop) with the no-wake-loop limiter, used by both runners |
| `crates/api/src/carlink/warmup.rs` | new | The status `warmup` block, and the two test verbs' executor plans |
| `crates/api/src/carlink/{core,mod,link,exec,verbs,routes,ui}.rs` | changed | Routing, `Out::Sched`, retain, status, resets, sharing, the BLE slot, the page view |
| `crates/api/src/winter_precondition.rs` | changed | dc settings and migration, the tracked test run, heat gate and `heat_stop`, live-status export |
| `crates/api/src/battery_heat.rs` | changed | dc fields and migration, name cleanup, `bh` ids, heat gate and `heat_stop`, S apply, store hooks |
| `crates/api/src/schedules.rs` | changed | Car edits from the Pi page go through the store (fresh read, B.1a ids, read-back, `origin:"pi"`) |
| `web/src/lib/schedules.ts`, `web/src/pages/Schedules.tsx` (+ tests) | changed | dc fields, dc checks, the sync chip, origin badges, the tracked test |

`supported_this_build` (core) lists the six PS rows only in a build that has this piece, so `registry::supported_v1`
stays as it is for the vectors. While the Pi cannot name its zone, the `schedules` group counts as off (P4.6).

## P4.2 The schedule store

**One store, two places (I.9, Q18).** The owner's data stays where it is today and follows the normal backup:

- warm-up settings in `sentryusb.conf`;
- battery-heat schedules in `/mutable/sentryusb-battery-heat.json`;
- the car's own lists in the car.

The control folder (`carlink::state_root()`, not backed up, every write through `fsutil::write_atomic` with fsync)
gets one new file, `sched/sync.json`, holding only the sync state:

```json
{"v":1,"ver":412,"n":231,"origin":"car","at_ms":1765389990000,"shared":true,"tz":"Europe/Amsterdam",
 "bh_mark":1765380000,
 "meta":{"ch-1765300000":{"ver":410,"origin":"car","at_ms":…},"bh-1765380000":{…},"wu":{…}},
 "snapshot":{"bh-1765380000":{…wire fields…},"wu":{…wire fields…}},
 "car":{"state":"asleep","ok_ms":…,"unaddressable":0,"truncated":false,
        "items":{"ch-1765300000":{…normalised wire fields…},"ld":{…}},
        "raw_ids":{"charge":[1765300000,…],"precond":[…]}},
 "unconfirmed":null}
```

- `ver`: the list version (S.2). It goes up by 1 on every change to the store's item set or wire fields, from any
  origin, whether sharing is on or off, and also on a sharing change and on a zone change. Invariant (checked
  before every save): every `meta[id].ver` ≤ `ver`. `n`: increases by 1 on every `sched` publish. Both are only
  ever written forward. The one exception is the reset below.
- `meta`: per item `ver`/`origin`/`at_ms`. An item's `ver` is the list `ver` at which that item last changed.
- `snapshot`: each Pi item's wire fields exactly as last recorded. This is the safety net of I.9: at start, and
  again under the lock before every publish, `reconcile_pi` rebuilds the Pi items from the two data files. Any
  difference from the snapshot is recorded as one new `ver` with `origin:"pi"`. That covers a crash between the
  data write and the `sync.json` write, a restored backup, a hand edit and a load-time re-normalisation.
- `car`: the car copy, as last read (S.2 normalised values), plus the raw ids of both lists (hidden items included)
  for B.1a id uniqueness. `items` holds only addressable items.
- `bh_mark`: the B.1a high-water mark. At every load it becomes max(stored, highest `bh` id in the battery-heat file).
  Unpair and pairing keep it.
- `unconfirmed`: at most one car write whose read-back failed (S.3 step 2): `{cmd: <ULID or "pi">, origin: "sm" |
  "pi", item, op: "add" | "edit" | "delete", fields, written_ms, expires_mono_ms}`. It is persisted, and dropped
  after the next complete read or after 30 min (monotonic).

**Type and lock.** `pub(crate) struct SchedStore` lives in `crates/api/src/carlink/sched/mod.rs`, with a
process-wide accessor `sched::store() -> &'static SchedStore` (a `OnceLock`, so it exists unpaired and in `--dev`). It
holds the state behind a `tokio::sync::Mutex<StoreState>`. This is the single schedule-store lock of S.3 step 1:
the Pi's Schedules page, the runners' Pi-item changes, the queue applier and the car-item S verbs all take it. Lock
order is always store lock, then a runner's own lock (`battery_heat` `entries`, `winter` `runtime`), never the
reverse. A runner never awaits the store lock while it holds its own lock.

**Entry points** (all `async`, all under the store lock):

```rust
impl SchedStore {
    /// Run `f` (which changes a Pi data file and fsyncs it), then record the
    /// difference as one new `ver` with `origin` (S.3 step 1 / I.9 order: data,
    /// counters, log, publish). Returns the new `ver`, or None when nothing changed.
    pub(crate) async fn pi_change<T>(&self, origin: Origin, f: impl FnOnce() -> Result<T, E>) -> Result<(T, Option<u64>), E>;
    /// Record a complete car read (P4.5): diff by id and field, `origin:"car"`
    /// (or the unconfirmed write's origin when the read shows exactly that write).
    pub(crate) async fn car_read(&self, read: CarReadResult) -> Option<u64>;
    /// Counters only (I.9): `n` = 0 (next publish 1), `ver` = 1, every item `ver` 1,
    /// `origin:"pi"`, `at_ms` now; `bh_mark`, the car copy and the data kept; `unconfirmed` dropped.
    pub(crate) async fn reset_counters(&self, now_ms: u64);
    /// Sharing or zone changed: `ver` + 1, `origin:"pi"` (zone: every Pi item takes that `ver`).
    pub(crate) async fn set_sharing(&self, shared: bool, tz: Option<String>);
    /// The next `sched` payload (P4.6), with `n` + 1 persisted before it is returned.
    pub(crate) async fn build(&self, pi: &PiIds, now_ms: u64) -> Result<Sched, CoreError>;
    pub(crate) async fn view(&self) -> SyncView;   // the Pi page (P4.12)
}
```

`record(new_items, origin)` is the one private function that bumps `ver`. It runs when the item set differs from the
current one, where "differs" compares wire fields, with `lat`/`lon` equal within 20 micro-degrees and the stored
value kept inside that tolerance. It gives only the added and changed items the new `meta`, and drops the removed
ids from `meta`, `snapshot` and `car.items` (the deletion propagates). It writes `sync.json` (fsync), then, while
paired, appends the D.8 `sched` entry `{ver, origin, items_changed}` (ids in S.2 order, from
`sched::items_changed`), then asks for a publish (P4.6). If the `sync.json` write fails, the change is not
recorded. The data file is already written, so the next `reconcile_pi` records it.

**First start of a build with this piece.** `sync.json` is absent, so the store starts at `ver` 1 with every item at
`ver` 1, `origin:"pi"` and `n` 0. Sentry Mate has never had a `sched` from this Pi (`last_ver` 0), so this is valid
even when the Pi is already paired.

**Resets (I.9, Q31).** `Core::pair_commit` and `Core::unpair` call `reset_counters` after the existing wipe and
before the first status of the new pairing. The list `ver` is never reset alone.

## P4.3 Mapping to the S.3 items

| Store source | S.2 type / id | Fields on the wire (S.3) | Notes |
|---|---|---|---|
| Car charge schedule (GVD 10, `ChargeSchedule`) | `charge` / `ch-<car id>` | `name`?, `days`, `start`?, `end`?, `one_time`, `enabled`, `lat`, `lon` | `start` only when `start_enabled`, `end` only when `end_enabled` (minutes, car time). `days` = `days_of_week` (identity, `sched::days_from_protocol`) |
| Car precondition schedule (GVD 11) | `precond` / `pc-<car id>` | `name`?, `days`, `precondition_time`, `one_time`, `enabled`, `lat`, `lon` | |
| GVD.Charge legacy scheduled charging | `legacy_charge` / `lc` | `enabled`, `minutes` | only when the car sends the fields (Q109). **Not in this build (Q114)** |
| GVD.Charge legacy scheduled departure | `legacy_departure` / `ld` | `enabled`, `minutes`, `precond`, `off_peak`, `off_peak_end` | **Not in this build (Q114).** `precond`/`off_peak` from the `preconditioning_times` / `off_peak_charging_times` one-ofs (`all_week` → `all`, `weekdays` → `weekdays`, absent → `off`) |
| `battery_heat.rs` `Schedule` | `battery_heat` / `bh-<id>` | `name`?, `days`, `start`, `max_minutes`?, `one_time`, `times`?, `target_dc`?, `start_below_dc`?, `enabled` | `id` → `bh-{id}` (`GET /api/battery-heat/{id}` maps 1:1). `days_of_week` → `days`; `start_time` → `start`; `times` keeps only `sun`..`sat` keys (canonical after the load-time `normalize`); empty name → no `name` |
| `winter_precondition::Settings` | `warmup` / `wu` | `on`, `mode`, `low_dc`, `high_dc`, `target_dc`, `how`, `start`, `end`, `days` | `enabled` → `on`, `method` → `how`, `window_*` → `start`/`end`/`days`. The broker settings never appear (S.3) |

- **Units.** Temperatures are integer deci-°C everywhere on the wire and in the stores after migration (P4.4).
  Minutes are wall-clock minutes. Car items are in car time. `bh` and `wu` are in the Pi's zone, named in `tz`
  (P4.6). Nobody converts times.
- **Days.** Bit 0 = Sunday in all three sources (the car's `days_of_week`, `Schedule::days_of_week`,
  `WINTER_PRECONDITION_WINDOW_DAYS`), so the map is the identity, as `days_to_protocol` already says. The B.1a
  confirmation against vehicle-command's `days_of_week` is still owed: `tesla_ble/src/schedules.rs` already writes
  that field with bit 0 = Sunday, and the field test (P4.14 step 6) checks one schedule set from the Tesla app.
- **Names.**
  - Car names: `sched::car_name` (S.2) when reading. The fresh read keeps the raw name, for the E.3 rule "write the
    car's raw name back when the edit's name equals its normalised form".
  - `bh` names: stored as received from an S command (never trimmed). The Pi page still trims what the owner types
    (`Schedule::normalize`, only on the page path). Both go through the B.1a character rules.
  - `wu` has no name.
- **Car ids.** `ch-`/`pc-` carry the car's u64 unchanged. A car item with id 0, or one that still fails S.3 after
  normalisation, is left out and counted in `car.unaddressable` (`sched::normalise_car_item` returns
  `Err(Unaddressable)`).
- **New ids (B.1a), before any write:**
  - `sched::next_car_id(now_s, &raw_ids)`: Unix seconds, +1 while the id is in either raw list, never 0. Used by
    `sched-add` and by the Pi page (this replaces `schedules::assign_id`).
  - `sched::next_bh_id(now_s, mark, &in_use)`: max(now_s, mark + 1), +1 while in use, never 0. Used by `sched-add`
    and by `battery_heat::upsert` (this replaces `now_unix.max(1)` + skip). Then `bh_mark` = the new id, saved
    under the lock before the data write.
- **Order and limits (S.2).** `sched::wire_rank(&ItemId)` sorts `ch-`, `pc-` (numerically), `lc`, `ld`, `bh-`
  (numerically), `wu`. At most 20 `bh`, exactly one `wu`, and at most 64 items: Pi items are never cut, car items
  fill up to 64 − Pi items, and `car_read.truncated` is set when car items were cut.

New pure helpers in `crates/carlink/src/sched.rs` (unit tests; Pi-only vector cases where an op exists):

```rust
pub fn wire_rank(id: &ItemId) -> (u8, u64);
pub fn items_changed(old: &[(ItemId, ItemBody)], new: &[(ItemId, ItemBody)]) -> Vec<ItemId>; // S.2 order
pub fn body_equal(a: &ItemBody, b: &ItemBody) -> bool;          // lat/lon within 20 µdeg, else exact
pub fn next_car_id(now_s: u64, raw: &[u64]) -> u64;
pub fn next_bh_id(now_s: u64, mark: u64, in_use: &[u64]) -> u64;
pub fn normalise_car_item(raw: &RawCarItem) -> Result<(ItemId, ItemBody), Unaddressable>;
pub fn dc_from_f_float(f: f64) -> Option<i32>;                  // round_half_away((f − 32) × 50 / 9), finite only
pub fn dc_from_c(c: f64) -> Option<i32>;                        // round_half_away(c × 10), status pack temps
```

## P4.4 Migration of the owner's stored data

The migration runs at every load and is idempotent, so restoring an old backup migrates again (B.1a, Q6, Q10). No
stored schedule or setting is dropped.

**Warm-up (`winter_precondition.rs`).**
- New keys `WINTER_PRECONDITION_LOW_DC`, `_HIGH_DC`, `_TARGET_DC` (integers). `Settings` gets `low_dc`,
  `high_dc`, `target_dc: i32` in place of the `_f` floats.
- `Settings::from_config`:
  - any `_DC` key present: the `_DC` keys win and the `_F` keys are ignored;
  - only `_F` keys present: each is converted with `dc_from_f_float`, and `migrated = true`.
- Range check in dc after conversion: `low_dc` −289..=267, `high_dc` ≤ 378 and ≥ `low_dc` + 27, `target_dc`
  0..=378, `start ≠ end`, `days` 1..=127. The old float ranges map inside these (−20..=80 °F → −289..=267, ≤ 100 °F
  → ≤ 378, 32..=100 °F → 0..=378). The old `high_f ≥ low_f + 5.0` gives at least 27.78 dc before rounding and at
  least 27 after, so every old valid setting stays valid. A hand-edited invalid value falls back as today: an
  invalid value takes its default and an invalid combination turns the feature off.
- `spawn()` writes the migrated keys once, through `store.pi_change(Origin::Pi, …)`: it writes the `_DC` keys,
  removes the `_F` keys and `K_OLD_CHECK`, and fsyncs. `sentryusb_config::write_file` gets an fsync of the file and
  its directory if it lacks one (I.9 write order).
- `Inputs`/`decide` compare in dc: the pack temperature is `dc_from_c(min_c)`, with `AT_MARK_F` replaced by exact
  integer comparison, so "at the mark" stays exact.
- The API keeps `lowF`/`highF`/`targetF` in GET (derived with `f_from_dc`, display only) and adds `lowDc`/`highDc`/
  `targetDc`. PUT accepts either. The new page sends dc; an old cached page's `_F` values are converted with
  `dc_from_f_float`. `validate` switches to the dc rules (Q10), so the page never refuses a pair that `warmup-set`
  accepts (33/38 °F).

**Battery heat (`battery_heat.rs`).**
- `Schedule` gets `target_dc`, `start_below_dc: Option<i32>` (serialised `targetDc`, `startBelowDc`). It keeps
  `target_f`/`start_below_f` as deserialise-only legacy fields (`#[serde(default, skip_serializing)]`), so
  `deny_unknown_fields` still accepts both the old file and an old page's POST.
- `from_saved` migrates each entry. A dc value present wins; otherwise the `_f` value is converted with
  `dc_from_f_float`.
- Names: `encoding::sanitise_name(name, 40)` (removes Cc/Cf/U+2028/U+2029; empty or White_Space-only becomes
  unnamed `""`).
- `times`: `normalize_times()` (the existing `normalize` without the name trim). Only days in `days`, no value
  equal to `start_time`, and an empty map becomes absent.
- If anything changed, the file is rewritten once (fsync) under `store.pi_change(Origin::Pi, …)`.
- A stored entry that still fails S.3 after this (a hand edit: `days` 0, `target_dc < start_below_dc`, a minute
  over 1439) is kept in the file and shown on the page as "Needs fixing". It is not run, and it is not published
  (Q108).
- `validate` compares in dc. Runs use `dc_from_c(coldest)` against `target_dc`/`start_below_dc`. The live
  `coldest_f` in the API stays (display), and `coldestDc` is added.
- File writes use `write_atomic` (fsync) instead of `fs::write` + rename.

**Runs survive the migration.** `SavedEntry.run` and `last_occurrence` are untouched, so a run in progress during
the update ends by its own rules.

## P4.5 Reading the car's schedules

`sched/car.rs`:

```rust
pub(crate) struct CarReadResult { pub state: CarReadState, pub items: Vec<RawCarItem>, pub legacy: Option<Legacy>, pub finished_ms: u64 }
pub(crate) async fn read_lists(lease: &mut dyn Lease, what: Lists) -> Result<CarReadResult, ReadFail>; // no wake, ever
pub(crate) async fn reread_task(svc: &'static Service);   // the S.2 triggers
```

- **BLE.** New `ReadWhat::ChargeSched` (GVD 10) and `ReadWhat::PrecondSched` (GVD 11) return the raw lists
  (`Snap::ChargeSched(Vec<RawCharge>)`, `Snap::PrecondSched(Vec<RawPrecond>)`), keeping the raw name and f32
  `lat`/`lon`. `ChargeSnap` gains `legacy: Option<LegacySnap>` (scheduled charging mode, start minutes, departure
  minutes, `preconditioning_times`, `off_peak_charging_times`, `off_peak_hours_end_time`) and
  `precon_supported`/`precon_allowed`, which P4.11 uses.
- **Never wakes.** Every read starts with `Op::Bcs`. If the car is asleep, the result is `state: asleep` with no
  list read; `car_read.state` becomes `asleep` and the car items stay as last read. No BLE key or adapter gives
  `no_ble`, a failed list read gives `failed`, and `ok` is set only when all three reads (10, 11, Charge) worked.
- **Triggers** (`reread_task`, one task per service, unpaired too, so the Pi page benefits):
  - every 10 min while the last BCS (executor cache or gate file) says awake and the BLE health check passes;
  - within 30 s after a BCS asleep → awake edge;
  - right before and after every car write (P4.7, P4.8);
  - after a Pi-page `GET /api/schedules` that read the car anyway (that read is recorded; no second read).
- **BLE slot.** Every API-side lease user takes `Service::ble_slot` (a `tokio::sync::Semaphore` of 1): the
  executor, the re-read, the heating gate (P4.11) and Pi-page car edits. A re-read holds its lease with a cancel
  flag. An executor job that wants the slot sets that flag, and the re-read ends without recording anything and is
  retried 30 s later. A re-read therefore never causes an SM command's `busy`, and SM commands always win.
- **Recording.** `SchedStore::car_read` normalises (S.2), keeps the raw ids, and compares with the car copy by id
  and every field (`body_equal`). New, changed and missing items make one `ver` with `origin:"car"`; a missing item
  is removed (the deletion propagates). Then `car_read`, `ok_ms` and `unaddressable` are updated and a publish is
  asked for, which makes a new `n` even when `ver` did not change (S.2 "after every re-read").
- **Unconfirmed write.** If `unconfirmed` is set and this complete read shows exactly the write (add or edit: the
  item equals `fields`; delete: the id is absent), that item is recorded with the write's origin (`sm` or `pi`), and
  anything else found in the same read gets a separate `origin:"car"` ver recorded first. Then `unconfirmed` is
  cleared. If the read shows something else, all differences are `car`.

## P4.6 Building and publishing `sched`

- **Sharing** (`SchedStore::sharing(&Local)`): paired, master switch on, `schedules` group on, and `tz::name()`
  returns a zone. `Core::set_settings` and the zone watcher call `set_sharing` when the result changes (`ver` + 1,
  `origin:"pi"`). While sharing is off, the status `allow` omits `schedules`, the S verbs get `group_off` (through
  the effective group set given to `check`), `warmup` and `sched_ver` are absent from the status, and the page says
  "Set the Pi's time zone to share schedules" when the zone is the reason.
- **Zone** (`sched/tz.rs`): `name()` reads `timedatectl show -p Timezone --value`, else `/etc/timezone`, else the
  `/etc/localtime` symlink target under `zoneinfo/`. It accepts only an IANA-looking name (`payload::is_tz`, with no
  POSIX `<…>`/offset strings), and `Etc/UTC`/`UTC` only when that is what the system says. Polled every 60 s and at
  every publish; a change bumps `ver` with every Pi item taking that `ver` (S.2 `tz`).
- **Build** (`SchedStore::build`): `reconcile_pi(Origin::Pi)` first. Then:
  - shared: `items` in `wire_rank` order with the truncation rule, `car_read` from the car copy;
  - not shared: `items: []`, no `car_read`.

  `tz` is always present: the zone, or the last known one when the zone cannot be named (the schema requires it).
  `Sched::validate()` runs, and so does the 64 KiB cap after sealing. A message that fails either is never
  published: it is logged locally at most 1/min and the last good one stays retained.
- **Triggers** (`Service`, coalesced to at most 1 per 2 s, always sending the latest state):
  - on every connection, right after the first status (`Core::subscribed` queues it after the status);
  - on every new `ver`;
  - after every recorded car re-read;
  - on a sharing change: the `shared:false` message goes out once, then only as the heartbeat;
  - every 15 min as a heartbeat (`tokio::time::interval`, same `ver`, new `n`);
  - **immediately, not coalesced:** the publish an S command needs before its final (S.3 step 3).
    `Out::Sched { bytes, urgent: true }`.
- **Link** (`link.rs`):
  - `Out::Sched` is published QoS 1 with **retain 1**, the only retained topic (C.1). The `publish` helper gets a
    `retain: bool` that is true only for `Topic::Sched`.
  - The outbox keeps at most one queued `sched`; a newer one replaces an unsent one.
  - In the priority pick, `Topic::Sched` joins `Res`/`Status`, in FIFO order among them, so an S command's
    `sched` always leaves before its final (today `Res` would overtake it).
  - The broker retains the latest copy in memory (C.1). The Pi never publishes a zero-length clear.
- **Log** (D.8): `sched` entries come from `record` (P4.2), so every new `ver` while paired is in the chain before
  its message goes out. The S command's own `cmd` entry follows the `sched` entry.
- **Status** (D.7): `sched_ver` = the `ver` of the latest built `sched` while sharing. `warmup` comes from P4.9. Both
  are added to `Core::status` and to `status_fingerprint` (temperatures excluded, S.5).

## P4.7 The S verbs from Sentry Mate

**Routing in `Core::handle_req`** (after I.3 and the caps; `registry::sched_args` already validates every arg rule,
including canonical `times`, `unknown_field` and the type/id match):

| Verb (args) | `Resolved.pi_only` | Goes to | Park gate | Wake |
|---|---|---|---|---|
| `sched-add` `type:"battery_heat"`; `sched-edit`/`sched-delete` on `bh-`; `warmup-set` | true | the schedule-store queue (`Out::SchedQueue(Job)`), `accepted` at once | none (any gear) | none |
| `sched-add` `charge`/`precond`; `sched-edit` on `ch-`/`pc-`/`lc`/`ld`; `sched-delete` on `ch-`/`pc-` | false | the serial executor (`Out::Run`, `busy` if it is running) | E.2 | `if_asleep` |
| `warmup-test-start`, `warmup-test-stop` | false | the serial executor | E.2 | start `if_asleep`; stop `none_already_if_asleep` (v1.3, Q110) |

`check::Local.sched_queue_full` is set from `queue.len() >= 8`, so a full queue answers `busy` (I.5). The two SM
endpoints (`…/commands`, `…/schedules/commands`) are SM's routing only. The Pi has one `req` topic and accepts the S
verbs there like any other verb.

**The schedule-store queue** (`sched/queue.rs`, in memory, FIFO, depth 8; separate from the executor, so a running
car command never blocks it):

- `Service::sched_queue: Mutex<VecDeque<Job>>`; one applier task, woken by `Notify`.
- Per entry:
  1. If `env.now_ms() > job.exec_deadline_ms`: final `expired`, nothing written.
  2. Take the store lock.
  3. **Conflict check** (below).
  4. Precondition: `start_below_dc` on an add or edit, or `warmup-set on:true`, while `SENTRY_MATE_MQTT_URL` is
     empty gives `refused`/`precondition` with the S.3 text. Nothing is written.
  5. Apply through `pi_change(Origin::Sm, …)` (P4.8 explains the battery-heat and warm-up apply functions).
  6. `record` makes the `sched` log entry, then the `cmd` entry.
  7. Publish `sched` (urgent).
  8. Final `done` with `sched:{ver, item}` and the `cmd` entry's `log_n`.
- `cancel` naming queued ids (or `all:true`), master off and G.5 local off drop entries, each with one final
  `cancelled`/`cancelled` and nothing written. An entry already being applied finishes with its own final. At unpair
  the queue is dropped with nothing published (the id cache is wiped). The `Out::Stop(scope)` handling in `mod.rs`
  drains matching queued entries through `Core::finish_dropped_sched`.
- Restart: the queue is not resumed (D.3). A command interrupted mid-apply gets the existing restart answer, and the
  snapshot reconcile at start records any half-applied change as `pi`.

**Conflict rule** (`sched/verbs.rs`, `fn conflict(store, &SchedArgs) -> Result<(), Refusal>`), run under the lock:

- `base_version > store.ver`: `refused`/`bad_args` (re-pair reset; SM reloads the dialog).
- `sched-edit`/`sched-delete`: the item is missing, or `meta[item].ver > base_version`. This gives
  `refused`/`changed_on_pi` with `sched:{ver: store.ver, item}`. Nothing is written.
- `warmup-set`: `meta["wu"].ver > base_version` is the same conflict, with `item:"wu"`.
- `sched-add`: never a version conflict. Too many items (21st `bh`, or 64 in all, counting the car copy) gives
  `refused`/`precondition` "Too many schedules".
- An unrelated change never conflicts.

**Car items** (`sched/verbs.rs`, `async fn run_car(job, lease, env, store) -> CarResult`, called by `exec::run` for
these verbs in place of the plain `send_loop`). It reuses the executor's wake, gate and `send_checked` machinery
unchanged.

1. Wake per `wake(verb, args)`, then the E.2 gate on fresh reads (the drive read started after the `accepted`
   PUBLISH, `SentMark`). Refusal `not_in_park`/`gear_unknown`; nothing read or written.
2. **Fresh read** of the item's list (`ChargeSched`, `PrecondSched`, or `Charge` for `lc`/`ld`), started after
   `accepted`. A failure ends `failed` (`ble_error`, `timeout` or `no_session`) with nothing written.
   `store.car_read` records any difference as `origin:"car"` and publishes.
3. Take the store lock (held until the read-back is recorded) and run the conflict rule. `sched-add` chooses
   `next_car_id` against the fresh raw ids.
4. Build the internal row:
   - `charge-schedule-add`/`precondition-schedule-add` with the id (add and edit), carrying `name` by the raw-name
     rule (E.3 notes) and `lat`/`lon` µdeg → f32 degrees;
   - `…-remove` for delete;
   - `scheduled-charging`/`scheduled-departure` for `lc`/`ld`.

   New `CarCmd::{ChargeScheduleAdd(ChargeSched), ChargeScheduleRemove{id}, PrecondScheduleAdd(PrecondSched),
   PrecondScheduleRemove{id}, ScheduledCharging{enabled, minutes}, ScheduledDeparture{…}}` are all `Repeat::Safe`
   (an add with the same id replaces the schedule). The gate re-runs before every try, and no try starts after
   `exec_deadline_ms`. The car's reply decides: a refusal is `refused`/`car_refused` with the car's words.
5. **Read-back** of the same list, which must finish within 15 s after the write. It may run past the deadline
   because it is not a send.
   - Shows the change (normalised, tolerance): `record` with `origin:"sm"`, the stored item taking the values read
     back; publish (urgent); `done`/`ok` with `sched:{ver, item}`.
   - Shows something else: record the differences as `origin:"car"` and publish, then `refused`/`car_refused`,
     "The car did not keep the change" (also when the car kept a shorter name).
   - Fails: persist `unconfirmed`, then `done`/`ok` with `sched:{ver: <before the write>, item, read_back:false}`,
     "Sent; not read back yet". The next complete read decides (P4.5).
6. `before`/`after` are `{}` (no state keys); `attempts` counts the builder's writes.

**Deletions propagate** on all three paths:
- a Pi-page or SM delete of a `bh` drops it from `items` at the new `ver` (a heating run is ended under the E.2 stop
  rule, P4.11);
- an SM delete of `ch-`/`pc-` is recorded from the read-back;
- an item that vanished in the car or the Tesla app is removed at the next re-read with `origin:"car"`.

`lc`, `ld` and `wu` are never deletable (`bad_args`, already in `sched_delete_parse`).

**`warmup-test-start` / `warmup-test-stop`** run in the executor (`comfort` group, Park-gated, `if_asleep`) through
`warmup::plan_test_start()`/`plan_test_stop()` (P4.10). Their result carries no `sched`.

## P4.8 The Pi's own Schedules page and the runners

The routes and their JSON shapes stay. Each change additionally goes through the store:

- `battery_heat::save_schedule` / `delete_schedule` run their existing `change(…)` inside
  `sched::store().pi_change(Origin::Pi, …)`. `upsert` takes `next_bh_id` for new ids and keeps its run rules
  (`runs_differently` ends a run on anything but a rename; a delete of a running schedule keeps the hidden entry
  until its stop went out, but the id leaves `items` at once).
- New `battery_heat::apply_sm(args: &SchedArgs, sentry_mate: bool) -> Result<u64, Refusal>` maps an S.3
  `BatteryHeat` body to `Schedule` (name stored exactly as received, `times` array → map, dc fields) and runs
  `upsert`/`remove` without the page's trim. `Run now`/`Stop` stay Pi-local: they change no wire field, so they make
  no `ver`.
- The runner's one-time "turn itself off after the run" (`after_end`) no longer edits the schedule inside `tick`.
  It queues `disable_after_run(id)`, which `tick` runs after dropping `entries`, through
  `pi_change(Origin::Pi, …)`. The `enabled:false` is then a `pi` ver with its log entry (S.3). Run-state saves
  (`SavedRun`) change no wire field and make no `ver`.
- `winter_precondition::put` runs its config write inside `pi_change(Origin::Pi, …)`. A change of only the broker
  settings changes no `wu` field and so makes no `ver`. New `winter::apply_warmup_set(body) -> Result<(), Refusal>`
  writes the nine `wu` fields (and nothing else) to `sentryusb.conf`, fsync, then `reconfigure`.
- **Car edits from the Pi page** (`schedules.rs` `save_charge`, `save_precondition`, `remove`) keep their URL and
  JSON. Each now does the following:
  1. Take `ble_slot` (wait at most 2 s, else 409 "The Pi is busy talking to the car; try again") and the store
     lock.
  2. Open a lease, wake as today (`actions::wakes_car_first`), and do a fresh read of the list.
  3. Choose a new id by `next_car_id`.
  4. Send the builder with `send_checked`.
  5. Read back.
  6. Record the result: read-back shows the change → `pi` ver; differs → `car` ver plus 502 "The car did not keep
     the change"; read-back failed → `unconfirmed` with origin `pi` and the page shows "Sent; not read back yet".

  Pi-page car edits are **not** Park-gated, as today. They are the owner's own local action, not a remote command
  (Q106). `GET /api/schedules` still reads live (and with `wake=1` still wakes on the owner's click). The read is
  recorded in the store, and the response gains `sync` (P4.12).

## P4.9 The status `warmup` block

`warmup.rs`: `pub(crate) fn live(now_ms: u64, now_mono: u64) -> Option<WarmupLive>` reads
`winter_precondition::live_snapshot()`, a new `pub(crate)` copy of the runtime fields under its lock. It returns
`None` unless sharing (D.7).

| Field | From |
|---|---|
| `state` | the warm-up `State`, mapped hyphen → underscore to `payload::WarmupState` (11 states, Q13), with these wire rules: `heating` whenever a warm-up or test heating is ours (so a test while the warm-up is off is `heating`, and `off` means warm-up off **and** no test); a heating start refused by the gate (`not_in_park` or `gear_unknown`) shows `not_in_park` for that occurrence until a later start passes or the occurrence ends; a broker that is not usable (`MqttState::Error`, or no URL) is `not_configured` on the wire (S.3 "never part of wu"), while the Pi page keeps its own `error` + `mqttDetail`; `error` only for a failed or refused heating command within `ERROR_SHOWN_SECS`; after a stop that gave up, `error` goes before all but `heating` (v1.3.4, Q125) |
| `msg` | only with `error`: fixed text plus the car's own words, e.g. "The car refused to start battery heating: <car reason>", "The car did not answer when asked to start battery heating; it may have happened" or "Could not start battery heating" (never a helper verb). It never contains helper output, the broker URL, host, user or a path; it is sanitised and cut like D.6 `msg` (≤ 200) |
| `test` | a tracked test run (P4.10) is going |
| `how` | the method of the heating that is ours, only while `state` is `heating` |
| `pack_min_dc` / `pack_max_dc` | `dc_from_c(Readings.min_c / max_c)` while `can_live`, else `null` (the warm-up only uses live readings) |
| `in_window` | `Settings::occurrence(local_now()).is_some()`, computed even while off |
| `plugged_in` | `Plug::Yes` → true, `Plug::Unplugged` → false, `LastKnown`/`Unknown` → `null` (Q107) |
| `since_ms` | Pi wall time when the wire `state` last changed (tracked in `warmup.rs`, not persisted; a restart restamps) |
| `age_ms` | `pi_ms` − the wall time of the pack reading, absent while there is none |

A change of `state`, `test`, `in_window` or `plugged_in` triggers a status (at most 1 per 2 s). Each runner pass
updates `winter::LIVE_TX: watch::Sender<LiveKey>`, the service's status loop selects on it, and
`Core::status_fingerprint` covers those four fields.

## P4.10 Test runs: one tracked run for Sentry Mate and the Pi page

`winter_precondition.rs` gets a tracked test in its `Control`:

```rust
pub(crate) struct TestRun { from: TestFrom /* PiPage | Sm(Ulid) */, how: Method, since: u64 /* mono */,
                            joined_bh: bool, ending: bool }
pub(crate) enum TestPlan { Already { test: bool }, Join, Start(Method), Refuse(&'static str) }
pub(crate) fn plan_test_start(method: Option<Method>) -> TestPlan;   // saved `how` for SM; the page may pick one
pub(crate) fn test_started(from: TestFrom, how: Method, joined: bool);
pub(crate) enum StopPlan { NotHeating, SharedWithBatteryHeat, Stop(Method) }
pub(crate) fn plan_test_stop() -> StopPlan;
pub(crate) fn stopped_by_request(how: Method);
pub(crate) fn end_sm_tests(scope: &StopScope);   // master off, unpair, cancel id / all, D.3 stop flag
```

**`warmup-test-start`** (executor):
1. Wake (`if_asleep`).
2. Pre-read GVD.Charge. `charging_state` `Disconnected` (or the warm-up's live `Plug::Unplugged`) gives
   `refused`/`precondition` "Plug in the car first". An unknown plug does not refuse.
3. `plan_test_start(None)`:
   - automatic heating already ours: `done`/`already`, nothing sent, stays automatic (`test:false`);
   - a test already running: `done`/`already`, keeps its 30-min end;
   - a battery-heat run holds `manual` and the saved `how` is `manual`: `test_started(Sm, Manual, joined: true)`,
     `done`/`already`, `test:true`, nothing sent;
   - otherwise `Start(how)`: the E.2 gate, then `CarCmd::BatteryPrecondition{on:true}` / `Climate{on:true}` /
     `DefrostMax{on:true}` with `send_checked`. On `ok`, `test_started(Sm(id), how, false)`. Under the
     `manual_turn` for `manual`, the sharing rule still holds.
4. The run's end is the runner's job, not the command's: the command ends `done` once the start is sent.

**The Pi page's Test now** (`POST /api/winter-precondition/test` `{"action":"start","method"?}`) uses the same
`plan_test_start(method)` and sends through `heat::start` (P4.11). The page still chooses a method locally (S.3), and
the route still answers with the first start's outcome. The difference is that the test is now tracked, where today
it is a one-shot send.

**Test end** (in the warm-up `decide`, before the automatic rules, at the first of these):
- the saved mode's stop temperature on a live reading (`high_dc` for range, `target_dc` for once);
- 30 min on the monotonic clock;
- a positive unplug;
- leaving P;
- `ending` set by `end_sm_tests` (SM-started tests only: master off, unpair, a cancel of its id or `all`, the D.3 stop
  flag).

At the end, no further start is sent and the heating is stopped once through `heat::stop` (P4.11): `manual` is
stopped, `climate`/`max` are released when a good read shows another gear than P. A joined test only releases its claim and sends
no stop while the battery-heat run still holds `manual`. `Core::stop_flags`, the master-off path, unpair and
`cancel` call `end_sm_tests`; the `kill` entry already lists the running id.

**`warmup-test-stop`** (executor, Park-gated, never wakes since v1.3; see "v1.3" below for the order), via `plan_test_stop()`:
- `NotHeating` (including when only a battery-heat run heats): `done`/`already`;
- `SharedWithBatteryHeat`: release the claim, `done`/`ok` "Heating continues for a battery-heat schedule", nothing
  sent;
- `Stop(how)`: send the off for that method (`send_checked`). On `ok`, `stopped_by_request(how)` ends the test or
  the automatic heating, as the page's Stop does. The page's `{"action":"stop"}` uses the same plan.

Whether automatic heating may restart in the same window occurrence is Q111. Until it is answered, it does not.

## P4.11 The heating gate and `park::heat_stop` in both runners

`crates/api/src/carlink/heat.rs` is the only way either runner (and the Pi page's Test now) sends a heating start or
stop. It is used whether or not Sentry Mate is paired.

```rust
pub(crate) enum HeatKey { Window(i32 /* local day */), BatteryHeat { id: u64, occurrence: Option<i32> }, Test(u64) }
pub(crate) enum StartOutcome { Sent(Outcome, Option<String>), NotInPark, GearUnknown, NoWake /* limiter */, Busy }
pub(crate) enum StopOutcome { Sent(Outcome, Option<String>), Released, Retry(String), GaveUp(String), NothingToStop, NotWanted }
pub(crate) async fn start(how: How, key: HeatKey) -> StartOutcome;
pub(crate) async fn stop(how: How, owner: HeatOwner, last_try: bool, wanted: &dyn Fn() -> bool) -> StopOutcome;
pub(crate) fn non_waking_gear(shift: Option<Shift>, at_mono: u64);   // CAN DI_gear, gate file, GVD read while awake
```

**`start`.**
1. Take `ble_slot` (wait ≤ 5 s, else `Busy` and the runner retries next pass) and open a lease.
2. `Op::Bcs`. If asleep: wake only if the limiter allows (below), else `NoWake`.
3. BCS read ≤ 2 s old, then a GVD.Drive read started after this decision (`decided_mono`, the stand-in for
   `accepted`).
4. `park::gate` with the registry row of the method's verb (`battery-precondition`/`climate-on`/`precondition-max-on`)
   and the freshness of `park::fresh` on the monotonic clock. This reuses `exec`'s gate helpers (`read_bcs`,
   `read_drive`, the post-wake re-read rule), moved into a `GateReader` that both use.
5. The send. For `manual`, the `precon_supported`/`precon_allowed` flags of a GVD.Charge pre-read replace the
   helper's old check, with "no" → `Outcome::Refused` and the car's words, and `precon_status` feeds
   `manualPreconStatus`.

Unknown gear never starts heating.

**No-wake-loop limiter** (E.2, Q16; in memory, keyed by `HeatKey`): after a start for a key failed the gate, no
further wake for that key until `non_waking_gear` reports P after the failure, and in any case at most one wake per
10 min per key. Without a wake, a start may still be tried whenever the car is awake anyway.

**`stop`.** Not gated and never wakes.
1. Take `ble_slot`; safety stops wait up to 30 s.
2. `Op::Bcs`. If awake, GVD.Drive. Both reads must finish ≤ 2 s before the send.
3. `park::heat_stop(how, bcs, drive, past_cap)`:
   - `Send`: send the off with `send_checked`.
   - `Release`: nothing is sent. The runner records the heating as no longer its own, and the page shows "Climate
     was left on because the car is not in Park".
   - `Retry`, `GiveUp` (v1.3.4): the gear could not be read; see "v1.3.4" below.
   - `Nothing` (v1.3, Q105): BCS positively asleep, for every method. Nothing is sent (`NothingToStop`) and every
     heating on record ends (see "v1.3" below).

**Runner wiring.**

`winter_precondition.rs`:
- `tick` calls `heat::start`/`heat::stop` instead of `run_command`, with `HeatKey::Window(occurrence)` (or
  `Test`).
- `NotInPark`/`GearUnknown`: the pass records `State::NotInPark` and a `gate_refused` occurrence.
- `Released`: `c.heating = None` with `last_action = "released"`. For warm-once, `ends_occurrence` still applies.
- `Retry`: a failed stop (60 s hold, heating on record). `GaveUp`: `StopWhy::GaveUp` (v1.3.4 below).
- The decide rules stay. `out_of_park` still triggers a safety stop on a current reading, but which stop
  (send/release) is now `heat_stop`'s.
- The 20-min re-send is a `start` (gated). The method never falls back on its own: `MethodChange` happens only on
  the owner's setting.
- Feed `non_waking_gear` from `on_mqtt_event` (`DI_gear`) and from the gate file.

`battery_heat.rs`:
- `tick` calls `heat::start(How::Manual, HeatKey::BatteryHeat{…})`/`heat::stop(How::Manual)`.
- `waiting_for` drops "or the gear is unknown": a start is only tried when no current reading says R/N/D, and the
  gate decides.
- `manual` stops always go out (`heat_stop` = `Send`).
- The shared-manual rule (`manual_turn`, `others_hold`) is unchanged and is taken around `heat::*`.

`run_command` (the `sentryusb-ble-action <verb>` path) leaves every heating path. The page's explicit
`{"action":"stop","method":…}` becomes `heat::stop(method)`, so nothing heats or stops outside this module.

## P4.12 The web Schedules page

- **Unchanged:** the sections, the editors and the routes. Battery heat stays "on the Pi" with Run now/Stop.
- **Units:**
  - `lib/schedules.ts` gains `fFromDc`, `dcFromF` (B.1a: `Math.sign(x) * Math.round(Math.abs(x))`) and
    `cFromDc`.
  - `BatteryHeatSchedule.targetDc`/`startBelowDc` and `WinterSettings.lowDc`/`highDc`/`targetDc`.
  - A field the owner did not touch is sent back with its original dc value (no drift).
  - `validateWinter` uses the dc rules ("High must be at least 5 °F (2.7 °C) above Low", `high ≥ low + 27`), and
    `validateBatteryHeat` uses 0..=378 dc and `target ≥ start below`.
- **Sync chip** (new `SyncChip` at the top), from `sync` in `GET /api/schedules`, `GET /api/battery-heat` and
  `GET /api/winter-precondition`, or from `GET /api/carlink/sched` (new route, `SchedStore::view`):
  - "Shared with Sentry Mate · list v412 · sent 12 s ago";
  - "Not shared: turn on Schedules in Settings › Sentry Mate control";
  - "Set the Pi's time zone to share schedules";
  - "Sentry Mate control is off";
  - hidden when not paired.

  Plus "Car copy as of 14:02 (car asleep)" from `car_read`, and "N schedules in the car can't be shown in Sentry
  Mate" when `unaddressable`.
- **Origin badges** per row, from `sync.items[id]`: "Set from Sentry Mate", "Changed in the car or Tesla app",
  "Set here", each with its time. A row with an unconfirmed write shows "Sent; not read back yet".
- **Warm-up card:**
  - the live state shows "Test (from Sentry Mate)" or "Test" with its end time;
  - `released` shows "Climate was left on because the car is not in Park";
  - `not_in_park` explains that a start waits for Park.
- **Edits while driving:** nothing changes on the page; Pi items were always editable.
- **No echo:** the page sends only on a click, as today.
- **Tests** (`Schedules.test.tsx`):
  - the chip states;
  - an untouched °F field round-trips its dc;
  - 33/38 °F accepted and a 4 °F gap refused;
  - badges;
  - the tracked test text;
  - a migrated response with only `lowF` still renders.

## P4.13 Tests

Rust (`cargo test --workspace --locked`). New `crates/api/src/carlink/tests_sched.rs` on the existing `sim` (fake
lease, fake car, `TestEnv` clocks) and the fake TLS broker of `tests.rs`, plus tests in the runner modules:

- **Counters:** `ver_and_n_survive_a_restart_and_never_go_back`;
  `a_repair_sets_the_list_and_every_item_ver_to_1_and_an_edit_at_base_version_1_succeeds` (and `bh_mark` kept);
  `sharing_off_on_and_a_zone_change_each_bump_ver`; `an_unnameable_zone_is_group_off_and_shared_false`.
- **Version conflict:**
  - `an_edit_with_an_old_base_version_on_a_changed_item_is_changed_on_pi_and_writes_nothing`, with `sched:{ver,
    item}`, no new `ver` and no BLE write;
  - `an_edit_of_another_item_after_base_version_succeeds`;
  - `base_version_above_ver_is_bad_args`;
  - `a_deleted_item_is_changed_on_pi`;
  - `warmup_set_conflicts_on_the_wu_ver`;
  - `a_fresh_read_that_finds_a_car_change_records_car_then_conflicts`.
- **Delete propagation:**
  - `a_pi_page_bh_delete_gives_a_pi_ver_without_the_item`;
  - `a_car_reread_missing_a_schedule_removes_it_with_origin_car`;
  - `an_sm_delete_of_a_car_item_is_recorded_from_the_read_back`;
  - `deleting_a_heating_bh_ends_its_run_with_a_manual_stop`;
  - `a_tesla_app_add_shows_with_origin_car`.
- **Driving edits:**
  - `pi_only_edits_apply_with_the_car_in_d_and_while_a_car_command_runs`;
  - `a_car_item_edit_in_d_is_not_in_park_and_writes_nothing`;
  - `a_ninth_queued_edit_is_busy`;
  - `a_queued_edit_past_its_deadline_is_expired_with_nothing_written`;
  - `cancel_and_master_off_drop_queued_edits_as_cancelled`;
  - `unpair_drops_the_queue_silently`.
- **Car items:**
  - `a_failed_fresh_read_writes_nothing`;
  - `read_back_shows_the_change_gives_an_sm_ver_with_the_read_back_values`;
  - `read_back_differs_is_car_refused_and_a_car_ver`;
  - `read_back_failure_is_done_read_back_false_with_the_old_ver` and its resolution by the next read (`sm`) or
    after 30 min;
  - `the_raw_car_name_is_written_back_when_unchanged`;
  - `a_new_car_id_is_unique_against_both_lists_and_hidden_items`;
  - `float_noise_in_lat_makes_no_new_ver`;
  - `no_read_wakes_a_sleeping_car`;
  - `sched_is_published_before_the_final`, checked on the outbox order;
  - `too_many_schedules_is_precondition`.
- **Store safety:**
  - `a_crash_between_the_data_write_and_the_counters_is_one_pi_change_at_start`;
  - `a_restored_backup_is_one_pi_change`;
  - `a_one_time_run_turning_itself_off_is_a_pi_ver_with_a_log_entry`.
- **Migration:**
  - `old_f_keys_migrate_to_dc_and_heat_the_same` (the defaults give 44/211/156, `−40 °F` and the range ends,
    non-integer °F floats);
  - `only_f_keys_after_a_restore_migrate_again`;
  - `dc_keys_win_over_f_keys`;
  - `bh_targetF_startBelowF_migrate_and_names_are_cleaned`;
  - `times_are_renormalised_at_load`;
  - `a_hand_broken_bh_item_is_kept_not_run_not_published`.
- **Warm-up status:**
  - `all_11_states_map_with_underscores`;
  - `how_only_while_heating`;
  - `an_unusable_broker_is_not_configured_and_msg_never_has_the_url`;
  - `warmup_and_sched_ver_absent_while_not_sharing`;
  - `a_state_change_publishes_a_status_temperatures_alone_do_not`.
- **Tests and heat:**
  - `warmup_test_start_is_park_gated_and_refused_when_positively_unplugged`;
  - `a_test_while_auto_heating_is_already_and_stays_automatic`;
  - `a_test_while_bh_holds_manual_joins_and_sends_nothing`;
  - `a_test_with_climate_while_bh_holds_manual_starts_climate`;
  - `a_test_ends_at_high_dc_or_target_dc_after_30_min_on_unplug_and_on_leaving_p`;
  - `master_off_unpair_cancel_and_the_stop_flag_end_an_sm_test_with_one_stop`;
  - `warmup_test_stop_with_bh_on_the_same_method_sends_nothing`;
  - `warmup_test_stop_when_not_heating_is_already`.
- **`heat_stop` wiring** (both runners, through `heat::stop` on the fake lease):
  - `out_of_park_stops_manual_and_releases_climate_and_max`;
  - `an_unknown_gear_releases_climate_and_a_failed_read_does_not`;
  - `a_stop_never_wakes_the_car`;
  - every `park.json` `heat_stop` case replayed through `heat::stop`'s decision.
- **Heating starts:**
  - `every_automation_start_is_park_gated_and_unknown_gear_never_starts`;
  - `a_failed_start_does_not_wake_again_until_a_non_waking_p_reading_or_10_min`;
  - `the_20_min_resend_is_gated`;
  - `winter_never_falls_back_to_climate`;
  - `winter_never_wakes_the_car_to_read_a_temperature`.
- **Fake broker** (`tls_broker`):
  - `sched_is_published_retained_right_after_the_first_status`;
  - `sched_publishes_are_coalesced_to_one_per_2_s_with_the_latest_state`;
  - `a_heartbeat_goes_every_15_min_with_the_same_ver_and_a_new_n`;
  - `sharing_off_publishes_one_retained_shared_false`;
  - `only_sched_is_retained`.
- **Crate** (`crates/carlink`): unit tests for every P4.3 helper.
- **`vectors/pi-extra/sched.json`:** `sched_message` cases built by the Pi's builder:
  - the `wu` defaults item;
  - a migrated `bh` item with canonical `times`;
  - a truncated list keeping every Pi item;
  - `shared:false` with `tz`;
  - the 64-item worst case.
- **`pi-extra/park.json`:** more `heat_stop` cases (`max` with a failed BCS read, `climate` with SNA and speed 0).
- **The existing tests** of `battery_heat.rs` and `winter_precondition.rs` keep passing; their °F fixtures become
  dc.

Checks: `cargo clippy --workspace --all-targets --locked -- -D warnings -A unknown-lints`;
`cd web && npx tsc -b && npm run -s lint && npm test`. Shell tests: none expected. If `sentryusb-ble-action`'s lease
gains the new ops through `run/` scripts, the matching `test/*.test.sh` are run.

## P4.14 Build plan

1. **Crate helpers and BLE** (`carlink::sched` helpers; `tesla_ble` reads and builders with their response decoding
   and unit tests).
2. **Heat gate first** (safety-relevant, independent of pairing):
   - `heat.rs`, the `GateReader` refactor of `exec.rs` and `ble_slot`;
   - both runners on `heat::start`/`heat::stop`;
   - the tracked test;
   - the dc migration of both stores.

   Shippable alone, with the S verbs not yet in `verbs`.
3. **Store** (`sched/mod.rs`, `tz.rs`, `car.rs`, the re-read task), Pi-page hooks and migration writes. No publish
   yet.
4. **Publish and status:** `Out::Sched`, retain, outbox priority, triggers, `warmup`, `sched_ver`, resets and
   sharing.
5. **S verbs:** the queue, `sched/verbs.rs`, the two test verbs in the executor; add the PS rows to `verbs`.
6. **Web page**, then a field test on the owner's car:
   - a schedule set from the Tesla app appears with `origin:"car"` within 30 s of the wake;
   - the `days` bit order (B.1a) is confirmed;
   - an SM edit is read back;
   - a warm-up test in P starts and stops;
   - a drive with the test on releases Climate and stops manual;
   - an edit while driving applies to `bh`/`wu` only.

## P4.15 New questions (added to `docs/car-control-questions.md`)

- **Q105.** `heat_stop` answers `send` when BCS says asleep, but a stop never wakes the car, and every heating off
  is an infotainment send. Proposal: a stop that finds the car asleep sends nothing and records the heating as
  ended ("a sleeping car is not heating"), for `manual` too.
- **Q106.** Pi-page car-schedule edits. S.3/E.2 gate Sentry Mate's commands; the Pi page is the owner's local
  action and is not gated today. Proposal: keep Pi-page car edits ungated, but do the fresh read, B.1a id,
  read-back and `unconfirmed` (origin `pi`) as S.3 step 2. Also confirm that the page's explicit "Wake and load"
  is allowed: "never wakes the car just to read" applies to the Pi's own re-reads. Answered in v1.3: the edits are
  Park-gated, carry the page's `ver` and have 75 s (see "v1.3, part 2" below).
- **Q107.** Status `warmup.plugged_in` when the warm-up holds only an old ("last known") plug reading. Proposal:
  `null` (unknown), since the warm-up does not act on it.
- **Q108.** A stored battery-heat schedule that fails S.3 after migration (a hand edit) cannot be in `items` (one bad
  item drops the message), and `unaddressable` counts only car items. Proposal: keep it on the Pi, never run it, and
  leave it out of `items`. Either document only that, or add an optional top-level `pi_invalid` count (≥ 1, like
  `unaddressable`) so that SM can say "N battery-heat schedules on the Pi need fixing". Answered in v1.3: the
  count is required (see "v1.3, part 2" below).
- **Q109.** `lc`/`ld` share one car field (scheduled charging mode Off/StartAt/DepartBy): enabling one disables the
  other. Proposal: the read-back compares the edited item, and the change it causes to the other legacy item is
  recorded in the same `origin:"sm"` `ver` (still "exactly one new ver"). Also define "the car reports them" as
  "GVD.Charge carries the scheduled-charging fields".
- **Q110.** `warmup-test-start`/`-stop` answers that come from the Pi's own record (`already`; the join;
  "Heating continues for a battery-heat schedule") need no car read. Proposal: decide them before the wake (no BLE
  at all), so a sleeping car is not woken to answer `already`. Answered in v1.3 (stricter): with heating on record,
  BCS is read first and never wakes; ASLEEP ends every recorded heating (see "v1.3" below).
- **Q111.** After "Stop heating" (`warmup-test-stop`, or the page's Stop) of the **automatic** heating, may the
  automation start again in the same window occurrence (keep in range would restart within one pass when the pack
  is still at or below `low_dc`)? Proposal: no new automatic start until the next window occurrence; the test
  verbs and the page's Test now still work. Answered in v1.3 (stricter, see "v1.3, part 2" below).
- **Q112.** Car-item S verbs run the conflict rule before the wake. Answered in v1.3 as proposed (the code says
  E.2 v1.3, Q112; no marker remains).
- **Q113.** `tz` when the Pi has never named its zone: `Etc/UTC` with `shared:false`. Answered in v1.3 as proposed
  (S.2 v1.3, Q113 in `sched/mod.rs`; no marker remains).
- **Q114.** `lc`/`ld` are not in this build: not read, published or written; an edit of them is `changed_on_pi`.

## v1.3 (spec v1.3, Sentry Mate `3b4b18b`): vectors, sleeping-car stops, test-verb answers

**Vectors (Q99 to Q101).** `crates/carlink/vectors/` is the v1.3 copy (1,387 cases and `SHA256SUMS`; 1,405 since
v1.3.4); `pi-extra/` stays the Pi's own (1,001 cases; 1,014 since v1.3.4). The runner checks the copy three ways: `vectors_match_sha256sums` (each copied file
against SM's `SHA256SUMS`, nothing missing or extra), `vectors_match_source` (`tests/vectors.sha256`: the `SOURCE`
commit and the hashes of every copied file, `SHA256SUMS` included) and, online, `tools/check-carlink-vectors.sh`
(the bytes against the `SOURCE` commit, which must be on SM's `main`). Five `pi-extra/park.json` cases changed
(`pi-extra/README.md` lists them).

**`park::heat_stop` (Q105; a read that fails: v1.3.4 below).** Three answers: `Nothing` for a positive ASLEEP read (any method, whatever an older
drive read says), else `Send` for `manual`, else `Send` only on a P read and `Release` otherwise. A failed or UNKNOWN
BCS read is not asleep. `heat::stop(how, owner)` returns `NothingToStop` and also ends the other feature's heating
on record (`HeatOwner::Warmup` ends battery-heat runs, `HeatOwner::BatteryHeat` ends the warm-up's); each runner
records its own. The warm-up records `StopWhy::Asleep` (`Sent::Asleep`, last action `asleep`, shown as "Heating
ended: the car is asleep. Nothing was sent"; it never ends a warm-once occurrence). Battery heat ends the run as
`car-finished`; a run still waiting to start is left alone.

**The test verbs (Q110, Q112), in this order:**
1. `before` and `after` always carry `warmup_state` from the Pi's record (also with nothing sent, `ble_down`,
   `expired`, `cancelled`).
2. `warmup-test-stop` with no warm-up heating on record: `done`/`already` before the cancel, deadline and Bluetooth
   checks; no Bluetooth is used.
3. The cancel, deadline and Bluetooth checks, then `hello`.
4. With heating on record (a Stop: the warm-up's; a start: the warm-up's or a battery-heat run's), BCS is read
   first and never wakes: ASLEEP ends every heating on record (`WarmupCtl::asleep_ends_heating`); a Stop is then
   `done`/`already` with nothing sent, a start goes on as a new start. A failed read is `refused`/`gear_unknown` with
   the record kept; UNKNOWN is the same for a start and "not asleep" for a Stop. A start with nothing on record keeps
   the old order (a failed read is `gear_unknown`; asleep wakes).
5. Under the manual turn, the record answers (`already`, the join, "Heating continues for a battery-heat
   schedule") before the plug check; then the plug check (start), the gate and the send. If the gate's own fresh
   read finds the car asleep, a Stop sends nothing (`done`/`already`) and the heating on record ends.

The car-item S verbs already answered a conflict and "Too many schedules" from the Pi's list before any car contact
(Q112, now a test with the car asleep).

**Small items.** `update_state` is `null` for the car's `Unknown` (Q102); the `control_off` text without a BLE key
is "The Pi has no BLE car key; set one up for this car" (Q103); `warmup.plugged_in` is `null` unless the reading is
current (Q107); `tz` while not shared is the last known zone or `Etc/UTC` (Q113). These needed no code change.
`Sched` carries `pi_invalid` (sent only when above 0, only while shared; the schema refuses 0, non-integers and a
count while not shared).

**Owners who never pair.** Schedules, battery heat and Winter warm-up work as before without Sentry Mate. The only
v1.3 changes that reach them are the ones every heating stop or page edit needs: a stop that finds the car asleep
sends nothing, never wakes it, and ends all recorded heating (the warm-up's, its Test now, and battery-heat runs);
the page's Stop holds automatic warm-up heating until the window's next occurrence (Q111); and the page's car
schedule edits need Park, the list `ver` the page loaded and the 75 s limit (Q106). The 64-item list cap is the
shared list's (S.2), so it does not refuse a page add while nothing is shared. Battery heat and warm-up
settings stay editable in any gear. Everything about the test verbs above is the Sentry Mate path; the Pi page's
Test now and Stop keep their own flow, and its Stop on a sleeping car now says "Nothing sent: the car is asleep, so it
is not heating".

## v1.3, part 2: page car edits (Q106), `pi_invalid` (Q108), the hold of a Stop (Q111)

**Car schedule edits on the Pi's own page (Q106; E.2, S.3 step 2, I.9).** `schedules::edit_car` is a car action,
paired or not, on the executor's BLE port (the `carlink-lease` helper, the same reads and guarded sends as Sentry
Mate's commands; the page's list reads stay on the one-shot helper verbs):
1. Before any car contact, the S.3 conflict rule with the list `ver` the page was loaded with (`ver` in the POST body,
   `?ver=` on a DELETE; the `ver` is the `sync.ver` of `GET /api/schedules`) as `base_version`
   (`SchedStore::page_conflict`): an item that changed or is gone, a `ver` above the list's (a re-pair reset it) or
   no `ver` at all is 409 `{changed:true, ver}`, "This changed on the Pi or in the car since the page loaded. Nothing
   was sent; check it and try again", and the page reloads its list. An item the car has but S.2 cannot address
   has no version of its own and passes. An add with 64 items is "Too many schedules" while the list is shared
   (the cap is the shared list's; an owner who never pairs adds up to the car's own limit).
2. The BLE slot, at most 2 s ("busy"); nothing is queued or repeated later.
3. The deadline: the click plus 75 s on the monotonic clock, checked before the wake and before every send (the
   send's `not_after` is the earlier of the gate reads' freshness and `deadline − est_ms`). After it nothing is sent:
   504 `{timedOut:true}`, "Timed out: nothing was sent to the car".
4. BCS; a sleeping car is woken. The page always says so: "Saving will wake the car." when the last read found it
   asleep, else "Saving wakes the car if it is asleep." (it can fall asleep after the list was read). A failed BCS
   read is 409 `{gearUnknown:true}` "The car's state could not be read, so nothing was sent", with no wake.
   Then the E.2 gate (the internal builder row: gated, wakes if asleep), with a GVD.Drive read started after the
   click: out of P is 409 `{notInPark:true}` "Car schedules can be changed only in Park"; an unreadable gear is 409
   `{gearUnknown:true}` "The car's gear could not be read, so nothing was sent". The lists are not read then.
5. The store's edit lock, the fresh read of both lists (recorded; a failed read sends nothing), the conflict rule
   again, the B.1a id against that read.
6. The gate again on reads ≤ 2 s old before each send (a send the guard stops, or one the car did not run, is
   gated again while the deadline allows; at most 3), then the read-back and the unconfirmed-write rule as before.
The explicit "Wake and load" (`GET /api/schedules?wake=1`) is unchanged. Battery-heat and warm-up edits never come
here: they are Pi-only, in any gear.

**`pi_invalid` (Q108; S.2, G.1).** `battery_heat::wire_split` gives the published items (valid ones, the first 20 by
id) and the count of the rest (failing S.3, or valid after the first 20); deleted-while-heating entries do not
count. `PiSources::pi_invalid` feeds `SchedStore::build`: the count goes in `sched` while shared (absent at 0 and
while not shared). It is outside the `ver` comparison, so a change of the count alone keeps `ver`: `sched_tick`
marks a publish due when the count differs from the last built one (`SchedInfo::pi_invalid_built`), coalesced like
any change. The S.3 add limit counts hidden schedules (`too_many`), so an SM add is "Too many schedules", not an
internal error. A valid schedule after the first 20 never begins a run, like a broken one. The page flags every
hidden one: `needsFixing` (fails S.3 or the item rules: "Needs fixing: edit and save it") or `overLimit` (valid,
after the first 20: "Over the limit of 20: delete another schedule"), from the same `wire_split`.

**The hold of a Stop (Q111; S.3, S.5, I.9).** `Control::stopped_occurrence` is the window occurrence a Stop holds.
`winter_precondition::hold_automatic` takes it (only with warm-up heating on record and inside the window) and saves
the run state at once with `fsutil::write_atomic` (fsync; kept in memory if the save fails); the warm-up's run state
file (`/mutable/sentryusb-winter-precondition.json`) is not in the control folder, so unpair does not lift it, and
saving settings or switching the warm-up off and on does not either (one taken on an unsynced clock ends at an off
and on: Q120, v1.3.2 below). It is taken:
- by `warmup-test-stop` first thing in `go()`, right after `accepted`, before the cancel, deadline and Bluetooth
  checks (`WarmupCtl::hold_automatic`), whatever the final;
- by the page's Stop at the click, before its Bluetooth check;
- when a `cancel`, master off, unpair or the stop flag ends an SM test run (`end_sm_tests`).
While it holds, `decide` sends no automatic start and no re-send (a test that was on record when it was taken is
marked `held_back` and gets no re-send either; a test started afterwards by "Start heating" or Test now is not held
back and re-sends under the normal gate and plug checks: Q115, answered in v1.3.2;
whether a test is held back is saved with it, so a restart keeps it either way). It never
changes the state: after a failed off the heating stays on record and `heating`, with all its end rules. Status
`warmup.held` (S.5) and the page show it ("Stopped until the next window"; "Automatic heating held until the next
window" while the heating is still on record after a failed off); `held` is part of the status fingerprint, so a
change sends a status.

Saves of the run state are numbered under the runtime lock and written one at a time; a snapshot older than the last
one written is skipped, so a slower writer (a tick's) can never put back a file without the hold. On the
multi-thread runtime the write (fsync) runs in `block_in_place`; the caller still waits for it, so the hold is on
disk before the Stop goes on.

**The hold and `once_done` on an unsynced clock (Q116, answered in v1.3.2).** The
occurrence is a wall-clock day, and the Pi has no real-time clock. `winter_precondition::clock_synced` reads the D.4
rule (`carlink::env::kernel_clock_synced`: adjtimex maximum error below 16 s) each time; the rules take it as an
argument (`take_hold`, `note_once_clock`, `resync`), so the tests set it. "Synced" is read once per pass, before
the time (`tick`; `hold_automatic` and `end_sm_tests` likewise), and that one value is used for the whole pass,
`note_once_clock` after a send included: a clock set between the reads or during a send then only waits for the
next pass, and nothing from an unsynced time is ever taken for synced. A hold taken unsynced
(`Control::stopped_unsynced`, saved as `stoppedUnsynced`) is taken with heating on record even where the wrong clock
says "no window", and `stop_holds` is then true for every occurrence: no automatic start and no re-send until the
clock syncs, across a restart. A `once_done` set while unsynced (`once_unsynced`, `onceUnsynced`, marked by
`note_once_clock` after each recorded command) keeps warm once "done" for any occurrence. The first `tick` with a
synced clock calls `resync` before deciding: both move to the occurrence containing the synced time, or end/are
dropped when it is in no window, and the run state is saved. Test runs are not automatic and are not blocked (Q115).
The page shows "Stopped until the Pi's clock syncs over the internet" (status `heldUntilClockSet`). The move at the
sync and its save are `resync_pass`. A sync ends or moves an unsynced hold, and switching the warm-up off and then
on ends it (Q120, v1.3.2 below). A build from
before Q116 ignores the two flags after a downgrade (Q121, accepted: no safety rule is affected).

**"Start heating" under a hold (Q117, answered in v1.3.2).** `plan_test_start(method,
from)` checks, under the runtime lock, whether automatic heating is on record with no test and a hold is on for the
occurrence now (or an unsynced hold): then `adopt_held_heating` makes it `from`'s test run (`since` now, not held
back), saves at once, wakes the loop and answers `TestPlan::AdoptedHeld` (the decision on the locked runtime is
`plan_test_start_in`, tested directly). Nothing is sent: `warmup-test-start`
ends `done`/`already` (`attempts:0`) and its job id becomes the test's (a `cancel` naming it ends the test); the
page answers "Heating was already on, so nothing was sent. It now runs as a test and stops by itself within 30
minutes". The 30-min end runs from the adoption; re-sends follow the test rules (gate on fresh reads, current
"plugged in"). The adoption restarts the re-send timer, so the first re-send goes 20 min later, never right after "nothing was
sent" (Q118, accepted as built in v1.3.2). The heating keeps its start time, and the test rules
check the 2 h cap first: heating adopted 110 min into its run stops at 120 min with the cooldown (`StopWhy::Cap`),
before the test's 30 min. The same holds for a test that took over an interrupted run's start (the cooldown's
same-run rule); a test started fresh still ends at its 30 min. Status `testEndsInSecs` is the earlier of the two
(`test_ends_at`).
The hold stays: after the test ends automatic heating waits for the next window. A "Start heating" while a
held-back test runs: Q119, v1.3.2 below.

**Sleeping car after a failed send.** `warmup-test-stop` sends nothing whenever its gate finds the car asleep, on a
retry too (the car can fall asleep after a first send with no usable answer); `Exec::stop_found_asleep` records
that, and every recorded heating ends (`asleep_ends_heating`). A battery-heat runner's own stop that finds the car
asleep ends every battery-heat run on record, not only its own (`battery_heat::record_step`).

**Questions of this round:** Q115-Q117 are answered by Sentry Mate (to be in the next spec text) and built as
above. New: Q118 (when the first re-send of adopted heating may go, `// SPEC-Q118`), Q119 ("Start heating" while
a held-back test runs, `// SPEC-Q119`), Q120 (an unsynced hold that only a sync ends, and a clock set from the car,
`// SPEC-Q120`) and Q121 (a downgrade with an unsynced hold saved; accepted, no marker). All four are answered in
v1.3.2 (next section).

## v1.3.2 (spec v1.3.2, prose only): Q118 to Q121 and a Stop while a start is being sent

v1.3.2 changes no message, no contract string and no vector: `crates/carlink/vectors/` stays at Sentry Mate
`3b4b18b` (`pi-extra/` is the Pi's own; Sentry Mate's copy of it from `c6c3e50` is identical). The spec and answers
files in `docs/spec/` are the v1.3.2 text.

**Q118 (accepted as built).** The takeover of held automatic heating (Q117) restarts the 20-min re-send timer
(`Heating::last_sent` = the takeover); the 2 h cap counts from `Heating::since`, the heating's real start. No code
change; the marker is now an "answered in v1.3.2" note.

**Q119: "Start heating" while a held-back test is on record.** `restart_held_test` (pure, on `Control`): with heating
on record and a test that is `held_back` and not `ending`, the test becomes `TestRun { since: now, held_back: false }`
and `last_sent` = now (Q118's timer); `since` of the heating is kept (the cap). `plan_test_start_in` calls it right
after the Q117 adoption check, under the runtime lock, makes `from` the test's owner (`test_from`: the new command's
id, so a `cancel` naming it ends the test and one naming the old id does not) and returns
`TestPlan::RestartedHeld` with the snapshot, which `plan_test_start` saves at once (fsync) before waking the loop.
`warmup-test-start` maps it to `done`/`already` (`attempts:0`, nothing sent); the page says "A test was already on,
so nothing was sent. It starts over now and stops by itself within 30 minutes". A test marked `ending` (a `cancel`,
master off, unpair, the stop flag) is not started over: `AlreadyTest`, as before.

**Q120: off and then on ends what was saved on an unsynced clock.** `lift_unsynced` (pure) clears
`stopped_unsynced` with its `stopped_occurrence`, and `once_unsynced` with its `once_done`; a hold or mark saved on a
synced clock is untouched. `warmup_switched_on` applies it to the runtime and saves at once. It is called where a
save switches the warm-up on (`switched_on(was_on, now_on)`: it was off and is now on): the page's `PUT
/api/winter-precondition` (`page_save_settings`, the saved setting before the update against the new one) and
Sentry Mate's `warmup-set` (`warmup_set_settings`, the saved setting against `on`), both after the config is written
and the runtime reconfigured. A save that keeps it on, or only switches it off, changes nothing. No clock is read
here, so the car's time never counts as synced (D.4 stays the one rule). Whether the off must come after the hold is
Q122, accepted as built (any off-to-on save counts). The page's text for an unsynced hold adds "or until you switch the
warm-up off and on".

**A Stop while a start is being sent.** `Runtime::in_flight` lists the warm-up starts being sent, each with its
number and a "held" mark, from the moment the start is decided until its outcome is recorded (`StartInFlight`, a
guard holding the number; `WarmupCtl::start_in_flight` / `StartGuard::seq` for the executor):
- `tick`: taken by `begin_start` inside the lock that decides an `Action::Start` (automatic starts and re-sends),
  returned with the decision, so it is declared before the manual turn and the later runtime locks and dropped
  after the record;
- the page's Test now: taken before `plan_test_start` (dropped on every path that sends nothing), kept through the
  manual turn and the send until `test_started`;
- `warmup-test-start`: taken before `plan_test_start` and so before the plug pre-read (a BLE read), until
  `test_started`.
There is no gap between deciding a start and counting it, so a Stop never sees "nothing on record" there.
While one is out:
- `warmup_heating_on_record` is true, and `hold_automatic` takes the hold (`take_hold_starting`; inside the window,
  or anywhere on an unsynced clock) and marks every start out at that moment (`hold_in`). A test is recorded held
  back only when its own start carries the mark (`test_started(.., by)`, `held_while_sent`): a start that began
  after the hold keeps its re-sends (Q115);
- `warmup-test-stop`: `exec::stop_waits_for_start`, run by `run_job` **before** it waits for the BLE, takes the
  hold and, while a start is being sent, waits for it in 250 ms steps (`Exec::wait_for_start`; `cancelled` on a
  cancel, `expired` at `exec_deadline_ms`, nothing read or sent, `warmup_state` in `before`/`after`), then takes the
  hold again (a start that began after the first look). The Stop holds no BLE and no manual turn while it waits, so
  the start it waits for (or a battery-heat stop holding the turn that start waits for) can get the BLE, send and
  return. Then `run` under the BLE: `go()` takes the hold again; a start that began in the short gap since cannot get
  the BLE now, so it is waited for (it gives up `Busy` within its 5 s slot, nothing sent) and the hold is taken
  again. Only then the "nothing on record" shortcut (a start that came back failed: `done`/`already`, nothing sent)
  or the normal path (BCS, the sleeping-car rule, the shared-method rule, the gate and the off through
  `heat::command` / `send_loop`);
- the page's Stop (`page_stop_waits`): the hold at the click; while a start is being sent, `wait_start_returned`
  (at most 45 s, `PAGE_START_WAIT`), then the hold again; then the Bluetooth check and its normal stop
  (`plan_test_stop`, `send_action` → `heat::stop` → `park::heat_stop`). If the start has not returned by then: 409,
  nothing sent; "A start is still being sent to the car. Automatic heating is held back. Press Stop heating again in
  a moment." when a hold was taken, "A start is still being sent to the car. Press Stop heating again in a moment."
  when none was (outside the window on a synced clock).
- `TestRun::ending` is saved (`test_ending`) and restored, so after a restart a test a cancel had ended is still
  stopped at the next pass and is not started over by Q119.

**Tests.** `winter_precondition`: `q119_start_heating_starts_a_held_back_test_over` (timer, 30-min end, cap, the
ending/not-held/no-heating exceptions), `q119_plan_test_start_restarts_on_the_runtime_and_saves_it` (new id, saved,
restored, page, an ending test), `q120_off_then_on_ends_what_was_saved_unsynced_only`,
`q120_only_a_save_that_switches_the_warm_up_on_counts` (both save paths), 
`a_stop_while_a_start_is_being_sent_takes_the_hold`, `only_a_start_out_when_the_hold_was_taken_is_held_back`,
`the_wait_for_a_start_ends_when_it_returns_or_at_its_limit` (on a runtime of its own),
`the_page_stop_waits_45_s_for_a_start_then_answers_409`, and `ending` in `heating_state_survives_a_restart` and the
Q119 test. `tests_sched` (service and executor with `FakeWarm::slow_start_ble`, which sends holding the rig's BLE
like a real start): `q119_start_heating_starts_a_held_back_test_over_for_the_new_id`,
`a_stop_while_a_start_is_being_sent_waits_then_sends_the_off` (order: hold during the start, the off only after it
returned; a failed start gives `already`; a page test being sent is held back), 
`a_stop_waiting_for_a_start_sends_nothing_after_its_deadline` (`expired` with no car contact; `cancelled`),
`a_stop_waits_for_a_queued_start_without_holding_the_ble` (a start waiting for the turn whose holder needs the BLE:
no time limit runs out, one off), `a_test_start_counts_as_being_sent_before_its_plug_read`,
`a_test_started_after_the_hold_keeps_its_re_sends`, `a_stop_takes_the_hold_before_it_gets_the_ble`. Web: the
unsynced-hold text.

**Q122** (does an off before the hold count for Q120's "off and then on"): accepted as built. The page says "Heating
may start now" when a save lifts a hold (`holdLifted` in the answer).

## Review of f03e7a1 (heating commands)

Sentry Mate's review (`docs/sentry-mate-review-f03e7a1.md`), all 11 items. Where this section and an older one
differ, this one is right. Nothing on the wire changed.

- **Three answers to a start (item 1).** `Outcome::Failed` now means "certainly not run"; `Outcome::Unknown` is "may
  have run" (no usable answer once the frame may have been written). Right before the frame goes out the start saves
  "may be heating" with its method (`winter_precondition::Maybe`, `battery_heat::Run::maybe_since`), so a power cut
  in that moment leaves it too. It is taken back when the start certainly did not run. It ends with an off the car
  accepted, a release, the car asleep, or a later accepted start of that method (heating on record from the first
  try, for the 2 h cap). `decide_maybe`: the automation's own retry may resolve it; in every other case the runner
  sends the off. It never shows as heating; the Pi page gets `maybeHeating`.
- **A refused off does not end the mark (item 1).** A refusal does not prove that the car is not heating. The runner
  asks again after `REFUSED_RETRY_SECS` (10 min), a time kept on the mark (`Maybe::off_after`, `Run::off_after`; not
  saved, so a restart may ask at once), so it holds back no normal start. When the runner's start is held by its own
  fresh reads (unplugged, out of Park) and the off that follows is refused, the next start waits `RETRY_SECS` as after
  any held start, and no other off follows one before `off_after`: the readings decided on may be up to 15 min old,
  and without this the two would repeat without a pause [`a_refused_off_after_a_held_start_does_not_loop`]. A Stop of the owner (the page's,
  `warmup-test-stop`, for battery heat also an edit or a delete) ignores that time and always sends its off.
  **Bound:** the first off of the runner that the car refuses once 2 h have passed since the start ends the mark,
  with the cap's cooldown whatever its reason was (the cap, unplugged, out of Park); a refused Stop of the owner never
  does. For battery heat it ends 2 h + 30 min after the start (`GIVE_UP_SECS`), as any run of it does, whatever the
  schedule's limit is or was. This bound is the one difference from the review's item 1 (Q123, accepted). A refused off of confirmed heating is unchanged: the runner counts it
  as stopped, a refused Stop of the owner leaves it on record with its end rules.
  **Battery heat, a run that is over:** a run that was stopped, edited, or can no longer start ends when the car
  refuses its off, as any run does, and leaves the mark on the schedule instead (`battery_heat::Left`, saved as
  `maybeUntil`, which an older build ignores). So Run now and a due start begin at once, with their own full limit. The
  off is sent again only when the schedule has no step of its own; a later start answered OK, an accepted off or the
  car asleep ends the mark. The page gets `maybeHeating` with the ended run's status and shows Stop beside Run now. A
  deleted schedule is kept, hidden, until the mark ends [`a_refused_off_of_a_stopped_run_blocks_no_other_run`].
  [`a_refused_off_keeps_a_start_with_no_answer_until_the_cap`, `the_page_stop_ends_a_start_with_no_answer`,
  `a_refused_stop_does_not_end_a_start_with_no_answer`, `a_run_never_ends_without_an_off_after_a_start_with_no_answer`]
- **Commands in flight (items 2, 6, 7, 8).** `Runtime::in_flight` lists starts and offs (`InFlight`: number, owner,
  held, ended, what it was decided on). A Stop waits for starts from before it; a "Start heating" waits for offs from
  before it and for the runner's own, then plans again; so they never wait for each other. `start_wanted` has the
  last word before the frame: a start decided before a Stop, a cancel or another run is not sent. A cancel while a
  test's start is out marks it, and the test it records is ending from the start. A test start does not go out when
  other heating went on record since its plan (it is planned again, mostly "already"); should two starts cross all
  the same, the heating that lost its place on record stays as "may be heating" and gets its off.
- **The wait is never made with the BLE in hand (item 8).** `exec::run_warmup`: wait, the shared manual turn, the
  BLE, look again; if something began in between, give both back and wait again. The deadline and a cancel end it.
- **The page (items 3, 7).** A command runs in its own task (`detached`): the server drops a handler when its
  connection closes. "Start heating" waits at most 45 s for an off on its way, never with the manual turn in hand,
  then 409.
- **Held-back test (item 4).** `held_back` alone decides its re-sends, inside and outside the window.
- **Saved owner (item 5).** The test's owner and command id are saved. A test an older version saved has neither: it
  counts as Sentry Mate's, ended by cancel all, master off, unpair and the stop flag.
- **Storage failure (item 9).** D.3's state ends Sentry Mate's test and blocks every heating start (`block_starts`);
  stops go out. A paired Pi whose state does not open at start is in it too; an unpaired one is not. A failed write
  of a page operation does not stop the service, so it blocks nothing. The whole change happens under the core's
  lock, in this order: the failed state, the start block, the running command's stop, the link off, the outbox
  empty, and last the end of the test (it waits for the disk). `retry_open` also switches the link back on under that
  lock. So a reopen that was already waiting never has its link switched off, or a new test ended, by the failure
  before it [`a_fatal_failure_switches_the_link_off_before_it_ends_the_test`].
- **Re-send to a sleeping car (item 10).** `StartKind::Resend` sends nothing, wakes nothing and ends the heating.
- **Cable (item 11).** `CP_chargeCablePresent` counts as a fallback only when it says "present".

## Review of bcaef67a (heating and commands)

- **Battery heat gives up 2 h + 30 min after the start, never without an off.** The bound no longer follows the
  schedule's limit: a limit made shorter while heating used to look long over, and the run ended with no off. The run
  ends at the bound only once an off was tried and did not get through (`Run::off_failed`, not saved; a Stop, an edit
  or a delete clears it, so each still gets its own off), as an error with the reason `stop-failed`. A run, or what one
  left (`Left::owed`), that looks hours old right after a restart therefore has its off tried first (30 min, see "Review of 4cff6b2"): the clock may have
  jumped since it was saved. `maybeUntil` in the file now counts the full bound and says so (`maybeFull`); one that
  test.59 or test.60 saved is lengthened at load
  [`shortening_the_limit_while_heating_still_sends_the_off`,
  `an_off_that_never_gets_through_ends_in_an_error_after_two_and_a_half_hours`,
  `heating_that_looks_hours_old_after_a_restart_is_tried_for_half_an_hour`,
  `a_saved_mark_of_an_older_version_gets_the_full_time`].
- **No start without its saved mark.** The owner's last word before a start's frame is `heat::Ready`: go, no longer
  wanted, or "may be heating" could not be saved. In the last case the mark is taken back, nothing is sent, and the
  start counts as failed (tried again after `RETRY_SECS`) with "the Pi could not save its state (storage full or
  read-only)". A run whose start window closes that way ends as an error with the reason `missed` and those words, not
  as done. `warmup-test-start` ends `failed`/`internal` with it. `write_saved` says whether the state is on disk; a
  failed write no longer counts as the newest one written [`a_full_disk_holds_back_every_start_and_no_stop`,
  `a_full_disk_holds_back_starts_and_no_stop`, `a_test_start_whose_mark_cannot_be_saved_is_not_sent`].
- **A full disk never blocks a stop.** Battery heat's Stop counts at once and is saved after it; a restart in between
  still has the heating on file, with its end rules. A delete or an edit that cannot be saved is refused as before, but
  the heating it would have ended is stopped, and the answer says both. The warm-up's Stop already worked this way.
- **Re-lock after a command that may have run (I.6, agreed).** `job_done` starts the watch after `unlock` and
  `remote-start` also when they did not end `done` but `may_have_run`
  [`an_unlock_or_remote_start_that_may_have_run_is_locked_again`].
- **`wake` and "it may have happened" (I.5).** See Q66. A helper that breaks
  while the wake is out counts as one with no usable answer (`broken_send`): one attempt, and the car is looked at
  again [`a_wake_with_no_answer_says_it_may_have_happened`,
  `a_wake_whose_helper_breaks_is_a_send_with_no_answer`].
- **A Climate or Max stop whose Park read fails** released the heating at that time; v1.3.4 changed the rule.

## v1.3.4 (spec v1.3.4, Sentry Mate `f4c760f`): a heating stop that can't read the gear

**The rule (E.2).** `park::heat_stop(how, bcs, drive, past_cap)` has two more answers, both only for `climate`/`max`
and only when GVD.Drive could not be read: `Retry`, and `GiveUp` when `past_cap`. A good read of another gear (SNA,
Invalid or absent too) still releases, asleep still ends the heating, and `manual` is always sent.

**`heat::stop`.**
- A failed BCS read takes no drive read, so a car that may be asleep is left alone. That is a read not taken: `Retry`.
- One try per pass, no loop. No contact with the car at all (the lease does not open) is a read not taken too: `Retry`.
  A busy BLE slot is a failed stop that says nothing about the gear.
- Its argument is `last_try`, not `past_cap` alone: `GiveUp` needs the cap **and** earlier passes that could not read
  the gear either. So a short Bluetooth failure at the cap never leaves the heating on; each try is a new connection.
- A Climate or Max off is written at most 2 s after its P reading was taken (`not_after`). Later, both are read again.

**The warm-up** (`winter_precondition.rs`), for its own offs, the end of a test (`end_sm_tests` and a `cancel`
included) and offs sent again, for heating on record and for "may be heating":
- `past_cap` is `Control::past_cap`: 2 h (`MAX_HEAT_SECS`) after the heating's own start, or the mark's, whichever is
  earlier. Both are saved, so a restart does not begin the count again.
- `last_try` is `Control::last_try`: past the cap, and the gear unread for 2 min or more (`GIVE_UP_AFTER_SECS`, the
  third try in a row). Tries before the cap count. More than 5 min between two tries, an off that was written, a new
  start and a restart of the service begin that count again; so the heating ends 2 to 3 min after the cap at the latest
  when the first stop is the one at the cap.
- `Retry` is a failed stop: the heating stays on record and the stop is due again after 60 s (`RETRY_SECS`). Nothing
  is read in between. The error says that the Pi tries again every minute.
- `GaveUp` ends the heating as `StopWhy::GaveUp`: no off, the 30 min rest after the cap, last action `gave-up`, and
  state `error` with "The Pi could not confirm that the heating stopped, so climate may still be on. Check the car."
  For 15 min that error goes before every state but `heating`, also with the warm-up off, the broker not usable or a
  refused re-send (`gave_up_error`; Q125).
- An error of a failed stop goes away once a stop or a start of that method went through, or the car is asleep
  (`settle_error`): the page never says that the Pi is still trying after it has stopped.
- The page's Stop answers 502. Before the cap it says that the gear could not be read, that nothing was sent, and to
  press again: a user's Stop is not repeated by itself (S.3). The heating stays on record and the runner goes on with
  its end rules. Past the cap it ends the heating as above.
- `warmup-test-stop` goes through the executor's Park gate: `refused`/`gear_unknown`, nothing sent, the record kept.

**Battery heat** is always `manual`, so its off goes out without a drive read and is never `Retry` or `GaveUp`. The two
bounds do not meet: the 2 h cap of E.2 only decides about a gear that can't be read, while S.3's 2 h + 30 min
(`GIVE_UP_SECS`, from the start, for every schedule) ends a run whose offs never got through.

**"It may have happened" (I.5).** One case was missing: an S write with no usable answer, sent again and answered OK,
which the read-back then does not find. Its `refused` now has the words as well.

**`ble_why` (D.7, point 5).** `repair_required` now wins over `telemetry_off` too. A new pairing clears it, also while
telemetry is off.

**As they were:** the re-lock watch (point 4), `sched_off` (point 5), and `busy` (point 6): it is only
answered before a command is accepted, so nothing was sent, and an `idem` is recorded only when one is accepted.

Tests: `an_unknown_gear_releases_climate_and_a_failed_read_does_not`,
`no_lease_is_a_read_not_taken`, `a_short_failure_at_the_cap_does_not_leave_the_heating_on`,
`only_failed_reads_in_a_row_count_towards_giving_up`, `the_error_of_a_stop_that_gave_up_is_never_hidden`,
`a_climate_off_never_goes_out_on_an_old_park_reading`,
`a_stop_that_cannot_read_the_gear_is_sent_again_a_minute_later`,
`a_gear_that_cannot_be_read_until_the_cap_ends_in_an_error`, `after_a_failed_read_the_next_look_decides`,
`the_page_stop_says_that_the_gear_could_not_be_read`, `a_test_stop_that_cannot_read_the_gear_keeps_the_heating`.

## Review of 4cff6b2 (heating)

- **Heating read from the file is not given up at once.** Its times can look hours old only because the clock jumped.
  A battery heat run or mark, and the warm-up's heating or mark, is therefore not given up before 30 min after the
  start of the service that read it (`Loaded`, `LOADED_TRY_SECS`); until then the off is tried every 60 s, or every
  10 min when the car refuses it. For the warm-up this concerns a Climate or Max stop that can't read the gear and a
  refused off of "may be heating"; a failed `manual` off was never given up there. Restarts do not go on for ever:
  every off of such heating is counted on disk before it goes out (`loadedOffs`, `maybeOffs`), and after 180 of them in
  all, whatever the clock says, the Pi gives up. A Stop of the owner starts battery heat's count again. While the
  storage can't be written the count can't be saved either, so then each restart has its own 30 min
  [`heating_that_looks_hours_old_after_a_restart_is_tried_for_half_an_hour`,
  `heating_that_looks_hours_old_after_a_restart_is_not_given_up_at_once`].
- **What a battery heat run left ends as an error** (`stop-failed`, "check the car"), after another run that is on.
- **No contact with the car for a start that can't be saved.** Every heating start asks `can_save` before its lease is
  opened: the state file is really written, unless that worked in the last 5 min (`savable`). After a failed write
  every try writes again, so starts come back within about a minute and a half of the storage. The check right before
  the frame stays. In the warm-up such a start holds back starts only (`unsaved_until`), no stop
  [`a_start_that_cannot_be_saved_never_contacts_the_car`, `a_start_that_cannot_be_saved_delays_no_stop`,
  `a_disk_that_fills_up_during_the_reads_holds_the_frame_back`,
  `the_storage_is_tested_before_a_start_but_not_every_time`].

## No limits unless the owner sets one (Q126, owner's decision of 2026-12-14)

The rules, the flood check and what a downgrade does are in Q126 of `docs/car-control-questions.md`. In the code:

- `caps::Limits` (in `Settings`) holds the three limits. `Resolved::limited` is false for the seven commands no limit
  refuses and none counts: `Resolved::first` (`cancel`, `lock`, `trunk-stop`, `tonneau` `stop`, `warmup-test-stop`), and
  `ping` and `log-sync`. `caps::buckets` is empty for them.
- `Caps` keeps the newest 1000 stamps of opening verbs and 100 of each other bucket. 100 is the largest limit, so a
  dropped stamp never loosens one. Counters of the removed caps in an older `state.json` are read and dropped.
- `settings.json` keeps the form of test.61 (`opening_per_h` 0..=3, 3 for "No limit"), as an older version that cannot
  open the state also blocks every heating start. A risky or per-minute limit, or 3 and more openings, goes into
  `limits.json` with the real master switch; `settings.json` then says `master_on:false`. The switch in `limits.json`
  counts only with the very `settings.json` (its key order is one test.61 never writes) and SM key, so a crash between the two writes, or a
  change by an older version, can only leave control off. "Reset Sentry Mate control" removes both files.
- `Store::record_accept` writes nothing for `ping`, `cancel` and `log-sync`: they have no `idem` and count nowhere, so
  their receipt is their only write of `state.json`. `IDEM_HARD` bounds the `idem` map. `CmdLog::oldest_n` reads one line.
- Status: `payload::StatusLimits`, always sent (`"limits":{}` with none set). It is in the status fingerprint, so a
  changed limit goes out at once (at most one status per 2 s). A status without it (an older build) still reads. The
  largest status is now 6095 of 6144 bytes, with `state`.
- API: the view has `limits: {opening_per_h, risky_per_h, all_per_min}`, a number or `null`. `PUT /api/carlink/settings`
  takes the same object; a name that is left out stays, `null` removes the limit. A page of test.61 or older that sends
  `opening_per_h` (its limit box; the rest of that page gets 409 `stale`, P2.9) gets 400 "This page is from an older version. Reload it, then set the limit again", and nothing of that
  request is saved.

Tests: `nothing_is_limited_by_default`, `limits_opening_risky_and_all`, `zero_openings_stays_blocked`,
`exempt_commands_are_never_limited_and_never_counted`, `decide_with_caps_ok_false`, `an_accept_writes_only_what_it_has`,
`status_limits`, `the_status_shows_the_limits_and_a_change_is_sent_at_once`, `settings_of_older_versions_are_read`, `limits_round_trip_and_an_older_version_fails_safe`,
`what_an_older_version_changed_is_not_undone`, `a_crash_between_the_two_files_is_safe`, `limits_file_over_pairing_and_rotation`,
`a_flood_keeps_the_counters_small`, `a_flood_cannot_grow_the_state_without_bound`, `limits_are_off_until_set_and_checked`.
