# Pi-only test cases

The Sentry USB Pi's own extra cases go here, one JSON file per topic, in exactly the format of the normative files
in `..` (`{file, contract, sections, about, fixtures, cases: [{name, op, in, out}]}`) and with the op names of
`../README.md`. They reach Sentry Mate through a Sentry Mate PR that copies the Pi repo's files here; Sentry Mate's
`tests/vectors.rs` (`pi_extra_vectors_pass`) then runs every case here as well. This folder (and `SOURCE`) is outside
the Pi CI's check that copied files equal the Sentry Mate commit. A case
whose `out` Sentry Mate computes differently is raised as a question on the spec; neither side changes its answer
to match until the question is settled.

Cases that need Pi-only inputs with no Sentry Mate op (for example read timings with `need_bcs`/`need_drive`
beyond the `fresh` op) stay in the Pi repo's own tests, not here.

## What the Pi's files add (Sentry USB)

The Pi's own cases from its v1.1 stand-in vectors, rewritten into this format for v1.2. Every case uses the
fixture keys and VIN of `..` where a key or VIN is involved. Cases that duplicate a case in `..` (the same op and the
same `in`) were dropped. 1,014 cases in all (727 from the stand-ins, 274 added for the S verbs and the `sched` message, 13
for v1.3.4):

| File | Cases | Ops | What it adds |
|---|---|---|---|
| `registry.json` | 235 | `args`, `name` | E.3/S.3 validator edges per verb (ranges, enums, unknown keys, wrong types, door names, `key-add` with `form`, names of 40/41), and the blocked, reserved (`nearby-chargers` included) and unknown names. The S verbs' args (S.3): `battery_heat` days 1..=127, `start`, `max_minutes` absent, `times` (keys, values, canonical form with and without `one_time`), `start_below_dc`/`target_dc`, the name rules (Cc, Cf, U+2028, spaces only); full field sets on `sched-edit` and `warmup-set` (also with `on:false` and `mode:"once"`), `type` against the id, `wu` refused, `sched-delete` ids, and the T0/T1, Pi-only and wake answers. |
| `park.json` | 178 | `park`, `fresh`, `heat_stop` | The Park gate for each gear, speed, occupancy and failed read, across the verb classes (VCSEC, infotainment, media, `sentry-off`, the Pi-only S cases); `remote-start`'s lock/occupancy table; the Pi's read timings as `fresh` cases. The S verbs: car-item edits (`charge`, `precond`, `lc`) gated, Pi-only edits (`battery_heat`, `warmup-set`) exempt in any gear and with failed reads, `warmup-test-stop`. The E.2 stop rule for R, N, Invalid, a failed BCS read with P, no drive read, asleep with unknown occupancy, and P while moving; failed and missing reads before and past the 2-hour cap (`past_cap`). |
| `sched.json` | 454 | `days_active`, `days_to_protocol`, `f_from_dc`, `dc_from_f`, `micro_degrees`, `latlon_equal`, `mirror`, `sched_message` | Every window shape (same-day and across midnight, each weekday, both edges), the S.4 mirror table (stored or not × `n`/`ver` below, equal, above × same or other content), coordinates and temperatures. The S.2 `sched` message: every item kind, `wu` (defaults, `once`, each `how`, a window across midnight, every field rule, one and only one, last), `battery_heat` (no `max_minutes`, `one_time`, `times` keys and values but not their canonical form, start-below, ids at the u64 edge), item order, item `ver`/`origin`/`at_ms`, list `origin`, `n`/`ver` 0, `tz`, sharing off, `car_read` states, and 64/65 items. |
| `encoding.json` | 116 | `b64url_encode`, `b64url_decode`, `hex_decode`, `ulid`, `car_slug`, `item_id`, `sched_id`, `json`, `schema` | Encoding edges, decimal `bh-` ids (v1.2), and the D.1 JSON edges with the v1.2 answers (negatives parse; depth 127 passes, 128 is `too_deep`). The status `warmup` block (S.5, `schema` with `t:"status"`): `how` refused in each of the other 10 states and required while `heating`, `msg` only on `error`, the required and optional members, `null` as unknown, an unknown key ignored. |
| `hash.json` | 13 | `vin_h`, `actor`, `idem` | Other VINs (whitespace, lower case), refused VINs, actors and idem keys. |
| `fp.json` | 11 | `parse_key_text` | Pasted-key refusals (wrong side, prefix, padding, non-canonical base64, length, whitespace, NBSP, ideographic space). |
| `log.json` | 7 | `entry_hash`, `log_batch` | The Pi's own log lines and their hashes, a whole batch, a re-serialised entry (chain break) and a missing entry (`wrong_n`). |

Not carried over from the stand-ins: the `nearby-chargers` args (the verb is removed in v1.2), the v1.1 shapes of
the battery-heat and warm-up args (`below_dc`/`stop_dc`, `how: battery`, `end`; `../registry.json` has the v1.2
ones), `key-temporary` (v1.2 adds `role`/`form` and a 90 s window), the hexadecimal `bh-` ids, the name cases
(32-character limit and NFC, the decomposed-é case included: v1.2 counts names as received), the `actor`/`idem`
format and ULID-generation cases (no op here), the Pi's `need_drive` timing with no drive read at all (the `fresh`
op cannot say that the gate needs one), and the TOTP, car-code presence and envelope cases (all already in `..`).

Every `out` here carries the informative keys too (`field`/`why` on an `args` refusal, `message` on a
`parse_key_text` refusal), because Sentry Mate's `pi_extra_vectors_pass` compares the whole object. The Pi's runner
compares these files exactly as well. The 274 S cases (appended at the end of `sched.json`, `registry.json`,
`encoding.json` and `park.json`) use only ops of `../README.md`; their `result`, `gate`, `stop` and the `args` answers
come from the spec (S.2, S.3, S.5, S.7, E.2, E.3). The 1,001 cases of then were run unchanged on a scratch copy of Sentry
Mate's own crate at `f2ad7d84729e936c21b9257deb70628d840d5ca1` and every `out` matches there, the informative
`field`/`why` words included (Q101).

**v1.3 (Sentry Mate `3b4b18b666dfece18963742d6482a481e773e90a`).** All 1,001 cases pass on the Pi against the v1.3
shared files, and every file names contract v1.3. Five cases changed with v1.3, none was added or removed:

- `park.json` `heat_stop: climate, asleep, user and lock unknown`, `heat_stop: climate, asleep, drive read failed`,
  `heat_stop: max, asleep, user and lock unknown` and `heat_stop: max, asleep, drive read failed`: `send` became
  `nothing` (Q105: a sleeping car is not heating; nothing is sent and the heating is recorded as ended).
- `park.json` `warmup-test-stop: asleep (woken, then P)` is now `warmup-test-stop: asleep, an older P read (never
  woken)`, and its `gate` became `pass_asleep` (Q110: `warmup-test-stop` never wakes, so a sleeping car ends the gate
  at step 1).

**v1.3.4 (Sentry Mate `f4c760facb3080ebad315af61011030264e709c8`).** A gear that can't be read no longer releases
`climate`/`max` (E.2). Four cases of `park.json` changed, `release` became `retry`:

- `heat_stop: climate, awake, no drive read`, `heat_stop: climate, no reads at all`, `heat_stop: max, awake, no drive
  read` and `heat_stop: max, no reads at all`.

13 cases are new, all with `past_cap`: for `climate` and `max` both reads failed (`retry`), and past the cap both reads
failed, no drive read in an awake car and no reads at all (`give_up`), `Invalid` (`release`) and asleep with a failed
drive read (`nothing`); for `manual` no reads at all past the cap (`send`).

Sentry Mate's copy has the four changed cases (1,001 cases); a Sentry Mate PR copies the 13 new ones.

Not covered here because no op of `../README.md` takes them: the S.3 conflict rule (`changed_on_pi`, `base_version`
above the Pi's `ver`) and the broker-URL preconditions, which need the Pi's stored list; they are in the Pi's own
tests (`crates/api/src/carlink/tests_sched.rs`).
