# Car-control test vectors (contract v1.3, 2026-12-11)

These files are the normative test vectors of `docs/car-control.md` (section B.1a and the cases K names). One
file, `pi-logs.json`, belongs to `docs/sentry-usb-logs.md` (the uploads of the Sentry USB's logs) and names that
contract instead. Both sides, Sentry Mate (`crates/carlink`) and the Sentry USB Pi, must produce the same `out` for
every case. When a vector and the spec disagree, that is a spec bug: raise it, and don't quietly match one side. The
readings below ("Readings the vectors encode") are all written into the spec's prose as of v1.3;
`docs/car-control-answers.md` lists the Pi team's questions Q1 to Q114 and where each answer now lives.

**Copying into the Pi repo (I.8).** Copy every file of this folder **except `pi-extra/`** unchanged into the Pi repo as
`crates/carlink/vectors/`, and write the Sentry Mate commit it was copied from into `vectors/SOURCE` (one line, the
full commit hash); the Pi's CI fails when a copied file differs from that commit (`SOURCE` and `pi-extra/` are not
checked). The Sentry Mate repository is public, so that CI fetches the named commit without credentials and compares
the files themselves. The Pi's own extra cases go in `vectors/pi-extra/` in the same case format and op names; a
Sentry Mate PR copies them into this folder's `pi-extra/`, and Sentry Mate then runs them too
(`pi_extra_vectors_pass`). The Pi repo is the source of that folder: the copy here can be older, so never copy it back
over the Pi's.

**`SHA256SUMS`** lists the SHA-256 of `README.md` and of each `.json` file of this folder in `sha256sum` format (not
itself, not `pi-extra/`), written by the regenerate step. The hashes are over the bytes git stores, with LF line
ends: a checkout that turned them into CRLF does not match until it is turned back. The list travels with the files,
so on its own it shows only that the copy is whole; that it is Sentry Mate's copy is shown by comparing it, or the
files, with the commit in `SOURCE`.

All data is made up. The keys come from fixed 32-byte test seeds. The VIN `XP7YGCEK0RB000042` is not a real car.
Never use these seeds or secrets for anything real.

## Files

| File | Sections | What it covers |
|---|---|---|
| `fp.json` | B.1 | Key text (`smk1:`/`spk1:`), kid, fingerprint (8 groups of 4), refusals of a pasted key, weak (small-order) keys, non-canonical encodings (y >= p), points not on the curve |
| `hash.json` | B.1 | `vin_h`, `actor`, `idem` (with the exact bytes hashed) |
| `encoding.json` | B.1a, D.1, D.6, D.7, S.5 | Strict base64url, lowercase hex, upper-case ULIDs, car slugs, schedule item ids, car `sched_id` above 2^53, carlink login names, TLS pins, strict JSON (numbers, duplicate keys, BOM, surrogates, depth), which fields may be negative, the result and status schema edges, and what SM keeps of a result (`res_kept`) |
| `envelope.json` | D.1 to D.9 | `seal` for every message type; `open` refusals: outer object, type binding, kid, size caps (exactly at the cap and 1 byte over, per type), payload rules, and Ed25519 edge cases |
| `registry.json` | E.1 to E.4, S.3, D.3 | Every registry row as data, name classes (BLOCK, reserved, internal), and the args validator with tier, group, wake, Pi-only, Park-exempt, opening, `est_ms` and the resend class, and the `charge-port-open`/`charge-cable-unlatch` cable check |
| `park.json` | E.2, S.7 | The Park gate, the freshness of its reads at a send, and the stop rule for heating the Pi started |
| `cc.json` | B.5, D.2 | TOTP (RFC 6238 SHA-1 secret, 6 digits), the car-code slot check (reuse, window, lockout, the clock-step clamp), and the `cc` presence rule |
| `sched.json` | S.2 to S.4, B.1a | The `sched` message schema, `days` (bit 0 = Sunday, windows that cross midnight), the °F/°C deci rules, micro-degrees, `latlon_equal`, the S.4 mirror action, and the Pi's car-name normalisation |
| `log.json` | D.8 | The hash chain, batch checks, and a signed log |
| `checks.json` | I.3 | The full I.3 check order on raw req envelopes, with drop/final/accept and whether seq is persisted |
| `pi-logs.json` | `docs/sentry-usb-logs.md` 2 to 5 | The signed list of a log upload (type `files`): sealing, every refusal, the payload's and its parts' schema edges and sizes, a Pi pinned for two cars, the rule of file names, a whole request body, and the answers to uploads one after the other (marks, `lost`, bad parts, generations, kinds, upload numbers) |

## Format

Each file is one JSON object:

```
{
  "file": "envelope.json",
  "contract": "docs/car-control.md v1.3 2026-12-11",    (pi-logs.json: "docs/sentry-usb-logs.md v1.0 2026-12-19")
  "sections": "...",
  "about": "what the ops in this file mean, in a few lines",
  "fixtures": { ... shared inputs (keys, state) ... },
  "cases": [ { "name": "...", "op": "open", "in": { ... }, "out": { ... } }, ... ]
}
```

To run a case, call your implementation of `op` with `in` and compare the result with `out`. Compare the whole
object: key order inside objects doesn't matter, but every key and value does. Case names are unique within a file
and are only labels. If `out` has a key your op doesn't produce yet (for example the informative `message`,
`field`/`why`, `hashed_hex` or `legacy_verify_accepts`), compare at least `result`/`code`/`gate`/`action` and every
byte-level value. The hex, base64 and envelope strings must always match exactly.

**Informative keys** describe Sentry Mate or only help a reader; the other side need not produce or compare them:
`message`, `field`, `why`, `hashed_hex`, `hmac_msg_hex`, `legacy_verify_accepts`, and in the `verb` op `can` and `evidence`
(Sentry Mate's confirm engine, H.3), `was` (Sentry Mate's own history of the row) and the `rule` of each `args`
entry (Sentry Mate's internal spelling of the arg rule; the `args` cases test the rule itself). Every other key is
normative, the `name` and `required` of each `args` entry included. Sentry Mate's own run still compares whole
objects, `pi-extra/` included, so a Pi-only case should carry the informative keys too.

Byte inputs are given as `{"text": "..."}` (the UTF-8 bytes of the string) or `{"hex": "..."}` (raw bytes, used
for a BOM and invalid UTF-8).

### Keys and fixtures

| Name | Seed (hex) | Role |
|---|---|---|
| `sm` | `000102...1f` | Sentry Mate's signing key (signs `req`) |
| `pi` | `202122...3f` | The Pi's signing key (signs `res`, `status`, `log`, `sched`, `will`, and `files`) |
| `sm2` | `404142...5f` | A second SM key (rotate-key, wrong-kid cases; in `pi-logs.json` any other key) |

The public keys and kids are in each file's `fixtures`. Ed25519 signing is deterministic (RFC 8032), so `seal`
outputs must match byte for byte. Other fixtures: actor secret `a0a1...bf`, car `c1`, and the RFC 6238 SHA-1 car-code
secret `3132333435363738393031323334353637383930` ("12345678901234567890").

### Ops

- **key_text** `{side, seed}` → `{pub, text, kid, fingerprint}`.
- **parse_key_text** `{expect: sm|pi, text}` → `{result, message, pub?}`. Codes: `ok`, `is_sm_key`, `is_pi_key`, `bad_prefix`, `bad_base64`, `bad_length`, `not_a_point`, `non_canonical_key`, `weak_key`. The text is taken exactly: no trimming, and the prefix is case-sensitive.
- **check_public** `{pub (hex)}` → `{result}`. Checks run in this order: `not_a_point`, `non_canonical_key` (the encoding is not what the point recompresses to), then `weak_key` (small order). The decoding is `curve25519-dalek`'s (`CompressedEdwardsY::decompress`), which both sides use through `ed25519-dalek`. One case depends on it: "identity with the sign bit set" (x = 0 with the sign bit 1). dalek decodes it to the identity, whose canonical encoding differs, so the answer is `non_canonical_key`; a decoder that follows RFC 8032 5.1.3 step 4 to the letter would answer `not_a_point`. Both are refusals; the vector records dalek's word.
- **vin_h / actor / idem**: the B.1 helpers. `hashed_hex`/`hmac_msg_hex` are the exact input bytes. `key_format_ok` says whether SM's HTTP layer accepts the Idempotency-Key.
- **b64url_decode / b64url_encode / hex_decode / ulid / car_slug / car_slug_of_id / item_id / sched_id**: the B.1a encodings.
- **login_car** `{text}` → `{car}`: the car slug of a carlink broker login name (`^carlink-(c[1-9][0-9]{0,9})-[0-9a-f]{8}$`), or `null`.
- **spki_pin** `{text}` → `{pin}`: a pasted TLS pin (SHA-256 of the leaf's DER SubjectPublicKeyInfo) as stored, 64 lowercase hex, after removing `:` and ASCII whitespace and accepting either case; `null` when refused.
- **json** `{text|hex}` → `ok` or `refused` + `code` (`bom`, `bad_utf8`, `bad_json`, `duplicate_key`, `bad_number`, `number_out_of_range`, `lone_surrogate`, `too_deep`, `not_object`). Depth: at most 127 levels, the top object counting as level 1. That is exactly where `serde_json::from_slice` with its default recursion limit stops (it refuses 128), so a Pi parsing with serde_json and then applying the other rules agrees; the generator checks serde_json on the 127/128/129 edges.
- **schema** `{t, payload}` → the D.6 to D.9 schema check of a payload (after the D.1 parse): `ok`, or `refused` + informative `field`/`why`. A refused payload is dropped whole.
- **res_kept** `{verb, payload}` → for a `res` that passed `schema`: `sched` (the `sched` object SM keeps, or `null`) and `before`/`after` after SM's D.6 filter. `verb` is the verb of the command the result answers (SM knows it from the `id`).
- **seal** `{signer, t, payload}` → `{message_hex` (`"sentrymate-cmd/v1/" + t` ‖ 0x00 ‖ payload), `sig`, `envelope`, `envelope_len}`.
- **open** `{t (the topic's type), pinned | pinned_pub + pinned_kid, envelope}` → `ok` + `payload`, or `drop` + `code` + `detail`. The checks run in this order, the first failure answering:
  1. `too_large` (the whole MQTT payload over the type's cap);
  2. `bad_outer` with detail `json` (not a strict JSON object), `keys` (not exactly `v`, `t`, `kid`, `p`, `sig`), `v` (not the integer 1), `type` (`t`, `kid`, `p` or `sig` not a string);
  3. `wrong_type` (`t` is not the topic's type);
  4. `wrong_kid` (`kid` is not the pinned signer's);
  5. `bad_outer` with detail `p` (not strict base64url), then `sig` (not strict base64url), then `sig_length` (not 64 bytes);
  6. `bad_signature` (`verify_strict` with the pinned key);
  7. `bad_payload` (detail: the `json` code of the payload bytes);
  8. `bad_version` (payload `v` not 1).
  Every vector has a single fault, but follow this order anyway.
- **verb / name / args**: the registry (E.3). In `verb`, `can`, `evidence`, `was` and `args[].rule` are informative ("Format" above). `args` returns `bad_args` with an informative `field`/`why`; the Pi sends only `bad_args`. On `ok` it gives `tier`, `group`, `wake`, `pi_only`, `park_exempt`, `opening`, `est_ms` (D.3; `null` when no BLE send is made) and `resend` (I.5: `safe` or `once`; every powered motion is `once`).
- **cable_check** `{verb, charging_state}` (the GVD.Charge `charging_state` as the car names it; `null` when absent or the read failed) → `{result}`: `ok` or `precondition` (E.3: `charge-port-open` only on `Disconnected`, `charge-cable-unlatch` only on a plugged-in state; other verbs `ok`).
- **park** `{verb, args, bcs, drive}`: each read is `{"read":"ok","value":{...}}`, `{"read":"failed"}` or `{"read":"not_taken"}` → `{gate}`: `exempt`, `pass_asleep`, `pass`, `not_in_park`, `gear_unknown`, `precondition`.
- **fresh** `{accepted_ms, send_ms, bcs_finished_ms, drive_started_ms, drive_finished_ms}` (Pi ms on the monotonic clock, D.4; the drive times `null` when the gate needs no GVD.Drive read) → `{result}`: `ok`, `need_bcs` or `need_drive` (E.2 "Freshness at send": every read used finished at most 2000 ms before the send, exactly 2000 passes; GVD.Drive started strictly after `accepted_ms`). A stale read is taken again, never used.
- **heat_stop** `{how, bcs, drive, past_cap}` (reads as in `park`; `past_cap` absent means `false`) → `{stop}`: `send`, `release`, `retry`, `give_up` or `nothing` (E.2 stop rule for heating the Pi started). BCS asleep is always `nothing`: a sleeping car is not heating, so nothing is sent, the car is not woken, and the heating is recorded as ended. Otherwise `manual` is always sent (failed reads included). `climate`/`max` are sent only when GVD.Drive shows `P`, and released with nothing sent on any other good GVD.Drive read. A GVD.Drive read that failed or was not taken says nothing of the car: `retry` (nothing sent, the heating stays on record, the stop is tried again in 60 s), and once the heating is past its 2-hour cap (`past_cap`) `give_up` (nothing sent, the heating ends as an error).
- **totp / car_code / cc_rule**: B.5. `car_code` returns the slot after the check (`last_step`, `failures` as Pi ms, `locked_until_ms`). Compare the code in constant time and without stopping at the first matching step.
- **sched_message / days_active / days_to_protocol / f_from_dc / dc_from_f / micro_degrees / latlon_equal / mirror / car_name**: section S. `car_name` `{name}` → `{name}`: the name the Pi publishes for a car schedule (`null`: no `name` key).
- **entry_hash / log_batch**: D.8. Issues are reported as `<issue>@<n>`. An entry line over 2048 bytes is `bad_entry`.
- **i3** `{payload, envelope, state?, lookups?}`: the Pi's I.3 checks. `state` and `lookups` replace keys of `fixtures.state` / `fixtures.lookups`. `payload` is only for reading; the input is `envelope`. Out: `drop` + `check` (silent), `republish_cached`, `final` + `status` + `code` (sent as the only result), or `accept` + `tier` + `pi_only`. `persist_seq` is true when the seq check has passed, so last_seq is persisted before acting. `lookups.id_cache` is `no`, `in_progress`, `accepted`, `final` or `orphaned` (D.5); `idem_earlier` returns only ids that were accepted (refusals and I.3 `expired` record no `idem`).
- **files_seal** `{signer, payload}` → `{message_hex` (`"sentrymate-cmd/v1/files"` ‖ 0x00 ‖ payload), `envelope`, `envelope_len}`. The envelope is one line, without its line feed.
- **files_kid** `{envelope}` → `{kid}`: the kid an envelope line names, before anything is verified; `null` when the line is no envelope of type `files`.
- **files_open** `{pinned, pairings, envelope}` → `{result}`: `ok` + `upload` (the payload as read: an absent `boot` of a part is `null`, an absent `lost` is `false`), or the code of the HTTP answer: `bad_upload` + `detail`, `not_paired`, `too_large`. `pairings` is a list of `{car, sm_kid}`: the cars the key `pinned` is pinned for, each with the kid of Sentry Mate's key in its pairing. Only Sentry Mate runs it; a Pi may skip it. `detail` is informative here. Order: the size of the line, its shape (no line feed, the outer object, `t`, `kid`, `p`, `sig`), the kid, the signature (`verify_strict`), the payload (strict JSON, then the fields, then that a state file's `(name, gen)` comes once), the sizes it names (`too_large`), and then `car` and `sm_kid`.
- **files_payload** `{payload}` → the same for a payload that is sealed with the Pi's key and opened with it, for whatever `car` and `sm_kid` it names. A Pi can run it on what it builds.
- **files_name** `{text}` → `{ok}`: whether a file may have this name.
- **files_body** `{signer, payload, packed}` → `{body_hex, body_len, body_sha256}`: the whole request body: the envelope, a line feed, then the gzip streams given as hex in `packed`. `fixtures.unpacked` has the texts they unpack to, for a check of `sha256` and of the gzip reader; a Pi's own compressor may give other bytes for the same text, so compare only what is made from the given ones.
- **files_answers** `{uploads}` → `{answers}`: what a Sentry Mate that has had nothing from this Pi key for this car answers to these uploads, one after the other. A Pi runs it for the server it tests against, and Sentry Mate also against its real store.
  - An upload is `{n, files}`, a part of it `{name, kind, gen, from, to}`, with `lost: true` and `bad: true` where they are so (left out when false). What the payload has besides is free.
  - **The bytes of a part:** `fixtures.fill` (ASCII) over and over, counted from the start of the generation, the same for every file and generation: the byte at offset `i` is the one at `i` mod the length of `fill`. A part has those from `from` up to `to`, `to` not included, packed as one gzip stream, with its right `packed` and `sha256`.
  - **`bad: true`:** the part is made in the same way, but its `sha256` in the list is the one of other bytes. (A wrong length or a broken gzip stream must give the same answer.)
  - An answer is `{status: 200, n, files}`, each of `files` with `name`, `gen`, `confirmed` (counted after the whole upload), `code`, and `newest_gen` with `old_gen`; or `{status: 409, code: "old_upload", last_n, gens}`, where `code` is the one in the body's `error`. Left out of the body here: `ok`, `max_body`, and the `message` of an error.
  - What Sentry Mate has stored may be deleted between two uploads (by age, by size, by an admin): the answers stay the same.

## Ed25519: what both sides must refuse

Verification is `ed25519-dalek` `verify_strict` with the pinned key. A key both sides pin must also pass
`check_public`. `envelope.json` (`ed25519:` cases) and `fp.json` cover each of these:

- one bit flipped in R, in S, or in the payload;
- a signature over another tag (res bytes shown as status, a req signed under the res tag, no tag at all);
- S + L and S with the top bits set (non-canonical S);
- small-order R (the identity) chosen so that the cofactorless equation holds: `legacy_verify_accepts: true` shows a plain verify would accept it, so only the small-order R check refuses it;
- R = the identity encoded as y = p + 1. This R is small order too, so the case overlaps the one above; a large-order non-canonical R needs no vector, because every library refuses it by comparing the recompressed R with the bytes;
- weak pinned keys, one case for each of the 8 small-order keys, each isolating the check on the public key A: R = [r]B (canonical, large order) and S = r, with r searched until k = H(R ‖ A ‖ M) mod L is a multiple of the key's order, so [k]A is the identity and the equation holds for that message. `legacy_verify_accepts: true` on each proves that only the weak-key check refuses it;
- the same for a non-canonical pinned key (the identity encoded as y = p + 1);
- an all-zero signature.

`legacy_verify_accepts` is informative only and records what a non-strict verify (`ed25519-dalek` `verify`) would
answer. Don't implement anything that accepts those cases.

## Readings the vectors encode

Each of these is in the spec's prose (v1.1, extended in v1.2 and v1.3). If the Pi team reads one differently, raise it in
`docs/car-control-questions.md` rather than diverging.

**Encoding and envelope**

1. JSON depth: at most 127 levels (top object = 1), matching serde_json's default limit; deeper is `too_deep`.
2. Unknown keys: ignored at the top level of every payload and inside known nested objects (status `vehicle`, `bcs`, `session`, `warmup`; sched `car_read`). Refused inside `args` (`bad_args`), inside sched items, and in `cc` (exactly `slot` and `code`). The outer envelope has exactly its 5 keys. A `null` value counts as absent everywhere except in result `before`/`after` (D.1).
3. Key text is parsed exactly as given (no trimming, case-sensitive prefix); refusal order `not_a_point`, `non_canonical_key`, `weak_key`.
4. `vin_h` input: trim ASCII whitespace, upper-case, then exactly 17 ASCII letters or digits, else `bad_vin`.
5. ULIDs: only the D.5 regex; the first character is not limited to 0..7.
6. `sched-<n>` actor: 1 ≤ n ≤ u64 max; `sched-0` is refused.

**Results and status (D.6, D.7, S.5)**

7. An `accepted` result carrying any final-only key (`took_ms`, `woke`, `attempts`, `before`, `after`, `log_n`) is refused whole. A final needs `took_ms`, `woke`, `attempts`, `log_n ≥ 1` and `before`/`after` objects.
8. `before`/`after` values: bool, null, a short enum string, or an integer 0..=2^53−1 (these fields are not on D.1's list of fields that may be negative). Anything else, a negative integer included, is dropped by SM's filter; the result itself is not refused.
9. Result `sched`: checked and kept only on `done`, and on `refused` with `changed_on_pi`, of the S verbs (`sched-add`, `sched-edit`, `sched-delete`, `warmup-set`). There `ver ≥ 1` (S.2), `item` is an item id, and `read_back` may only be `false` and only on `done`. On every other result (`accepted` included) and for every other verb it is ignored without being checked: never a refusal, always dropped.
10. Status `allow` may hold only the 9 group names a Pi switch turns on (I.7): `security`, `access`, `charging`, `comfort`, `schedules`, `alerts`, `media`, `software`, `admin`. `basic`, `system`, `internal` or anything else refuses the status.
11. Status `warmup`: `state` is one of `off`, `not_configured`, `no_data`, `unplugged`, `not_in_park`, `outside_window`, `waiting`, `heating`, `cooldown`, `done`, `error`; `how` (`manual`, `climate`, `max`) is required while `heating` and refused in any other state; `msg` (at most 200 scalar values) only with `error`.
12. Status: every `vehicle` value may be `null` and a member the Pi has not read is absent; `gear_age_ms` only with `gear`; `doors_open` ≤ 15 (bit 0 driver front, 1 passenger front, 2 driver rear, 3 passenger rear); `car_code_slots` ≤ 16; `version` at most 32 characters; optional `relock_s` 30..=300. Senders omit empty optional fields (`busy`, `gear`); a receiver takes `null` as absent.

**Commands (I.3, E, B.5)**

13. Bad fields needed before the id-cache step (`v`, `car`, `vin_h`, `id`, `seq`) are a silent drop (`checks.json` `check`: `wrong_car`, `wrong_vin_h`, `bad_id`, `bad_seq`). Every other bad field is checked at its own I.3 step and answers `bad_args`: a missing `issued_ms`, `tier` outside 0..=2, a `tier` above the verb's, a malformed `cc`, a `verb` that is not a string.
14. I.3 order: envelope; car; vin_h; id and seq format; id cache (`in_progress` = silent drop, `accepted` or `final` = `republish_cached` of the latest cached result, `orphaned` = the restart answer `failed`/`internal`); seq replay (drop); `clock_unsynced`; `clock_skew` (> 5000 ms ahead); `expired` (now > deadline; now = deadline passes); verb name (`blocked_verb`, or `unknown_verb` for reserved, internal, unknown or unsupported); window (0 < deadline − issued ≤ the verb's window, else `bad_args`); actor; idem (absent exactly when the actor is `sys`); args; tier (`tier_too_low`); 14a the actor binding (`ping`, `cancel`, `log-sync`, `log-push-now` need `sys`, and `sys` is refused with any other verb; `rotate-key` needs a `u-` actor; a `sched-` actor is refused with a system verb, an S verb or a tier-2 command: `bad_args`); `cc` presence; `control_off` (`ping`, `cancel`, `log-sync`, `log-push-now` exempt); `group_off`; car code; `rate_limited` (a limit the owner set; never for `lock`, `trunk-stop`, `tonneau` stop, `warmup-test-stop`, `cancel`, `ping`, `log-sync` and `log-push-now`); `duplicate_of:<id>`; `busy` (Pi-only verbs are busy only when the schedule-store queue is full; `cancel`, `ping`, `log-sync`, `log-push-now` never). seq is persisted for every outcome after the replay check.
15. `wake` is refused `group_off` when the only group on is `schedules` (E.4: `schedules` never implies `basic`).
16. `cc`: on a T0/T1 verb it is `bad_args`. On a T2 verb a `cc` is always verified, even with the Pi's switch off; a T2 verb without `cc` is `car_code_needed` only when the switch is on.
17. Car code: ±1 step; the accepted step must be greater than the slot's `last_step`, and the greatest matching step wins; a reused step is a failure; a failure exactly 900 s old no longer counts; the 5th failure within 15 min locks the slot for 15 min (that answer is still `car_code_wrong`, and the failures are cleared); attempts while locked are not counted; the slot unlocks once now ≥ `locked_until`; an unknown slot is `car_code_wrong` and is not counted. First, the clock-step clamp: a failure stamped more than 900 s after now is re-stamped to now, and a lock is cut to at most now + 900 s; `last_step` never moves back. A verified step is used up at once, even when a later I.3 step refuses (the `car_code` lookup in `checks.json` has already updated the slot).
18. Park gate: a failed or missing BCS read is `gear_unknown`; a gear other than P/R/N/D (SNA, invalid, none) passes only if speed is absent or 0 and `user_present` is exactly false; P passes at any speed; media verbs while asleep are `precondition`; remote-start needs `locked` true and `user_present` false, checked after the gate; Pi-only cases, system verbs and `wake` are exempt; `sentry-off` and `warmup-test-stop` never wake and pass step 1 while asleep (the Pi then answers `done`/`already` with nothing sent); `speed` is max(|speed|, |speed_float|) and only exactly 0 is still. Freshness of the reads (op `fresh`): each read finished at most 2000 ms before the send, and GVD.Drive started strictly after `accepted` was published. Heating stops (op `heat_stop`): asleep, nothing to stop and nothing sent; otherwise `manual` always sent, `climate`/`max` only on a positive P reading, released only on another good reading, and tried again every 60 s while the gear can't be read, until the 2-hour cap.
19. Tier, group and wake by args: tonneau stop 0, close 1, open 2; sunroof close is T0 in `comfort`, vent/open T2 in `access`; climate-keeper `dog` is T1; `sched-edit` with `enabled:false` is T1; `sched-delete` is T1; `warmup-set` with `on:false` is T1. `battery_heat` items and `warmup-set` never wake, are Pi-only and are Park-exempt. `resend`: `once` for the verbs E.3 lists (`volume` with `delta`, `tonneau` open/close and every powered motion included), `safe` otherwise (`trunk-stop`, `tonneau` stop and the latch releases included).
20. Args: `volume` takes exactly one of `abs_x10` or `delta`, and `delta` is ±1; `cancel` takes exactly one of `ids` (1..=32, duplicates allowed) or `all:true`; `rotate-key`'s `new_kid` must equal kid(`new_pub`); `key-add` and `key-temporary` need an uncompressed P-256 point on the curve, a `role` (`driver`, `charging_manager`, `vehicle_monitor`) and a `form` (`ios_device`, `android_device`, `cloud_key`); doors are `driver_front`, `passenger_front`, `driver_rear`, `passenger_rear`.
21. Internal rows `charge-schedule-add` / `precondition-schedule-add` take the S.3 field set of their type plus `sched_id` (never `"0"`: the Pi chooses the id first), `name` included (the Pi writes it to the car).
22. `est_ms` (D.3) is per verb: 3000 for VCSEC verbs (wake `none`, and `wake` itself, `is_wake`), 5000 for infotainment verbs (wake `if_asleep`, the media verbs with wake `none_refused_if_asleep`, which never wake but need the infotainment session, and `sentry-off` and `warmup-test-stop`, `none_already_if_asleep`); `null` for system verbs and Pi-only cases. The wake sent before an infotainment verb uses that verb's 5000.

**Names and NFC**

23. Names are counted in Unicode scalar values as received, never normalised; SM sends names in NFC. Schedule names are 1..=40, `set-vehicle-name` 1..=20. Refused: Cc, Cf (Unicode 16.0 list), U+2028, U+2029, and all-whitespace names; an empty `name` is refused (omit the key instead). Leading and trailing spaces are allowed. `car_name` is the Pi's normalisation of a name the car reports (S.2).

**Schedules (S)**

24. `sched-add` and `sched-edit` carry the type's full field set (no partial edits). Charge items need at least one of `start`/`end`, and `start ≠ end`; charge and precond `days` is 0..=127 and 0 only with `one_time`. `battery_heat` (v1.2): `start`, optional `max_minutes` 5..=120, `one_time`, optional `times` (day keys `sun`..`sat`, values 0..=1439; in S command args only in canonical form, else `bad_args` with detail `not_normalized`; details are never result codes), optional `target_dc`/`start_below_dc` 0..=378 with `target_dc ≥ start_below_dc`, no `end`, no `how`. Warm-up (`wu`, `warmup-set`): `mode` `range`/`once`, `low_dc` −289..=267, `high_dc` ≤ 378 and ≥ `low_dc` + 27, `target_dc` 0..=378, `how` `manual`/`climate`/`max`, `start` ≠ `end`. `sched-delete` accepts only `ch-`, `pc-` and `bh-` items.
25. `sched` message: `tz` always required; `car_read` present exactly when `shared` is true, with `ok_ms` absent only when its state is `never`; `unaddressable` absent rather than 0; the optional top-level `pi_invalid` (how many of the Pi's own schedules fail S.3 and were left out of `items`) is an integer ≥ 1, absent rather than 0 and absent when `shared` is false; at most 64 items, unique and strictly in S.2 order (charge ids numerically), at most 20 `battery_heat` (`bh-` ids sort numerically) and exactly one `wu`; each item's `ver` is 1..=the list `ver`.
26. S.4 mirror: an `n` not above the last one is dropped; a higher `ver` replaces the mirror; the same `ver` with identical content is accepted; the same `ver` with other content, or a lower `ver`, is a conflict; with no mirror stored, the same `n` and `ver` as the last received is accepted (rebuild from the retained copy).
27. `days_to_protocol` is the identity (bit 0 = Sunday). **The Pi team must confirm this against vehicle-command's `days_of_week` before shipping**; if it differs, the vectors change. A window that crosses midnight belongs to the day it starts on.
28. Temperatures: conversions round half away from zero (dc −225 → −9 °F → −228 dc). A field the user did not touch is resent with its original dc value.
29. Coordinates: micro-degrees = the f32 widened to f64, × 1e6, rounded half away from zero (1/128 → 7813); two values are equal within 20 micro-degrees, inclusive.
30. Log: a batch has 1..=20 entries; entry 1's `prev` is 64 zeros; the hash covers the exact line bytes, so a re-serialised entry breaks the chain at the next entry.
31. Not in this crate: SM's own `amps` maximum for `set-charging-amps` (the car's live maximum, or 48 when unknown). The validator here is the Pi range 1..=80; SM's tighter limit is server work (J.5).

## Regenerating

The files are written by `crates/carlink/tests/vectors.rs`. Run
`CARLINK_REGEN=1 cargo test -p carlink -- --ignored regenerate` to rewrite them and `SHA256SUMS` (also after an edit
of this README, which `SHA256SUMS` covers); without `CARLINK_REGEN=1` the test
does nothing, so a run with `--include-ignored` never rewrites the files. A normal `cargo test -p carlink` fails if
the files differ from what the code produces, and runs every case again from its `in`. Where the spec states an
answer, the generator also asserts it, so a regeneration can't write a wrong answer into a file without failing.
