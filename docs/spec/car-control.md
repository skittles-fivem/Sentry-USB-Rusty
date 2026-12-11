# Sentry Mate Car Control: the Sentry Mate / Sentry USB contract

- **Version:** v1, 2026-12-10.
- **What this is:** the contract between Sentry Mate (the server) and Sentry USB (the Pi in the car, Sentry-USB-Rusty) for car commands, schedule sync and the battery warm-up. Two independent Rust implementations, one on each side, build from it and must be byte-compatible on the wire. The test vectors in `crates/carlink/vectors/` (copied into the Pi repo) are normative; where the prose and a vector disagree, the vector wins until the question raised about it is answered.
- **Questions and change requests:** add them to `docs/car-control-questions.md` on the Pi branch (Sentry-USB-Rusty). An answer that changes the wire, a rule both sides check, or a vector bumps this version (v2, …) and is listed here.
- **Base:** Sentry Mate main @617abcb6. Sentry USB branch `claude/inspiring-thompson-g3pghe`.

Ground rules:

1. **The Pi is in the car.** It is USB-powered, travels with the car, and has internet through a hotspot or LTE when one is available.
   - A command that acts on the car can run when the Pi is online on the broker and has a BLE session to the car.
   - Every car action except Wake requires gear = P. The Pi checks this itself, with a fresh drive-state read right before it executes. Edits of data stored only on the Pi (warm-up settings, battery-heat schedules) are allowed while driving (E.2).
2. **Scope:** everything TeslaFi and the Tesla app can do that the vehicle-command BLE protocol carries. Fleet-API-only features are a later phase (L).
3. **Who:** admins plus chosen users. Permissions are per user, per car, and per group or verb (F).
4. **Placement:** a dedicated Controls tab, plus a dedicated Schedules tab for the car's and the Pi's schedules and the battery warm-up (S). Nothing goes on Overview.
5. **Off by default everywhere:** global, per car, per user, and on the Pi.
6. **No password and no 2FA by default for car commands.** Being signed in with the permission is enough. T0 runs on one click; T1 and T2 show a confirm dialog naming the car and the action. A password, a 2FA code (per user) and a Pi-checked car code (per car) are opt-in steps for risky (T2) commands; fleet admins may set a minimum (E.1, F.3, G.2). Account and security settings still need the password (G.4).

Words used:
- **SM**: the Sentry Mate server.
- **Pi**: Sentry USB.
- **Car code**: a TOTP secret that is enrolled on the Pi only and checked only by the Pi. Opt-in per car (B.5).
- **Steps**: the optional extra checks on a T2 command: the account password, the account 2FA code, the car code (F.3).
- **Reconfirm**: what SM asks for on account and security settings (G.4). Car commands never use it; they use steps.
- **BCS**: the Pi's unauthenticated VCSEC `body_controller_state` read.
- **GVD.x**: the Pi's typed `GetVehicleData` read.
- **CAN**: the live stream from the CAN Bridge app. It is a separate device and login, so it is independent evidence.

---

## 0. Security review points and where they are handled

| # | Point | How it is handled (section) |
|---|---|---|
| 1 | Pairing can be hijacked over the broker | No key exchange on the broker. The owner pastes SM's public key into the Pi's local UI and the Pi's key into SM. Both sides must tick a fingerprint confirmation. There is no pair topic (B). |
| 2 | A compromised SM can unlock | Opt-in, per car: with the Pi's car-code switch on, every T2 verb (E.3 notes), which includes every opening verb (unlock, frunk/trunk/door/tonneau open, windows vent, sunroof vent/open, HomeLink, remote start) and sentry off, needs a **car code** that only the Pi verifies; SM cannot mint it. With it off (the default), SM is as trusted as a car key for every enabled verb, and the trust statement says so plainly (B.5, B.6). Pi caps opening verbs at 3 an hour either way (I.4). |
| 3 | The Pi is in the car | Reachability = the Pi's signed status, freshly received over the broker, plus its BLE session (H). Park gate on every verb except Wake, the non-car verbs and Pi-only edits, scheduled ones included. The gate that counts is the Pi's fresh read, taken after any wake, finished ≤ 2 s before each send and re-run before every retry (E.2). |
| 4 | The gear gate on a sleeping car | SM refuses early only if a CAN `DI_gear` frame received in the last 5 s shows not-P. Otherwise the Pi decides. Asleep counts as parked; awake means a fresh GVD.Drive read (E.2). |
| 5 | Execution after the user gave up | Signed `exec_deadline_ms`. The Pi never starts or retries a BLE send after it. Each verb has its own window. The UI shows "unknown, may have happened" and blocks repeats (D.3, H). |
| 6 | Duplicates and idempotency | A duplicate `id` makes the Pi re-send the cached signed result. The browser sends an `Idempotency-Key`. The broker keeps no session and SM never publishes while the Pi is not subscribed. Closures use explicit OPEN/CLOSE only (D.5, G.1). |
| 7 | Unsigned retained status | Status is signed and not retained. Freshness is judged by SM's receive time. `allow` is for display only. Every chip shows its age (C, D.7, H). |
| 8 | Lock state | BCS lock and closures are in the signed status and in result `before`/`after`. They are labeled "Pi, Bluetooth, N s ago" (D.7, H). |
| 9 | Wrong "confirmed" | Only a CAN frame received after `sent_ms` that shows the target counts as "Confirmed". Pi read-backs are labeled "Reported by Pi". If the state was already the target before the command: "No change: already …" (H.3). |
| 10 | Pi text injection | Size caps, a per-verb whitelist of state keys, and `msg` sanitising on SM. The UI renders text only (D.6, G.6). |
| 11 | Bearer tokens on the route | The route takes a session cookie only. A request with an `Authorization` header gets 401. JSON content type only (415 otherwise). CSRF header. `frame-ancestors 'none'`. Tests cover each (G.1, K). |
| 12 | Hardening the T2 steps | The steps (password, 2FA code, car code) are opt-in per user or car, with admin minimums (F.3). When a 2FA code is asked for, each TOTP step is used once (already true in `accounts::totp`) and recovery codes are refused. Failure throttle per account and per IP, with audit and a T2 lock. Per-actor limits (G.2, G.3, G.4). |
| 13 | Backups and moves copy the key | The private key and `seq` live in `<data>/.carlink/`. Dot folders at the top are never carried by export, move or plain export. After a restore or move, a re-pair is required. Rotation is defined. The final kill is removing the Pi's key in the car (B.3, B.4, B.7). |
| 14 | Pi clock | The Pi refuses everything until `NTPSynchronized=yes` and reports `clock_synced:false`. SM also refuses if the Pi's clock is more than 3 s off (D.4). |
| 15 | Easy off | Turning car control off (global, per car, a grant or a right) asks only for the account password (never a 2FA code) and takes effect at once. Off sends a signed `cancel all` and marks pending commands cancelled. The Pi's local switch drops its queue (G.5). |
| 16 | Tiers too low | Sentry off is T2. Frunk is T2 with "can't be closed remotely". Unlock is T2, kept apart from Lock, names the car, and auto-relocks after 60 s. Honk and flash are T1 with their own cap (E). |
| 17 | Pi quiet on bad input | The signature is checked before any inner parse or BLE work. Bad signature, wrong car or a replayed old seq is dropped silently, logged locally at 1/min at most. Only verified envelopes get answers (I.3). |
| 18 | Session takeover | The carlink login allows one session. A takeover or replaced connection gives audit `car-link-takeover`, an admin notice and a Controls banner. The Pi's own reconnects (proved by a signed `prev_conn`) are not takeovers, so LTE hand-offs in a moving car don't trip `auto_off`. A command with no `accepted` (or final) within 3 s says "The Pi didn't answer" (C.2, H). |
| 19 | The Pi's own audit | The Pi keeps an append-only, hash-chained, signed log. It is published on `…/log`. SM stores it and shows it beside its own history, with mismatch flags (D.8, H.5). |
| 20 | Long-held HTTP | `POST` answers `202 {id}` at once. Progress arrives as `command` events on `/api/v1/events`. `GET …/commands/{id}?wait=10` is an optional short wait (G.1). |
| 21a | Who decides waking | The Pi's per-verb wake table decides. The envelope has no wake flag. Charge-port verbs wake when BCS says asleep (E, I). |
| 21b | Max charge amps | SM caps at the car's live maximum (E.3). |
| 21c | Lasting sentry hold | Remote `sentry-off` sets a persistent hold on the Pi (not `/tmp`). It is cleared by `sentry-on`, on the Pi's UI, or when the car next leaves P (I.6). |
| 21d | `navigation_request` | Not in v1. Fleet-API-only features are a later phase with their own backend; their names are reserved now (L). |
| 21e | `actor` in envelopes | The envelope carries only an opaque pseudonym (`u-` + 12 hex of an HMAC). Names live only in SM's audit (D.2). |
| 21f | Restricted key role | The Pi's car key must hold Driver or Owner for the opening verbs, so a compromised Pi is a car key. The Pi allowlist is policy, not a security boundary. This is stated in the Pi UI and in docs (B.6). |

---

## A. Architecture and data flow

```
Browser (Controls tab, session cookie)
  | POST /api/v1/cars/{car}/commands   JSON, X-Sentry-Mate:1, Idempotency-Key, [confirm{password,code}], [car_code]
  v
SM web: policy guard (TLS, rate, CSRF, session, car visible)
  -> control::perm::may (global/car switches, grant, tier), rate limits
  -> T2 only: the steps that are on (password / 2FA code / car code slot), F.3, G.2
  -> early gates (pairing, Pi fresh, clock skew, CAN gear < 5 s, busy group)
  -> 202 {id} <-- answered here
  -> sign envelope (Ed25519, .carlink key), seq++ (fsync), store row "queued"
  -> broker.publish_internal_qos("sentrymate-cmd/<car>/req", env, qos 1, retain 0)
  v
Built-in MQTTS broker (memory only, clean sessions, carlink login = 1 session)
  v
Pi in the car (outbound TLS over hotspot/LTE; no inbound port)
  verify sig -> car -> dup id -> seq -> clock -> deadline -> verb/blocklist -> args -> tier
  -> Pi switches/groups -> car code (T2: if sent, or if the Pi's car-code switch is on) -> Pi caps -> idem -> busy (I.3)
  -> publish signed res "accepted"
  -> car verbs: wake per table -> Park gate (fresh read) -> before-read -> send_checked (BLE) -> after-read
  -> Pi-only edits: schedule-store queue -> apply (no BLE, no Park gate, allowed while driving)
  -> publish signed res final; append signed Pi log entry
  v
SM broker internal subscriber (only from that car's carlink login)
  -> verify Pi sig -> schema + sanitise -> update row -> audit -> SSE "command" event
  -> confirmation engine: CAN frames after sent_ms -> "confirmed" / "unconfirmed" (SSE)
Browser: updates the button state from SSE; reads GET …/commands/{id} on reconnect

Schedules (section S):
Pi: on any change (its own page, a re-read of the car, an applied SM edit) and on connect
  -> signed t:"sched" {ver, n, items…} -> "sentrymate-cmd/<car>/sched", qos 1, retain 1
SM internal subscriber -> verify -> n/ver rules (S.4) -> replace mirror wholesale (db) -> SSE "sched"
Browser (Schedules tab) -> GET /cars/{car}/schedules (mirror + pending)
                        -> POST /cars/{car}/schedules/commands (sched-*/warmup-*; same G.2 path as above)
```

Components:

| Component | Where | New or changed |
|---|---|---|
| `carlink` protocol crate (types, canonical rules, sign/verify, verb registry, test vectors) | `crates/carlink/` (new). The vectors are also copied into the Pi repo. | new |
| Broker `Access::CarLink`, internal QoS 1 publish, internal subscriber, takeover notes | `crates/web/src/broker/*` | changed |
| Command key store + seq | `crates/web/src/control/keys.rs`, files in `<data>/.carlink/` | new |
| Control settings, grants, effective permission | `crates/web/src/control/perm.rs`, db setting `car_control` | new |
| Command service (routes, gates, limits, ingest, confirm engine) | `crates/web/src/control/{routes,service,ingest,confirm}.rs` | new |
| Command history | db table `car_commands`, `car_pi_log` | new |
| Controls tab, Car control settings, Users control section | `ui/packs/instrument/web/pages/controls.js`, `settings-car-control.js`, `settings-server.js` | new / changed |
| Schedule mirror (ingest of `t:"sched"`, mirror rules, pending edits, routes) | `crates/web/src/control/sched.rs`, db tables `car_sched_mirror`, `car_sched_versions` | new (S) |
| Schedules tab | `ui/packs/instrument/web/pages/schedules.js` | new (S) |
| Pi side | Sentry-USB-Rusty (section I) | new |

Data flow invariants:
- SM never re-publishes a `req`. One command id = one publish.
- SM publishes only while the car's carlink client is connected and subscribed to `…/req`. Otherwise the answer is `409 pi_offline` and nothing is published, so nothing is ever queued for later.
- Nothing under `sentrymate-cmd/` is retained, except the Pi's signed schedule state on `…/sched` (S.2). The broker keeps that one retained message per car in memory only.
- SM never shows a schedule the car or the Pi doesn't have: the Schedules tab shows only the latest verified `sched` message, plus edits clearly marked pending (S.4).
- Status freshness is SM's receive time, never the Pi's timestamp.

---

## B. Pairing, keys, rotation, backups

### B.1 Keys and formats

- **SM command key:** Ed25519, generated once per server install on first pairing.
  - Private key: `<data>/.carlink/command-key`, sealed with the vault data key.
  - Meta: `<data>/.carlink/command-key.json` = `{kid, pub, created_ms}`.
- **Pi key:** Ed25519, generated on the Pi when control is first set up.
  - Stored mode 0600, root-owned, in the Pi's persistent config folder.
  - Excluded from every Pi backup or export (I.1).
- **Public key text:**
  - SM: `smk1:` + base64url (no padding) of the 32 bytes.
  - Pi: `spk1:` + base64url (no padding) of the 32 bytes.
  - A wrong prefix is refused: "This is a Sentry Mate key; paste the Pi key here", and the reverse.
- **kid:** lowercase hex of the first 8 bytes of SHA-256(pub).
- **Fingerprint:**
  - Take the first 20 bytes of SHA-256(`"sentrymate-carlink-fp"` ‖ 0x00 ‖ pub).
  - Encode as RFC 4648 base32, upper case, no padding (32 chars).
  - Show as 8 groups of 4 joined by `-`. Both sides use the same function. Test vectors are in `crates/carlink/vectors/fp.json`.
- **`vin_h`:** lowercase hex of the first 8 bytes of SHA-256(`"sentrymate-vin"` ‖ 0x00 ‖ VIN in upper case).

### B.1a Canonical encodings (both implementations must match byte for byte; every item has a vector in `crates/carlink/vectors/`)

- **Hash and HMAC inputs** are raw bytes. "‖" is plain concatenation. ASCII literals carry no length prefix and no terminator except the explicit 0x00.
- **Public keys** in `kid`, fingerprint and HMAC inputs are the raw 32 Ed25519 bytes, never the `smk1:`/`spk1:` text.
- **base64url** everywhere = RFC 4648 §5, no padding. Decoders refuse `=`, whitespace, characters outside the alphabet, and non-zero trailing bits (non-canonical encodings). Rust: `base64::engine::general_purpose::URL_SAFE_NO_PAD` with default (strict) decode config.
- **Hex** is lowercase on output. Decoders refuse upper case.
- **Car slug** (`<car>` in topics and the `car` field) = `"c"` + the decimal SM car id with no leading zeros, matching `^c[1-9][0-9]{0,9}$`. It never contains `/`, `+` or `#`.
- **Account id** in `idem` and `actor` inputs = the decimal ASCII of the u64 `AccountId`, no leading zeros.
- **VIN** in `vin_h` = the 17 ASCII characters, trimmed, upper case.
- **`actor`** = `u-` + lowercase hex of the first 6 bytes of HMAC-SHA256(key = the 32 random bytes of `.carlink/actor-secret`, msg = `"sentrymate-actor"` ‖ 0x00 ‖ account id).
- **`idem`** = lowercase hex of the first 16 bytes of SHA-256(`"sentrymate-idem"` ‖ 0x00 ‖ account id ‖ 0x00 ‖ car slug ‖ 0x00 ‖ Idempotency-Key ASCII). The Pi treats it as an opaque string matching `^[0-9a-f]{32}$`.
- **`actor` on the wire** matches `^(u-[0-9a-f]{12}|sched-[1-9][0-9]{0,19}|sys)$` (D.2); anything else is `bad_args`.
- **ULID** `id` = 26 characters, Crockford base32, **upper case**, compared byte for byte. Decoders refuse lower case.
- **`conn`** = base64url of 12 random bytes (16 characters), fresh per MQTT connection.
- **Times** are integer milliseconds since the Unix epoch (UTC) on the clock of the side named: `issued_ms` and `exec_deadline_ms` are SM's clock; `pi_ms`, `at_ms` and log `at_ms` are the Pi's clock at the moment it signs; `since_ms` (S.5) and `car_read.ok_ms` (S.2) are the Pi's clock at the event they name. Durations (`took_ms`, `age_ms`, `gear_age_ms`) are relative to the containing payload's own time field: `age_ms` = `pi_ms` − the time the Pi read the value; `took_ms` = final `at_ms` − the Pi's receive time of the `req`.
- **Clock-of-day values** in args and in `sched` items (`minutes`, `start`, `end`, `precondition_time`, `off_peak_end`) are **wall-clock** minutes after local midnight, exactly as the store that applies them keeps them: for car items the car's own local time; for **Pi-stored items** (S: the warm-up window and battery-heat schedules) the Pi's zone, which the Pi names in the `sched` message as `tz` (an IANA zone name, `^[A-Za-z0-9_+/-]{1,64}$`). **Nobody converts them on the wire or on save:** the value the user types in a dialog is the value sent, and the value read is the value shown. SM may add a hint in the user's zone (computed with `tz`, the Pi being in the car) when that zone differs; the hint is never sent back. DST: a Pi window whose start falls in a skipped hour starts at the first minute after the gap; a repeated hour is evaluated once (the first occurrence).
- **Schedule item ids** (S.2) are strings: `ch-<car id decimal>` (charge schedule), `pc-<car id decimal>` (precondition schedule), `lc` (legacy scheduled charging), `ld` (legacy scheduled departure), `wu` (the battery warm-up), `bh-<8 lowercase hex>` (Pi battery-heat schedule). The decimal follows the `sched_id` rule of E.3 (no leading zeros, ≤ u64 max, never `0`). Regex: `^(ch|pc)-[1-9][0-9]{0,19}$|^(lc|ld|wu)$|^bh-[0-9a-f]{8}$`.
  - **Car ids belong to the car's list.** `ch-`/`pc-` carry the 64-bit id the car reports for that schedule, unchanged; `ch-` and `pc-` are separate namespaces. An edit is written back under the same id (the protocol's add with an existing id replaces it), so the id survives edits. If the car (or the Tesla app) deletes and re-adds a schedule under a new id, that is a removal plus an addition, never an edit.
  - **New car ids** (`sched-add`) are chosen by the Pi, not by SM: the Pi's Unix time in seconds at the add, +1 until it is in neither list of the fresh read (S.3), and never `0`. The Pi uses the same rule for adds from its own page.
  - A car schedule the car reports with id `0` cannot be addressed; the Pi leaves it out of `items` and counts it in `car_read.unaddressable` (an integer, absent when 0). SM shows "N schedule(s) in the car can't be shown; change them in the car".
- **Temperatures** in S (`below_dc`, `stop_dc`, `pack_min_dc`, `pack_max_dc`) are integer deci-°C and may be negative. The UI shows °C with one decimal (dc / 10) or whole °F. °F = round_half_away(dc × 9 / 50 + 32); on save from °F, dc = round_half_away((°F − 32) × 50 / 9). `round_half_away` rounds a .5 away from zero (Rust `f64::round`; in JS `Math.sign(x) * Math.round(Math.abs(x))`, never plain `Math.round`, which differs for negative halves); a vector covers −40 °F, 0 °F and the range ends. A field the user did not touch is sent back with its original dc value, so a round-trip never drifts. Range and `stop_dc ≥ below_dc + 10` checks run on the dc values.
- **`days`** bitmask: bit 0 = Sunday, bit 1 = Monday … bit 6 = Saturday, in the item's own zone (car time or `tz`). For a window that crosses midnight (`end < start`), the bit names the day the window **starts**. The Pi maps it to the protocol's `days_of_week`; a vector covers the mapping.
- **Vector files** (`crates/carlink/vectors/`, all normative; each case gives inputs, the exact expected bytes or result, and for refusals the expected code). Test keys are fixed 32-byte seeds in the files, never real keys.
  - `fp.json`: `smk1:`/`spk1:` text, `kid`, fingerprint, wrong-prefix refusals.
  - `hash.json`: `vin_h`, `actor`, `idem`.
  - `encoding.json`: base64url (padding, whitespace, bad alphabet, non-zero trailing bits refused), hex case, ULID case, car slug, schedule item ids, `sched_id` above 2^53, the D.1 number rules (`80.0`, `8e1`, `080`, `-0`, ±(2^53−1) and one beyond, negative values only in the fields D.1 lists).
  - `envelope.json`: one signed envelope per `t` (`req`, `res`, `status`, `log`, `sched`, `will`) with the exact signed message bytes; refusals: a payload signed under another `t`, an extra/missing/duplicate outer key, a duplicate inner key, a BOM, an unpaired surrogate, each size cap and one byte over.
  - `registry.json`: for every verb and every args case that changes the result: `group()`, `tier()`, `wake()`, window, `admin_only_verb()`, valid args and each range edge refused; the BLOCK names (`blocked_verb`), the reserved L names and the internal rows (`unknown_verb`).
  - `park.json`: the E.2 gate inputs (BCS sleep, `shift_state`, `speed`, `user_present`, read failure, Pi-only case) and the outcome.
  - `cc.json`: car-code TOTP (secret, Pi time, code, slot state) → accept, `car_code_wrong` (including a reused step), `car_code_locked`; and the D.2 `cc` presence rules (tier, Pi switch) → outcome.
  - `sched.json`: a full `sched` message, the `days` mapping (including a window crossing midnight), the °C/°F conversions, the `lat`/`lon` normalisation and 20 micro-degree tolerance, the S.4 accept/ignore cases.
  - `log.json`: a log batch with the hash chain, entry 1, and a re-serialised entry that breaks the chain.

### B.2 Pairing procedure (out-of-band, both sides confirm)

Preconditions:
- The SM broker is on.
- The SM account is an admin.
- The global car-control switch may still be off; pairing doesn't turn anything on.

1. **SM: Settings > Car control > *car* > Pair Sentry USB.** This asks for reconfirm (G.4). SM then:
   - creates the command key if missing;
   - creates a carlink broker login: username `carlink-<car>-<8 hex>`, password 256 random bits shown once;
   - creates a pairing record `{state:"awaiting_pi_key", login_id, started_ms}`.

   The dialog shows: broker URL (`mqtts://<host>:<web port>`), username, password, the car slug, `vin_h`, `smk1:` text, and SM's fingerprint. It also shows the TLS SPKI SHA-256 of SM's certificate, for an optional pin.
2. **Pi local UI** (reached on the home Wi-Fi or the Pi's own access point; never through SM): Settings > Sentry Mate control > Pair. Pairing, New Pi key, Car codes and every control setting on the Pi need the Pi's local admin login; if the Pi has no local login set, these pages are refused until one is set. Re-pairing a Pi that is already paired also shows the old SM fingerprint and needs a second checkbox ("Replace the Sentry Mate this Pi trusts").
   - The owner pastes the broker URL, username, password and `smk1:` text.
   - The Pi shows the fingerprint it computed and a required checkbox: "This matches the fingerprint Sentry Mate shows". There is no Save until it is ticked.
   - On save, the Pi generates its key and shows `spk1:` text and its fingerprint.
   - The Pi reads the VIN from the car (BLE) and shows `vin_h` with "must match Sentry Mate".
   - The Pi stores `{sm_pub, sm_kid, car, vin_h, last_seq:0}`. Its control master switch stays **off**.
3. **SM pairing dialog, step 2:**
   - The owner pastes the `spk1:` text. SM shows its fingerprint and a required checkbox: "This matches the fingerprint the Pi shows".
   - Saving needs reconfirm again (G.4; a new TOTP step when the account has 2FA).
   - SM pins `{pi_pub, pi_kid, pinned_ms}`, resets `seq` to 0, clears the car's schedule mirror and its stored `sched` `n`/`ver` (S.4), sets state `pinned`, and writes audit `car-link-paired` (target `car:<id>`, detail = both fingerprints).
4. **Verification:**
   - When the Pi connects, it publishes a signed status. SM verifies it with the pinned key.
   - SM then sends a signed `ping` (D.2; no BLE, no Park gate).
   - A signed `done` makes the pairing state `verified`. The pairing page shows "Paired and verified · last heard N s ago".
   - If the first status fails verification, the state becomes `pi_key_mismatch`, with audit `car-link-bad-signature` and a red banner. Nothing is sent.

The pairing record times out after 30 min in `awaiting_pi_key`, and the login is then deleted.

### B.3 Rotation

- **SM key rotation** (Settings > Car control > Rotate command key; reconfirm):
  - SM makes a new key and sends each verified car a `rotate-key` command, `{new_pub:"smk1:…", new_kid}`. It is signed by the **current** key, tier T2. On a car where the car code is on (B.5: SM's setting or the Pi's switch) it carries `cc` with the acting admin's `admin_cc` slot for that car and a car code typed for that car in the rotate dialog; a car with the car code on and no `admin_cc` slot for that admin is skipped and listed ("No car-code slot"). Only the Pi's switch makes this binding, so a compromised SM cannot rotate in its own key. With the car code off it needs none; a compromised SM could already send every enabled verb with the current key, so nothing is lost.
  - The Pi checks the new key and pins it. It resets `last_seq` to 0 for the new kid. Its `done` result is signed with the Pi key; the status from then on shows the new `sm_kid`.
  - SM keeps the old key until every paired car has acknowledged, or until "Retire old key" is pressed. A car that never acknowledges must be re-paired locally (B.2).
  - Audit: `car-link-key-rotated`.
- **Pi key rotation:** Pi local UI > New Pi key. The owner pastes the new `spk1:` into SM's pairing page > Replace Pi key (reconfirm plus the fingerprint checkbox). Audit `car-link-pi-key-replaced`.
- **Broker password rotation:** SM pairing page > New broker password (reconfirm). The owner types it on the Pi locally. It does not affect the signing keys.

### B.4 Restore, move, backups

- `<data>/.carlink/` is a dot folder at the top of the data folder. `moving::tree` never carries it (exports, the direct move, plain export, later `.backups/`). A test asserts this (K).
- `seq` lives in `<data>/.carlink/seq-<car>`: a u64, written and fsynced before publish. It travels with the key.
- On start, if a pairing record (carried in the db) exists but `.carlink/command-key` is missing, or its kid differs from the record's `sm_kid`:
  - the car's pairing state is set to `needs_repair`;
  - the carlink login is disabled;
  - all control for that car is off;
  - the car's schedule mirror, its stored `sched` `n`/`ver` and the broker's retained `…/sched` are cleared (S.4);
  - the Controls tab and pairing page say: "This server has no command key for this car (restored or moved). Pair again on the Pi; until then commands are off."
  - Audit `car-link-needs-repair`.
- A re-pair resets `seq` to 0 on both sides. The Pi accepts `last_seq` reset only through local pairing or `rotate-key`.

### B.5 Car codes (the Pi-held second factor, opt-in per car)

Car codes are **off by default**. There are two switches; either one makes SM ask for a car code on that car's T2 commands, but only the Pi's switch protects against a compromised SM:

- **The Pi's switch** (authoritative): Pi local UI > Car codes > "Require a car code for risky commands", default off. It can be changed only on the Pi's local UI (Pi local admin login); SM can neither turn it on nor off. While it is on, the Pi refuses every T2 envelope without a valid `cc` (`car_code_needed`, D.2). The Pi reports it in its signed status as `car_code_required` (D.7). Turning it on needs at least one slot.
- **SM's car setting** `car.car_code` (Settings > Car control > *car* > "Require the car code"), default off. SM then asks every user for the car code on that car's T2 commands and sends it in `cc`; the Pi verifies any `cc` it receives. This is a server-side policy only (a compromised SM could skip it), and the page says so: "Only the switch on the Pi protects against a hacked server." When SM's setting is on and the Pi's switch is off, the page shows that warning in amber.
- **Car code on** for a car (used by F.3 and G.2) = `car.car_code` **or** the latest verified status has `car_code_required:true`.

Slots:

- **Pi local UI > Car codes > Add person.**
  - Label: local only, never sent anywhere.
  - The Pi makes a 160-bit secret and a slot id `cc-<8 hex>`. It shows an `otpauth://totp/…` QR code and the base32 text **once**.
  - The person scans it into an authenticator app and types the current code to finish.
  - At most 16 slots.
- **Verification on the Pi:**
  - RFC 6238, SHA-1, 6 digits, 30 s step, ±1 step.
  - A step is accepted **once per slot**: the Pi persists the last used step per slot.
  - 5 failures per slot in 15 min lock that slot for 15 min, with a log entry.
- An admin enters the slot id in that person's grant on SM (F.4); an admin sets their own slot per car (`admin_cc`, F.2). While the car code is on, SM sends `cc:{slot, code}` in that car's T2 envelopes. The Pi checks only that slot.
- **Removing a slot on the Pi** is a Pi-side revoke that SM cannot undo. Removing the last slot while the Pi's switch is on is refused ("Turn off Require a car code first").
- Car codes are never stored by SM. They are redacted from history and audit.

### B.6 Trust statement (shown on the pairing page and in docs)

The pairing page and the docs show the whole statement. The account's Car commands settings, the Car control page and the Controls tab footer show the matching line next to each opt-in (F.4, H.2).

"By default, car commands need no password and no 2FA code. Anyone signed in with a permission can run a command with one click (T0) or one confirm (T1, T2). That includes unlocking and opening the car.

- **Ask for my password** (per user) is off: anyone with your signed-in session (an unlocked browser or phone, a stolen session cookie) can open the car. On: they also need your password.
- **Ask for my 2FA code** (per user) is off: anyone with your session (and your password, if it is asked for) can open the car. On: they also need your authenticator.
- **Car code** (per car, the switch on the Pi) is off: this server, or anyone who takes it over, can send every command enabled for the car, including unlock, as if it held a car key; the steps above are checked by this server only and do not stop that. On: risky (T2) commands, which include every command that opens the car, also need a code that only the Pi checks, so a hacked server cannot open the car. It can still send the T0 and T1 commands that are enabled.
- An admin may require more for the users and cars they manage; you can add more, never less.

The Pi's key in the car is a full key: if the Pi is stolen or hacked, remove its key in the car (Controls > Locks > Keys on the car's screen). The Pi's allow list is a policy, not a lock."

### B.7 Final kill switch

Documented on the Controls tab footer and the pairing page: "To cut off the Pi completely: on the car's screen, Controls > Locks, remove the 'Sentry USB' key." Unpair on SM (`DELETE …/pairing`, password only, G.4) deletes the carlink login, the pinned key, the car's schedule mirror and the broker's retained `…/sched` message at once (audit `car-link-removed`).

---

## C. MQTT topics, QoS, retain, carlink login and ACL

### C.1 Topics (`<car>` = SM car slug, e.g. `c1`)

| Topic | Publisher | QoS | Retain | Payload | Rate |
|---|---|---|---|---|---|
| `sentrymate-cmd/<car>/req` | SM internal only | 1 | 0 | signed envelope `t:"req"` | per command |
| `sentrymate-cmd/<car>/res` | the car's carlink login | 1 | 0 | signed `t:"res"` (id inside) | at most 1 `accepted` + 1 final per id (D.6), plus cached re-sends (D.5) |
| `sentrymate-cmd/<car>/status` | carlink | 1 | 0 | signed `t:"status"` | on connect, on change (at most 1 per 2 s), and every 30 s |
| `sentrymate-cmd/<car>/log` | carlink | 1 | 0 | signed `t:"log"` (one entry, or a batch of up to 20) | per entry; batches on `log-sync` |
| `sentrymate-cmd/<car>/sched` | carlink | 1 | **1** | signed `t:"sched"` (S.2): the full schedule list and warm-up settings | on connect, on every change from any origin, and after each re-read of the car (S.2) |
| `sentrymate-cmd/<car>/will` | broker (the carlink will) | 0 | 0 | signed `t:"will"` made at connect: `{v,car,conn,online:false}` | once |

- SM accepts a `will` only if its `conn` equals the `conn` of the latest verified status. Otherwise it is ignored.
- The broker hands the will to SM's internal subscriber with the **owning** carlink login id (the login of the connection that set it), so G.6's login check applies to wills too.
- The Pi signs a new will for every connection (its `conn` changes), so an old will cannot mark a newer connection offline.
- There is no pair topic. Nothing is retained except `…/sched`: the broker keeps the latest one per car **in memory only** (never on disk), hands it only to SM's internal subscriber (no other login may subscribe under `sentrymate-cmd/`, C.2), and drops it when the car's carlink login is deleted (unpair, re-pair). A retained `sched` is still verified like any other message (G.6); retain adds no trust. A zero-length retained publish on `…/sched` (the MQTT way to clear a retained message) clears the broker's copy and is handed to nobody; SM's mirror is never touched by it.

### C.2 The carlink login kind

- `StoredLogin` gains `kind: "carlink"` and `car: "<slug>"`, both `#[serde(default)]`, so old logins load as before. `mqtt-broker.js` and the devserver mock learn the kind.
- `Access::CarLink { car: String }`, with `word() = "carlink"` and `root = "sentrymate-cmd/" + car`:
  - `may_subscribe(f)`: true only if `f == root + "/req"` exactly. No wildcards.
  - `may_publish(t)`: true only if `t` is `root + "/res"`, `"/status"`, `"/log"` or `"/sched"`. The publish must also have QoS ≤ 1, and retain = 0 on every topic except `"/sched"`, where retain may be 0 or 1. The broker passes the flags to a new `may_publish_with(topic, qos, retain)`.
  - `will(t)`: `Some(true)` only if `t == root + "/will"` with retain 0. Otherwise `Some(false)` (CONNACK 5).
- **A refused PUBLISH or SUBSCRIBE from a carlink login closes the connection.** This is the opposite of the current drop-and-PUBACK. It writes Note `publish_refused` / `subscribe_refused` and audit `car-link-refused` (at most 1 per login per minute).
- **Other logins:**
  - `add_login` refuses any `Bridge.prefix` or `Read.prefixes` entry equal to `sentrymate-cmd` or under it.
  - `Access::Read`/`Bridge` `may_subscribe` also returns false for any filter whose first level is `sentrymate-cmd`, as a second check.
  - Internal publishes to `sentrymate-cmd/…` go only to carlink sessions of that car (an extra check in delivery).
- **Sessions:** carlink logins have `sessions_per_login = 1`.
  - A second CONNECT with the same login takes over, as today, but makes Note `taken_over`. The control service turns that into audit `car-link-takeover` and an admin notice ("The Pi's link for *car* was replaced by a new connection from <ip>").
  - It also sets `takeover_seen_ms` for the Controls banner (shown for 24 h).
  - 3 takeovers in 10 min also turn the car's control off (`auto_off:"takeover"`). Turning it back on needs reconfirm.
  - **The Pi reconnecting is not a takeover.** In a moving car the uplink changes (hotspot to LTE, tunnels), and the Pi often reconnects before the broker has noticed the old TCP connection is dead. So a replaced connection is first held as `replaced_pending` for 10 s. If the new connection's first **verified** status (D.7) arrives within 10 s with `prev_conn` equal to the replaced connection's `conn`, it is a reconnect: audit `car-link-reconnect` (at most 1 per 10 min per car), no notice, no banner, and it does not count toward `auto_off`. Otherwise (no verified status in 10 s, a bad signature, or a different `prev_conn`) it is a takeover as above. `prev_conn` is signed, so a stolen broker login cannot fake it.
  - While `replaced_pending`, SM answers `409 pi_offline` and publishes nothing.
- **Clean session** is already forced. Messages are never queued for a disconnected client.

### C.3 Broker API additions

- `publish_internal_qos(topic, payload, qos: u8, retain: bool) -> Delivered`. `Delivered` is `{subscribers: usize}`. The control service refuses with `pi_offline` when it is 0.
- `subscribe_internal(prefix) -> mpsc::Receiver<InternalMsg{login_id, topic, payload, recv_ms}>`. It carries messages that clients published under `sentrymate-cmd/`. Each message includes the publishing login id, so SM checks that it is that car's carlink login.
- `client_for_login(login_id) -> Option<ClientInfo>` and `subscribed(login_id, filter) -> bool`, used for the early gate.
- `retained(topic) -> Option<InternalMsg>` (the in-memory retained `…/sched`, with the login id that published it) and `clear_retained(topic)`. SM reads it when the car's `schedules` group is turned back on and its mirror is empty (S.4). `subscribe_internal` also delivers any retained `…/sched` when the subscriber is (re)created.

---

## D. Signed envelopes

### D.1 Outer envelope (every message type)

The MQTT payload is UTF-8 JSON with exactly these keys:

```json
{"v":1,"t":"req","kid":"3f9a0c1d2e4b5a69","p":"<base64url of payload bytes, no padding>","sig":"<base64url of 64-byte signature, no padding>"}
```

- **Outer object:** exactly the five keys `v`, `t`, `kid`, `p`, `sig`, in any order, each once; anything else (extra key, missing key, duplicate key, wrong JSON type) is a silent drop. `v` is the integer 1. The outer object is not signed, so its key order and whitespace do not matter.
- **`kid`** is the signer's kid: SM's `sm_kid` on `req`; the Pi's `pi_kid` on `res`, `status`, `log`, `sched` and `will`.
- **Signature:** Ed25519 (RFC 8032, pure), verified with strict verification (`ed25519_dalek::VerifyingKey::verify_strict`; small-order and non-canonical points refused). `sig` decodes (B.1a) to exactly 64 bytes.
- **Signed message** = ASCII `"sentrymate-cmd/v1/"` + `t`, then a 0x00 byte, then the payload bytes, which are the **base64url-decoded bytes of `p`** (not the `p` text). `t` ∈ {`req`, `res`, `status`, `log`, `sched`, `will`}.
  - The type is bound to the signature, so a `res` can never pass as a `status`.
  - The verifier verifies the received bytes and then parses only those bytes. It never re-serialises, so no canonical JSON is needed.
- **Payload bytes:** a UTF-8 JSON object with no BOM, made by the sender's serializer. The verifier refuses (after the signature passes):
  - duplicate keys at any depth;
  - any number written with a fraction, an exponent, a leading zero or `-0` (so `80.0`, `8e1`, `080` are refused), and integers outside −(2^53−1)..=2^53−1 (`rssi`, `lat`/`lon`, the `volume` arg `delta`, and the S temperatures `below_dc`, `stop_dc`, `pack_min_dc`, `pack_max_dc` may be negative; everything else in this spec is ≥ 0, and a negative value there is refused like an out-of-range one);
  - a `v` other than 1;
  - payloads over the size cap;
  - invalid UTF-8, a BOM, or unpaired `\u` surrogate escapes.
- **Optional fields:** an absent key and a JSON `null` mean the same thing. Senders omit empty optional fields; receivers accept both. The one exception is the values inside result `before`/`after` (D.6): there a key with `null` means "the Pi tried and could not read it", and an absent key means "not reported".
- **Size caps (whole MQTT payload):** req 4 KiB, res 3 KiB, status 6 KiB, log 24 KiB (a batch), sched 64 KiB (64 items with 32-character names fit after base64url), will 512 B. Larger payloads are dropped before parsing.
- Unknown top-level payload keys are ignored. Unknown `args` keys are **refused** (`bad_args`).

### D.2 Command payload (`t:"req"`)

```json
{"v":1,"car":"c1","vin_h":"9be1c2d3a4f50617","id":"01JF3Q8V7Y5K2M9N4P6R8T0W2X","seq":1043,
 "verb":"set-charge-limit","args":{"pct":80},"tier":0,
 "issued_ms":1765390000000,"exec_deadline_ms":1765390025000,
 "actor":"u-3f9a0c1d2e4b","idem":"5c0e…32 hex…"}
```

A T2 envelope (for example `unlock`, `"tier":2`) on a car with the car code on (B.5) also carries `"cc":{"slot":"cc-1a2b3c4d","code":"123456"}`. Key order in the payload is the sender's choice; the receiver never depends on it (D.1).

| Field | Type / rule |
|---|---|
| `car` | SM car slug. It must equal the Pi's paired `car`. |
| `vin_h` | It must equal the Pi's `vin_h` (B.1). |
| `id` | ULID, 26 chars Crockford, upper case (B.1a), made by SM. |
| `seq` | Integer 1..=2^53−1. Strictly increasing per (SM `kid`, car). Starts at 1 after pairing. |
| `verb` | A registry name (E). |
| `args` | An object, validated per verb on both sides (E.3). `{}` when there are none (never absent). |
| `tier` | 0, 1 or 2: always exactly `tier(verb, args)`. The Pi computes it with the same function and refuses `tier_too_low` if `tier` is below it, `bad_args` if above (E.3 notes). |
| `issued_ms` | SM clock, epoch ms, when signed. |
| `exec_deadline_ms` | `issued_ms` + the verb's window (E). The Pi refuses (`bad_args`) any envelope where `exec_deadline_ms − issued_ms` is ≤ 0 or exceeds that verb's window in the registry (and so never more than 120000). |
| `actor` | Per B.1a: `u-…` for a person, `sched-<J.10 schedule id decimal>` for a scheduled command, `sys` for SM-issued verbs. Opaque to the Pi beyond the B.1a regex. SM maps it back. |
| `idem` | Per B.1a. Present for `u-` and `sched-` actors (J.10 gives the scheduler's key); absent for `sys`. |
| `cc` | Optional. SM sends it **only** when `tier` is 2 **and** the car code is on for the car (B.5), and then always. `slot` matches `^cc-[0-9a-f]{8}$`, `code` matches `^[0-9]{6}$` (a string, so leading zeros survive). The Pi refuses `bad_args` if `cc` is present with tier < 2. With tier 2: if `cc` is present the Pi verifies it (B.5; an unknown slot is `car_code_wrong`) whatever its switch says; if it is absent and the Pi's car-code switch is on, `car_code_needed`; if it is absent and the switch is off, no car code is checked. Redacted in SM's history. |

There is no nonce field. Replay is prevented by `seq` (strictly increasing and persisted on both sides) plus the deadline plus the id cache. `id` is unique per command.

Non-car verbs (no BLE, no Park gate) use the same envelope:
- `ping`
- `cancel {ids:[…]}` or `cancel {all:true}`
- `log-sync {from_n}`
- `rotate-key {new_pub,new_kid}`

### D.3 seq, deadline and clock rules

- **SM:**
  - `seq = load(.carlink/seq-<car)) + 1`, then write and fsync, then sign and publish.
  - A crash between the fsync and the publish leaves a gap, which is harmless.
  - A per-car mutex orders the steps.
- **Pi:**
  - Persists `last_seq` per `sm_kid`. In **one** fsynced write it sets `last_seq = seq` and adds the `id` to the cache as `received`, **before** acting on any verified envelope.
  - `seq ≤ last_seq` and `id` not in the cache: drop silently, log locally (rate-limited).
  - An `id` found as `received` with no final (the Pi restarted mid-command) is answered with a signed final `failed`/`internal`, `msg` "Pi restarted during the command; it may have happened". It is never run again.
- **Deadline:**
  - The Pi refuses with `expired` if `now > exec_deadline_ms` on receipt.
  - Before every BLE send, the Pi checks `now + est_ms(verb) ≤ exec_deadline_ms`. `est_ms` is 3000 for VCSEC and 5000 for infotainment. This applies to the wake, every retry and the action itself.
  - Past the deadline it stops with `expired`, and with `woke:true` if it had woken the car. It never sends late.
  - Future skew: it refuses `issued_ms > now + 5000` (`clock_skew`).

### D.4 Clock sync

- **The Pi** refuses every verb (code `clock_unsynced`) until `timedatectl show -p NTPSynchronized` = `yes` since boot. It reports `clock_synced` in its status. The SM UI then shows "Pi clock not synced yet".
- **SM** computes `skew = pi_ms − (recv_ms − 300)` from each status (`recv_ms` = SM's clock when the broker handed it the PUBLISH; the 300 ms is a fixed allowance for transit). If |skew| > 3000 ms for the last two statuses, SM refuses with `409 clock_skew` ("The Pi's clock is off by N s").
- SM's own clock must be NTP-synced. The health page already warns when it isn't. Car control refuses with `409 server_clock` if the system reports it as not synced.

### D.5 Duplicate handling

- **Pi:**
  - It keeps a cache `id → [signed accepted bytes, signed final bytes]` for the last 512 ids or 24 h, persisted.
  - A verified envelope whose `id` is in the cache: re-publish the latest cached signed result verbatim. It is never a new evaluation and never a `replay` rejection.
  - The same `idem` with a different `id` within 10 min (by the Pi's receive time): do not run it; answer the **new** `id` with a single signed final `refused`, code `duplicate_of:<earlier id>` (the earlier id's ULID, so the code matches `^duplicate_of:[0-9A-HJKMNP-TV-Z]{26}$`), and no `accepted`.
- **SM:**
  - Per id, the first verified `accepted` and the first verified final are kept.
  - Later identical ones are ignored.
  - A later final that differs is ignored, stored as `conflict`, and audited as `car-command-conflict`.
  - A result for an unknown id is dropped and counted.
- **HTTP:** `Idempotency-Key` (required, 16 to 64 chars `[A-Za-z0-9_-]`). The UI makes a new random key for each user action (each click or dialog submit) and reuses it only for automatic retries of that same POST, so two deliberate honks are two commands. SM keeps (account, car, key) → id for 10 min. A repeated POST returns the same `202` body with `"replayed":true`. A repeated key with a different body gets `409 idempotency_mismatch`.
- **Closures:** only explicit OPEN(3), CLOSE(4) or STOP(2). MOVE(1) is never sent.

### D.6 Result payload (`t:"res"`, signed by the Pi)

```json
{"v":1,"car":"c1","id":"01JF…","seq":1043,"status":"done","code":"ok","msg":"",
 "at_ms":1765390003100,"took_ms":3100,"woke":false,"attempts":1,
 "before":{"locked":false},"after":{"locked":true},"log_n":5512}
```

- `status` ∈ `accepted` | `done` | `refused` | `failed` | `expired` | `cancelled`.
- `accepted` is sent only for an envelope that passed every I.3 check. An envelope refused (or `expired`) by an I.3 check gets its final as the **only** result, with no `accepted`. After `accepted`, exactly one final follows (a cached copy may be re-sent, D.5).
- `took_ms`, `woke`, `attempts`: on finals only (`took_ms` per B.1a; `attempts` = BLE action sends made, 0 when none). `accepted` carries `at_ms` and none of these.
- `code` (closed set; anything else is stored as `other`):

| status | codes |
|---|---|
| accepted | `ok` |
| done | `ok`, `already` (`before` was the target) |
| refused | `control_off`, `group_off`, `blocked_verb`, `unknown_verb`, `bad_args`, `tier_too_low`, `car_code_needed`, `car_code_wrong`, `car_code_locked`, `rate_limited`, `busy`, `not_in_park`, `gear_unknown`, `precondition` (for example remote start not locked), `car_refused`, `clock_unsynced`, `clock_skew`, `duplicate_of:<id>`, `changed_on_pi` (S.3: the item changed or was deleted after `base_version`) |
| failed | `ble_down`, `no_session`, `wake_failed`, `timeout`, `ble_error`, `internal` |
| expired | `expired` |
| cancelled | `cancelled` |

- `msg`: at most 200 chars, the car's or Pi's words. SM strips control characters and bidi overrides, collapses whitespace, and truncates. It is only ever shown as text.
- `before` and `after`: keys only from the verb's whitelist (E column "state keys"). The values are bool, an integer within the D.1 rules, or a short enum string (`^[a-z0-9_]{1,16}$`), or `null` when the Pi could not read it (D.1). SM drops any other key or value type. On finals both objects are always present (`{}` when the verb has no state keys or nothing was read); `accepted` has neither.
- `seq` echoes the request's `seq`. Every result for one `id` carries the same `id` and `seq`.
- `log_n`: on finals, the `n` of this command's `cmd` log entry (D.8). The Pi appends that entry **before** it publishes the final. Absent on `accepted`.
- `sched` (only on results of the S verbs `sched-add`, `sched-edit`, `sched-delete`, `warmup-set`): `{"ver":<int>,"item":"<item id>","read_back":false}`. On `done` it is the list version that contains the change (S.3) and the item's id (for `sched-add`, the new id). `read_back` is present (always `false`) only on a car-item `done` whose read-back failed (S.3); then `ver` is the version **before** the write and SM must not treat the mirror at that `ver` as the answer (S.4). On `refused` with code `changed_on_pi` it is the Pi's current version and the item asked for. Absent on every other result (`accepted`, other refusals, `failed`, `expired`, `cancelled`). SM drops it from any other verb's result.

### D.7 Status payload (`t:"status"`, signed by the Pi)

```json
{"v":1,"car":"c1","vin_h":"…","pi_kid":"…","sm_kid":"…","conn":"b64-12B","prev_conn":"b64-12B","n":88,"pi_ms":1765390000000,
 "clock_synced":true,"control_on":true,"allow":["charging","comfort","security"],
 "ble":"connected","rssi":-58,"session":{"vcsec":true,"infotainment":false},
 "vehicle":{"asleep":true,"user_present":false,"gear":"P","gear_age_ms":42000,
        "bcs":{"locked":true,"doors_open":0,"frunk_open":false,"trunk_open":false,"charge_port_open":false,"age_ms":4000}},
 "busy":null,"last_seq":1043,"access_used_hour":0,"car_code_slots":2,"car_code_required":false,"verbs":["wake","lock",…],
 "warmup":{"state":"heating","test":false,"how":"battery","pack_min_dc":-82,"pack_max_dc":-40,
           "in_window":true,"plugged_in":true,"since_ms":1765389000000,"age_ms":12000},
 "sched_ver":412,"version":"x.y.z","log_n":5512}
```

- `warmup` is the battery warm-up's live status (S.5). Present only while the Pi shares schedules (S.2); absent otherwise.
- `sched_ver` is the version of the Pi's latest `sched` message (S.2). SM uses it only to notice that it missed one (S.4).

- The car's state lives under `vehicle` (not `car`, which is the slug; a second `car` key would be a duplicate key and fail D.1).
- `gear` ∈ `P`, `R`, `N`, `D`, `SNA`, or `null` when unknown. `doors_open` is a bitmask: bit 0 fl, 1 fr, 2 rl, 3 rr.
- `pi_ms`: the Pi's clock when it signed this status (B.1a).
- `conn`: random per MQTT connection (B.1a). `prev_conn`: the `conn` of this Pi's previous connection (persisted across restarts; absent on the first connection after pairing). `n`: starts at 1 and increases within `conn`. SM drops a status whose `n` is not greater than the last one for that `conn`.
- **Fresh** = SM received it ≤ 75 s ago. The UI shows the age everywhere.
- `allow` and `control_on` are for display only. The Pi enforces them.
- `car_code_required`: bool, always present: the Pi's car-code switch (B.5). SM uses it to ask for the car code before sending (B.5 "car code on") and to show it on the Car control page; the Pi enforces it. `car_code_slots`: the number of enrolled slots (0..=16).
- `ble`: `connected` | `connecting` | `no_key` | `adapter_off` | `error`. `rssi`: integer dBm, absent when unknown. `session`: `{vcsec, infotainment}` bools.
- `busy`: `null`, or `{"id":"<ULID>","verb":"<verb>"}` for the car command the executor is running (I.5). Pi-only edits in the schedule-store queue are not shown here.
- `last_seq`: the Pi's persisted `last_seq` for `sm_kid`. `access_used_hour`: opening-verb sends counted in the last hour (I.4). `verbs`: every registry verb this Pi build supports (SM hides the rest, J.8). `version`: the Pi build version string (≤ 32 chars). `log_n`: the `n` of the Pi's newest log entry.
- `gear_age_ms` and `bcs.age_ms`: per B.1a; `gear_age_ms` is absent when `gear` is `null`.

### D.8 Pi log entry (`t:"log"`)

```json
{"v":1,"car":"c1","first_n":5512,"entries":["<base64url of the exact line bytes of entry 5512>", "…"]}
```

One line (entry) in the Pi's append-only file, before base64url:

```json
{"n":5512,"prev":"<hex sha256>","at_ms":…,"kind":"cmd","id":"01JF…","verb":"lock","actor":"u-…","seq":1043,"status":"done","code":"ok","cc_slot":null}
```

- `entries` are strings, not objects: each is the base64url (B.1a) of the entry's exact bytes as written in the file, without the trailing newline. SM decodes each, hashes those bytes, and parses them with the D.1 strict parser (entry lines carry no `v`, so the `v` rule does not apply to them; every other D.1 payload rule does). SM never re-serialises an entry. Entries are consecutive, starting at `first_n`; at most 20 per batch.
- `kind` ∈ `cmd` (exactly one per verified command id, written when its final is decided and before the final is published; a re-sent cached result writes nothing), `dropped` (counted summary, never per message), `kill`, `pair`, `rotate`, `relock`, `car_code`, `boot`, `sched` (below).
- `h(entry)` = SHA-256 of those exact bytes. `prev` = lowercase hex of `h` of entry `n−1`. Entry 1 has `prev` = 64 `0` characters.
- SM checks the chain and flags a break or a gap as `pi_log_gap`. If `log-sync {from_n}` asks for entries the Pi has rotated away, the Pi answers from its oldest kept entry and SM flags the missing range as `rotated` (shown, not alarmed), not as a break.
- `kind` also takes `sched` (S): one entry per new schedule version, `{…,"kind":"sched","ver":412,"origin":"pi","items_changed":["bh-1a2b3c4d"]}`, so the Pi's own list changes are in the hash chain too.

### D.9 Schedule state (`t:"sched"`, signed by the Pi)

Defined in S.2. Every D.1 rule applies (outer object, signature over `"sentrymate-cmd/v1/sched"` ‖ 0x00 ‖ payload bytes, strict parse, size cap 64 KiB).

---

## E. Verbs

### E.1 Columns

- **Tier:**
  - **T0:** one click.
  - **T1:** a confirm dialog naming the car and the action.
  - **T2** (risky: everything that opens the car, sentry off, remote start, PINs, keys, software update scheduling, key rotation; the exact list is in the E.3 notes): a confirm dialog naming the car and the action, in danger styling. By default nothing else. Plus the **steps** that are on for this user and car (F.3): the account password, the account 2FA code (SM checks both) and the car code (the Pi checks it). T2 also has its own rate limits (G.3) and Pi caps (I.4) and can never be scheduled (J.10).
  - **BLOCK:** never exposed.
  - The tier is part of the signed envelope and both sides compute it with the same `tier(verb, args)` (D.2); the steps are not, except the car code (`cc`).
- **Group:** used by permissions (F) and by the Pi's allow list.
- **Park:** every car verb needs gear P (E.2). Only `wake` and the non-car verbs are exempt.
- **Wake:** the Pi's own table. `none` means VCSEC, works asleep. `if-asleep` means wake first when BCS reports asleep.
- **Window:** `exec_deadline_ms − issued_ms`.
- **Confirm:** the evidence used in H.3. **CAN** means an independent frame (signal names from `Model3CAN.dbc`). **BCS** and **GVD** mean "Reported by Pi".
- **Phase:** P1 = Pi already has the verb. P2 = quick builders. P3 = the rest. P4 = admin, security and keys. PS = needs a Pi build with I.9 (section S).
- **Pi-only:** a verb (or an args case) that changes only data stored on the Pi and makes no BLE send (S: `warmup-set`, and `sched-add`/`sched-edit`/`sched-delete` on `battery_heat` items). It is treated like a non-car verb for the Park gate and the BLE early gate (E.2, G.2).

### E.2 The Park gate (identical on SM and Pi)

- **SM, early refusal only:** if a CAN `DI_gear` frame was received ≤ 5 s ago and its value is not P, refuse `409 not_in_park`. CAN that is stale or missing is **not** a refusal; the Pi decides.
- **Which verbs:** every verb with a BLE action, including Pi-originated side effects except `relock` (I.6). Exempt: `wake`, the system verbs `ping`, `cancel`, `log-sync`, `rotate-key`, and the Pi-only cases of E.1. Scheduled commands are gated the same way. The S verbs that touch the car (`sched-*` on car items, `warmup-test-start`, `warmup-test-stop`) are gated like any verb.
- **Pi-only edits while driving:** the Pi-only cases (`warmup-set`, `sched-*` on `battery_heat` items) are allowed in any gear, while driving included. They send nothing to the car. The Pi puts them on its schedule-store queue (FIFO, persisted, depth 8, separate from the BLE executor, I.5) and applies them in order under the schedule-store lock (S.3 step 1); a full queue answers `busy`. An entry still unapplied when `now > exec_deadline_ms` is dropped with final `expired` and nothing written. `accepted` is sent when the entry is queued. An edit never makes the Pi act on the car by itself; the warm-up automation uses the new settings at its next trigger under its own rules, and any car action it then takes is Park-gated like every other.
- **Order on the Pi:** wake first if the verb's wake rule says so, **then** the gate, then the action. So step 1 below can only pass for verbs that do not wake (wake = `none`), and only while the car is still asleep.
- **Freshness at send:** the gate's read must have **finished ≤ 2 s before** each BLE action send. Before every retry, and whenever more than 2 s have passed since the last gate read, the Pi runs the gate again. A gate that fails on a retry ends the command `refused`/`not_in_park` (or `gear_unknown`), with `attempts` showing the sends already made.
- **Pi, authoritative**, right before the action and after any wake:
  1. Read BCS (≤ 2 s old). If the car is asleep (`vehicleSleepStatus = ASLEEP`), it is parked. Pass; the verb (wake = `none` only) stays VCSEC-only without waking.
  2. Otherwise, read GVD.Drive (`shift_state`, `speed`). The read must have started after `accepted` was sent.
     - `P`: pass.
     - `R`, `N` or `D`: refuse `not_in_park`.
     - `SNA`, `Invalid` or absent: pass only if `speed` is absent or 0 **and** BCS `user_present = false`. Otherwise refuse `gear_unknown`.
  3. A failed read refuses with `gear_unknown`. The gate never passes on a missing read except as step 1 allows.
- Remote start also needs BCS `locked = true` and `user_present = false`, else `precondition`.

### E.3 Verb table

Arg rules are checked on SM (400 `bad_args`) and again on the Pi (`bad_args`). Integers only unless noted. Temperatures are sent as integer deci-°C. Booleans are JSON `true`/`false` (never 0/1). Enum values are lower-case strings exactly as listed. Encodings of times of day, `days`, ids and keys follow B.1a. Every arg in a row is **required** unless marked optional. Wherever a verb's tier, group or wake rule depends on its args (`tonneau`, `sunroof`, `climate-keeper`, `sched-edit`, `warmup-set`, and the wake rule of `sched-*` by item type), both sides use the registry's `tier(verb, args)`, `group(verb, args)` and `wake(verb, args)` functions, and the vectors cover each case.

| verb | group | tier | args (validation) | wake | window s | state keys | confirm | phase |
|---|---|---|---|---|---|---|---|---|
| `wake` | basic | T0 | none | (is wake) | 40 | asleep | BCS asleep→false; any CAN frame | P1 |
| `lock` | security | T0 | none | none | 25 | locked | CAN `VCLEFT_*LatchStatus` / BCS locked | P2 |
| `unlock` | access | T2 | none | none | 25 | locked | BCS locked=false | P2 |
| `auto-secure` | security | T1 | none (Model X only; Pi refuses `unknown_verb` on others) | none | 40 | locked, doors_open | BCS | P3 |
| `remote-start` | access (admin-only verb, own car flag) | T2 | none | none | 25 | drive_enabled | CAN `DI_driveBlocked` | P4 |
| `frunk-open` | access | T2 | none | none | 25 | frunk_open | CAN `VCFRONT_frunkLatchStatus` | P2 |
| `trunk-open` | access | T2 | none (CMR.5 OPEN) | none | 25 | trunk_open | CAN `VCRIGHT_trunkLatchStatus`, `VCLEFT_liftgateState` | P2 |
| `trunk-close` | access | T1 | none (CMR.5 CLOSE; power liftgate only) | none | 40 | trunk_open | same | P2 |
| `trunk-stop` | access | T0 | none (CMR.5 STOP) | none | 25 | trunk_open | same | P2 |
| `door-open` | access | T2 | `door` ∈ fl,fr,rl,rr (powered doors only) | none | 25 | doors_open | CAN `VCLEFT_frontDoorState`/`rearDoorState` | P3 |
| `door-close` | access | T1 | same | none | 40 | doors_open | same | P3 |
| `tonneau` | access | open T2 / close T1 / stop T0 | `action` ∈ open,close,stop | none | 40 | tonneau_open | BCS | P3 |
| `charge-port-open` | charging | T0 | none | if-asleep | 40 | charge_port_open | CAN `CP_chargeDoorOpen` | P1 |
| `charge-port-close` | charging | T1 | none | if-asleep | 40 | charge_port_open | CAN `CP_chargeDoorOpen` | P1 |
| `charge-cable-unlatch` | charging | T1 | none; the Pi requires plugged in (GVD.Charge) else `precondition` | if-asleep | 40 | cable_latched | CAN `CP_latchState` | P1 |
| `charge-start` | charging | T0 | none | if-asleep | 40 | charging | CAN `CP_hvChargeStatus`, `BMS_uiChargeStatus` | P1 |
| `charge-stop` | charging | T0 | none | if-asleep | 40 | charging | same | P1 |
| `set-charge-limit` | charging | T0 | `pct` 50..=100 | if-asleep | 40 | limit_pct | CAN `UI_chargeTerminationPct` | P1 |
| `set-charging-amps` | charging | T0 | `amps` 1..=max. SM max = the car's live max (CAN `CP_acChargeCurrentLimit` or GVD `charge_current_request_max`, freshest ≤ 10 min); if unknown, 48. Pi range 1..=80. | if-asleep | 40 | amps | CAN `UI_acChargeCurrentLimit` | P1 |
| `scheduled-charging` | internal (S.3; was charging) | T0 | `enabled` bool, `minutes` 0..=1439 | if-asleep | 40 | sched_on | GVD.Charge | P3 |
| `scheduled-departure` | internal (S.3; was charging) | T0 | `enabled`, `minutes` 0..=1439, `precond` ∈ off,all,weekdays; `off_peak` ∈ off,all,weekdays; `off_peak_end` 0..=1439 | if-asleep | 40 | departure_on | CAN `UI_scheduledDepartureEnabled` | P3 |
| `charge-schedule-add` | internal (S.3; was charging) | T0 | `sched_id` decimal string `^(0|[1-9][0-9]{0,19})$` ≤ u64 max ("0" = new; a string because car ids can exceed 2^53), `days` bitmask 1..=127, `start`/`end` 0..=1439 (optional), `lat`/`lon` integer micro-degrees (−90000000..=90000000 / −180000000..=180000000), `enabled` bool, `one_time` bool | if-asleep | 40 | (none) | GVD.ChargeSched | P1 |
| `charge-schedule-remove` | internal (S.3; was charging) | T0 | `sched_id` as above, not "0" | if-asleep | 40 | — | GVD.ChargeSched | P1 |
| `charge-schedule-remove-batch` | internal (S.3; was charging) | T1 | `home`,`work`,`other` bool (≥ 1 true) | if-asleep | 40 | — | GVD.ChargeSched | P3 |
| `nearby-chargers` | charging | T0 | `count` 1..=10, `radius_km` 1..=200 | if-asleep | 40 | — | reply only | P3 |
| `climate-on` / `climate-off` | comfort | T0 | none | if-asleep | 40 | hvac_on | CAN `UI_hvacReqUserPowerState` | P1 |
| `climate-set-temp` | comfort | T0 | `driver_dc` 150..=280, `passenger_dc` 150..=280 (optional; defaults to the driver value) | if-asleep | 40 | set_dc | CAN `UI_hvacReqTempSetpointLeft`/`Right` | P1 |
| `defrost-max` | comfort | T0 | `on` bool | if-asleep | 40 | defrost_on | CAN `UI_hvacReqManualDefogState` | P1 |
| `battery-precondition` | comfort | T0 | `on` bool | if-asleep | 75 | precond_on | CAN `UI_batteryPreconditioningRequest` | P1 |
| `seat-heater` | comfort | T0 | `seat` ∈ fl,fr,rl,rc,rr,3l,3r; `level` 0..=3 | if-asleep | 40 | seat_level | CAN `UI_frontLeftSeatHeatReq` etc. | P2 |
| `seat-cooler` | comfort | T0 | `seat` ∈ fl,fr; `level` 0..=3 | if-asleep | 40 | seat_cool | GVD.Climate | P2 |
| `auto-seat-climate` | comfort | T0 | `seat` ∈ fl,fr; `on` | if-asleep | 40 | auto_seat | GVD.Climate | P2 |
| `steering-heater` | comfort | T0 | `on` | if-asleep | 40 | wheel_heat | GVD.Climate | P2 |
| `climate-keeper` | comfort | T0 (`dog`: T1) | `mode` ∈ off,keep,dog,camp | if-asleep | 40 | keeper | CAN `UI_hvacReqKeepClimateOn` | P2 |
| `bioweapon-mode` | comfort | T0 | `on` | if-asleep | 40 | bioweapon | GVD.Climate | P3 |
| `cabin-overheat` | comfort | T0 | `on`, `fan_only` | if-asleep | 40 | cop | GVD.Climate | P2 |
| `cop-temp` | comfort | T0 | `level` ∈ low,medium,high | if-asleep | 40 | cop_level | GVD.Climate | P3 |
| `precondition-schedule-add` / `-remove` | internal (S.3; was comfort) | T0 | as for charge schedules (`precondition_time` 0..=1439) | if-asleep | 40 | — | GVD.PrecondSched | P1 |
| `precondition-schedule-remove-batch` | internal (S.3; was comfort) | T1 | flags | if-asleep | 40 | — | GVD.PrecondSched | P3 |
| `windows-vent` | access | T2 | none | if-asleep | 40 | windows_open | GVD.Closures | P2 |
| `windows-close` | comfort | T0 | none (may need the key nearby: `car_refused`) | if-asleep | 40 | windows_open | GVD.Closures | P2 |
| `sunroof` | access (open/vent) / comfort (close) | vent/open T2, close T0 | `action` ∈ vent,open,close | if-asleep | 40 | sunroof_pct | GVD.Closures | P3 |
| `sentry-on` | security | T0 | none | if-asleep | 40 | sentry_on | CAN `UIsentryMode284` | P1 |
| `sentry-off` | security | T2 | none; sets the persistent Pi hold (I.6) | if-asleep | 40 | sentry_on | CAN `UIsentryMode284` | P1 |
| `honk` | alerts | T1 | none | if-asleep | 25 | — | CAN `VCFRONT_hornOn` | P2 |
| `flash` | alerts | T1 | none | if-asleep | 25 | — | CAN `VCFRONT_hazardLightRequest` (indirect) | P2 |
| `homelink` | access | T2 | none (the Pi supplies the car's own GVD.Location lat/lon) | if-asleep | 40 | — | CAN `UI_a040_HomelinkTransmit` | P3 |
| `media-toggle`, `media-next`, `media-prev`, `media-fav-next`, `media-fav-prev` | media | T0 | none | none (refused `precondition` if asleep) | 25 | — | GVD.Media | P3 |
| `volume` | media | T0 | `abs_x10` 0..=110, or `delta` ∈ −1,1 (exactly one) | none (as above) | 25 | volume | GVD.Media | P3 |
| `guest-mode` | security | T1 | `on` | if-asleep | 40 | guest_on | GVD | P4 |
| `keep-accessory` | admin | T1 | `on` | if-asleep | 40 | keep_acc | CAN `UI_accessoryPowerRequest` | P1 |
| `low-power-mode` | admin | T1 | `on` | if-asleep | 40 | low_power | — | P4 |
| `speed-limit-set` | admin | T1 | `mph` 50..=120 | if-asleep | 40 | limit_mph | CAN `UI_speedLimit` | P4 |
| `speed-limit-activate` / `-deactivate` | admin | T2 | `pin` string `^[0-9]{4}$` (redacted in SM history) | if-asleep | 40 | limit_on | CAN `UI_limitMode` | P4 |
| `speed-limit-clear-pin` | admin | T2 | `pin` string `^[0-9]{4}$` (VA#7 only) | if-asleep | 40 | — | GVD.ParentalControls | P4 |
| `valet-mode` | admin | T2 | `on`, `pin` string `^[0-9]{4}$` (optional when `on` is false) | if-asleep | 40 | valet_on | CAN `UIvaletMode284` | P4 |
| `valet-reset-pin` | admin | T2 | none | if-asleep | 40 | — | — | P4 |
| `pin-to-drive` | security (admin-only verb) | T2 | `on`, `pin` string `^[0-9]{4}$` | if-asleep | 40 | p2d_on | CAN `UI_PINToDriveEnabled` | P4 |
| `pin-to-drive-reset` | security (admin-only verb) | T2 | none (VA#78 only) | if-asleep | 40 | p2d_on | CAN `UI_PINToDriveEnabled` | P4 |
| `sw-update-schedule` | software | T2 | `offset_s` 0..=86400 | if-asleep | 40 | update_state | GVD.SwUpdate | P4 |
| `sw-update-cancel` | software | T1 | none | if-asleep | 40 | update_state | GVD.SwUpdate | P4 |
| `set-vehicle-name` | admin | T1 | `name` 1..=20 Unicode scalar values after NFC, no control (Cc), format (Cf, which includes bidi) or line/paragraph separators, not all whitespace | if-asleep | 40 | — | GVD | P4 |
| `key-add` | admin | T2 | `pub` = base64url (B.1a) of the 65-byte uncompressed SEC1 P-256 point (first byte 0x04, on the curve); `role` ∈ driver,charging_manager,vehicle_monitor (**never owner**); needs a key-card tap in the car | none | 90 | — | VCSEC whitelist info | P4 |
| `key-remove` | admin | T2 | `pub` as above. The Pi refuses its own key and SM's listed owner keys (`precondition`). | none | 40 | — | whitelist info | P4 |
| `key-temporary` | admin (separate car flag, off) | T2 | `pub`, `seconds` 60..=604800 | none | 40 | — | whitelist info | P4 |
| `sched-add` | schedules | T0 | `base_version`; `type` ∈ charge,precond,battery_heat; then that type's fields (S.3) | if-asleep (car items) / none (`battery_heat`, Pi-only) | 75 (wake, fresh read, write and read-back) | — (result `sched`, D.6) | the next `sched` that contains the new item (S.4) | PS |
| `sched-edit` | schedules | T0; **T1** when `enabled` is false | `base_version`; `item` (an id per B.1a, never `wu`); `type` matching the id; that type's **full** field set (S.3) | as `sched-add` | 75 | — (result `sched`) | the next `sched` showing the edit | PS |
| `sched-delete` | schedules | T1 | `base_version`; `item` = a `ch-`, `pc-` or `bh-` id (`lc`, `ld`, `wu` are turned off with an edit, never deleted). The item type (car or Pi-only, for `wake()` and the Park gate) is taken from the id prefix. | as `sched-add` | 75 | — (result `sched`) | the next `sched` without the item | PS |
| `warmup-set` | schedules | T0; **T1** when `on` is false | `base_version`; `on`, `below_dc`, `stop_dc`, `how`, `start`, `end`, `days` (S.3) | none (Pi-only) | 25 | — (result `sched`) | the next `sched` with the new `wu` | PS |
| `warmup-test-start` | comfort | T0 | none (the Pi uses the saved `how`) | if-asleep | 75 | warmup_state | per saved `how`: CAN `UI_batteryPreconditioningRequest` / `UI_hvacReqUserPowerState` / `UI_hvacReqManualDefogState`; then status `warmup.state` | PS |
| `warmup-test-stop` | comfort | T0 | none | if-asleep | 40 | warmup_state | same | PS |
| `ping`, `cancel`, `log-sync` | system | T0 | per D.2 | — | 25 | — | reply | P1 |
| `rotate-key` | system | T2 | `new_pub`, `new_kid` | — | 60 | — | reply | P1 |

Notes on the table:
- The T2 rows are exactly: `unlock`, `remote-start`, `frunk-open`, `trunk-open`, `door-open`, `tonneau` open, `windows-vent`, `sunroof` vent/open, `sentry-off`, `homelink`, `speed-limit-activate`/`-deactivate`, `speed-limit-clear-pin`, `valet-mode`, `valet-reset-pin`, `pin-to-drive`, `pin-to-drive-reset`, `sw-update-schedule`, `key-add`, `key-remove`, `key-temporary`, `rotate-key`.
- `dog`: the UI adds "Cabin temperature alerts depend on the car."
- `windows-vent` is T2 because it opens the cabin.
- `honk` and `flash`: the SM cap is 2 a minute per car (G.3).
- `key-add` and `key-temporary` stay in Phase 4 and behind their own car flags.
- **BLOCK** (never in the registry, hard-coded on the Pi): `erase-user-data` (VA#72), `speed-limit-clear-pin-admin` (VA#79), `pin-to-drive-reset-admin` (VA#89), `key-remove-all` (WL.16), `summon`, `smart-summon`, `come-to-me`; plus any whitelist add with `ROLE_OWNER` or `ROLE_FM` (an args case of `key-add`, refused `bad_args` because `role` never allows them). An envelope naming a BLOCK verb is refused `blocked_verb`; any other name not in the registry (including the reserved L names and the internal rows) is refused `unknown_verb`. On SM every one of them is 400 `unknown_verb`.
- **Tier in the envelope:** SM always sends exactly `tier(verb, args)`. The Pi refuses `tier_too_low` if `tier` is below it, and `bad_args` if it is above it.
- **Not in v1 (Fleet API only):** send destination (navigation share), boombox, calendar sync. A later phase may add them through a Fleet API backend (L). Their names are reserved now.
- **Not built (moves the car):** Summon, Smart Summon, Dumb Summon / "come to me". They are not on the vehicle-command BLE protocol and would defeat the Park gate; they are on the Pi's BLOCK list by name (`summon`, `smart-summon`, `come-to-me`) so a later registry edit can't expose them.
- **System verb args:** `ping` `{}`; `cancel` exactly one of `ids` (1..=32 ULIDs) or `all` (`true`); `log-sync` `from_n` integer ≥ 1; `rotate-key` `new_pub` (`smk1:` text) and `new_kid` (must equal the kid computed from `new_pub`, else `bad_args`). `sw-update-schedule` `offset_s` counts from when the car receives the command.
- **Internal rows (S.3):** `scheduled-charging`, `scheduled-departure`, `charge-schedule-*` and `precondition-schedule-*` are no longer wire verbs. They stay in the registry as the Pi's builders that `sched-add`/`sched-edit`/`sched-delete` run, with their arg rules (which S.3 reuses). SM never sends them; `POST` refuses them (400 `unknown_verb`) and the Pi refuses them in an envelope (`unknown_verb`). One path for every schedule change keeps the version check of S.3 whole.
- **S verbs** (`sched-*`, `warmup-*`) are accepted only on `POST /cars/{car}/schedules/commands` (G.1); `POST …/commands` refuses them with 400 `unknown_verb`, and the schedules route refuses every other verb the same way. They can never be J.10 scheduled commands.
- **TeslaFi features that are not verbs:**
  - Sleep management stays the Pi's keep-awake policy. It is shown read-only on the Controls tab.
  - Scheduled commands are in step J.10.
  - The car's and the Pi's own schedules, and the battery warm-up, are in section S.

### E.4 Groups

| group | verbs | grantable to drivers |
|---|---|---|
| basic | wake | implied by any other grant except `schedules`. For the car it counts as enabled whenever any group other than `schedules` is enabled; it is never listed in `car.groups`. |
| security | lock, auto-secure, sentry-on, sentry-off, guest-mode, pin-to-drive* | yes (pin-to-drive* admin only) |
| access | unlock, remote-start†, frunk/trunk/door/tonneau, windows-vent, sunroof open/vent, homelink | yes, except †, which is admin-only and needs its own car flag |
| charging | charge-port-*, charge-cable-unlatch, charge-start/stop, set-charge-limit, set-charging-amps, nearby-chargers (the schedule rows moved to `schedules`, S.3) | yes |
| comfort | climate-*, defrost, battery-precondition, seats, wheel, keeper, bioweapon, cabin-overheat, cop-temp, windows-close, sunroof close, warmup-test-start, warmup-test-stop (the precondition schedule rows moved to `schedules`) | yes |
| schedules | sched-add, sched-edit, sched-delete, warmup-set; plus the **view** right on the Schedules tab (S.7) | yes, as a level, not a plain group: grant `sched` ∈ none, view, edit (F.2). Viewers may get `view` only. It never implies `basic`/wake. |
| alerts | honk, flash | yes |
| media | media-*, volume | yes |
| software | sw-update-* | no (admin only) |
| admin | keep-accessory, low-power-mode, speed-limit-*, valet-*, set-vehicle-name, key-* | no (admin only) |
| system | ping, cancel, log-sync, rotate-key | never shown to users and **never accepted on `POST …/commands`** (400 `unknown_verb`, for admins too). SM issues them itself: `ping` at pairing, `cancel` per G.5, `log-sync` per H.5, `rotate-key` only from the B.3 route. |

**Admin-only verbs** (a fixed list in the registry, `admin_only_verb(verb)`, never grantable to a driver through `groups` or `allow`): `remote-start`, `pin-to-drive`, `pin-to-drive-reset`, every verb in the `software` and `admin` groups, and every `system` verb.

---

## F. Permissions

### F.1 Roles

The account role is unchanged (`Admin`, `WatchOnly`). Car control adds a **control role per (account, car)**:

| Control role | Who | May do |
|---|---|---|
| **admin** | every account with `Role::Admin` that sees the car | Every verb enabled for the car (F.3). Admin-only groups, remote start (if the car flag is on), the settings, pairing and grants. Not editable per car; an admin is restricted only by the car's own enables. |
| **driver** | a chosen account (Admin or WatchOnly) with a grant | Exactly the granted groups and verbs, intersected with the car's enables, never admin-only groups. T2 only if `t2:true` (and a car-code slot while the car code is on). Sees only their **own** commands in history and events. |
| **viewer** | a chosen account with a viewer grant | Sees the Controls tab: state and reachability. No verbs, so no history (history shows only one's own commands). Sees the Schedules tab only with `sched:"view"` (S.7). |
| (none) | everyone else | The Controls tab is not in the nav. `GET …/control` answers `404 no_such_car`, the same as an unseen car. |

No control role needs two-step sign-in. 2FA matters only when a step asks for the code (F.3).

**Who sees which commands.** Admins see every command on the cars they see. Drivers and viewers see only commands they sent themselves: in history (G.1, H.4), in `command` SSE events, in `pending`, in the Pi log list (H.5) and in the Schedules tab's Recent changes (S.6). Another person's command is never listed to them, not even anonymised; it shows only indirectly, as a `busy` refusal or a changed car state.

**Fleets and admins.** "Sees the car" is the existing account car limit (`SignedIn::sees`, `cars.allows`). An admin limited to fleet A's cars has no control role on fleet B's cars: their Controls tab, `GET …/control`, history, Pi log, SSE events, grant editing, pairing and car settings for a fleet B car all answer `404 no_such_car`. Limits of this boundary, stated on the Car control page:
- Any admin can still change account car limits, including their own (with reconfirm, as today). SM therefore does not separate admins from each other; it separates admins from drivers. When an admin's car set gains a car that has control enabled, SM writes audit `car-control-admin-gained` and sends a notice to every other admin who sees that car.
- For opening verbs (T2) the real boundary is the Pi's car code, **when its switch is on** (B.5): an admin can then open a car only with a car-code slot enrolled on **that car's Pi** (F.3), which only someone with local access to that Pi can create. With the switch off, every admin who sees the car can open it.

### F.2 Stored data

The db setting `car_control` holds one JSON document. Changes go through `settings::CHANGES`:

```json
{"v":1,"enabled":false,
 "steps":{"<account id>":{"password":false,"code":false}},
 "cars":{"c1":{"enabled":false,"groups":[],"verbs_off":[],"remote_start":false,"key_mgmt":false,"key_temporary":false,"schedules":false,
               "auto_off":null,
               "car_code":false,
               "min":{"password":false,"code":false},
               "admin_cc":{"<admin account id>":"cc-1a2b3c4d"},
               "grants":{"<account id>":{"role":"driver","groups":["comfort","charging"],"allow":["lock"],"deny":["honk"],
                                          "sched":"none",
                                          "t2":false,"cc_slot":null,"min":{"password":false,"code":false},
                                          "expires_ms":null,"by":"<admin id>","at_ms":…}}}}}
```

- **Steps (F.3):**
  - `steps[account]` is the user's own choice, for every car: "Ask for my password for risky car commands" (`password`) and "Ask for my 2FA code for risky car commands" (`code`). Only the account itself sets it (`PUT /account/car-control`, G.1). `code` can be turned on only when the account has 2FA set up.
  - `car.min` is the minimum for **everyone** on that car, admins included. `grant.min` is the minimum for that user on that car. Both are set by an admin who sees the car (F.4).
  - `car.car_code` is SM's "Require the car code" for the car (B.5).
  - A user can always add steps on top of the minimums, never remove one an admin set.
- **Schedules (S.7):** the car enables the feature by listing `"schedules"` in `car.groups` (default absent = off). A grant's `sched` ∈ `none` (default), `view`, `edit`. `"schedules"` may never appear in a grant's `groups`, and no `schedules`-group verb (`sched-add`, `sched-edit`, `sched-delete`, `warmup-set`) may appear in `allow`; such a save is refused 400. `warmup-test-start`/`-stop` are `comfort` verbs and may be in `allow` like any comfort verb (S.7). A viewer grant with `sched:"edit"` is refused 400. `deny` may name S verbs (it still wins).
- Not to be confused with `car.schedules` (bool), the J.10 flag for SM-run **scheduled commands**. The group `schedules` is the car's and the Pi's own schedules (S).

- `admin_cc` holds each admin's car-code slot **for that car** (slots are per Pi, so per car). An admin sets only their own entry.
- `role` ∈ `driver`, `viewer`. A grant for an account with `Role::Admin` is ignored (admins get the admin control role), except that it is kept for when the account is later made WatchOnly.
- A `deny` entry always wins over `groups` and `allow`. `allow` may never contain an admin-only verb (E.4) or a system verb; such a save is refused 400.

- `auto_off` ∈ `null`, `"takeover"` (C.2), `"needs_repair"` (B.4).
- Every new key defaults to off or empty. There are no migrations beyond `#[serde(default)]`.
- A grant whose account no longer exists, or that no longer sees the car, is ignored on read and removed on the next save of that car.
- Audit records the removal.

### F.3 Effective permission (one pure function, `control::perm::may`)

```
may(account, car, verb, args) =
     verb is in the registry && group(verb, args) != system
  && global.enabled
  && car.enabled && car.auto_off == null
  && pairing(car) == verified
  && account.sees(car)
  && car_group_on(car, group(verb, args)) && verb not in car.verbs_off
  && (verb != remote-start || car.remote_start) && (verb not in {key-add, key-remove} || car.key_mgmt)
  && (verb != key-temporary || car.key_temporary)
  && ( account.role == Admin
       || ( account.role != Admin
            && g = car.grants[account]; g != null && g.role == driver
            && (g.expires_ms == null || now < g.expires_ms)
            && !admin_only_group(group(verb, args)) && !admin_only_verb(verb)
            && verb not in g.deny
            && ( group(verb, args) == schedules
                   ? g.sched == edit
                   : (group(verb, args) in g.groups || verb in g.allow
                      || (verb == wake && wake not in g.deny
                          && g grants at least one non-wake verb outside `schedules` that is on for the car)) )
            && (tier(verb, args) < 2 || g.t2) ) )

car_group_on(car, basic) = car.groups minus {schedules} is not empty
car_group_on(car, x)     = x in car.groups

steps(account, car, verb, args, pi_car_code) =      // only asked when may() is true; G.2 step 6
  if tier(verb, args) < 2: {}                        // T0/T1: never a step
  g    = (account.role == Admin) ? null : car.grants[account]
  me   = settings.steps[account]                     // absent = both false
  password = me.password || car.min.password || (g != null && g.min.password)
  code     = me.code     || car.min.code     || (g != null && g.min.code)
  car_code = car.car_code || pi_car_code             // pi_car_code = car_code_required of the latest verified status
  slot     = (account.role == Admin) ? car.admin_cc[account] : g.cc_slot
  return {password, code, car_code, slot}

may_view_sched(account, car) =                      // the Schedules tab and GET …/schedules (S.7)
     global.enabled && car.enabled
  && car_group_on(car, schedules)
  && account.sees(car)
  && ( account.role == Admin
       || ( g = car.grants[account]; g != null && g.role in {driver, viewer}
            && g.sched in {view, edit}
            && (g.expires_ms == null || now < g.expires_ms) ) )
```

- `may_view_sched` deliberately ignores `auto_off` and the pairing state: the tab still shows the last mirror (marked as such, S.6) while commands are off. It never grants a verb; every S command still goes through `may()`.
- **Every** POST on `…/schedules/commands`, including the `comfort` verbs `warmup-test-start`/`-stop`, needs `may_view_sched` **and** `may()` (G.2 step 4). So Start/Stop heating needs the car's `schedules` group on and at least the `view` level, besides `comfort`; a driver with `comfort` alone cannot reach it.

- `steps()` is a pure function too; the caller passes `pi_car_code`. Every `true` in it is a check G.2 step 6 makes before anything is sent:
  - `password`: the request carries the account password and it is correct.
  - `code`: the account has 2FA set up (else `403 two_step_needed`: "Your settings ask for a 2FA code, but this account has no authenticator set up"), and the request carries a valid, unused TOTP code (G.4).
  - `car_code`: `slot` is set (else `403 no_car_code_slot`), and the request carries a 6-digit car code, which SM forwards in `cc` for the Pi to check.
  - With all three `false` (the default), a T2 command needs only the confirm dialog.
- The `cc.slot` SM puts in the envelope is the `slot` from `steps()`, never a value from the request body.
- `tier(verb, args)` and `group(verb, args)` come from the registry; `tonneau`, `sunroof` and `climate-keeper` depend on their args (`sunroof close` is comfort/T0, `vent`/`open` access/T2).
- A viewer grant (`g.role == viewer`) never passes `may()` for any verb.
- **Enforcement:** the server checks it on every POST, and again when a schedule fires.
- **Display:** `GET /cars/{car}/control` returns the list of verbs the signed-in account may use, with each tier (empty for a viewer), and the account's T2 steps on that car (`steps:{password, code, car_code}`, with which ones an admin set), so the dialog shows exactly the fields that will be checked. The UI hides the rest. The UI is never trusted.
- **Grant edits** (`PUT /accounts/{id}/car-control`): the acting admin must see every car named in the body and the target account must see it too, else `404 no_such_car` for that car. An admin cannot edit their own `grants` entry (only their own `admin_cc`).
- **Losing sight of a car** (account car limit narrowed, role changed to WatchOnly, account removed, grant expired): counts as a rights reduction under G.5 for that account and car (in-flight commands cancelled, schedules created by that account for that car disabled). Lowering `sched` from `edit` to `view` or `none` is a rights reduction too; it never touches the car's or the Pi's schedules themselves.

### F.4 How admins grant it

- **Settings > Server > Accounts**, account row > **Car control** (new section in `settings-server.js`):
  - One row per car that **both** the target account and the acting admin see: control role (none / viewer / driver). For an Admin account the row instead shows "Admin: every enabled verb" and, on the admin's own row only, their car-code slot for that car.
  - Group checkboxes. Admin-only groups are not shown.
  - "Per-verb exceptions" (expandable): allow or deny per verb.
  - "Schedules": None / View / Edit (S.7). Viewers get None / View only.
  - "May use risky commands (T2: opening the car, sentry off)".
  - "Minimum steps for this person on this car": Password, 2FA code (`grant.min`). The 2FA box warns when the account has no 2FA set up ("They can't run risky commands until they set it up").
  - Car-code slot id (`cc-xxxxxxxx`, format checked; "Create it on the Pi: Car codes"). Needed only while the car code is on for the car.
  - Expires (date, optional).
  - A "Driver basics" button pre-fills comfort, charging, alerts, `lock` and `sentry-on`. Nothing is granted until Save.
- **Password (G.4):** every save asks for at least the password. A save that only removes rights, sets the role to none, or raises a minimum asks for the password only; it applies at once and a removal cancels that account's in-flight commands for the car. A save that adds a right or lowers a minimum asks for the full reconfirm.
- **Settings > Account > Car commands** (every account with a control role, for itself; `GET/PUT /account/car-control`): "Ask for my password for risky car commands" and "Ask for my 2FA code for risky car commands" (offered only when the account has 2FA). Next to each, its B.6 line. A minimum an admin set shows as ticked and locked ("Required by an admin"). Turning a step on asks for the password; turning one off asks for the full reconfirm.
- **Settings > Car control** (new page `settings-car-control.js`, admin only):
  - The global switch.
  - Per car: switch, enabled groups (including "Schedules and battery warm-up", off by default), verbs off, remote start, key management, temporary keys.
  - Per car, risky-command steps: "Minimum for everyone on this car": Password, 2FA code (`car.min`); "Require the car code" (`car.car_code`), with the Pi's own switch shown beside it from the latest status ("On the Pi: on/off, N slots") and the B.5 warning when only SM's is on. Each with its B.6 line.
  - Pairing, keys and rotation.
  - A read-only "Who can do what" matrix (accounts × groups, plus each account's effective T2 steps) per car.
- **Audit codes** (group `cars`, item `car` unless noted). Each stores verb, args (redacted), tier, id, result and the actor account; never a password, code or PIN.
  - `car-control-changed`: switches, groups, flags, `car.min`, `car.car_code`, an admin's own `admin_cc` slot.
  - `car-control-steps-changed`: item `account`; an account changed its own steps (before/after).
  - `car-control-admin-gained`: item `account`; an admin's car set gained a car with control enabled (F.1).
  - `car-schedule-changed` (J.10).
  - `car-control-grant-changed`: item `account`, detail = car + before/after.
  - `car-command-sent`, `car-command-done`, `car-command-failed`, `car-command-refused` (local gate, limit, permission or Pi refusal), `car-command-expired`, `car-command-cancelled`, `car-command-unknown` (deadline + 10 s, no final), `car-command-conflict`.
  - `car-command-step-failed` (a wrong password or 2FA code on a T2 command; never the value).
  - `car-link-paired`, `car-link-removed`, `car-link-takeover`, `car-link-reconnect` (C.2), `car-link-refused`, `car-link-bad-signature`, `car-link-needs-repair`, `car-link-key-rotated`, `car-link-pi-key-replaced`, `car-link-pi-log-gap`.
  - Schedules (S.7): `car-sched-mirror-updated` (a new verified version: `ver`, origin, ids added/changed/removed), `car-sched-edit-conflict` (an S edit refused `changed_on_pi`), `car-sched-version-conflict` (a `sched` with the same `ver` but different items, or a lower `ver`; ignored), `car-sched-sharing-changed` (the Pi turned sharing on or off). S commands themselves use the `car-command-*` codes above.
  - Add them to `audit_codes.rs` and regenerate `ui/shared/audit-codes.json` with `SENTRY_MATE_WRITE_AUDIT_CODES=1`.

---

## G. Server rules

### G.1 Routes

All routes are under `/api/v1`. All are TLS only, go through the policy guard, and are session-cookie only.

| Method & route | Access | Body / answer |
|---|---|---|
| `POST /cars/{car}/commands` | new `CONTROL_WRITES` (Signed; the handler applies F.3) | Body: `{verb, args, confirm?:{password?, code?}, car_code?}` (the step fields, T2 only, F.3). Headers: `Content-Type: application/json` (else 415 `json_only`), `X-Sentry-Mate: 1`, `Idempotency-Key`. Answer: **202** `{id, status:"queued", verb, tier, exec_deadline_ms, replayed}` |
| `GET /cars/{car}/commands?limit=1..100&before=<id>` | Signed + control role ≥ viewer | History. Admins see every command. Drivers and viewers see only their own (F.1); a viewer's list is empty. |
| `GET /cars/{car}/commands/{id}?wait=0..10` | same; a driver or viewer gets `404` for another person's command | One command. `wait` holds the call for at most 10 s until the status changes. |
| `GET /cars/{car}/control` | same | `{role, verbs:[{verb,tier,group}], steps:{password, code, car_code, set_by_admin:[…]}, reachability{…ages}, car_state{…source, age}, pi:{version, allow, clock_synced, car_code_required}, pending:[ids], banners:[…]}`. `verbs` is `[]` for a viewer. `pending` lists only the account's own commands (all for admins). Connection addresses (takeover IPs) appear only for admins. |
| `GET /cars/{car}/control/pi-log?limit=&before_n=` | same | Admins: every Pi log entry plus mismatch flags. Drivers: only the `cmd`/`sched` entries whose `id` is one of their own commands. Viewers: empty. |
| `GET/PUT /account/car-control` | Signed, own account only. PUT: the password to turn a step on; the full reconfirm to turn one off (G.4). | The account's own steps (F.2 `steps`), plus the admin minimums that apply per car (read-only). |
| `GET /cars/{car}/schedules` | Signed + `may_view_sched` (F.3), else `404 no_such_car` | The mirror (S.4): `{level:"view"\|"edit", shared, ver, tz, recv_ms, pi_ms, car_read:{state, ok_ms, as_of_ms}, items:[…], warmup:{settings, status, status_age_ms}, pending:[{id, verb, item, status, ver}], verbs:[{verb,tier}], recent:[…], pi:{online, ble, control_on}}`. `verbs` lists the S verbs `may()` allows: at `view` level only `warmup-test-start`/`-stop`, and only when `comfort` allows them (S.6); otherwise empty. `as_of_ms` is SM-clock time (S.4). `recent` = the last 20 versions from `car_sched_versions`. |
| `POST /cars/{car}/schedules/commands` | `CONTROL_WRITES` (Signed; the handler applies `may_view_sched` (else `404 no_such_car`) and then `may()`, F.3) | Same body, headers, answers and G.2 order as `POST …/commands`, but only S verbs (E.3 note). Answer **202** as above. |
| `GET/PUT /settings/car-control` | Admin. PUT: the G.4 level of the change (password only if it only turns things off or adds protection; full reconfirm otherwise). | global + per-car settings, including `car.min` and `car.car_code` |
| `POST /car-control/off`, `POST /cars/{car}/control/off` | Admin, **password only** (G.4) | the kill switches (G.5) |
| `POST /cars/{car}/control/pairing` | Admin + reconfirm | start (B.2 step 1) |
| `PUT /cars/{car}/control/pairing` | Admin + reconfirm | pin the Pi key (B.2 step 3) |
| `DELETE /cars/{car}/control/pairing` | Admin, **password only** | unpair |
| `POST /car-control/rotate-key` | Admin + reconfirm | B.3. Body adds `car_codes:{"<car slug>":"<6 digits>"}` for each car whose car code is on (B.5). |
| `PUT /accounts/{id}/car-control` | Admin + the G.4 level of the change (F.4) | grants and per-user minimums (F.4) |

Policy changes:
- `policy.rs` gets `CONTROL_WRITES: &[(&str,&str)] = &[("POST","/cars/{car}/commands"), ("POST","/cars/{car}/schedules/commands")]`, mapped to `Access::Signed`. It is **not** added to `WATCH_WRITES`.
- **Token auth:** the command, control and schedules routes refuse any request carrying an `Authorization` header or a `token=` query parameter, with `401 session_only`. This is checked in the guard before the session is read. The routes are kept out of `token_route`.
- **Framing:** `headers()` already sends `X-Frame-Options: DENY` and a CSP that allows nothing on API answers. The UI document's CSP must include `frame-ancestors 'none'`; a test asserts it (K).
- **Events:** the SSE stream gains:
  - `command` `{car, id, verb, status, code, msg, at_ms, confirm:{state, source, at_ms}}`, sent to admins who see the car and to the account that sent the command; never to other drivers or viewers (F.1).
  - `carlink` `{car, online, ble, session, clock_synced, control_on, car_code_required, status_age_ms, takeover_ms}`, on change and at most every 5 s, to admins and every account with a control role on the car. No addresses.
  - `sched` `{car, ver, shared, car_read:{state, as_of_ms}, warmup_status, pending_changed:[ids]}`, on each new verified `sched`, on a warm-up status change (at most every 5 s) and when a pending S command changes state; only to accounts that pass `may_view_sched`. The browser re-reads `GET …/schedules` on a new `ver`.
  - Accounts with no control role on a car receive none of these events for it.

### G.2 Order of checks in `POST …/commands` (first failure answers)

1. Guard: TLS, IP rate, CSRF, `session_only`, session, car visible, JSON content type.
2. Idempotency-Key format. If the key was seen: return the stored 202 (or 409 `idempotency_mismatch`).
3. Verb in the registry and not a system verb, not an internal row, and on the right route (S verbs only on `…/schedules/commands`, everything else only on `…/commands`) (400 `unknown_verb`), args valid (400 `bad_args` with the field name). For S verbs that carry `base_version`, it must be ≤ the mirror's `ver` (400 `bad_args`, field `base_version`); when SM has no mirror this comparison is skipped and step 7 answers. `confirm` and `car_code` are accepted only for tier 2 and refused (400 `bad_args`) otherwise; the body can never name a slot.
4. On `…/schedules/commands` only: `may_view_sched` (else `404 no_such_car`, F.3). Then, on both routes, `may()` (403 `not_allowed`, with a reason: `control_off` | `car_off` | `unpaired` | `group_not_granted` | `admin_only` | `t2_not_granted` | `expired_grant`).
5. Rate limits (429 `rate_limited`, `retry_after_s`).
6. **Steps, T2 only** (T0 and T1 skip this step; they never need more than being signed in with the permission). Compute `steps()` (F.3) with the latest verified status's `car_code_required`. Then, in this order:
   - the T2 lock (G.4): `403 t2_locked`;
   - `code` on and the account has no 2FA: `403 two_step_needed`; `car_code` on and no slot: `403 no_car_code_slot`;
   - any step that is on but missing from the body: `403 step_needed` with `needs:["password","code","car_code"]` (the ones on). Nothing is checked or counted; the UI shows the fields and resends with a new Idempotency-Key;
   - `password` on: the account password is checked (in `app.blocking`); `code` on: `code` must be 6 digits (recovery codes refused) and a valid, unused TOTP step; `car_code` on: `car_code` must be a JSON string matching `^[0-9]{6}$` (ASCII digits only; else 400 `bad_args`; SM cannot check it, the Pi does). A wrong password or code gives `403 step_failed` (which step is not said), audit `car-command-step-failed`, and a count against G.4.
   - Step fields for steps that are off are ignored and never stored or forwarded.
7. Early gates (409):
   - `pi_offline`: no verified status for 75 s, or no subscribed carlink client.
   - `pi_control_off`: the Pi status says `control_on:false`.
   - `ble_down`: status `ble` is not `connected`; `wake` and the Pi-only cases (E.1) are allowed through.
   - `clock_skew`, `server_clock`.
   - `not_in_park`: E.2 SM rule (not for Pi-only cases).
   - S verbs only: `sched_sharing_off` when SM holds no mirror for the car (never received, or cleared per S.4 and not rebuilt yet) or the mirror says `shared:false` (S.2); `changed_on_pi` when the mirror already shows the target item changed or gone after `base_version` (S.3 rule), body `{current_ver}`. (A `base_version` above the mirror's `ver` is already 400 `bad_args` at step 3.) The Pi still makes the authoritative check (S.3).
   - `busy`: a command of the same group is in flight for this car, or any T2 command is. Pi-only edits are never `busy` on SM and never count as in flight for this check; the Pi queues them (E.2).
   - `pending_unknown`: the same verb is in the `unknown` state within the last 2 min (H.2).
8. Sign, `seq`, store, publish (D.3). Answer 202.

### G.3 Rate limits

They are token buckets in memory, keyed as shown. They are checked at G.2 step 5, and a token is taken only by a POST answered 202 (a refusal at steps 6 to 7 takes none).

| Key | Limit |
|---|---|
| per car, all verbs | 6 / min |
| per car, `wake` | 1 / min |
| per car, `honk` + `flash` | 2 / min |
| per car, T2 | 3 / 10 min |
| per actor, all cars | 10 / min |
| per actor, T2 | 5 / h |
| scheduler, per car | 12 / h |
| per car, S edits (`sched-*`, `warmup-set`) | 20 / h |
| per car, `warmup-test-start` | 4 / h |

The Pi has its own caps (I.4).

### G.4 Step checks and settings reconfirm

**Car commands** never ask for reconfirm. Their only extra checks are the T2 steps (F.3, G.2 step 6), all off by default:
- When the 2FA code is asked for, TOTP steps are single-use (`accounts::totp` already refuses a reused step), so two T2 commands in one 30 s step need two different codes (an automatic retry with the same Idempotency-Key gets the stored 202 at G.2 step 2 and checks nothing). Recovery codes are not accepted for car commands.
- Failures (wrong password or wrong 2FA code):
  - The existing `accounts::throttle` per address and per account applies.
  - In addition, 5 failed T2 step checks for one account within 1 h block T2 commands for that account for 1 h (`403 t2_locked`), with audit and an admin notice.
- Car-code failures are counted and locked out on the Pi (B.5), not here.

**Account and security settings** always need the account password, never just a session. Two levels:
- **Reconfirm** (the existing `accounts.confirm`): the account password, plus a 2FA code when the account has 2FA set up. Used for anything that adds a right, turns something on or lowers protection: turning car control on (global, car, group, flag, `auto_off` reset), adding a grant or a right in one, lowering a minimum (`car.min`, `grant.min`), turning off `car.car_code`, turning off one's own step, pairing and replacing keys (B.2, B.3), rotating keys and broker passwords.
- **Password only:** used for anything that only takes away rights or adds protection: the kill switches and every other off (G.5), unpair (B.7), removing rights or a grant, raising a minimum, turning on `car.car_code`, turning on one's own step. Never a 2FA code, so an emergency off is one field.
- Failures count against `accounts::throttle` like any reconfirm.

### G.5 Kill switches

- **Off** (global, per car, a grant removed or reduced, or an account losing sight of the car per F.3):
  - An admin's off asks for the password only (G.4) and takes effect at once. Automatic offs (losing sight of the car, an expired grant, `auto_off`) need nothing.
  - Every in-flight command of the scope is marked `cancelled` on SM. A late `done` from the Pi is still stored and shown ("Ran after cancel").
  - SM publishes a signed `cancel {all:true}` (or `{ids}`) when the Pi is online. Turning the global switch off cancels every car.
  - Audit `car-control-changed`.
- **On:** needs reconfirm (G.4).
- `auto_off` (from C.2 takeovers or a B.4 restore) counts as off until an admin turns it back on.
- **Schedules off on SM** (the car's `schedules` group removed, or the car or global switch off): S commands are cancelled like any other; SM **deletes its stored mirror** and stops storing `sched` messages for that car (they are verified and only advance the high-water marks, S.4). Nothing is sent to change the car's or the Pi's schedules: off on SM never deletes a real schedule. Turning it back on (reconfirm) rebuilds the mirror from the broker's retained `…/sched` (C.3) or the Pi's next publish.
- **Pi local switch "Accept commands from Sentry Mate" off:**
  - Stops the current action before its next BLE send and empties the queue.
  - Publishes status `control_on:false`.
  - No code is needed to turn it off and no Sentry Mate password is involved; the Pi's local UI login is enough.

### G.6 Ingest of Pi messages

- Accept only messages from the car's carlink login id, on its own topics.
- Size check, then outer parse, then `t` matches the topic it arrived on (`res` on `…/res`, `status` on `…/status`, `log` on `…/log`, `sched` on `…/sched`, `will` on `…/will`; else dropped), then `kid == pinned pi_kid`, then signature, then inner parse, then `car` matches the topic's slug and the pairing, and `vin_h` matches where the payload has it (status, sched), and `pi_kid` (status, sched) equals the pinned `pi_kid`, and `sm_kid` (status) is a kid SM holds, then schema.
- Then sanitise `msg`, apply the state-key whitelist, then store and emit.
- `sched`: after the checks above, the S.2 schema (every item validated with the S.3 field rules; an invalid item drops the **whole** message, never part of it), item `name` sanitised like `msg` (≤ 32 chars), then the S.4 `n`/`ver` rules.
- A failed signature from the right login gives audit `car-link-bad-signature` (at most 1 per 10 min per car) and a red Controls banner. The message is never processed.

---

## H. Controls tab

### H.1 Placement and wiring

- New page id `controls`, `car:'required'`, in the car group.
- Shown in the nav only for accounts with a control role on the selected car.
- Wiring: `core/pages.js`, `shared/state.js` and `ui/shared/state.js`, `CAR_PAGES`, and `docs/parity/coverage-matrix.json`.
- Nothing on Overview.
- Schedules (charge, precondition, legacy, battery heat) and the battery warm-up are **not** on the Controls tab; they have their own Schedules tab (S.6). The Climate section links to it ("Schedules and battery warm-up ›") when the account passes `may_view_sched`.

### H.2 Layout and states

**Header (reachability):** each chip shows its source and age, taken from the latest **verified** status by SM's receive time.

| Chip | Shows | Rule |
|---|---|---|
| Pi | `Online · 12 s` / `Offline · last heard 3 h ago` | fresh ≤ 75 s |
| Bluetooth | `Connected (−58 dBm)` / `Connecting` / `No key` / `Adapter off` | from status |
| Car | `Asleep` / `Awake` / `Parked` / `In D` (gear with "Pi, Bluetooth, 42 s ago" or "Live CAN, 2 s ago") | the freshest source |
| Clock | only when there is a problem: `Pi clock not synced` / `Pi clock off by 8 s` | D.4 |
| Control | `On` / `Off on this server` / `Off on the Pi` / `Off: link replaced (takeover)` / `Re-pair needed` | settings + status |

**Banners, in priority order** (each disables the buttons named):
- **Unpaired or needs re-pair:** all buttons. "Pair the Sentry USB in this car: Settings › Car control."
- **Control off** (server or Pi): all buttons. It names which side. Admins get a link.
- **Pi offline:** all buttons. "The Sentry USB in the car is offline (last heard N ago). It needs power from the car and internet (phone hotspot or LTE)."
- **BLE not connected:** all except Wake. "The Pi has no Bluetooth link to the car right now."
- **Not in Park** (fresh CAN or Pi gear not P): all except Wake. "The car is in D. Controls work only in Park."
- **Clock problem:** all. "The Pi's clock isn't synced; commands are refused until it is."
- **Takeover seen in the last 24 h:** amber, buttons still enabled. "The Pi's link was replaced by another connection at 14:02. If this wasn't the Pi restarting, unpair and re-pair." Admins also see the address ("from <ip>"); drivers and viewers never do. Pi reconnects (C.2) never raise it.
- **Bad signature seen:** red, all buttons disabled until an admin presses Acknowledge.

**Sections:** Security (Lock, Sentry), Access (opening verbs; Unlock sits at the far side of the section, **not** next to Lock, with a red outline), Climate, Seats & wheel, Charging, Alerts, Media, Software, Admin. Only the verbs the viewer may use are shown. Groups the car has off are omitted.

**Current values:**
- Each value shows its source and age: "Live CAN, 2 s", "Pi, Bluetooth, 40 s", "Tesla API, 12 min".
- Only CAN values are ever labeled "Live".
- Lock and closures come from BCS in the status.

**Button state machine** (per command id; `sent_ms` = when the 202 arrived):

| State | Shown | Entered when |
|---|---|---|
| Idle | normal button | — |
| Sending | spinner; other buttons of the same group disabled | POST in flight |
| Queued | "Sent to the Pi…" | 202 |
| No answer | amber "The Pi didn't answer (link may have been replaced)" | no `accepted` and no final within 3 s |
| Accepted | "Pi is working… (waking the car)" if the verb wakes and BCS said asleep, else "Sending to the car…" | `accepted` |
| Done | tick, "Car accepted" | final `done/ok` |
| Already | grey "No change: already locked" | `done/already`, or the CAN baseline (H.3) showed the target before `sent_ms` and the Pi `before` agrees |
| Confirmed | green "Confirmed by Live CAN: locked" | H.3 |
| Reported by Pi | green-grey "Reported by Pi (Bluetooth): locked" | the `after` state matches and there is no CAN confirmation |
| Unconfirmed | amber "Car accepted; no Live CAN frame shows it yet" | `done` and no CAN confirmation within 20 s (verbs with a CAN signal only) |
| Failed | red message plus a reason (the list below) | final `refused/failed/expired` |
| Unknown | amber "No answer by the deadline. It may still have happened. Check the car's state." Repeating the same verb is blocked until a late result or a fresh status arrives, or for 2 min. | deadline + 10 s, no final |
| Cancelled | grey "Cancelled (control turned off)" | G.5 |

**Failure reasons** (from the result code): refused by the car ("The car said: <msg>"), not in Park, gear unknown, Pi offline, no Bluetooth link, wake failed, timed out on the Pi, deadline passed, password or code wrong, risky commands locked for 1 h, 2FA needed but not set up, car code needed (the Pi's switch was just turned on: the dialog reopens with the car-code field), car code wrong, car code locked for 15 min, no car-code slot, Pi limit reached, busy, Pi control off, Pi clock not synced, not allowed.

**Dialogs** (`<car name>` is the car's display name in Sentry Mate; `<action>` the verb's label):
- **T0:** none; one click sends.
- **T1:** a confirm that names the car and the action, and its effect. For example: "Close the charge port on *<car name>*? If someone is plugging in, it closes on the connector."
- **T2:** a confirm with `danger:true` styling that names the car and the action in the title ("Unlock *<car name>*?"). By default it has no fields: one more click sends. It adds a field only for each step that is on for this account and car (`GET …/control` `steps`): Password, 2FA code, Car code. A step required by an admin is labelled "Required by an admin".
  - Unlock adds: "The Pi locks the car again if no door opens within 60 s."
  - `frunk-open` adds: "The frunk can't be closed remotely."
  - `sentry-off` adds: "Sentry stays off until you turn it on, or the car next leaves Park."

**Footer:** the B.7 kill-switch text, and a "Risky commands on this car need: confirm only / + password / + 2FA code / + car code" line with the matching B.6 risk line for each step that is off and a link to Settings › Account › Car commands (and, for admins, the car's Car control page).

### H.3 Confirmation engine (SM, `control::confirm`)

- When the command is stored, SM records the **baseline**: the last value and receive time of the verb's CAN signal, if any.
- **Confirmed** needs a CAN frame **received after `sent_ms`** whose decoded value equals the target. The CAN Bridge login is a different device from the Pi, so this is independent evidence.
  - A cached `now` value does not count.
  - A frame received before `sent_ms` does not count.
- **Already:** the baseline is ≤ 10 s old and equals the target, **and** the Pi's `before` equals the target. Shown as "No change: already …".
- Without a CAN signal, or with no CAN Bridge on the car, the best possible state is **Reported by Pi**. It is never labeled confirmed.
- The watch window is 20 s after `done`. Results are emitted as a `command` SSE event with `confirm`.
- **S edits** (`sched-*`, `warmup-set`) have no CAN signal. Their best state is **In the Pi's list**: a verified `sched` with `ver` ≥ the result's `sched.ver` that shows the change (S.4). It is labeled "In the Pi's list (v415)" for Pi items and "In the car (read by the Pi, v415)" for car items, never "Confirmed".
- `warmup-test-start`/`-stop` use the CAN signal of the saved `how` like any verb, then the status `warmup.state`.

### H.4 Recent commands (server history)

- Admins see every command, with the actor's name. Drivers see only their own; viewers have none (F.1).
- Each row: time, verb, args (redacted), actor (admins only), status and code, `took_ms`, confirmation, and a source badge.
- Rows from the scheduler show "Schedule: <name>".
- S commands appear here too, with the item's name or id (for example "Schedules: edit 'Home' (charge)").

### H.5 The Pi's own log

- A second list, "On the Pi", from `…/control/pi-log`. It is matched to server rows by `id`. Admins see the whole log; drivers see only the Pi entries of their own commands (G.1); viewers do not see the list.
- **Flags** (admins only):
  - "Not in the Pi's log": a server row ≥ 60 s old with no Pi entry while the Pi was online.
  - "Not in Sentry Mate's history": a Pi entry with no server row. This would be a forged or erased command; it raises an admin notice.
  - "Pi log gap / chain break".
- SM sends `log-sync {from_n}` on connect when it is behind.

---

## S. Schedules and battery warm-up sync

Goal: a dedicated Schedules tab that controls the car's schedules, kept in two-way sync with the Sentry USB Pi, with the Pi's winter battery warm-up fully part of it. What is set on Sentry Mate exists on the Pi side; what is changed or deleted on the Pi (its Schedules page), in the car or in the Tesla app shows up on Sentry Mate, and a deletion disappears.

### S.1 Source of truth

| Item | Stored by | Source of truth | Item type (S.2) | How the Pi reads it | How it is changed |
|---|---|---|---|---|---|
| Charge schedules (VA#97/98) | the car | **the car** | `charge` | `read_schedules` / GVD 10 | car screen, Tesla app, Pi page, SM (`sched-*`) |
| Precondition schedules (VA#99/100) | the car | **the car** | `precond` | `read_schedules` / GVD 11 | same |
| Legacy scheduled charging (VA#41) | the car | **the car** | `legacy_charge` (id `lc`) | GVD.Charge | same (edit only) |
| Legacy scheduled departure (VA#42) | the car | **the car** | `legacy_departure` (id `ld`) | GVD.Charge | same (edit only) |
| Battery warm-up ("Warm the battery") | the Pi | **the Pi** | `warmup` (id `wu`, exactly one) | its own store | Pi page, SM (`warmup-set`) |
| Battery-heat schedules (the Pi branch's new type) | the Pi | **the Pi** | `battery_heat` | its own store | Pi page, SM (`sched-*`) |

- **Sentry Mate holds a mirror only.** It never stores a schedule of its own, never invents one, and never pushes a stored copy back to the car or the Pi. Every SM change is a signed command (S.3) that the Pi applies to the true store; the mirror changes only when the Pi's next signed `sched` message (S.2) shows it.
- **The Pi is the only writer of the mirror.** It merges what it reads from the car with its own store and signs the result. For car items its copy is "the car as of the last read" (`car_read`); the car stays the truth.
- The legacy items are present only when the car reports them (firmware that still has VA#41/42).
- Not in S: SM's own J.10 scheduled commands. They are SM timers that send verbs; they are not stored in the car or the Pi and are not mirrored.

### S.2 The Pi's schedule state message (`t:"sched"`)

Published by the Pi on `sentrymate-cmd/<car>/sched`, QoS 1, **retain 1** (C.1), signed per D.1/D.9.

```json
{"v":1,"car":"c1","vin_h":"…","pi_kid":"…","n":231,"ver":412,"pi_ms":1765390000000,
 "origin":"car","at_ms":1765389990000,"shared":true,"tz":"<IANA zone>",
 "car_read":{"state":"asleep","ok_ms":1765386400000},
 "items":[
  {"id":"ch-1765300000","type":"charge","ver":410,"origin":"car","at_ms":…,
   "name":"Home","days":62,"start":120,"end":360,"one_time":false,"enabled":true,"lat":…,"lon":…},
  {"id":"pc-1765300500","type":"precond","ver":398,"origin":"sm","at_ms":…,
   "days":62,"precondition_time":450,"one_time":false,"enabled":true,"lat":…,"lon":…},
  {"id":"ld","type":"legacy_departure","ver":12,"origin":"car","at_ms":…,
   "enabled":false,"minutes":420,"precond":"off","off_peak":"off","off_peak_end":360},
  {"id":"bh-1a2b3c4d","type":"battery_heat","ver":405,"origin":"pi","at_ms":…,
   "days":127,"start":300,"end":360,"how":"battery","enabled":true},
  {"id":"wu","type":"warmup","ver":412,"origin":"pi","at_ms":…,
   "on":true,"below_dc":-50,"stop_dc":50,"how":"battery","start":240,"end":420,"days":127}
 ]}
```

| Field | Rule |
|---|---|
| `n` | Integer ≥ 1, **strictly increasing per publish**, persisted on the Pi across restarts and connections. Reset only by pairing. |
| `ver` | Integer ≥ 1, the **list version**. +1 every time the content of `items` changes, from any origin, and also when `shared` or `tz` changes (below). Never decreases; persisted; set to 1 at every pairing, first or repeat (I.9), and never reset otherwise. Re-publishing the same content keeps `ver` (and takes a new `n`). Invariant: every item's `ver` ≤ the list `ver`, and two messages with the same `ver` carry the same `shared`, `tz` and `items`. |
| `origin`, `at_ms` | The origin and Pi time of the change that produced `ver`. |
| `origin` values | `pi`: the Pi's Schedules page or the Pi's own automation. `car`: found by a re-read of the car (the car screen, the Tesla app or another key; a read can't tell them apart). `app`: reserved for when the Pi can attribute a change to the Tesla app; today's Pi sends `car`, and SM shows both as "In the car or Tesla app" unless `app`. `sm`: applied by an S command from SM. |
| `shared` | `false` when the Pi's `schedules` group is off (I.7, I.9). Then `items` is `[]` and `car_read` is absent. Turning sharing off or on is a change: `ver` + 1 with `origin:"pi"` (so the `shared:false` message never repeats a `ver` that had items, and the list that returns on "on" is newer than it). The Pi publishes the `shared:false` message (retained) when sharing is turned off, so SM drops its mirror; while sharing is off it keeps reading and storing as usual but publishes only the `shared:false` heartbeat. Status `warmup` is also absent. |
| `tz` | The Pi's zone for Pi items (B.1a). A change of the Pi's zone is a change: `ver` + 1, and every Pi item (`wu`, `bh-`) gets that `ver` with `origin:"pi"`, so an edit opened under the old zone conflicts (S.3) instead of being saved at a shifted time. |
| `car_read.state` | `ok` (the last attempt read every car list), `asleep` (not read: the car is asleep and the Pi does not wake it to read), `no_ble`, `failed`, `never`. |
| `car_read.ok_ms` | Pi time when every car list was last read completely. Absent when `never`. Car items are "the car as of `ok_ms`". |
| `items[]` | At most 64, in this order: `charge`, `precond`, `legacy_charge`, `legacy_departure`, `battery_heat`, `warmup`, each type by id ascending (car ids numerically). Each has a stable `id` (B.1a), `type`, its own `ver` (the list version at which **this item** last changed), `origin`, `at_ms`, and the type's fields (S.3 rules; optional fields omitted when unset). Ids never change while the item exists; a car item's id is the car's own schedule id (B.1a). `bh-` ids sort by byte order. At most 16 `battery_heat` items; `wu` is always present while `shared` is true (with the Pi's defaults, `on:false`, until it is set). If the car reports more charge and precondition schedules than fit, the Pi includes the first ones in the order above up to 64 items and sets `car_read.truncated:true`; SM shows "The car has more schedules than Sentry Mate can show". |
| `car_read.unaddressable`, `car_read.truncated` | Optional (B.1a, above). |

**Car field values** in `items` are the car's values as read, normalised once by the Pi: `lat`/`lon` = the car's float degrees × 10^6 rounded half away from zero; times and `days` as integers; `name` NFC, cut to 32 scalar values. The Pi compares a read-back or a re-read with its stored copy using these normalised values, with `lat`/`lon` equal when within 20 micro-degrees (the car keeps them as 32-bit floats); within that tolerance the stored value is kept, so a re-read never makes a new `ver` from float noise.

**When the Pi publishes** (coalesced to at most 1 per 2 s; the latest state always goes out; the publish that S.3 requires before an S command's final result is sent at once, not held by the coalescing):
- on every connection, right after its first status;
- on every new `ver` (any origin);
- after every re-read of the car, even with no change (same `ver`, new `n`, fresh `car_read`);
- when sharing is turned on or off;
- every 15 min as a heartbeat (same `ver`, new `n`), so a lost message heals.

**Re-reading the car's schedules** (`read_schedules` / GVD 10/11 and GVD.Charge for `lc`/`ld`):
- every **10 min** while the car is awake and the BLE session is up;
- within 30 s after the car wakes (BCS asleep → awake). The Tesla app wakes the car to change a schedule, so app changes reach SM soon after;
- right before and right after every car write (S.3);
- **never wakes the car just to read.** While it is asleep, `car_read.state` is `asleep`, car items stay as last read, and SM shows "Car copy as of <time>".
- A read compares each car item by id and every field. New, changed and missing items make one new `ver` with `origin:"car"`; a missing item is removed from `items` (the deletion propagates). Only items that changed get the new item `ver`/`origin`/`at_ms`.

### S.3 Sentry Mate edits (signed commands)

Every change from SM is one of these verbs (E.3), sent through `POST /cars/{car}/schedules/commands` and the normal G.2 path and envelope (D.2). There is no other write path.

**Common args:**
- `base_version`: integer 0..=2^53−1, the mirror `ver` the user's edit was based on (the `ver` the browser got from `GET …/schedules`).
- `item`: an id per B.1a.
- `type` ∈ `charge`, `precond`, `legacy_charge`, `legacy_departure`, `battery_heat` (`sched-add` only `charge`, `precond`, `battery_heat`).

**Fields per type** (the full set is required on `sched-add` and `sched-edit`; an edit replaces the item's fields wholesale, never a patch).

**`battery_heat` and `warmup`: the Pi branch wins.** These two types are the Pi's own data. The rows below are this spec's v1 reading of the Pi branch. Where the Pi branch's `battery_heat` type or warm-up settings use other fields, names or ranges, the Pi branch is right: the Pi team records the difference in `docs/car-control-questions.md`, and this table, E.3, the B.1a temperature rules and the vectors are changed to match (a version bump) before either side ships J.11 or I.9. SM never sends a field the Pi branch does not have.

| type | fields (validation) |
|---|---|
| `charge` | `name` optional, 1..=32 Unicode scalar values after NFC with the `set-vehicle-name` character rules; `days` 1..=127; `start`, `end` 0..=1439, each optional but at least one present, and not equal when both are; `one_time` bool; `enabled` bool; `lat`, `lon` integer micro-degrees (as `charge-schedule-add`) |
| `precond` | `name` optional (as above); `days` 1..=127; `precondition_time` 0..=1439; `one_time`; `enabled`; `lat`, `lon` |
| `legacy_charge` | `enabled`; `minutes` 0..=1439 (as `scheduled-charging`) |
| `legacy_departure` | `enabled`; `minutes`; `precond`; `off_peak`; `off_peak_end` (as `scheduled-departure`) |
| `battery_heat` | `name` optional; `days` 1..=127; `start`, `end` 0..=1439, both required, not equal (`end < start` crosses midnight); `how` ∈ `battery`, `climate`, `defrost`; `enabled` |
| `warmup` (`warmup-set` only) | `on` bool; `below_dc` −300..=100 (heat below −30.0..10.0 °C); `stop_dc` −200..=250 (stop at −20.0..25.0 °C) and `stop_dc ≥ below_dc + 10`; `how` ∈ `battery` ("Manual battery preconditioning"), `climate` ("Climate"), `defrost` ("Max defrost"); `start`, `end` 0..=1439, not equal (`end < start` crosses midnight); `days` 1..=127 |

**Verbs:**
- `sched-add {base_version, type, …fields}`: a new item. For car items the Pi chooses the car schedule id by the B.1a rule (Unix seconds, unique against the fresh read) **before** the write, so the id is known even if the read-back fails; for `battery_heat` the Pi makes a random `bh-<8 hex>` not already in use. The new id comes back in `sched.item`. An add that would exceed 16 `battery_heat` items, or 64 items in all, is `refused`/`precondition` ("Too many schedules"); the car's own limit shows as `car_refused`.
- `sched-edit {base_version, item, type, …fields}`: `type` must match the id (`ch-`→`charge`, `pc-`→`precond`, `lc`, `ld`, `bh-`→`battery_heat`), else `bad_args`. `wu` is refused (`bad_args`; use `warmup-set`). A car item is written back under the same id (B.1a).
- `sched-delete {base_version, item}`: `ch-`, `pc-`, `bh-` only.
- `warmup-set {base_version, on, below_dc, stop_dc, how, start, end, days}`: the whole warm-up setting.
- `warmup-test-start {}`: the Pi page's "Test now, Start heating". It heats now with the saved `how`, whatever the window and temperature, and ends by itself at `stop_dc`, after 30 min, or when the car leaves P (then the Pi stops managing heat and leaves the car as it is), whichever comes first. `done/already` if heating already runs.
- `warmup-test-stop {}`: "Stop heating". It ends the heating the warm-up is doing now (test or automatic) by sending the off for the method in use. Automatic heating may start again at its next trigger under the Pi's own rules, as with the Pi page's Stop. `done/already` if nothing is heating.

**Optimistic concurrency (on the Pi, authoritative; SM pre-checks per G.2):**
- An edit or delete **conflicts** when the target item's `ver` is greater than `base_version`, or the item no longer exists. `warmup-set` conflicts when the `wu` item's `ver` is greater than `base_version`. An add never conflicts on version.
- A conflict is a signed result `refused`/`changed_on_pi` with `sched:{ver:<current ver>, item}`. Nothing is written. SM writes audit `car-sched-edit-conflict`.
- `base_version` greater than the Pi's current `ver`: `refused`/`bad_args`.
- Unrelated changes do not conflict: editing item A succeeds even if item B changed after `base_version`.

**Order on the Pi** (after I.3 and `accepted`):
1. **Pi items** (`battery_heat`, `warmup`; Pi-only, no BLE, no Park gate, accepted in any gear, while driving included, E.2): queued on the schedule-store queue, then, in order: take the schedule-store lock, check the conflict rule, apply, `ver` + 1 with `origin:"sm"`, fsync, append the log entries (`kind:"sched"` for the new `ver`, then the command's `kind:"cmd"`), publish `sched`, then the final `done` with `sched:{ver, item}` and that `cmd` entry's `log_n` (D.6). Every new `ver` from any origin gets its `sched` log entry before its `sched` message is published. The Pi page's own edits take the same lock, so the two never interleave.
2. **Car items:** wake per `wake(verb, args)` → Park gate (E.2) → a **fresh read** of that item's list, started after `accepted`. A fresh read that fails ends the command `failed` (`ble_error`, `timeout` or `no_session`) with nothing written; the Pi never writes a car list it has not just read. If the read differs from the Pi's copy, the Pi first records that as a new `ver` (`origin:"car"`) and publishes `sched`. Then the conflict rule, under the schedule-store lock, which is held until the read-back is recorded. Then the builder (the internal E.3 row: `charge-schedule-add`/`precondition-schedule-add` with the item's id for add and edit, `…-remove` for delete, `scheduled-charging`/`scheduled-departure` for `lc`/`ld`) with `send_checked`, then a read-back of the list.
   - The read-back shows the change (compared with the S.2 normalisation and tolerance): `ver` + 1 (`origin:"sm"`; the stored item takes the values **read back**, not the values sent), publish `sched`, final `done` with `sched:{ver, item}`.
   - The read-back shows something else: final `refused`/`car_refused`, `msg` "The car did not keep the change"; any difference read is published as a new `ver` with `origin:"car"`.
   - The read-back fails: final `done`, code `ok`, with `sched:{ver:<the ver before the write>, item, read_back:false}` and `msg` "Sent; not read back yet". Nothing is recorded yet; the Pi keeps the unconfirmed write (persisted) and retries the read on its next chance (S.2). If that read shows exactly the write, it is recorded with `origin:"sm"`; anything else it finds is recorded with `origin:"car"`. The unconfirmed write is dropped after that read or after 30 min. SM keeps the edit pending (S.4).
   - The read-back is not a send and changes nothing, so it may run past `exec_deadline_ms`, but it must finish within 15 s after the write; otherwise it counts as failed.
3. The `sched` publish always goes out **before** the final result, so SM normally sees the new list before (or with) the `done`.
4. **No echo.** A `sched` message is only ever a report. Neither side turns a received or re-read list into a write: SM never sends an S command it was not asked to send by a user action (no automatic retry, no "re-apply" of a pending edit, no reconcile after a conflict), and the Pi never writes the car because of what it read. An S command's own effect therefore produces exactly one new `ver` (plus any `origin:"car"` versions that a read finds), and nothing comes back.

### S.4 Mirror rules on Sentry Mate (`control::sched`)

- **High-water marks.** Per car SM keeps `last_n` and `last_ver` (in `car_sched_mirror`, separately from the mirror itself). They are reset to 0 only at pairing, unpair and `needs_repair`, together with the mirror. Turning schedules off on SM (G.5) deletes the mirror but **keeps** them, and while off SM still verifies each `sched` and advances them by the rules below without storing items.
- **Accepting a `sched`** (after G.6):
  - **With a mirror stored:** `n` must be greater than `last_n` (else silent drop: an old retained copy or a duplicate). Then:
    - `ver` > `last_ver`: accept.
    - `ver` = `last_ver`: accept only if `shared`, `tz` and `items` are equal field for field (only `n`, `pi_ms`, `at_ms`, `car_read` may differ); otherwise ignore it and write `car-sched-version-conflict` with an admin notice.
    - `ver` < `last_ver`: ignore and write `car-sched-version-conflict`.
  - **With no mirror stored** (never received, or deleted by off): accept when `n ≥ last_n` and `ver ≥ last_ver` (equal is allowed here, so the broker's retained copy that SM already counted while off can rebuild the mirror); otherwise ignore as above.
  - An accepted message sets `last_n` and `last_ver` to its own values.
- **Replace wholesale.** An accepted message replaces the whole mirror. Nothing is merged; an item missing from the new list is gone from the mirror and from the tab at once (a deletion on the Pi, in the car or in the Tesla app vanishes).
- **Stored:** the latest raw signed bytes and the parsed mirror in `car_sched_mirror` (one row per car), plus `car_sched_versions` (the last 100 versions per car: `ver`, origin, `at_ms`, ids added/changed/removed) for the tab's "Recent changes" and the `car-sched-mirror-updated` audit. On start SM re-verifies the stored bytes with the pinned Pi key; a failure clears the mirror.
- **Cleared** at pairing (B.2), unpair (B.7), `needs_repair` (B.4) (mirror and high-water marks), and when schedules are turned off on SM (G.5) (mirror only). A `shared:false` message replaces the mirror with an empty one marked "Sharing off on the Pi".
- **Times on SM's clock:** list `recv_ms`; car copy `as_of_ms = recv_ms − (pi_ms − car_read.ok_ms)`.
- **Stale states** (shown, never hidden):
  - the Pi is not fresh (D.7, 75 s): the whole list is "As of <recv time> (Pi offline)";
  - `car_read.state` ≠ `ok`, or `as_of_ms` older than 30 min: car items are "Car copy as of <time>" with the reason (car asleep / no Bluetooth / read failed);
  - a fresh status has `sched_ver` greater than the mirror's `ver` twice in a row: "Updating…" until the next `sched` (at most the 15 min heartbeat).
- **Pending edits** (one per accepted S command, kept in the command row, never in the mirror):
  - shown as a separate, clearly marked row or overlay ("Saving…", then "Saved on the Pi, waiting for the updated list"); the real list underneath is unchanged;
  - final `refused`/`failed`/`expired`/`cancelled`: the pending entry ends with the H.2 failure text (`changed_on_pi` has its own text, S.6);
  - final `done` with `sched.ver` = V and no `read_back`: it stays pending until an accepted mirror with `ver` ≥ V. If that mirror shows the edit (add: the id is present; edit: the item's fields equal the edit, with `lat`/`lon` within 20 micro-degrees (S.2); delete: the id is absent; `warmup-set`: `wu` equals the settings sent), the entry clears with a short "Saved" tick. If it does not, the entry clears with "Changed again on the Pi or in the car after your edit".
  - `done` with `sched.read_back:false` (never decided by the message's text): pending ("Sent; not read back yet") until an accepted mirror whose `car_read.ok_ms` is later than the result's `at_ms` decides it as above, or 30 min pass ("Not seen in the car's list yet"; then cleared). A mirror at a `ver` ≥ V without a newer read does not decide it.
  - Pending entries never cause a send. Clearing one, however it ends, is display only (S.3 step 4).
  - `unknown` (no final by deadline + 10 s): "May have happened" until the next accepted mirror after the deadline, which is the truth; then cleared.
- **Never show what the car or the Pi doesn't have:** the list on the tab is exactly the mirror. Pending entries are never drawn as normal items and never counted as existing.

### S.5 Battery warm-up live status (in the Pi's signed status)

D.7 `warmup`, present while the Pi shares schedules:

| Field | Meaning |
|---|---|
| `state` | `off` (warm-up off and no test running), `waiting` (on, not heating now), `heating` |
| `test` | `true` while a Test now heating runs (started on the Pi page or by `warmup-test-start`) |
| `how` | the method in use while heating (`battery`, `climate`, `defrost`); absent otherwise |
| `pack_min_dc`, `pack_max_dc` | the coldest and warmest battery temperatures the warm-up uses, integer deci-°C, may be negative; `null` when unknown |
| `in_window` | now is inside the window on one of the `days` (in `tz`) |
| `plugged_in` | bool, `null` when unknown |
| `since_ms` | Pi time when `state` last changed |
| `age_ms` | age of the pack temperature read (B.1a) |

- Temperatures are °C on the wire (deci-°C integers); the UI converts to the user's unit (B.1a).
- A change of `state`, `test`, `in_window` or `plugged_in` counts as a status change (D.7 rate, at most 1 per 2 s); temperatures alone ride the 30 s status.
- SM shows it with source and age ("Pi, Bluetooth, 40 s"), from the latest verified status by SM's receive time; when the status is not fresh, the card is greyed with "last heard N ago".

### S.6 Schedules tab (`schedules.js`)

- **Placement:** new page id `schedules`, `car:'required'`, in the car group, shown in the nav only when the account passes `may_view_sched` for the selected car. Wiring as H.1 (`core/pages.js`, the state files, `CAR_PAGES`, the parity matrix). Nothing on Overview.
- **Header:** the Pi chip and Bluetooth chip as on the Controls tab (H.2); a list chip "Pi list v412 · 12 s ago"; a car-copy chip "Car copy as of 14:02 (car asleep)" or "Car read 2 min ago".
- **Sections** (each lists its items; empty sections say "None"):
  - Charge schedules (in the car);
  - Precondition schedules (in the car);
  - Scheduled charging / Scheduled departure (in the car; only when the car reports them; edit only);
  - Battery heat schedules (on the Pi);
  - Battery warm-up card (on the Pi).
- **Item row:** name (or "Unnamed"), days, time(s) exactly as stored (B.1a: car time for car items, labeled "car time"; `tz` for Pi items), plus a hint in the user's zone when it differs from `tz`, the location as the nearest saved place or "Other location", an enabled switch, Edit, Delete, and an origin badge: "Set here", "Set on the Pi", "Changed in the car or Tesla app" ("Tesla app" when `origin:"app"`), with the time.
- **Add / Edit dialogs:** the fields of S.3 for the type, with the same validation shown inline. Location: the car's current location, a saved place, or a pin. The dialog keeps the `ver` it was opened at as `base_version`; a mirror update while it is open never changes that value or the draft (only "Apply my change again" moves `base_version` forward, below). Times are typed and saved as the wall-clock values the car or Pi keeps (B.1a), never converted. In °F, "Stop at" must come out at least 1.0 °C above "Heat below" after conversion ("Stop at must be at least 2 °F above Heat below"). A 400 `bad_args` on `base_version` (the list was reset by a re-pair) reloads the dialog like a conflict. Saving the enabled switch to off, Delete, and turning the warm-up off are T1: a confirm that names the car, the action and the item ("Delete the charge schedule 'Home' on *<car name>*? It is removed from the car."). Everything else is T0. No S verb is T2, so no step (password, 2FA code, car code) is ever asked for here.
- **Warm-up card:** the same fields and labels as the Pi page: "Warm the battery" on/off, "Heat below", "Stop at" (in the user's unit), "How to heat" (Manual battery preconditioning / Climate / Max defrost), window start and end, days, and Save (`warmup-set`). Below it the live status (S.5): Off / Waiting / Heating (with "Test" when `test`), pack coldest and warmest, "In window" yes/no, "Plugged in" yes/no/unknown, each with its age. **Start heating** and **Stop heating** buttons (`warmup-test-start`/`-stop`) when `may()` allows them, with the H.2 button states.
- **Pending and results:** pending entries per S.4. Failure reasons per H.2.
- **Conflict message** (`changed_on_pi`, from SM's pre-check or the Pi): "This changed on the Pi or in the car since you opened it (now version 415). Your change was not applied." The dialog reloads the current values, keeps the user's draft beside them, and offers "Apply my change again", which sends a new command with the new `base_version`. Deleted meanwhile: "This schedule was deleted on the Pi or in the car." and the dialog closes.
- **States:**
  - Pi offline: the list is shown greyed, "As of <time> (Pi offline, last heard N ago)"; every edit and both heating buttons are disabled.
  - No Bluetooth link to the car (out of range or no session): car-item edits and the heating buttons are disabled ("The Pi has no Bluetooth link to the car right now"); Pi items stay editable.
  - Car asleep: car items read "Car copy as of …"; edits stay enabled and say "Saving will wake the car".
  - Not in Park (E.2 SM rule), driving included: car-item edits and the heating buttons disabled ("Car schedules can be changed only in Park"); the warm-up card and battery-heat schedules stay editable, and saving says "Saved on the Pi; it applies it while you drive".
  - Control off (server or Pi), unpaired, needs re-pair, clock problem, bad signature: the H.2 banner; all edits disabled; the last mirror is still shown with its age.
  - Sharing off on the Pi: "The Sentry USB doesn't share its schedules. Turn on Schedules on the Pi: Settings › Sentry Mate control." No list.
  - Never received: "Waiting for the Sentry USB's schedule list."
  - View only (`sched:"view"`): no Add, Edit, Delete, Save or switches; Start/Stop heating only if `comfort` grants them.
- **Recent changes:** the last 20 versions (`car_sched_versions`): time, origin and what changed, as the list itself shows it. For `sm` changes, admins see the actor; a driver or viewer sees "by you" on their own changes and no name or command details on anyone else's (F.1).
- Every Pi-supplied text (item `name`, `msg`) is rendered as text only.
- **No echo from the UI.** Switches, fields and dialogs are set from the mirror without firing change handlers; only a user's click or submit sends an S command, each with a new Idempotency-Key (D.5). Re-rendering on an SSE `sched` event, a reload or a reconnect never sends anything (S.3 step 4).

### S.7 Permissions, tiers and audit

- **Group `schedules`** (E.4), off by default on SM per car (`car.groups`) and on the Pi (its `schedules` group, I.9). The grant has a **level**, `sched` ∈ `none` (default), `view`, `edit` (F.2):
  - `view`: the Schedules tab and `GET …/schedules` (`may_view_sched`, F.3). Drivers and viewers may get it.
  - `edit`: also `sched-add`, `sched-edit`, `sched-delete`, `warmup-set` through `may()` (F.3). Drivers only.
  - Admins have both on every car they see where the group is on.
- **Warm-up Start/Stop heating** belong to the existing **`comfort`** group (it is a heating action, like `battery-precondition`), not to `schedules`. So the Start/Stop buttons need `comfort` (or an `allow` entry), and seeing them needs `view`. Default off with the rest of `comfort`.
- **Tiers:** `sched-add` T0; `sched-edit` T0, T1 when it sets `enabled:false`; `sched-delete` T1; `warmup-set` T0, T1 when `on:false`; `warmup-test-start` T0 and `warmup-test-stop` T0. No S verb is T2, so none ever asks for a step.
- **Park:** the S verbs that touch the car are Park-gated like every other verb (E.2): car-item edits and both warm-up test verbs. Pi-only edits (`warmup-set`, `battery_heat` items) never send to the car; they are allowed in any gear, while driving included, and the Pi queues and applies them (E.2, S.3 step 1).
- **Limits:** G.3 (per car 20 S edits an hour, 4 test starts an hour) and I.4 on the Pi.
- **Audit:** the commands use `car-command-*` with the verb, the redacted args and the item id. Plus `car-sched-mirror-updated`, `car-sched-edit-conflict`, `car-sched-version-conflict`, `car-sched-sharing-changed` (F.4). Grant changes to `sched` use `car-control-grant-changed`; turning the group on or off uses `car-control-changed`.

---

## I. Pi side (Sentry-USB-Rusty) checklist

### I.0 Prerequisite
- [ ] Ship `claude/inspiring-thompson-g3pghe` (`send_checked`, HMAC check, wake/retry fix). Status shows the build version; SM refuses control when the Pi version is below the first one with I.1 to I.7.

### I.1 Keys, pairing, storage
- [ ] Local UI only: Settings > Sentry Mate control > Pair (B.2), with the fingerprint checkbox required. No pairing over MQTT.
- [ ] Ed25519 Pi key, 0600 root. `sm_pub`, `sm_kid`, `car`, `vin_h`, `last_seq`, id cache, car-code slots and the log are in a persistent folder **excluded from every Pi backup or export**.
- [ ] `rotate-key` (T2; car code when sent or when the car-code switch is on, B.3). New Pi key. Unpair (wipes all of the above except the log).
- [ ] The UI text of B.6 (a full car key; the allow list is policy; what is exposed while the car-code switch is off).

### I.2 MQTT client
- [ ] MQTT 3.1.1 over TLS to SM's web port. System trust by default; optional SPKI pin from the pairing dialog.
- [ ] `clean_session=1`, keepalive 30 s, client id `smpi-<car>`.
- [ ] Will on `…/will` (signed, D.1, with `conn`).
- [ ] Subscribe `…/req` QoS 1. Publish res/status/log/sched QoS 1 with PUBACK and resend on DUP.
- [ ] Reconnect with backoff of 1, 2, 4 … 60 s plus jitter. Works over any uplink (hotspot, LTE, home Wi-Fi).
- [ ] Never publish retained, except `…/sched` (retain 1, S.2). Never subscribe to anything else.

### I.3 Envelope checks (in this exact order; drops are silent, with a local log at most 1/min)
- [ ] Size ≤ 4 KiB, then outer JSON with exactly v,t,kid,p,sig, then `t=="req"`, then `kid == sm_kid`, then `verify_strict` over the D.1 message. **No inner parse before this point.**
- [ ] Inner parse (refuse duplicate keys), then `v==1`, then `car` and `vin_h` match. Anything failing so far: silent drop.
- [ ] `id` in cache: re-publish the cached signed result(s); a `received` id with no final gets the D.3 restart answer. Done.
- [ ] `seq ≤ last_seq`: silent drop. Otherwise persist `last_seq` and the `received` cache entry in one fsynced write (D.3).
- [ ] From here every outcome is a signed result, checked in this order (code in brackets): clock synced (`clock_unsynced`), `issued_ms ≤ now+5 s` (`clock_skew`), `now ≤ exec_deadline_ms` (status `expired`), BLOCK name (`blocked_verb`), verb in the registry, not an internal row and supported by this build (`unknown_verb`), `0 < exec_deadline_ms − issued_ms ≤` the verb's registry window (`bad_args`), `actor`/`idem` format and args valid, unknown keys refused (`bad_args`), `tier` equal to `tier(verb, args)` (below: `tier_too_low`; above: `bad_args`), `cc` absent unless `tier == 2` (`bad_args`), Pi master on (`control_off`), `group(verb, args)` in the Pi allow list (`group_off`; `basic` counts as allowed when any group other than `schedules` is allowed; `system` is always allowed), car code (tier 2 only: if `cc` is present, verify it: `car_code_wrong`/`car_code_locked`; if absent and the car-code switch is on, `car_code_needed`; if absent and off, nothing), Pi caps (`rate_limited`), `idem` duplicate (`duplicate_of:<id>`, D.5), busy (`busy`; for Pi-only edits: the schedule-store queue is full).
- [ ] A refusal here is the only result for that id (no `accepted`, D.6). Pi caps are counted only for envelopes that pass every check here.
- [ ] Publish `accepted` within 2 s of receipt.

### I.4 Pi caps (persisted counters)
- [ ] All verbs 10/min. `wake` 2/min. `honk`/`flash` 4 per 10 min.
- [ ] **Opening verbs** (unlock, frunk/trunk/door/tonneau open, windows-vent, sunroof open/vent, homelink, remote-start) **3 per hour**, owner-adjustable on the Pi within 0..=3 (it can be lowered, never raised).
- [ ] Counters are sliding windows over the Pi's clock, persisted so a reboot does not reset them.
- [ ] T2 overall 6/h.
- [ ] S edits (`sched-*`, `warmup-set`) 30/h. `warmup-test-start` 6/h.

### I.5 Execution
- [ ] Serial executor, depth 1. A second command while busy → `busy` (except `cancel`, `ping`, `log-sync`, which run immediately, and the Pi-only edits, which go to the schedule-store queue).
- [ ] Schedule-store queue for Pi-only edits (E.2): FIFO, persisted, depth 8, applied in any gear under the schedule-store lock (S.3 step 1), never blocked by a running car command; full → `busy`. `cancel` drops queued entries it names (or all).
- [ ] Wake table per verb (E column "wake"); the envelope has no wake flag. Charge-port verbs wake when BCS says asleep.
- [ ] Park gate per E.2, using a **fresh** read after `accepted` and after any wake, finished ≤ 2 s before each send, and re-run before every retry.
- [ ] `before` read, then `command::send_checked` with retries only while the deadline allows (D.3), then `after` read (BCS or GVD per verb), then final result.
- [ ] Closures: explicit OPEN/CLOSE/STOP only.
- [ ] New builders and verbs for every P2 to P4 row of E.3, each with response checking.
- [ ] BLOCK list hard-coded. `key-add` refuses Owner/FM roles; `key-remove` refuses its own key.
- [ ] Cancel: set a flag checked before each BLE send. Return `cancelled` for the in-flight command and drop the queue.

### I.6 Side effects
- [ ] **Auto-relock:** after `unlock` `done`, watch BCS every 5 s. If no door, trunk or frunk opens within 60 s (owner-adjustable 30 to 300 s on the Pi), send RKE LOCK and log `relock`. Cancel the watch if any door opens, a `lock` arrives, BCS shows `user_present`, or the car leaves P. The relock is the one Pi-originated send that skips the Park gate (locking is always safe). It respects the local master switch and cancel.
- [ ] **Remote start:** after `done`, if CAN or GVD does not show D within 120 s, send `lock` again and log it.
- [ ] Side effects that send anything other than `lock` (none today) must pass the E.2 gate like any verb.
- [ ] **Sentry hold:** remote `sentry-off` writes a persistent hold (in the Pi's settings folder, not `/tmp/keep_awake_sentry_hold`). `sentry-ensure` respects it. It is cleared by `sentry-on`, by the Pi UI, or when GVD/CAN shows the car left P.

### I.7 Status, clock, log, car codes
- [ ] Signed status per D.7: on connect, on change (≥ 2 s apart), and every 30 s. It includes BCS lock/closures with `age_ms`, gear with age, `ble`, `rssi`, sessions, `clock_synced`, `control_on`, `allow`, `verbs`, `last_seq`, `access_used_hour`, slot count, `car_code_required`, version, and (while sharing schedules) `warmup` (S.5) and `sched_ver`.
- [ ] Refuse everything until `NTPSynchronized=yes`.
- [ ] Append-only hash-chained log (D.8), publish each entry, and answer `log-sync`. The local UI shows the log. The log is never deleted by unpair; it rotates at 10 MB keeping 2 files.
- [ ] Car codes (B.5): the "Require a car code for risky commands" switch (default off, local UI only, needs at least one slot; a status is published on change), enrol, delete (not the last slot while the switch is on), per-slot single-use step, lockout. Verify every `cc` received, whatever the switch says.
- [ ] Local switch "Accept commands from Sentry Mate", default off. Turning it off drops the queue (G.5). Settings for groups (`charging`, `comfort`, `security`, `access`, `alerts`, `media`, `software`, `admin`, `schedules`), all default off. `schedules` also switches the sharing of the `sched` message and the status `warmup` (S.2). `basic` (wake) follows "any group other than `schedules` on"; `system` verbs are always accepted from the paired SM (none of them touches the car; `rotate-key` is T2, so it follows the car-code rule of I.3 like any T2 verb). Group names are the E.4 names exactly; status `allow` uses them.
- [ ] Persist `prev_conn` (D.7) and send it in the first status of each connection.

### I.8 Pi tests
- [ ] Every vector file in `crates/carlink/vectors/` (B.1a list) passes.
- [ ] Replay, old seq, expired, future-issued, wrong car, wrong `vin_h`, bad signature (silent), duplicate id (cached result), and duplicate `idem`.
- [ ] Park gate cases (asleep, P, D, SNA with speed, failed read). Deadline stops retries. Clock unsynced. Car-code single use and lockout. Car-code switch: off + T2 without `cc` runs; on + T2 without `cc` → `car_code_needed`; off + T2 with a wrong `cc` → `car_code_wrong`; `cc` on a T1 → `bad_args`. An I.3 refusal publishes only its final (no `accepted`) and counts no cap. Caps. A Pi-only edit still queued at its deadline → `expired`, nothing written. Cancel mid-retry. Auto-relock. Pi-only edits applied with the car in D and while a car command is running.
- [ ] A fake broker test: connect, will, takeover, reconnect.
- [ ] Schedules (I.9): `ver` and `n` survive a restart and never go back; after a local re-pair the list `ver` and every item `ver` are 1 and an edit with `base_version:1` succeeds; sharing off/on and a `tz` change each bump `ver`; a car re-read whose `lat` differs only by float noise makes no new `ver`; a failed fresh read before a write writes nothing; a new car id is unique against both lists; a Pi-page delete gives a new `ver` with `origin:"pi"` and the item absent; a car re-read that finds a schedule added in the Tesla app gives `origin:"car"`; no read wakes a sleeping car; an edit with an old `base_version` on a changed item is `changed_on_pi` and writes nothing, while an edit of another item succeeds; a car-item edit publishes `sched` before its final; a read-back failure gives `done` with the old `ver`; sharing off publishes `shared:false` and stops `warmup` in status; `warmup-test-start` is Park-gated and ends at `stop_dc`, after 30 min or on leaving P; the S.3 arg-range edges.

### I.9 Schedules and battery warm-up sync (S)
- [ ] Schedule store on the Pi: `wu`, `battery_heat` items and the car copy, with per-item `ver`/`origin`/`at_ms`, the list `ver` and the publish `n`, persisted (fsync) in the control folder. One lock shared by the Pi's Schedules page, the warm-up automation and S commands.
- [ ] Ship the `battery_heat` type from the Pi branch with stable `bh-<8 hex>` ids. Its fields and ranges are the Pi branch's (S.3); report any difference from S.3 in `docs/car-control-questions.md` before shipping.
- [ ] Build and sign `t:"sched"` (S.2, D.9) and publish it retained on `…/sched` at every S.2 trigger, coalesced to 1 per 2 s, with a 15 min heartbeat.
- [ ] Re-read the car's schedules (`read_schedules` / GVD 10/11, GVD.Charge for `lc`/`ld`) every 10 min while awake and connected, within 30 s of a wake, and around every car write. Never wake the car to read. Diff by id and field; a missing item is removed.
- [ ] The Pi's own Schedules page: every add, edit, delete and warm-up change (including deletes of car schedules sent from the Pi page) bumps `ver` with `origin:"pi"` (car items after the Pi's read-back) and publishes.
- [ ] Verbs `sched-add`, `sched-edit`, `sched-delete`, `warmup-set`, `warmup-test-start`, `warmup-test-stop` per S.3, including the conflict rule, the order of S.3 (fresh read before a car write, `sched` before the final) and the `sched` field in results (D.6). The internal builders (E.3) are refused as wire verbs (`unknown_verb`).
- [ ] `warmup` in the signed status (S.5), in deci-°C.
- [ ] Sharing follows the Pi's `schedules` group (I.7): off publishes one retained `shared:false` message.
- [ ] A `sched` log entry (D.8) per new `ver`.
- [ ] On unpair and at every local pairing (first or repeat), reset the counters (not the schedules) consistently: `n` restarts at 1; the list `ver` becomes 1 and **every stored item's `ver` becomes 1** (origin `pi`, `at_ms` now; `wu` is always stored, so the store is never empty). Never reset the list `ver` alone: an item `ver` above the list `ver` would make every edit of it conflict forever (S.3).
- [ ] Bump `ver` on a sharing switch change and on a change of the Pi's time zone (S.2).
- [ ] New car ids by the B.1a rule; `lat`/`lon` normalisation and tolerance (S.2) for every comparison; no write of the car without a fresh read (S.3); no write caused by a read (S.3 step 4).

---

## J. Sentry Mate work, ordered PR-sized steps

Each step ships with its tests, the `docs/ui-api.md` text, devserver mock entries and the parity matrix where it applies. Each step passes CI.

1. **J.1 `crates/carlink` (S):**
   - Envelope types, D.1 sign/verify (`ed25519-dalek` `verify_strict`), strict inner parse (duplicate-key refusal), fingerprint, `kid`, `vin_h`, `idem`, `actor` helpers.
   - The verb registry (E.3 as data: group, tier fn, args validator, window, wake, state keys, CAN confirm signal, phase), and BLOCK names.
   - JSON test vectors.
2. **J.2 Broker carlink (M):**
   - `Access::CarLink`, `may_publish_with`, will rule, disconnect on refusal, `sentrymate-cmd` exclusion for other logins and in `add_login`.
   - `sessions_per_login=1` for carlink. `publish_internal_qos`, `subscribe_internal`, `subscribed()`. Takeover Note.
   - `StoredLogin.kind/car` (serde default), `mqtt-broker.js` and the mock show carlink logins read-only ("made by Car control").
3. **J.3 Keys and pairing (M):**
   - `.carlink/` store (sealed key, `seq` files, actor secret) and the `needs_repair` check on start.
   - Pairing routes (B.2), unpair, broker password rotation.
   - Audit codes for pairing.
   - A test that `moving::tree` and plain export never carry `.carlink/`.
4. **J.4 Settings and permissions (M):**
   - The `car_control` setting (including `steps`, `car.min`, `grant.min`, `car.car_code`), `perm::may`, `perm::steps`, `CONTROL_WRITES` in policy, the `session_only` refusal.
   - `PUT /accounts/{id}/car-control`, `GET/PUT /settings/car-control`, `GET/PUT /account/car-control`, kill routes, with the two G.4 reconfirm levels.
   - Grant and steps audit codes. The Users UI Car control section, Settings > Account > Car commands, and the Settings > Car control page (switches, groups, steps and car code, pairing, matrix), each with its B.6 risk lines.
5. **J.5 Command service core (L):**
   - `POST`/`GET` commands, G.2 order, idempotency store, G.3 limits, the T2 steps (G.2 step 6, G.4: password, single-use 2FA code with recovery-code refusal, car code forwarding, the T2 lock), own-commands-only visibility (F.1).
   - Early gates (Pi fresh, clock, CAN gear < 5 s, busy, pending_unknown).
   - Signing and `seq`, publish. Ingest (G.6) for res/status/will/log.
   - The `car_commands` table (id, car, account, actor_ref, verb, args_redacted, tier, `idem`, `seq`, times, status, code, msg, before/after, confirm, raw signed result bytes) and the `car_pi_log` table. Retention 400 days.
   - SSE `command`/`carlink` events. Deadline sweeper (`unknown`). Kill cancel. Takeover → audit, notice and `auto_off`.
   - Command audit codes.
6. **J.6 Controls tab (M):**
   - `controls.js` + CSS, H.2 states and banners, dialogs (T1 confirm; T2 danger confirm with only the fields for the steps that are on), the footer, source and age labels.
   - History and Pi log lists. Nav wiring and the parity matrix.
   - P1 verbs only (wake, charge-*, set-charge-limit, set-charging-amps, climate-*, defrost-max, battery-precondition, sentry-on/off, keep-accessory). Charge and precondition schedules are not here; they are on the Schedules tab (J.12).
7. **J.7 Confirmation engine (S):** baseline capture, CAN-after-`sent_ms` matching per the registry's signal and target, already/reported-by-Pi/unconfirmed, and SSE updates.
8. **J.8 P2 verbs (S):** registry entries are already in J.1, so this enables them in the UI: lock, unlock (placed apart), frunk/trunk, seat/wheel heat, seat cooler, auto seat, climate keeper, cabin overheat, windows vent/close, honk/flash. Ships when the Pi version supporting them is out; SM hides verbs missing from the Pi status `verbs`.
9. **J.9 P3/P4 verbs (M):** auto-secure, doors, tonneau, sunroof, homelink, media/volume, bioweapon, cop-temp, batch removes, nearby chargers, guest mode, low power, speed limit, valet, PIN to drive, software, rename, remote start (car flag), key management (car flags). Also SM key rotation (B.3).
10. **J.10 Scheduled commands (S):**
    - Settings > Car control > Schedules: (car, verb, args, days, time, timezone). They are created by an admin, or by a driver for verbs granted to them.
    - T0 and T1 verbs only; for a T1 verb the confirmation is given once, at save. T2 verbs, S verbs and system verbs can never be scheduled.
    - At fire time: `may()` is re-checked for the creator, `actor = sched-<id>`, and the normal limits apply. A Pi that is offline gives `pi_offline` and no retry. The Park gate applies as for any verb.
    - The scheduled envelope's `idem` uses Idempotency-Key = `sched-<id>-<scheduled fire time in epoch ms>`, so a scheduler restart cannot fire one slot twice.
    - Schedules are off by default per car (`car.schedules:false`, a car flag on the Car control page); a schedule is disabled, not deleted, when its creator loses the right (F.3).
    - Audit `car-schedule-changed`.
11. **J.11 Schedule sync, server side (M)** (needs J.5; ships when a Pi with I.9 is out, hidden until the Pi status lists the S verbs):
    - `carlink`: the `t:"sched"` type, the S verbs in the registry (args validators of S.3, `tier`/`wake` by args, `PS`), the internal flag on the old schedule rows, vectors (a `sched` message, item ids, negative deci-°C).
    - Broker: `…/sched` publish with retain for carlink only, the in-memory retained store, `retained()`/`clear_retained()`, delivery of the retained copy to the internal subscriber.
    - `control::sched`: G.6 ingest of `sched`, the S.4 `n`/`ver` rules, wholesale replace, `car_sched_mirror` and `car_sched_versions` tables, re-verify on start, clearing on pair/unpair/needs_repair/off, pending tracking from command rows, the `as_of` and stale rules.
    - Permissions: grant `sched` level, `car.groups` `schedules`, `may()` and `may_view_sched` (F.3), the save refusals (F.2).
    - Routes `GET /cars/{car}/schedules` and `POST /cars/{car}/schedules/commands` (route split of G.2 step 3, the S early gates), `CONTROL_WRITES`, the `sched` SSE event, the G.3 buckets, the S audit codes.
    - The devserver mock serves a fake mirror and warm-up status; `docs/ui-api.md` text.
12. **J.12 Schedules tab (M)** (needs J.11):
    - `schedules.js` + CSS per S.6: sections, item rows, add/edit/delete dialogs, the warm-up card with live status and Start/Stop heating, pending entries, conflict handling, stale and offline states, Recent changes.
    - Nav wiring, the parity matrix, the Controls tab link (H.1), the Users "Schedules" level and the Car control group switch (F.4).
    - Remove the charge/precondition schedule controls from any earlier Controls tab build.

Rough size: J.1 to J.7 about 4.5 to 5.5k lines including tests; J.8 to J.10 about 1.5k; J.11 and J.12 about 2k.

Not in v1: the Fleet API backend (L).

---

## K. Test plan

### K.1 Unit tests (Rust)
- **carlink:**
  - vectors round-trip; signature over the tag (a `res` signed bytes fails as `status`);
  - `verify_strict` refuses non-canonical signatures;
  - duplicate keys refused; size caps; unknown `v`; unknown args keys → `bad_args`;
  - every E.3 range edge (pct 49/50/100/101, dC 149/150/280/281, amps 0/1/max/max+1, minutes 1439/1440, mph 49/50/120/121, name 20/21 and with a bidi character);
  - tier fn for tonneau, sunroof and keeper; group fn for sunroof; BLOCK names (including `summon`, `smart-summon`, `come-to-me`) absent from the registry and refused `blocked_verb` by the fake Pi; an envelope `tier` above `tier(verb, args)` → `bad_args`, below → `tier_too_low`;
  - the I.3 order: a refusal before `accepted` produces exactly one result and no `accepted`; a second `id` with the same `idem` → `refused`/`duplicate_of:<first id>`;
  - B.1a vectors: `kid`, fingerprint, `vin_h`, `actor`, `idem`, car slug, `days` mapping, `sched_id` above 2^53; base64url with padding, whitespace or non-zero trailing bits refused; lower-case ULID refused; `80.0`/`8e1`/`080`/`-0` refused; negative `rssi`/`lat` accepted;
  - a status vector with the `vehicle` object parses; one with two `car` keys is refused;
  - log batch: entries hashed from the decoded line bytes; entry 1 `prev` all zeros; a re-serialised entry (key order changed) breaks the chain.
- **acl:**
  - carlink may subscribe only `…/c1/req` (not `…/c1/#`, `…/c2/req`, `#`);
  - may publish only res/status/log/sched, QoS ≤ 1, retain only on `…/sched` (a retained res/status/log closes the connection);
  - will only `…/will`;
  - Read prefix `sentrymate` cannot subscribe to `sentrymate-cmd/#`;
  - `add_login` refuses `sentrymate-cmd` prefixes.
- **perm::may:** a table test of every F.3 clause (global off, car off, auto_off, unpaired, unseen car, group off, verbs_off, remote-start flag, admin-only group for a driver, deny overrides allow, expired grant, T2 without `t2`, wake implied). Plus: an account without 2FA passes `may()` for T0/T1/T2; a driver with `access` and the car's `remote_start` on is still refused `remote-start`; a driver with `security` is refused `pin-to-drive`; `allow:["remote-start"]` is refused at save; an admin limited to other cars gets nothing; a viewer grant passes no verb; `wake` with every other granted verb off for the car is refused; system verbs are refused for everyone.
- **perm::steps:** T0/T1 give `{}` whatever is set; T2 with nothing set gives all `false`; each source alone turns its step on (`steps[me]`, `car.min`, `grant.min`; `car.car_code`, `pi_car_code`); `grant.min` is ignored for admins but `car.min` applies to them; the slot is `admin_cc[me]` for an admin and `g.cc_slot` for a driver. Save rules: `steps[me].code:true` refused for an account without 2FA; a user's own `false` never turns off a step that a minimum turns on (the stored value is the user's own choice; the minimum is ORed in on read).
- **seq:** fsync-before-publish ordering via a fake publisher that fails; restart continues at the last persisted value + 1.
- **confirm:** a frame before `sent_ms` doesn't confirm; a cached `now` doesn't; a fresh baseline equal to the target + Pi `before` gives `already`; a no-CAN verb gives at most `reported_by_pi`.
- **Park gate (shared vectors with the Pi):** the cases in E.2. Plus: Pi-only S cases pass with the car in D; car-item S edits and `warmup-test-*` are refused `not_in_park`.
- **Schedules (S):**
  - S.3 arg edges: `below_dc` −301/−300/100/101, `stop_dc` −201/−200/250/251, `stop_dc = below_dc + 9` refused and `+ 10` accepted, `start == end` refused, a `charge` item with neither `start` nor `end` refused, `days` 0/1/127/128, `name` 32/33, an unknown field → `bad_args`, `sched-edit` with `item:"wu"` or a type that doesn't match the id → `bad_args`, `sched-delete` of `lc`/`ld`/`wu` → `bad_args`, item id regex (`ch-0`, `ch-01`, `bh-1A2B3C4D` refused).
  - `tier()`: `sched-edit` with `enabled:false` is T1, with `true` T0; `sched-delete` T1; `warmup-set` with `on:false` T1. `wake()`: `if-asleep` for car items, `none` for `battery_heat`.
  - Mirror rules: higher `ver` replaces wholesale (an item absent from the new list is gone); same `ver` with only `car_read` changed is accepted; same `ver` with different items, `shared` or `tz` is ignored and audited; lower `ver` ignored; `n` not greater dropped; a `sched` with one invalid item is dropped whole. After schedules off then on, the retained message with `n = last_n` rebuilds the empty mirror; with a mirror stored the same message is dropped. A `sched` of 64 items with 32-character non-ASCII names fits the 64 KiB cap.
  - Pending: `done` with V stays pending until a mirror ≥ V; cleared as "Saved" when it shows the edit (a `lat` 15 micro-degrees off still counts), "Changed again" when it doesn't; a delete clears when the id is absent; `read_back:false` is not decided by a mirror at V without a newer `car_read.ok_ms`; no pending outcome ever produces a publish.
  - B.1a vectors: °F/°C conversion with negative halves (dc −225 ↔ −8.5 °F rounds to −9 °F), −40 °F = −400 dc; `days` with a window crossing midnight.
  - `may()`/`may_view_sched`: `sched:"view"` passes view and refuses every S edit; `"edit"` passes edits; a viewer with `"edit"` is refused at save; `"schedules"` in `groups` or `sched-*`/`warmup-set` in `allow` refused at save, `warmup-test-start` in `allow` accepted; a grant with only `sched:"edit"` does not get `wake`; `car.groups:["schedules"]` alone does not turn `basic` on; Start/Stop heating need `comfort`, not `schedules`, **and** `may_view_sched` (a driver with `comfort` and `sched:"none"` gets 404 on `…/schedules/commands`).

### K.2 Route tests (`crates/web/tests/car_control.rs`)
- **Auth:**
  - no session → 401; `Authorization: Bearer x` with a valid cookie → 401 `session_only`; `?token=` → 401;
  - missing CSRF → 403; `application/x-www-form-urlencoded` → 415;
  - a WatchOnly account without a grant → 403 `not_allowed`; an unseen car → 404.
  - an admin limited to other cars: POST commands, `GET …/control`, history, Pi log, pairing, car settings and grant edits for this car → 404; no SSE events for it.
  - `POST` with verb `rotate-key`, `cancel`, `ping` or `log-sync` → 400 `unknown_verb` (admin and driver); a body naming a car-code slot → 400.
  - a viewer: `GET …/control` has `verbs:[]` and no addresses; POST → 403; history and Pi log are empty although other people's commands exist.
  - **Visibility:** driver A and driver B on one car: A's history, `GET …/commands/{id}` for B's id (404), `pending`, Pi log and `command` SSE events show only A's commands; an admin sees both.
  - `("POST","/cars/{car}/commands")` is not in `WATCH_WRITES`, is in `CONTROL_WRITES`, and is not a `token_route`.
  - The UI document CSP has `frame-ancestors 'none'`.
- **Idempotency:** the same key returns the same id with `replayed:true`; the same key with another body → 409; a different key → a new id.
- **No steps by default:** with nothing set, T0, T1 and T2 (`unlock`) by an account **without 2FA** → 202 with no `confirm` and no `car_code`, and the envelope has no `cc`.
- **T2 steps:**
  - user opt-in `password`: without it → 403 `step_needed` `needs:["password"]`, nothing counted; a wrong password → 403 `step_failed` and a counter; right → 202. The same for `code`: the same TOTP step twice → second refused; a recovery code → refused.
  - `car.min.password` and `grant.min.code` each force their step even when the user's own setting is off; a user whose own settings ask for more gets more.
  - `code` required by an admin for an account without 2FA → 403 `two_step_needed`.
  - 5 step failures → `t2_locked` for 1 h.
  - car code: `car.car_code` on, or the latest status `car_code_required:true` → `needs:["car_code"]`; no slot → `no_car_code_slot`; with a code → the envelope carries `cc` with the stored slot; `car_code` not 6 digits → 400; `confirm` or `car_code` on a T1 verb → 400.
  - T0 and T1 never ask for a step, whatever is set.
- **Settings need the password:** `PUT /account/car-control`, `PUT /settings/car-control`, `PUT /accounts/{id}/car-control`, pairing routes and the kill switches without it → 403; a change that needs the full reconfirm (own step off, minimum lowered, `car.car_code` off, a right added, anything on) with the password but without the 2FA code on a 2FA account → 403; the kill switches and unpair with the password only → 200.
- **Limits:** each G.3 bucket, with `retry_after_s`.
- **Gates:**
  - Pi status 76 s old → `pi_offline`; no subscriber → `pi_offline` and **nothing published**;
  - ble down → refused except `wake`; skew 4 s twice → `clock_skew`;
  - fresh CAN gear D → `not_in_park`; stale CAN gear D → passes to the Pi;
  - group busy → `busy`; unknown within 2 min → `pending_unknown`.
- **Kill switches:**
  - off with the password only → 200 and cancels pending, with a signed `cancel` published; off without the password → 403; on without the full reconfirm → 403;
  - removing a grant needs the password only and adding one needs the full reconfirm.
- **Ingest:**
  - a forged result (wrong key) is ignored and audited; a result from another car's login is ignored;
  - a duplicate final is ignored; a conflicting final gives `conflict`;
  - `msg` with `<script>` and control/bidi characters is stored sanitised; a non-whitelisted state key is dropped;
  - a stale `n` status is dropped; a will with a mismatched `conn` is ignored.
- **Audit:** every change route writes its own code (the existing `audit_log.rs` sweep). Passwords, codes, PINs and car codes never appear in the audit or history JSON (a grep test).
- **Later-phase names:** `navigation-share`, `boombox`, `calendar-sync` → 400 `unknown_verb` on both routes (L).
- **Moves and backups:** export and move of a data folder with `.carlink/` leave it out. Starting with a pairing record but no key → `needs_repair`, login disabled, control off, schedule mirror cleared.
- **Schedules routes:**
  - `GET …/schedules`: 404 without `may_view_sched` (no grant, `sched:"none"`, group off on the car, unseen car, admin limited to other cars); `level:"view"` and `verbs:[]` for a view grant without `comfort`, and only `warmup-test-start`/`-stop` with it; token auth → 401 `session_only`.
  - `POST …/schedules/commands` with a non-S verb → 400 `unknown_verb`; `POST …/commands` with an S verb or an internal row (`charge-schedule-add`) → 400 `unknown_verb`; `base_version` above the mirror → 400 `bad_args`; a view-only account → 403 `not_allowed`.
  - Early gates: mirror `shared:false` → 409 `sched_sharing_off`; the mirror already shows the item changed after `base_version` → 409 `changed_on_pi` with `current_ver`; BLE down → a `battery_heat` edit passes, a `charge` edit is refused `ble_down`; fresh CAN gear D → `warmup-set` and a `battery_heat` edit pass (202), a `charge` edit and `warmup-test-start` are refused `not_in_park`; a `warmup-set` while a car command is in flight is not `busy`.
  - Turning the group off on SM deletes the mirror and publishes nothing that changes a schedule; turning it on (reconfirm) rebuilds the mirror from the retained message.
  - Ingest: a `sched` signed by the wrong key, from another car's login, or on `…/status` is ignored and audited as for other types; a `sched` with retain from a non-carlink login is refused by the broker.

### K.3 End-to-end (devserver mock + a fake Pi in `crates/web/tests/carlink_e2e.rs`)

The fake Pi is a Rust MQTT client implementing I.3 to I.5 against a simulated car.

1. Full pairing through the routes, plus the fake Pi's key; `ping` verified.
2. `climate-on`: 202 → `accepted` → `done` → a CAN frame after `sent_ms` → `confirmed` (SSE order checked).
3. `sentry-on` while already on: `already`.
4. A simulated car that takes 30 s: the deadline passes, the Pi sends `expired`, and no BLE send is logged after the deadline. The UI goes `unknown` → late `expired`.
5. QoS duplicate delivery (the broker re-sends with DUP): one execution, the cached result re-sent, SM shows `done` once.
6. Takeover by a second client with the carlink login: audit, banner, `No answer` after 3 s, and `auto_off` after 3. A fake-Pi reconnect (new connection before the old one drops, signed status with the right `prev_conn`) 5 times in 10 min: `car-link-reconnect` only, no banner, no `auto_off`.
7. Unlock with the default steps (confirm only, no `cc`) → `done` → no door opens → the fake Pi auto-relocks within 60 s → the Pi log has `relock`. Then turn on the fake Pi's car-code switch: the next status has `car_code_required:true`, SM asks for the car code, and an unlock with it → `done`. An envelope sent without `cc` before SM saw the new status → the Pi refuses `car_code_needed` and the UI reopens the dialog with the car-code field.
8. Gear D on the fake car: the Pi refuses `not_in_park` even though SM had no fresh CAN.
9. Pi log mismatch: delete a server row in the test db → "Not in Sentry Mate's history" flag and a notice.
10. The fake Pi restarts between persisting `seq` and finishing; the broker redelivers: the Pi answers `failed`/`internal` "may have happened" and does not run it again.
11. Gear flips from P to D between the first gate read and a retry: the retry is not sent, result `not_in_park`.

Schedules (S; the fake Pi also implements I.9 against a simulated car with charge and precondition lists):

12. **Version conflict:** user A opens the tab at v10 and edits `ch-…`; the fake Pi's page edits the same item first (v11, `origin:"pi"`). A's `sched-edit` with `base_version:10` → `changed_on_pi` with `ver:11`, nothing written, audit `car-sched-edit-conflict`, the tab shows the conflict message with the new values; "Apply my change again" with `base_version:11` → `done`. An edit of a different item with `base_version:10` succeeds.
13. **Deletion on the Pi propagates:** delete a `bh-` item and a `ch-` item on the fake Pi's page → one `sched` each with a higher `ver` and `origin:"pi"`; both vanish from `GET …/schedules` and the open tab without a reload; Recent changes lists them as removed.
14. **Car changed from the Tesla app propagates on the next read:** add a charge schedule directly in the simulated car while it is asleep → no read and no wake (the mirror says "Car copy as of …"); wake the simulated car → within 30 s a `sched` with `origin:"car"` and the new item; the same with the car awake but no wake event → it appears at the next 10 min read (test clock).
15. **Pending → confirmed:** `sched-add` (charge) → 202 → pending "Saving…" → the `sched` at V arrives (before the final) → the final `done` with `sched.ver:V` → the entry clears with "Saved" and the item shows as a normal row with origin "Set here". Same for `warmup-set`. A read-back failure leaves it pending "Sent; not read back yet" until the next read decides it.
16. **Stale mirror shown as such:** disconnect the fake Pi → after 75 s the list shows "As of <time> (Pi offline)" and every edit is disabled; reconnect → the Pi republishes on connect and the label clears. With the car asleep for 2 h, car items show "Car copy as of" with a time 2 h old while Pi items stay current.
17. **Warm-up:** `warmup-test-start` with the car in P → `accepted` → `done`, status `warmup.state:"heating"`, `test:true`; `warmup-test-stop` → `off`/`waiting`; with the car in D → `not_in_park`. With the car in D, `warmup-set` and a `battery_heat` edit → `done` and a new `sched`, and the simulated car receives nothing. Pack temperatures below 0 °C round-trip as negative deci-°C and show in °F for a °F user.
18. **Sharing off on the Pi:** the fake Pi turns its `schedules` group off → a retained `shared:false` → the mirror empties, the tab says sharing is off, `warmup` leaves the status; S commands → 409 `sched_sharing_off`.
19. **SM restart:** the mirror is shown from `car_sched_mirror` (re-verified) right after start; a retained message with an `n` not above the stored one is dropped.

### K.4 UI tests (instrument pack, Playwright, in CI)
- Every H.2 state and banner from mock SSE.
- Unlock is not adjacent to Lock.
- T0 sends on one click; T1 and T2 dialogs name the car and the action; the T2 dialog has no fields by default and exactly the fields for the steps that are on (password, 2FA code, car code), with "Required by an admin" where it applies.
- Settings › Account › Car commands: the 2FA option is hidden without 2FA; admin minimums show ticked and locked; each option shows its B.6 risk line; the Controls footer shows the steps in force.
- A driver's history shows only their own commands.
- Ages tick.
- Pi-supplied text is rendered as text (an injected `<img onerror>` stays literal).
- A viewer sees no buttons and no history. A driver sees only granted verbs.
- The non-granted account has no nav entry.
- **Schedules tab:** every S.6 state from the mock (Pi offline, no Bluetooth, car asleep, not in Park, sharing off, never received, view only); pending → Saved; the conflict dialog with the draft kept; a deletion arriving over SSE removes the row; T1 confirms on delete, disable and warm-up off; with mock gear D, the warm-up card and battery-heat items stay editable while car items are disabled; °F/°C display round-trips without drift on an untouched field; an item `name` with `<img onerror>` stays literal; an account without `may_view_sched` has no nav entry.

### K.5 Field test, before turning anything on for others
- A real car with the Pi on a phone hotspot:
  - P1 verbs from away from home;
  - one drive, during which every car verb except Wake is refused `not_in_park`, while a warm-up change and a battery-heat schedule change made on SM during the drive are applied by the Pi;
  - Pi offline (unplug its uplink) → banner within 75 s;
  - SM kill switch during a waking command → cancelled, no action after.
  - Unlock with the default steps (one confirm), then with "Ask for my password" on, then with the Pi's car-code switch on.
  - Schedules: add a charge schedule on SM and see it in the car and on the Pi page; delete one on the Pi page and in the Tesla app and see both vanish on SM (the app one after the car's next wake or read); change the warm-up on SM and see it on the Pi page; Start/Stop heating from SM on a cold morning while parked.
- Clean soak: 24 h with the Pi connected and no spurious takeovers or bad signatures.

---

## L. Later phase: Fleet API backend (not in v1)

Send destination (navigation share), boombox and calendar sync are not on the vehicle-command BLE protocol. A later phase may add them through an optional Tesla Fleet API backend, after the Pi path (J.1 to J.12) works in the field. It needs a registered developer app, a public-key domain and a cloud token, and Tesla charges per call above its monthly credit. Nothing of it is built or wired in v1.

What v1 does to keep the door open:
- **Reserved names:** `navigation-share`, `boombox`, `calendar-sync`. They are not in the v1 registry; SM refuses them (400 `unknown_verb`) and the Pi refuses them in an envelope (`unknown_verb`). Neither side may use these names for anything else.
- **Registry backend field:** every E.3 row has `backend: "pi"` in the `carlink` registry data. v1 accepts only `"pi"`. A later `"fleet"` backend would be called by SM directly and never go through the Pi, the broker or the signed envelope, so this contract (B to D, I) does not change for it.
- **Same front door:** a Fleet verb would use the same `POST /cars/{car}/commands`, the same `may()`, groups, tiers, steps, limits, history and visibility (F, G), so the UI and permissions need no redesign. Its Park and state rules would be written when the phase is specified.
- That phase gets its own version of this document.

---

## Decisions

These are settled for v1 and folded into the sections named.

1. **No password and no 2FA by default for car commands:** signed in plus the group permission; T0 one click, T1 and T2 a confirm dialog naming the car and the action (E.1, G.2, H.2).
2. **Opt-in steps for risky (T2) commands:** per user "Ask for my password" and "Ask for my 2FA code"; per car the Pi-checked car code; admins may set a minimum, users may add more, never less (B.5, F.2, F.3, F.4, G.2, G.4).
3. **Settings still need the password:** the step opt-ins, pairing and unpairing, grants and the kill switches (G.1, G.4, G.5).
4. **Plain trust statement:** what is exposed with each opt-in off is stated on the pairing page, in settings and on the Controls tab (B.6, F.4, H.2).
5. **Drivers and viewers see only their own commands;** admins see everyone's (F.1, G.1, H.4, H.5, S.6).
6. **Pi-only edits while driving:** warm-up settings and battery-heat schedules may be changed in any gear and are queued and applied by the Pi; car actions stay Park-gated (E.2, S.3, S.7, I.5).
7. **Fleet API:** an optional later phase for send destination, boombox and calendar sync; names reserved, not in v1 (E.3, L).
8. **Battery-heat and warm-up fields:** the Pi branch wins; differences go to `docs/car-control-questions.md` and update S.3, E.3 and the vectors (S.3, I.9).
