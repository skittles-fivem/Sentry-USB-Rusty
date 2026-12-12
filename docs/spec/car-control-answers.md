# Answers to the Pi team's questions (Q1 to Q121)

Contract: `docs/car-control.md` **v1.3, 2026-12-11**. Read this first. Each answer is short; the section named after **Spec:** is where the full rule now lives, and the spec wins if the two ever differ. The vectors in `crates/carlink/vectors/` were regenerated for v1.2 and again for v1.3 (Q99 to Q114, below). Q115 to Q121 (v1.3.2) change the prose only: same contract string, same vectors. Where a v1.3 answer changes an earlier one, the earlier one says so.

**Owner decisions.** A few answers pick a default that the owner may still change. They are marked **Default chosen, owner may change** and collected at the end. Build to the default. If the owner changes one, it comes back as a v1.2.x note.

**What "Pi:" means.** It lists the change the Pi branch needs. "None" means the branch already does it, or the answer only clarifies.

---

## Vectors

**Q1 — The normative vectors.**
- **What exists:** they are published in `crates/carlink/vectors/`. v1.2 had 10 files and 1,369 cases, plus `README.md`; v1.3 has 1,387 cases and adds `SHA256SUMS` (Q99).
- **What the Pi does:**
  - Copy every file except `pi-extra/` unchanged. The Pi repo is the source of `pi-extra/`; Sentry Mate's copy may be older.
  - Record the Sentry Mate commit in `vectors/SOURCE`. CI fails if a copied file differs from it; `SOURCE` and `pi-extra/` are not checked.
  - Run every case with the ops in `README.md` (`{name, op, in, out}`, comparing whole `out` objects).
  - Rewrite the stand-ins as Pi-only cases in `vectors/pi-extra/`, using the same case format and op names. A Sentry Mate PR copies them into its own `vectors/pi-extra/` (ask for it in the questions file, naming the Pi commit), and Sentry Mate then runs them too (`pi_extra_vectors_pass`). Any disagreement becomes a new question.
- **What a comparison by meaning found:**
  - These all agree: kid, fingerprint, `vin_h`, `actor`, `idem`, TOTP, the hash chain, dc/°F, micro-degrees, the windows, the S.4 mirror, the size caps, and the 117 shared args cases.
- **What the Pi must fix:**
  - Allow JSON depth 127, and refuse 128.
  - Treat negatives as a per-field schema rule (Q21), not a parser rule.
  - A media verb while asleep answers `precondition`.
  - Use Sentry Mate's codes:
    - fp: `is_sm_key`, `bad_prefix`, `bad_base64`/`bad_length`, `not_a_point`/`non_canonical_key`/`weak_key`. The identity key is `weak_key`.
    - envelope: `wrong_type`, `bad_outer` + detail, `wrong_kid`, `bad_payload`, `bad_version`.
    - json: `bad_number`, `number_out_of_range`, `bad_utf8`, `lone_surrogate`, `bad_json`.
    - wake: `none_refused_if_asleep`, `not_applicable`.
  - A malformed `cc` is `bad_args`, not a counted failure.
  - Drop the decomposed-é name case.
  - Adopt `checks.json`.
  - Replace the stand-in VINs with the fixture VIN `XP7YGCEK0RB000042`.
- **Spec:** header, B.1a "Vector files", I.8.

## Battery heat and warm-up (the Pi's design wins)

**Q2 — Battery-heat ids.**
- The id is `bh-<decimal>`: the Pi's u64 id. No leading zeros, never `0`, at most u64 max. It sorts numerically.
- The Pi chooses a new id before the write: max(Unix seconds, high-water mark + 1), then +1 while that id is in the store. The mark is persisted; at every load it becomes max(stored mark, highest `bh` id in the store), because the control folder is not backed up, a local reset wipes it and the Pi has no real-time clock. Unpair and pairing keep it.
- **Spec:** B.1a "Schedule item ids", S.2, S.3, I.1. **Pi:** the high-water mark, rebuilt from the store at load, and the in-use skip (as the branch's "+1 until unused").

**Q3 — Start plus `max_minutes`, no `end`.**
- Fields: `start` 0..=1439 and an optional `max_minutes` 5..=120.
- With no `max_minutes`, the car ends preconditioning by itself; the Pi stops it after 120 min at the latest.
- The start may be sent within [start, start + max or 120). The `days` bit is the day the start falls on.
- An `end` key is `bad_args` (detail `unknown_field`; details are never result codes, S.3).
- **Spec:** S.3 "`battery_heat` runs".

**Q4 — No `how` on battery heat.**
- It always uses manual battery preconditioning. A `how` key is `bad_args` (detail `unknown_field`).
- **Spec:** S.3.

**Q5 — `one_time` and per-day `times`.**
- `one_time` is required. A one-time schedule runs at its next start time on any day of the week (the Pi's model): `days` is ignored while `one_time` is true and kept only for switching back to weekly; on a day in `days` the start is `times[day]` or `start`, on any other day `start`. After the run, the Pi sets `enabled:false` (an `origin:"pi"` change).
- `times` keys are `sun`..`sat`; any other key is `bad_args` (detail `unknown_day`). Values are 0..=1439.
- In S command args, `times` must be canonical: only days set in `days`, no value equal to `start`, and not empty. Otherwise it is `bad_args` (detail `not_normalized`; the Pi may send the detail in `msg`).
- In a `sched` message only the keys and values are checked. The Pi re-normalises its stored items when it loads them.
- **Spec:** S.3 "`battery_heat` runs" and "Refusal codes and details", B.1a "Clock-of-day values". **Pi:** the load-time re-normalisation; `one_time` already runs on any day (`day_on`).

**Q6 — `target_dc`, `start_below_dc`.**
- Both are optional, 0..=378 dc, and `target_dc ≥ start_below_dc` when both are present.
- `start_below_dc` with no Sentry Mate broker URL saved is `precondition`, "Start-below needs the Sentry Mate connection on the Pi".
- **Spec:** S.3, B.1a "Temperatures". **Pi:** a one-time °F→dc migration, which runs again if only the old `_F` keys are present.

**Q7 — 20 battery-heat items.**
- At most 20 battery-heat items, and 64 items in all. The 21st add is `precondition` "Too many schedules".
- The worst-case `sched` fits under 64 KiB, with raw UTF-8 and also with full `\u` escapes (`envelope.json` proves both).
- **Spec:** S.2, S.3, D.1.

**Q8 — Names up to 40.**
- 1..=40 scalar values for every schedule type. An empty name means no `name` key; `name:""` is `bad_args`.
- The Pi stores an S command's name exactly as received, never trimmed.
- **Spec:** B.1a "Names", S.3. **Pi:** the character rules on its pages, and a one-time cleanup of stored names.

**Q9 — Warm-up `mode`.**
- `mode` is `range` or `once`, and is required.
- The `wu` defaults: `on:false`, `range`, 44/211/156 dc, `manual`, 300/480, days 127.
- **Spec:** S.3 "Warm-up defaults", S.6.

**Q10 — Warm-up temperatures.**
- `low_dc` −289..=267; `high_dc` ≤ 378 and `≥ low_dc + 27`; `target_dc` 0..=378. All three are always present.
- The minimum gap is 27, not 28, so every whole-°F pair 5 °F apart migrates validly.
- Only `low_dc`/`high_dc` may be negative.
- **Spec:** S.3, B.1a "Temperatures", D.1. **Pi:** the `_F`→dc migration, and the Pi page runs the same integer dc checks (ranges in dc, `high_dc ≥ low_dc + 27`) instead of its float °F rule (`high_f ≥ low_f + 5.0`, −20..=80), so the page never refuses a pair that `warmup-set` accepts (for example 33/38 °F).

**Q11 — Method names.**
- The values are `manual`, `climate` and `max`, in `warmup-set`, `wu` and status `warmup.how`.
- **Spec:** S.3, S.5, E.3 `warmup-test-start`.

**Q12 — Warm-up on needs the Pi's connection.**
- `on:true` with no broker URL is `precondition`, "Set up the Sentry Mate connection on the Pi first". `on:false` is always accepted.
- The broker settings are Pi-local and never on the wire.
- **Spec:** S.3. **Pi:** none.

**Q13 — Warm-up states.**
- There are 11 states: `off`, `not_configured`, `no_data`, `unplugged`, `not_in_park`, `outside_window`, `waiting`, `heating`, `cooldown`, `done`, `error`.
- `msg` is allowed only with `error`, at most 200 scalar values, and never contains credentials.
- **Spec:** S.5, D.7. **Pi:** map hyphens to underscores.

**Q14 — Test runs.**
- `warmup-test-start` and the Pi page's "Test now" are the same tracked run, using the saved `how`.
- It is refused when the car is positively unplugged.
- Heating already running:
  - the warm-up's automatic heating: `done`/`already`, nothing sent, and it stays automatic (`test:false`, no 30-min end; since v1.3.2 not under a hold, Q117);
  - a test run: `done`/`already`, it keeps its own end;
  - a battery-heat run holds `manual` and the saved `how` is `manual`: the test joins it (`done`/`already`, `test:true`, nothing sent);
  - a battery-heat run holds `manual` and the saved `how` is `climate`/`max`: the test starts its own method.
- It ends at the first of:
  - `high_dc` (range) or `target_dc` (once);
  - 30 min (monotonic clock);
  - an unplug;
  - leaving P (Q16).
- A test run SM started also ends on master off, unpair, a `cancel` naming its id (or `all`) and the D.3 stop flag: no further start, one stop under the E.2 stop rule.
- **Spec:** S.3, I.5, G.5, D.3. **Default chosen, owner may change:** see Q16; automatic heating stays automatic. **Pi:** the tracked run (the branch's test is a one-shot send today) with these end conditions.

**Q15 — Battery-heat "Run now"/"Stop" from Sentry Mate.**
- Not in v1: no S verb and no run state.
- An SM edit that changes anything other than `name`, a disable, or a delete of a schedule that is heating ends its run. A rename alone does not (as the branch's `runs_differently`).
- **Spec:** S.3, S.5. **Pi:** none.

**Q16 — Heating starts are gated; stops are not.**
- Every heating start the Pi sends passes the Park gate: automation, re-sends, battery-heat runs, Run now and tests. Unknown gear never starts heating.
- A start that fails the gate shows warm-up state `not_in_park` (for `not_in_park` and `gear_unknown` alike; there is no `gear_unknown` state).
- No wake loop: after a start of one occurrence failed the gate, the Pi wakes the car again for it only after a non-waking reading (CAN, the gate file, or GVD while already awake) shows P, and at most once per 10 min.
- A stop of heating the Pi started is not gated and never wakes the car. `manual` is always stopped. **Changed in v1.3 (Q105):** while BCS says asleep nothing is sent for any method. `climate`/`max` are stopped only when a read finished ≤ 2 s before the send shows P; anything else (R/N/D, SNA, no gear, a failed read) releases them with nothing sent (`park.json` `heat_stop`).
- **Spec:** E.2 "Pi-only edits while driving", S.5. **Default chosen, owner may change:** release `climate`/`max` in an awake car unless it is positively in P; the wake limit. **Pi:** route automation starts through the gate with the wake limit; the release rule (the branch currently stops all three); the `heat_stop` vectors.

**Q17 — Shared manual preconditioning.**
- If a battery-heat run holds the same method, `warmup-test-stop` sends nothing and answers `done`/`ok` "Heating continues for a battery-heat schedule".
- A test start while a run holds `manual` joins the run (`already`, `test:true`) only when the saved `how` is `manual`; with `climate`/`max` it starts that method (Q14).
- `warmup-test-stop` is confirmed by status `warmup.state`, not CAN.
- **Spec:** S.3, H.3, E.3. **Pi:** none.

**Q18 — Where the data lives.**
- Settings stay in `sentryusb.conf` and schedules in `/mutable/sentryusb-battery-heat.json`, and both are backed up.
- The control folder holds only the sync state, the id high-water mark and a snapshot of each Pi item as last published.
- Write order: data, then counters, then log, then `sched`, then final.
- A snapshot mismatch at start or before a publish is one `pi` change.
- **Spec:** I.9. **Pi:** the snapshot comparison.

## Car schedules

**Q19 — Car items that would break the message.**
- The Pi cleans each car name: it removes Cc/Cf/U+2028/U+2029 and cuts to **40** scalar values; empty means no `name`.
- Charge and precond `days` 0 is allowed only with `one_time`.
- Any car item still failing S.3 is hidden and counted in `car_read.unaddressable`.
- G.6 stays strict. (The question's 32 became 40, to match Q8.)
- **Spec:** S.2 "Car field values", B.1a, S.3. **Pi:** normalise in the read path.

**Q20 — Internal add rows.**
- They take the S.3 field set plus `sched_id`, which is never "0". `name` is included, because add-with-id replaces the whole schedule.
- `precondition-schedule-add` refuses `start`/`end`.
- Name write rule: if the name is unchanged after normalisation, the Pi writes the car's raw name back. Otherwise it writes the edit's name, and an absent name is written as `""`.
- **Spec:** E.3 notes, S.3 step 2.

## Envelopes, checks and caching

**Q21 — Negatives.**
- The parser accepts any integer in ±(2^53−1) at any depth up to 127.
- The schema allows negatives only at the named locations: `rssi`, charge/precond `lat`/`lon`, `volume.delta`, warm-up `low_dc`/`high_dc`, and status `pack_min_dc`/`pack_max_dc`.
- Unknown keys are ignored or refused whatever their value.
- **Spec:** D.1. **Pi:** move the negatives rule from the parser to the schema.

**Q22 — Missing fields.**
- A bad `v`/`car`/`vin_h`/`id`/`seq` is dropped silently. Every other bad field is `bad_args` at its own step.
- `clock_unsynced` (step 6) beats a missing `issued_ms` (step 7). An expired deadline beats a missing `verb` or bad `args`.
- **Spec:** D.2, I.3. **Pi:** move the missing-field check after steps 6 to 8.

**Q23 — System verbs with the master switch off.**
- `ping`, `cancel` and `log-sync` are exempt from step 16. `rotate-key` is not: it answers `control_off`, and SM shows how to finish the rotation.
- **Spec:** I.3 step 16, I.7, E.4, B.3.

**Q24 — When an `idem` is recorded.**
- Only on accept, and persisted before `accepted` is published.
- It blocks for 10 min (exactly 10 min no longer blocks). Refusals and I.3 `expired` record nothing.
- **Spec:** D.5. **Pi:** none.

**Q25 — Actor binding.**
- New step 14a:
  - `ping`/`cancel`/`log-sync` need `sys`, and `sys` is refused with any other verb;
  - `rotate-key` needs `u-`;
  - a `sched-` actor is refused with a system verb, an S verb or tier 2.
- **Spec:** I.3, D.2.

**Q26 — Car-code details.**
- Already settled in B.5, the same way as the Pi does it. Replace the stand-in `cc.json`.
- A malformed `cc` is `bad_args` and counts nowhere.
- **Spec:** B.5.

**Q27 — Caps.**
- Counted at accept only, for every accepted envelope, system verbs included.
- `cancel` is counted but never refused. `ping` and `log-sync` are capped.
- `access_used_hour` counts accepted opening-verb envelopes.
- **Spec:** I.4, I.3 step 19, D.7.

**Q28 — Log entry kinds.**
- The kinds are `cmd`, `dropped`, `kill`, `pair`, `rotate`, `relock`, `car_code`, `boot` and `sched`, with exact fields.
- Optional fields are omitted, never `null`. A line is at most 2048 bytes.
- SM checks only the chain fields and the size.
- **Spec:** D.8.

**Q29 — How much `log-sync` sends.**
- At most 200 entries per request, in batches of up to 20 entries and ≤ 24576 bytes, at most 1 batch per second.
- SM expects entries up to E = min(start + 199, the status `log_n` when it asked), where start is `from_n` or the first batch's higher `first_n`; once it holds E it asks again at once, so there is no 30 s stall per 200 entries. The Pi needs no end marker.
- **Spec:** D.8 `log-sync`. **Pi:** the 200 cut.

**Q30 — The queue across a restart.**
- The schedule-store queue is in memory only and never resumed.
- Entries dropped while the Pi runs (by `cancel` or master off) each get `cancelled`/`cancelled`, nothing written.
- Every id received without a final gets the restart answer at start.
- **Spec:** E.2, I.5, G.5, D.3.

**Q31 — When `sched` `n` resets.**
- At unpair and at every local pairing; never otherwise.
- **Spec:** S.2.

**Q32 — `tz` with no IANA name.**
- No POSIX strings. `Etc/UTC` only when the zone really is UTC (while `shared` is false it may be a placeholder, Q113).
- If the Pi cannot name its zone, it treats `schedules` as off (`shared:false`, S verbs `group_off`).
- **Spec:** S.2. **Pi:** implement this; `tz` is always required.

**Q33 — ULIDs.**
- Only the regex; there is no first-character limit.
- **Spec:** B.1a. No change.

**Q34 — `sentry-off` wake.**
- New wake class `none_already_if_asleep`. It never wakes. (Since v1.3 `warmup-test-stop` has it too, Q110.)
- Asleep gives `done`/`already` with `before`/`after` `{sentry_on:false}` (from the sleep state: the stated exception to "GVD keys are `null` while asleep" and "`after` is `{}` when nothing was written"), `attempts:0` and nothing sent. Awake is an infotainment send with `est_ms` 5000. The hold is still written, and kept: the I.6 Undo never removes a hold after a `done`.
- **Spec:** E.1, E.3 "State key values", I.5, I.6, D.3, D.6. **Pi:** keep the hold on this `done`.

**Q35 — Id cache size.**
- Keep an entry while it is among the newest 512 **or** younger than 24 h.
- Never evict an id in process. The hard cap is 4096.
- **Spec:** D.5.

**Q36 — `null` in examples.**
- Senders omit empty optional fields (`busy`, `gear`/`gear_age_ms`, `cc_slot`), and receivers accept `null` as absent. `before`/`after` keep their exception.
- **Spec:** D.1, D.7, D.8.

**Q37 — Park-gate timing.**
- Each read must finish ≥ send − 2000 ms; exactly 2000 passes.
- GVD.Drive must start strictly after `accepted` was published.
- A stale read is taken again.
- Every time here is on the monotonic clock (`CLOCK_BOOTTIME`), so a wall-clock step cannot make a stale read look fresh.
- **Spec:** E.2, D.4, `park.json` `fresh`. **Pi:** use the monotonic clock for read times, `accepted_sent_ms`, retry waits and relock windows.

**Q38 — A code used before a later refusal.**
- A verified step is used up at once, even if caps, `duplicate_of` or busy then refuse. The UI says "Wait for a new code".
- **Spec:** B.5, H.2.

**Q39 — The id-cache states.**
- The states are `no`, `in_progress` (silent drop), `accepted` (re-publish), `final` (re-publish) and `orphaned` (restart answer).
- A duplicate gets the latest cached result.
- **Spec:** D.5, I.3.

**Q40 — Window ends, floats, tolerance.**
- Already settled: start is inclusive, end exclusive; f32→f64×10^6 rounded half away; within 20 µ° (inclusive) counts as equal.
- **Spec:** B.1a. No change.

**Q41 — The clock steps back.**
- Stamps more than one window ahead are re-stamped to now. A lock is cut to now + 15 min.
- `last_step` never moves back.
- **Spec:** I.4, B.5.

## Pairing, link and storage

**Q42 — What unpair and a re-pair reset.**
- The exact wipe, set and keep lists are in I.1. Unpair and pairing set the master switch and every group off.
- A repeat pairing is unpair then pair, so the car-code slots are wiped and everyone enrols again.
- **Spec:** I.1, B.2. **Default chosen, owner may change:** wipe (the alternative is to keep the slots when the re-pair is with the same `sm_kid`). **Pi:** the repeat-pairing wipe.

**Q43 — Where the VIN comes from.**
- From the VIN the BLE car key is paired with. With none, pairing is refused.
- While that VIN does not match the paired `vin_h`, every verb except `ping`/`cancel`/`log-sync` is `control_off`.
- **Spec:** B.2, I.1. **Pi:** the mismatch gate and a test.

**Q44 — The car slug.**
- The slug is pasted on its own.
- The login name format is normative: `^carlink-(c[1-9][0-9]{0,9})-[0-9a-f]{8}$`. The Pi pre-fills the slug from it and refuses a mismatch.
- **Spec:** B.1a, B.2. Vectors: `encoding.json` `login_car`.

**Q45 — TLS pin.**
- SHA-256 of the leaf's DER SubjectPublicKeyInfo, as 64 lowercase hex characters. Parsing removes `:` and whitespace and accepts either case.
- A pin replaces the CA, name and date checks.
- Certificate renewal warns while any car is paired.
- **Spec:** B.1a, B.2, I.2, G.1. Vectors: `spki_pin`.

**Q46 — Resends with `clean_session=1`.**
- Nothing is resent within a connection; a PUBACK missing for 30 s closes it.
- Every new connection re-publishes the unacked `res`, then the unacked `log`. DUP is informational.
- SM ignores identical log entries; the same `n` with different bytes is `pi_log_gap`.
- **Spec:** I.2, D.8. **Pi:** re-publish at every connect.

**Q47 — The receipt cannot be saved.**
- No answer and no PUBACK; the Pi closes the connection.
- **Spec:** D.3.

**Q48 — `allow` order.**
- Not significant; `allow` is a set.
- **Spec:** D.7.

**Q49 — A status from a build without the executor.**
- Allowed. Members that were not read are absent, and `verbs` lists the system verbs only.
- **Spec:** D.7. Vectors: `schema`.

**Q50 — `dropped` pace.**
- At most one per 60 s, with `count`, `from_ms`, `to_ms` and `reasons` (keys are the `checks.json` silent-drop check names, `in_progress` included).
- **Spec:** D.8, I.3.

**Q51 — Overlapping `log-sync`.**
- Each one gets its own final at once, and a newer one replaces the owed range.
- SM keeps only one outstanding per car, and asks for the next range as soon as it holds the end it expects (Q29).
- **Spec:** D.8.

**Q52 — `rotate-key` details.**
- The same key gives `already`.
- Crash-safe order: new `last_seq`, then pin, then forget the old.
- Kept: switches, codes, caches and counters.
- SM answers `busy` while a rotation is in flight.
- **Spec:** B.3, G.2.

**Q53 — "Synced".**
- It means synced now, checked per envelope and per status. "An NTP daemon disciplines the clock" means exactly this "synced now", so the Pi may step from the car's clock exactly while unsynced (an `ntpd` with no internet counts as unsynced).
- **Spec:** D.4, I.7.

**Q54 — The link with the master switch off.**
- The Pi stays connected with a status. Only `ping`/`cancel`/`log-sync` run; every other verb is still answered, with a signed `refused`/`control_off`.
- Schedule sharing needs the master switch **and** `schedules` on.
- **Spec:** I.7, S.2. **Default chosen, owner may change:** share only with the master switch on.

**Q55 — The Pi key at a re-pair.**
- Kept. It is generated only if missing.
- **Spec:** B.2, I.1.

**Q56 — One combined pairing text.**
- Not in v1. Each value is shown and pasted on its own.
- **Spec:** B.2. **Default chosen, owner may change:** no combined text in v1 (a later `smpair1:` format could add one).

**Q57 — `prev_conn`.**
- The Pi's latest connection whose first status got a PUBACK.
- SM matches it against the latest status it verified.
- **Spec:** D.7, C.2.

**Q58 — Restart answer without a repeat.**
- At start the Pi answers every id that has no final. `took_ms` is clamped at ≥ 0. SM shows "May have happened".
- **Spec:** D.3, H.2.

**Q59 — Finals never acknowledged.**
- Marks are persisted, and those finals are re-published on every new connection.
- **Spec:** I.2, D.5.

**Q60 — A rotation learnt from status.**
- A verified status with the new `sm_kid` counts as the acknowledgement.
- **Spec:** B.3.

**Q61 — Which "NTPSynchronized".**
- systemd's rule: `adjtimex` ok and `maxerror` < 16 s.
- Never step a clock while it is synced ("disciplined" = `NTPSynchronized=yes` now); stepping from the car's clock is allowed exactly while unsynced.
- **Spec:** D.4. **Pi:** fix the hourly `ntpdig -S` step.

**Q62 — Storage failure after the receipt.**
- Treated like a restart: stop, close, and answer at the next good start. The Pi never publishes a result it has not persisted.
- Nothing more goes to the car except two sends in the safe direction: a running relock watch still locks, and heating the Pi started is stopped under the E.2 stop rule. An SM-started test run ends.
- **Spec:** D.3, D.5, I.6. **Default chosen, owner may change:** the relock and heating stops still go out.

**Q63 — Groups after unpair or pairing.**
- All off. A group can always be turned off locally.
- **Spec:** B.2, I.1, I.7. (Car-code slots at a re-pair: Q42.)

**Q64 — An unreadable control state.**
- The Pi stays off and offers a local "Reset Sentry Mate control". The log and key are kept, or renamed aside.
- The reset is logged as `pair` `what:"reset"`. A log renamed aside is replaced by a new one starting at `n` = 1 with `prev` = 64 zeros.
- At every pairing SM starts a new log segment and checks the chain only from the first entry after the pairing, so a restarted log is shown as a new segment, never `pi_log_gap`.
- **Spec:** I.1, D.8 "A new log". **Pi:** use `reset`; start a replaced log at `n` = 1.

## Execution

**Q65 — `attempts`.**
- Frames of the verb's own action written to the car. The automatic wake is not counted; for `wake` itself it is.
- **Spec:** D.6.

**Q66 — Retries.**
- At most 3 tries.
- The "not run" list is retried for every verb.
- MessageFault `TIMEOUT`/`INTERNAL` mean "no usable answer". Such a send is resent only for `safe` verbs; `once` verbs end `failed` "it may have happened".
- Every powered motion is `once` (`trunk-open`/`-close`, `door-open`/`-close`, `tonneau` open/close, `sunroof`, `windows-vent`/`-close`, `charge-port-close`): a resend after a lost answer could restart a motion a person or the pinch protection stopped. Stops and latch releases stay `safe`.
- **Spec:** I.5, E.3 "Resend class". Vectors: `resend` in every `args` case. **Pi:** reclassify `TIMEOUT`/`INTERNAL`; mark the powered motions `once`.

**Q67 — `already`.**
- The command is still sent, except in the nothing-sent cases D.6 lists (`wake` when awake, `sentry-off` while asleep, the `warmup-test-*` joins and stops). `already` when `before` held the target, or the car gave an "already" reason.
- The target per verb is listed in D.6 "The target" (the same map as the branch's `verbs.rs`); verbs without one get `already` only from the car. SM only displays it.
- **Spec:** D.6.

**Q68 — `cancel` after a send.**
- `done` if a frame was answered OK.
- `failed` if the last frame got no usable answer.
- Else `cancelled`.
- **Spec:** I.5. **Pi:** fix `send_loop` (no `cancelled` after an unknown send).

**Q69 — Drive read right after a wake.**
- One re-read after 1000 ms, only within the deadline including `est_ms`.
- **Spec:** E.2 step 3. **Pi:** fix the deadline check.

**Q70 — Which speed.**
- max(|speed|, |speed_float|). Only exactly 0 is still; NaN counts as moving.
- **Spec:** E.2 step 2. Vectors: speed −0.4. **Pi:** use the max.

**Q71 — `charge-cable-unlatch`.**
- Sent as `ChargePortDoorOpen`, after a GVD.Charge read shows a plugged-in state. Phase P2.
- Because `charge-port-open` (T0) sends the same car message, it now needs its own GVD.Charge read showing `Disconnected`; a plugged-in, `Unknown` or unreadable state refuses `precondition` with nothing sent. Otherwise a T0 click could release the cable and stop charging, bypassing the T1 tier.
- **Spec:** E.3, I.5. Vectors: `registry.json` `cable_check`. **Pi:** a GVD.Charge pre-read for `charge-port-open` (today it has `Pre::None`) and a test.

**Q72 — Door names.**
- `driver_front`, `passenger_front`, `driver_rear`, `passenger_rear`. `doors_open` bits follow the same order.
- SM confirms by drive side: the registry lists both sides' door signals (`VCLEFT_*` and `VCRIGHT_*`) and SM picks the pair.
- **Spec:** E.3, D.7, H.3.

**Q73 — `key-add`.**
- Only the unsigned card-tap flow. New required `form` ∈ `ios_device`/`android_device`/`cloud_key`.
- WAIT leads to polling. The finals are listed.
- **Spec:** E.3.

**Q74 — `key-temporary`.**
- Adds `role` and `form`. `addImpermanentKey` with the card-tap flow, window 90 s.
- **Spec:** E.3.

**Q75 — `key-remove` checks.**
- The Pi reads the whitelist and refuses its own key, an unreadable list, a missing key, or a role that cannot be removed.
- **Spec:** E.3.

**Q76 — `nearby-chargers`.**
- Removed from v1 and reserved (`unknown_verb`).
- **Spec:** E.3 notes. **Default chosen, owner may change:** drop it from v1.

**Q77 — Model X.**
- The 4th VIN character is `X`.
- **Spec:** E.3 `auto-secure`.

**Q78 — `battery-precondition`.**
- `ManualPreconditioningAction`. The `precond_on` mapping is given.
- **Spec:** E.3.

**Q79 — State key values.**
- A full table. Four keys are always `null` over BLE. `update_state` adds `none`.
- **Spec:** E.3 "State key values". **Pi:** `none` for "no update".

**Q80 — `manual_override`.**
- Always `false`.
- **Spec:** E.3 notes.

## Side effects

**Q81 — Auto-relock.**
- The full rules are in I.6.
- `relock_s` 30..=300 is reported in status.
- **A cancel never ends or prevents a watch.** Master off and unpair do end it, with no send; each dropped watch gets its own `relock` entry `failed` with `dropped` (`master_off`, `unpaired`), and the Pi UI says "may be unlocked". The D.3 stop flag does not end a watch: the lock still goes out.
- Window, polls and retries are timed on the monotonic clock.
- **Spec:** I.6, D.3, D.7, D.8, G.5. **Default chosen, owner may change:** cancel never stops the relock; master off and unpair do (no send, visible note). **Pi:** a cancel must not end the watch.

**Q82 — Remote-start re-lock.**
- R, N or D ends the watch. `user_present` does not stop this lock.
- **Spec:** I.6. **Pi:** end on R/N too, and ignore `user_present`.

**Q83 — The Sentry hold.**
- It is written once, before the first send. It is undone only for this command's own hold, only when the final is not `done` and nothing ran. A `done` (the asleep `already` included) always keeps it.
- It is cleared by `sentry-on` `done`, the Pi UI, or R/N/D after `set_ms`.
- **Spec:** I.6.

**Q84 — `before`/`after` sources.**
- Order: wake, then pre-reads, then `before`, then gate, then send, then `after`.
- Sources are in the E.3 table.
- **Spec:** I.5, E.3.

**Q85 — BLE health.**
- No key gives `no_session`; down or paused gives `ble_down`. Nothing is sent.
- **Spec:** D.6, D.7.

**Q86 — VCSEC WAIT.**
- Never `done`. It counts as "no usable answer", except for key adds (card tap).
- **Spec:** I.5.

**Q87 — A damaged hold file.**
- The file's presence is the hold.
- **Spec:** I.6.

**Q88 — `wake` with an unknown BCS.**
- Only AWAKE gives `already`. Otherwise the Pi sends the wake and polls.
- **Spec:** E.3 `wake`.

**Q89 — What counts as a try.**
- Writes, connect failures and handshake failures count. Guard refusals do not.
- **Spec:** I.5.

**Q90 — The `relock` entry.**
- Fields: `id`, `why`, `status`, `code` and `attempts`, with the outcomes listed, plus the optional `dropped` (`master_off`, `unpaired`, `restart`) on a watch that ended without locking, so the chain always records "the car may be unlocked". `kill` gains `what:"unpaired"` and lists the ids it ended; it carries no relock text.
- **Spec:** D.8, I.6. **Pi:** start the watch after a cancelled-but-done unlock; use `already`; write `dropped`.

**Q91 — Which hold a failed `sentry-off` removes.**
- Only its own, and only when its final is not `done` (Q83).
- **Spec:** I.6.

**Q92 — "Left P" readings.**
- Only readings made after the watch started count.
- There is a fresh check before every relock try.
- **Spec:** I.6.

**Q93 — Removable roles.**
- Driver (3), vehicle monitor (5), charging manager (6) and guest (8).
- **Spec:** E.3 `key-remove`.

**Q94 — Waking for an action that won't fit.**
- The wake is sent only if the action still fits. The AWAKE poll stops at deadline − `est_ms`.
- **Spec:** D.3.

**Q95 — "Already" reasons.**
- `already` (any verb), `is_charging` (charge-start) and `not_charging` (charge-stop). Everything else is `car_refused`.
- **Spec:** D.6.

**Q96 — A late cancel of `remote-start`.**
- The re-lock watch still starts.
- **Spec:** I.6.

**Q97 — "A lock arrives".**
- An SM `lock` ending `done`, or BCS reading locked.
- **Spec:** I.6.

**Q98 — Relock across a restart.**
- Watches survive, for at most 15 min. The age is checked after NTP sync, on the synced clock, right before the watch resumes; the Pi waits for sync at most 15 min (monotonic) after the service starts. An older or disallowed record is dropped, with a `relock` `failed` entry `dropped:"restart"`.
- **Spec:** I.6. **Pi:** the age limit checked after sync, and the drop entry.

---

## Schedule sync build (Q99 to Q114, answered in v1.3)

**Q99 — Checking the copied vectors.**
- The Sentry Mate repository is **public**, not private. The Pi's CI can fetch the commit in `vectors/SOURCE` with no credentials (for example `https://raw.githubusercontent.com/<owner>/<repo>/<commit>/crates/carlink/vectors/<file>`) and compare the bytes. That is the check; also require the commit to be on Sentry Mate's `main`, because GitHub serves commits of forks under the same address.
- `SHA256SUMS` is added as proposed (`sha256sum` format, `README.md` and the 10 `.json` files, over the LF bytes git stores), written by the regenerate step and checked by `vectors_are_current`. It travels with the files, so it proves a whole copy, not the right one.
- The Pi's 11 hashes for `f2ad7d84729e936c21b9257deb70628d840d5ca1` are **confirmed**: all equal the LF contents stored in git at that commit.
- **Spec:** B.1a "Vector files", I.8, `vectors/README.md`. **Pi:** fetch and compare in CI; keep the manifest as the offline check; `SHA256SUMS` is a copied file like the others.

**Q100 — Keys that only describe Sentry Mate.**
- Accepted: in the `verb` op `can`, `evidence`, `was` and `args[].rule` are informative, like `message` and `field`/`why`. Every other key is normative.
- **Spec:** `vectors/README.md` "Format", B.1a. **Pi:** none.

**Q101 — The `pi-extra/` cases.**
- Copied unchanged from the Pi's commit `8756fd7`: 7 files, 727 cases, and the README section. Run in `pi_extra_vectors_pass`: **all 727 agree, none differs**, also after the v1.3 changes. The data is made up: both VINs in `hash.json` fail the VIN check digit, and the coordinates are city centres.
- The Pi repo stays the source of `pi-extra/`: a re-copy of the vectors must leave it out, or Sentry Mate's older copy could replace newer Pi cases without CI noticing.
- **Spec:** B.1a. **Pi:** none now; ask for a new copy when the schedule-message cases are written.
- **Copied again for v1.3.2**, unchanged, from the Pi's commit `c6c3e50`: the same 7 files, now 1,001 cases (274 more, for the S verbs, the `sched` message and the status `warmup`), and the README. **All 1,001 agree, none differs.** The new data is made up too.

**Q102 — `update_state` when the car says `Unknown`.**
- `null`, as the Pi does. `none` only when the read worked and carries no status at all; a status the Pi does not know is `null` too.
- **Spec:** E.3 "State key values". **Pi:** none.

**Q103 — No BLE car key after pairing.**
- Accepted: the same gate, with msg "The Pi has no BLE car key; set one up for this car".
- **Spec:** I.1. **Pi:** none.

**Q104 — The car's answer to the key-card request.**
- Option (b). No answer frame decides the result, because none can be matched to the request; only the whitelist does. `car_refused` is dropped for `key-add` and `key-temporary`. Calling a stray error a refusal could hide a key that a later tap still adds. An error heard within 5 s may be quoted in `msg`.
- **Spec:** E.3 `key-add`, D.6, I.5. **Pi:** WAIT, OK and ERROR all lead to polling; the new timeout text. The verbs stay off until a field test.

**Q105 — A heating stop on a sleeping car.**
- Accepted: send nothing, never wake, record the heating as ended, for every method. Only a positive ASLEEP read for this stop counts; UNKNOWN or a failed read does not (then `manual` is sent, `climate`/`max` follow the gear rule).
- The vector changes, so it no longer says `send` for something that sends nothing: `heat_stop` answers `nothing` while asleep.
- **Spec:** E.2 stop rule, `park.json` `heat_stop`. **Pi:** `park::heat_stop` gets the third answer; `stop_on` already behaves this way.

**Q106 — Car schedules edited on the Pi's own page.**
- **Not accepted as proposed:** these edits are Park-gated too. They are car sends, and "Pi-only edits in any gear" covers only what the Pi itself stores. Little is lost, because the car's screen and the Tesla app still edit schedules while driving.
- The rest is accepted: S.3 step 2 with `origin:"pi"`, the explicit "Wake and load" button, at most 2 s for the Bluetooth slot, and not recording an unlocked read that a write overtook. The page says "Saving will wake the car" first. Nothing is queued or repeated later.
- Added, because a page edit has no `base_version` or deadline of its own: the page sends the list `ver` it was loaded with (the normal conflict rule, before the wake and after the fresh read), and nothing is sent more than 75 s after the click. The gate's drive read starts after the click.
- **Spec:** E.2, S.2, S.3 step 2, S.7, I.9. **Default chosen, owner may change.** **Pi:** add the E.2 gate, the version check and the deadline to the page's add, edit and delete of car schedules, paired or not.

**Q107 — `plugged_in` with an old reading.**
- Accepted: `null` unless the reading is current enough for the warm-up to act on.
- **Spec:** S.5. **Pi:** none.

**Q108 — A stored battery-heat schedule that fails S.3.**
- Accepted: kept in the file, never run, left out of `items`, shown on the Pi page as "Needs fixing". Hiding it silently would mislead, so the count is **required**: top-level `pi_invalid` (≥ 1, absent rather than 0, absent while not shared).
- Hidden schedules count towards the limit of 20, so fixing one can never make the list too long to send; valid ones beyond the first 20 are hidden and counted the same way.
- `wu` is never left out: settings that fail S.3 are switched off with the bad values replaced by defaults (the Pi does this).
- Sentry Mate's `GET …/schedules` passes the count on, so the tab can show it.
- **Spec:** S.2, B.1a, G.1, S.6, `sched.json`. **Pi:** send `pi_invalid`, publish when it changes, and count hidden schedules in the add limit ("Too many schedules", not an internal error).

**Q109 — `lc` and `ld` share one car field.**
- Accepted: the other item's change belongs to the same `origin:"sm"` version, and success is judged on the edited item only.
- Added: the pair also shares the conflict rule. An edit of either conflicts when either one changed after `base_version`, since it can switch the other off.
- "Present" means GVD.Charge carries the mode and every field the item needs; a missing value is never guessed. The two are published **together or not at all**, so an edit can never switch off one that is hidden. With neither in the list, the tab says where to look instead.
- **Spec:** S.1, S.3, S.6. **Pi:** when `lc`/`ld` are built.

**Q110 — Test-verb answers without a wake.**
- Accepted, with one guard: a record of heating does not count while the car sleeps. So:
  - `warmup-test-stop` with no warm-up heating on record: answered from the record, no read of the car, no Bluetooth needed. A start with nothing on record takes the normal order.
  - Otherwise read BCS first (never wakes), also before "Heating continues for a battery-heat schedule".
  - Asleep: **every** heating on record has ended, battery-heat runs included; a stop is `done`/`already` with nothing sent, and a start goes on as a new start (wake, plug check, gate). An old battery-heat run left on record could otherwise keep the new test's stop from being sent.
  - Awake: the record answers ("already", join, "Heating continues"), or the stop goes on to the gate and the off.
  - A failed read: `refused`/`gear_unknown`, no wake, nothing sent, the record kept. UNKNOWN is the same for a start; for a stop it counts as not asleep (E.2), so a stop can still reach the car.
- Both verbs always report `warmup_state` in `before` and `after`, also with nothing sent (the Pi does this today).
- `warmup-test-stop` therefore never wakes, and its wake rule becomes `none_already_if_asleep`.
- **Spec:** E.1, E.2 "Answers before the wake" and stop rule, E.3, I.5, S.3, `registry.json`, `park.json`. **Pi:** replace the wake-first order; new wake rule in the registry.

**Q111 — Automatic heating after "Stop heating".**
- Accepted and made a little stricter: no automatic start or 20-min re-send until the window's next occurrence. It also holds when the heating stopped was a **test run** (else the automation could restart it 30 s later), and from the moment the Stop is taken (right after `accepted`, before the Bluetooth check), whatever its final is. It survives a restart; saving settings does not lift it.
- The record decides: a Stop on a sleeping car with heating on record sets the hold too. So does a `cancel`, master off, unpair or stop flag that ends a test run.
- It only blocks new automatic starts and re-sends. After a failed or refused off the status stays `heating` and the heating keeps its own limits; Sentry Mate never shows such a Stop as confirmed. The Stop is not repeated by itself.
- New optional status field `warmup.held` (`true` while it holds), so Sentry Mate can say "Stopped until the next window" instead of a plain "Waiting".
- "Start heating", "Test now" and battery-heat schedules still work.
- **Spec:** S.3 `warmup-test-stop`, S.5 `waiting` and `held`, H.3, I.5. **Default chosen, owner may change.** **Pi:** save the mark right after `accepted`, for test runs and their cancel too; keep `heating` after a failed off; send `held`.

**Q112 — The conflict check before the wake.**
- Accepted. A conflict found in the Pi's own list is final, because a read only adds newer versions. "Too many schedules" is answered before the wake too: an out-of-date count can only refuse an add once too often, never send one wrongly. The same goes for a `base_version` above the Pi's `ver` (`bad_args`). All of it is checked again under the lock after the fresh read.
- **Spec:** E.2 "Answers before the wake", S.3 step 2. **Pi:** none (the branch does exactly this).

**Q113 — `tz` when the Pi never knew its zone.**
- Accepted: `tz` stays required; while `shared` is false it is a placeholder (the last known zone, or `Etc/UTC`) that SM ignores.
- **Spec:** S.2. **Pi:** none.

**Q114 — No `lc`/`ld` in the first release.**
- Accepted. Their absence is already valid, and an edit that still arrives is `changed_on_pi` with nothing read or sent. They come in a later Pi update with the Q109 rules.
- **Spec:** S.1, I.9. **Default chosen, owner may change.** **Pi:** none now.

## Warm-up hold (Q115 to Q121, answered in v1.3.2)

**Q115 — Re-sends of a test run and the hold.**
- Accepted: the hold does not apply to a test run started after it was taken. That run gets its 20-min re-sends, each with the normal fresh Park gate and plug check.
- A test run on record when the hold was taken gets no re-send.
- **Spec:** S.3 "The hold", I.8, I.9. **Pi:** save with the run state whether the test was on record when the hold was taken.

**Q116 — A hold taken while the clock is not synced.**
- It blocks every automatic start until the clock syncs, also across a restart.
- At sync it moves to the window occurrence that contains the synced time. If that time is in no window, the hold ends.
- A `once_done` saved while unsynced is treated the same way.
- "Synced" is the D.4 rule. `warmup.held` is `true` while the hold lasts, as for any hold.
- **Spec:** S.3 "A hold taken while the Pi's clock is not synced", S.5, I.8, I.9. **Pi:** save with the hold and with `once_done` whether the clock was synced.

**Q117 — "Start heating" while automatic heating is on record under a hold.**
- Accepted: it answers `done`/`already` and sends nothing at that moment, and that heating becomes the test run's (`test:true`). Its 30-min end starts now, and its re-sends are allowed, each with the normal fresh Park gate and plug check.
- The hold stays for automatic heating. Without a hold, automatic heating stays automatic (Q14).
- **Spec:** S.3 `warmup-test-start`, S.5, I.8. **Pi:** save the change at once.

**Q118 — The first re-send after Q117's takeover.**
- Accepted as the Pi built it: the takeover starts the 20-min re-send timer again, so the first re-send goes 20 min later. Nothing goes out inside the command.
- The Pi's 2-hour cap still counts from the heating's real start, so it can end the test before its 30 min.
- **Spec:** S.3 `warmup-test-start`. **Pi:** none.

**Q119 — "Start heating" while a held-back test is on record.**
- Accepted as proposed: it becomes a test started now. Its 30-min end starts now, its re-sends are allowed, and it belongs to the new command's `id`. The answer is still `already`.
- Q118's timer and the 2-hour cap apply.
- It does not apply to a test that is already ending because of a `cancel` or an off switch.
- **Spec:** S.3 `warmup-test-start`. **Pi:** build it (it left the test held back until now).

**Q120 — An unsynced hold that never ends, and a clock set from the car.**
- Switching the warm-up off and then on ends a hold taken while the clock was not synced, and drops a `once_done` saved while unsynced.
- A plain save does not: it could undo a Stop by accident.
- The car's own time does not count as synced; D.4 stays the one rule.
- A hold taken with a synced clock keeps its rules.
- **Spec:** S.3 "A hold taken while the Pi's clock is not synced". **Pi:** build it for the Pi page and `warmup-set`.

**Q121 — Going back to an older Pi build with an unsynced hold saved.**
- Accepted: nothing is needed. Downgrades are not a supported path, and the Park gate and the plug checks still apply.
- **Spec:** "Changes in v1.3.2", item 5. **Pi:** none.

**A Stop while a start is being sent** (found while reading the Pi's code, no question number).
- A start being sent counts as heating on record. The Stop takes the hold, waits for the start to return, then sends the off.
- **Spec:** S.3 `warmup-test-stop`. **Pi:** count an automatic start that has not returned yet too.

---

## Defaults chosen, owner may change

| Q | Default chosen | Alternative |
|---|---|---|
| Q14/Q16 | The Pi always stops `manual` but stops `climate`/`max` only when a fresh read shows P; otherwise (out of P, gear unknown, a failed read) it releases them; asleep there is nothing to stop (Q105) (switches nothing off in a moving car) | Stop all three methods when the car leaves P |
| Q16 | After a heating start fails the Park gate, no new wake for that occurrence until a non-waking reading shows P, and at most one wake per 10 min | Another wake limit |
| Q14 | A test start while automatic warm-up heating runs leaves it automatic (`test:false`, no 30-min end), unless a hold is on (Q117) | Turn it into a test run |
| Q66 | Every powered motion, `charge-port-close` included, is `once` | `charge-port-close` `safe` |
| Q62/Q81 | After a storage failure (D.3 stop flag) the relock lock and the Pi's heating stops still go out | Stop everything, with a "may be unlocked" note |
| Q42 | A repeat pairing wipes car-code slots (everyone re-enrols) | Keep the slots when the re-pair is with the same `sm_kid` |
| Q54 | Schedules are shared only while the Pi's master switch is on | Share whenever `schedules` is on |
| Q56 | No combined pairing text in v1 | A later `smpair1:` format |
| Q76 | `nearby-chargers` is dropped from v1 (reserved) | Keep it with a typed `chargers` result field (a later version) |
| Q81 (Q90, Q96) | A cancel never stops a relock watch; master off and unpair end it with no send and a "may be unlocked" note | Let cancel stop the watch too |
| Q106 | Car schedules edited on the Pi's own page need Park, like every car action | Leave the page ungated, as before |
| Q111 | "Stop heating" holds automatic warm-up heating back until the next window | Let it start again at its next trigger |
| Q114 | The first Pi release leaves out the car's older scheduled charging/departure | Wait for them before releasing |
