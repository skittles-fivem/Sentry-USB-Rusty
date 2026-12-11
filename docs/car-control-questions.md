# Car control: questions and change requests from the Pi

This file answers the Sentry Mate car-control contract (`docs/spec/car-control.md`, v1 of 2026-12-10, as copied
from Sentry Mate at commit `15f9e1f`) from the Pi side (Sentry-USB-Rusty, branch `claude/car-control-pi`).

Each entry names the spec section, states the problem, and proposes a change. Until an entry is answered, the
Pi implements the most conservative reading and marks that code with a `// SPEC-Q<n>` comment, so every
provisional rule can be found with `grep -rn "SPEC-Q" crates/`.

Entries Q2 to Q18 are the differences between the Pi branch's battery-heat schedules and winter battery warm-up and
the spec's S.3 `battery_heat` and `warmup` rows. S.3 says the Pi branch wins for those two types, so for them the
proposal is the spec change that makes the spec match the Pi branch (or, where the spec rule cannot carry the Pi
branch's data as it is, the smallest change to either side). Until they are answered, the Pi does not list any S
verb in its status `verbs` and does not share schedules (I.9 is not shipped), as S.3 requires.

Sources on the Pi branch: `crates/api/src/battery_heat.rs` (battery-heat schedules, store
`/mutable/sentryusb-battery-heat.json`), `crates/api/src/winter_precondition.rs` (winter warm-up, settings in
`sentryusb.conf`), `crates/tesla_ble/src/schedules.rs` and `crates/api/src/schedules.rs` (the car's charge and
precondition schedules), `crates/tesla_ble/src/actions.rs` (wake rules).

---

## Q1. The normative test vectors do not exist yet

- **Section:** header ("The test vectors in `crates/carlink/vectors/` … are normative"), B.1a "Vector files", I.8.
- **Issue:** Sentry Mate has not built J.1, so `crates/carlink/vectors/` does not exist in the Sentry-Mate repo
  and nothing could be copied. The Pi cannot test against the normative vectors.
- **What the Pi does:** it writes its own vectors from the spec text, in `crates/carlink/vectors/` of this repo,
  with the file names B.1a lists (`fp.json`, `hash.json`, `encoding.json`, `envelope.json`, `registry.json`,
  `park.json`, `cc.json`, `sched.json`, `log.json`), fixed 32-byte test seeds, and the same case layout B.1a
  describes. Ed25519 is deterministic, so signed vectors made from the same seeds and payload bytes must be
  byte-identical on both sides. Each file carries `"source":"pi-provisional"` at the top.
- **Proposal:** when Sentry Mate publishes J.1's vectors, the two sets are diffed case by case. Every difference is
  either a bug on one side or a new question here. After that, the Sentry-Mate files replace the Pi's (the Pi keeps
  any extra cases as `crates/carlink/vectors/pi-extra/`), and both sides run both sets in CI. Proposed for the spec:
  name the Sentry-Mate commit the copied vectors come from in the Pi repo (`vectors/SOURCE`), so a later vector
  change is visible.
- **Note for the diff:** `envelope.json`'s `small-order R` case (R = identity, S = k·a mod L) is accepted by a
  loose (cofactorless, non-strict) Ed25519 check and refused only by `verify_strict`, so it shows that D.1's strict
  verification is used. Sentry Mate's set should keep a case with that property. `fp.json` refuses leading and
  trailing whitespace in key text (B.1a); only the Pi's local paste field trims ASCII whitespace before parsing.

## Q2. Battery-heat item ids: `bh-<8 hex>` vs the Pi's numeric ids

- **Section:** B.1a "Schedule item ids", S.2 `items[]`, S.3 `sched-add`.
- **Issue:** the Pi branch gives each battery-heat schedule a `u64` id: the Pi's Unix time in seconds at the add,
  +1 until unused (`battery_heat::upsert`), never 0. The spec wants `bh-` + 8 random lowercase hex. The ids are
  already stored in owners' files; changing them would need a migration and would differ from the Pi page's own
  URLs (`DELETE /api/battery-heat/{id}`).
- **Proposal:** `bh-<decimal>` with the same rule as `ch-`/`pc-` ids: `bh-` + the Pi's id in decimal, no leading
  zeros, ≤ u64 max, never `0`. The id regex becomes
  `^(ch|pc|bh)-[1-9][0-9]{0,19}$|^(lc|ld|wu)$`. `sched-add` for `battery_heat` makes the id by the Pi branch's
  existing rule (Unix seconds, +1 until unused among the Pi's battery-heat ids). Sorting in S.2: `bh-` ids
  numerically, like car ids. The K.1 case `bh-1A2B3C4D` becomes `bh-01` (leading zero) and `bh-0`.

## Q3. Battery-heat `end` vs the Pi's start time plus `max_minutes` ("let the car finish")

- **Section:** S.3 `battery_heat` row (`start`, `end` both required, not equal, `end < start` crosses midnight),
  S.2 example.
- **Issue:** a Pi battery-heat schedule has no end time. It has `start_time` (0..=1439, Pi local time) and an
  optional `max_minutes` (5..=120). Without `max_minutes` the car ends its manual battery preconditioning by itself
  ("let the car finish"), with a 2-hour safety cap on the Pi. The start may still be sent up to `max_minutes` (or 2
  hours) after the start time if the Pi was busy or the plug state was unknown.
- **Proposal:** replace `start`, `end` with `start` (0..=1439, required) and `max_minutes` (integer 5..=120,
  optional; absent = the car finishes by itself, the Pi stops it after 120 min at the latest). Drop the
  "not equal" and "crosses midnight" rules for this type.

## Q4. Battery-heat `how` does not exist on the Pi

- **Section:** S.3 `battery_heat` row, S.2 example (`"how":"battery"`).
- **Issue:** a Pi battery-heat schedule always uses the car's manual battery preconditioning
  (`manual-precondition-start`/`-stop`); that is the point of the type ("heat only the battery"). There is no
  method choice.
- **Proposal:** remove `how` from the `battery_heat` row and the S.2 example. SM never sends it (a `how` key in
  `sched-add`/`sched-edit` args is then an unknown key, `bad_args`).

## Q5. Battery-heat fields the spec lacks: `one_time` and per-day start times

- **Section:** S.3 `battery_heat` row.
- **Issue:** the Pi branch has two more fields that change when a schedule runs:
  - `one_time` (bool, default false): runs at its next start time on any day, then turns itself off (sets
    `enabled:false`, which is a change by origin `pi`); `days` are kept so switching it back to weekly restores them.
  - `times` (object, optional): per-day start times for days that differ from `start`, keys `sun`, `mon`, `tue`,
    `wed`, `thu`, `fri`, `sat`, values 0..=1439. The Pi drops keys for days not in `days` and keys equal to `start`
    when it saves.
- **Proposal:** add to the row: `one_time` bool (required, like `charge`); `times` optional object with only those
  seven keys (unknown key → `bad_args`), each value 0..=1439. Normalisation (the Pi drops redundant keys) is part of
  the item as stored and published, so SM's S.4 "the item's fields equal the edit" comparison must compare after
  the same normalisation; proposed: SM applies it before sending, so what it sends is what the Pi stores.

## Q6. Battery-heat temperature options (`target`, `start_below`) and their units

- **Section:** S.3 `battery_heat` row, B.1a "Temperatures".
- **Issue:** a Pi battery-heat schedule has two optional temperature options, stored as **°F floats**:
  `target_f` (stop early once a live reading shows the coldest cell at or above it) and `start_below_f` (only heat
  when the coldest cell is below it; already warm = that occurrence is done without heating). Each is 32..=100 °F;
  `target_f ≥ start_below_f` when both are set. `start_below_f` is refused unless the Sentry Mate CAN broker is
  set up on the Pi (live temperatures come from it). D.1 forbids fractions on the wire, and B.1a uses deci-°C.
- **Proposal:** add `target_dc` and `start_below_dc`, both optional integer deci-°C, 0..=378 (32 °F → 0,
  100 °F → 378 by B.1a's rounding), `target_dc ≥ start_below_dc` when both are present. Add them to D.1's list of
  fields that may be negative only if the range ever goes below 0 (it does not today). A `start_below_dc` while the
  Pi has no Sentry Mate CAN broker configured is refused `precondition` with `msg` "Start-below needs the Sentry
  Mate connection on the Pi". The Pi moves its own store to integer deci-°C (see Q10 for why and how).

## Q7. Battery-heat limit: 20 on the Pi, 16 in the spec

- **Section:** S.2 `items[]` ("At most 16 `battery_heat` items"), S.3 `sched-add`.
- **Issue:** the Pi branch allows 20 battery-heat schedules (`MAX_SCHEDULES`).
- **Proposal:** 20. 64 items in all is unchanged. The 64 KiB `sched` cap still holds: see Q8 for the size check.

## Q8. Name length and rules: 40 on the Pi, 32 in the spec

- **Section:** S.3 `charge`/`precond`/`battery_heat` `name` (1..=32 scalar values after NFC, `set-vehicle-name`
  character rules), S.2 "`name` NFC, cut to 32", G.6 (`name` ≤ 32 chars).
- **Issue:**
  - The Pi branch accepts names up to **40** characters for battery-heat schedules and for the car's charge and
    precondition schedules (`tesla_ble::schedules::MAX_NAME_CHARS = 40`). It trims the name, refuses control
    characters (Rust `char::is_control`, i.e. Cc only), and allows an **empty** name (meaning unnamed).
  - With the spec as written, a 33..40-character name made on the Pi page (or in the car) is cut to 32 in the
    mirror; an SM edit of that item then sends the cut name and the car or Pi stores the shorter name, a silent
    change the user did not make.
- **Proposal:** 40 scalar values after NFC for all three types (G.6 sanitising cut at 40). An empty name and an
  absent `name` mean the same ("Unnamed"); the Pi publishes no `name` key for an empty name. Keep the spec's
  stricter character rules (no Cc, Cf, Zl, Zp, not all whitespace) for names SM sends; the Pi branch's own pages
  adopt them too, so a name made on the Pi always passes S.3 (see Q19 for names the car reports). Size check for
  the cap: 64 items with 40-character names of 4-byte UTF-8 characters are about 30 KB of payload, about 40 KB
  after base64url, under 64 KiB.

## Q9. Warm-up `mode` (keep in range / warm once) is missing

- **Section:** S.3 `warmup` row, S.6 warm-up card.
- **Issue:** the Pi's winter warm-up has two modes: `range` ("Keep in range": start at the low mark, stop at the
  high mark, as often as needed inside the window) and `once` ("Warm once": from the window's start, heat until the
  target, then not again until the window's next occurrence). The spec's row has one pair (`below_dc`, `stop_dc`)
  and no mode, which is `range` only. A `warmup-set` from SM would either drop an owner's `once` setting or be
  unable to express it.
- **Proposal:** add `mode` ∈ `range`, `once` (required). Fields per Q10. Pi defaults (used for `wu` while it has
  never been set): `on:false`, `mode:"range"`, low 40 °F, high 70 °F, target 60 °F, how `manual`, window 05:00 to
  08:00, every day.

## Q10. Warm-up temperatures: names, units, ranges and the minimum gap

- **Section:** S.3 `warmup` row, B.1a "Temperatures", K.1 Schedules edges, S.6 ("at least 2 °F above").
- **Issue:** the Pi branch stores **°F floats** with these rules:

  | Pi field | Meaning | Pi rule |
  |---|---|---|
  | `low_f` | range mode: start heating at or below | −20..=80 °F |
  | `high_f` | range mode: stop at or above | ≥ `low_f` + 5 °F and ≤ 100 °F |
  | `target_f` | once mode: heat until at least | 32..=100 °F |

  The spec has `below_dc` −300..=100 (−22..50 °F), `stop_dc` −200..=250 (−4..77 °F) and `stop_dc ≥ below_dc + 10`
  (1.8 °F). Owners' current settings can be outside the spec's ranges (for example high 80 °F = 267 dc > 250),
  so a `sched` message carrying them would fail S.3 on SM, and G.6 drops the **whole** message. Floats also cannot
  cross the wire (D.1), and converting a stored °F float to deci-°C and back drifts (40 °F → 44 dc → 39.92 °F).
- **Proposal:**
  - Fields: `low_dc`, `high_dc`, `target_dc` (all three always present, each kept whatever the mode, like the Pi
    branch keeps all three), integer deci-°C.
  - Ranges, the Pi branch's °F rules converted with B.1a's `round_half_away`: `low_dc` −289..=267,
    `high_dc` ≤ 378 and `high_dc ≥ low_dc + 28` (5 °F), `target_dc` 0..=378.
  - The Pi branch migrates its stored warm-up and battery-heat temperatures to integer deci-°C once (each value
    rounded half away from zero), and from then on keeps only deci-°C; its pages show and take °F or °C by B.1a.
    That removes the drift and makes the Pi's own rule and SM's rule the same integer check.
  - D.1's list of fields that may be negative: replace `below_dc`, `stop_dc` with `low_dc`, `high_dc` (and keep
    `pack_min_dc`, `pack_max_dc`).
  - S.6: "High must be at least 5 °F (2.8 °C) above Low".
  - K.1 edges become: `low_dc` −290/−289/267/268, `high_dc` 378/379, `high_dc = low_dc + 27` refused and `+ 28`
    accepted, `target_dc` −1/0/378/379.
  - Until answered the Pi implements the spec's v1 row and never enables the S verbs (see the intro).

## Q11. Warm-up heating method names: `manual`/`climate`/`max` vs `battery`/`climate`/`defrost`

- **Section:** S.3 `warmup` row (`how`), S.5 `how`, E.3 `warmup-test-start` confirm column.
- **Issue:** the Pi branch's values are `manual` (Tesla's manual battery preconditioning, car software 2026.44
  and newer; the default), `climate` (cabin climate) and `max` (Max preconditioning, labelled "Max preconditioning
  (Defrost)"; sent as `precondition-max-on/-off`).
- **Proposal:** wire values `manual`, `climate`, `max` in `warmup.how`, the `wu` item and status `warmup.how`;
  labels "Manual battery preconditioning", "Climate", "Max preconditioning (Defrost)". The E.3 confirm column for
  `warmup-test-start`: `manual` → `UI_batteryPreconditioningRequest`, `climate` → `UI_hvacReqUserPowerState`,
  `max` → `UI_hvacReqManualDefogState`.

## Q12. Turning the warm-up on needs the Pi's Sentry Mate CAN connection

- **Section:** S.3 `warmup-set`, D.6 codes.
- **Issue:** the Pi branch refuses to turn the warm-up on while no Sentry Mate MQTT broker (the CAN data source for
  the battery temperature) is configured on the Pi ("Add your MQTT broker before turning this on"). The spec gives
  no outcome for a `warmup-set {on:true}` in that state. The broker settings themselves (URL, user, password,
  prefix, pin) are part of the Pi's warm-up settings and must never be sent or mirrored.
- **Proposal:** such a `warmup-set` is `refused`/`precondition`, `msg` "Set up the Sentry Mate connection on the Pi
  first", nothing written. State in S.3 that the Pi's CAN broker settings are Pi-local and not part of `wu`.

## Q13. Warm-up live status: the Pi has more states than off / waiting / heating

- **Section:** S.5, D.7 `warmup`.
- **Issue:** the Pi's warm-up state is one of `off`, `not-configured`, `no-data` (no live temperature),
  `unplugged`, `not-in-park`, `outside-window`, `waiting`, `heating`, `cooldown` (after the 2-hour heating cap, a
  30-minute rest), `done` (warm once: done for this window), `error`. Collapsing them into `waiting` hides why the
  car is not being heated, which is what the owner needs to see.
- **Proposal:** `state` ∈ `off`, `not_configured`, `no_data`, `unplugged`, `not_in_park`, `outside_window`,
  `waiting`, `heating`, `cooldown`, `done`, `error` (underscores, so each matches the D.6 short-enum pattern),
  plus optional `msg` (≤ 200 chars, the Pi's last error text, sanitised like D.6 `msg`). The UI groups them
  under Off / Waiting / Heating with the reason as a sub-line.

## Q14. `warmup-test-start` / `-stop` do not match the Pi's "Test now"

- **Section:** S.3 `warmup-test-start`, `warmup-test-stop`, S.5 `test`, I.8.
- **Issue:** the Pi branch's test (`POST /api/winter-precondition/test`) sends **one** start or stop command with
  the saved method (or a method the owner picks), and does not change what the automatic loop thinks it started.
  It does not track a test run: there is no end at the stop temperature, no 30-minute limit, no end on leaving P,
  and no `test` flag. The spec describes a tracked test run with three automatic ends.
- **Proposal (needs a decision, not a rename):** the spec's tracked test run is safer (it always ends), so the Pi
  branch adds it: a test run is held like automatic heating, ends at `high_dc` (range mode) or `target_dc` (once
  mode) per Q10, after 30 min, or when the car leaves P (then the Pi stops managing heat and leaves the car as it
  is, as the spec says), and sets status `warmup.test:true`. The Pi page's "Test now" uses the same run. Spec
  change: replace "`stop_dc`" in S.3 with "the stop temperature of the saved mode (Q10)". The method choice of the
  Pi page stays Pi-local; `warmup-test-start` always uses the saved `how`.

## Q15. Battery-heat "Run now" / "Stop" and live status have no counterpart

- **Section:** S.3 verbs, S.5.
- **Issue:** each Pi battery-heat schedule has "Run now" and "Stop" buttons (`POST /api/battery-heat/{id}/run`,
  `/stop`) and a live status (`idle`, `waiting` with a reason, `heating` with since/until, `done` with a reason,
  next run time). The spec has neither a verb nor a status for them.
- **Proposal:** v1: none (SM shows only the schedule). State it in S.3 so neither side invents one. A later version
  may add `sched-run`/`sched-stop {item}` (comfort, T0, Park-gated like `warmup-test-start`) and a status
  `battery_heat:[{item, state, since_ms}]`.

## Q16. Pi-only edits that stop heating, and the Park gate for the Pi's own automation

- **Section:** E.2 "Pi-only edits while driving" ("An edit never makes the Pi act on the car by itself … any car
  action it then takes is Park-gated like every other"), S.3 step 1.
- **Issue:**
  1. On the Pi branch an edit can make the Pi send a command: editing, disabling or deleting a battery-heat schedule
     while it is heating ends its run with `manual-precondition-stop` (unless the warm-up also holds manual
     preconditioning); `warmup-set {on:false}` or a method change stops the warm-up's heating. These are stops, sent
     by the automation on its next pass, not by the edit's apply step.
  2. The Pi branch's automation has its own gear rule, not E.2's: battery heat starts when the gear is P **or
     unknown**; both features read gear from Sentry Mate's live CAN or the BLE telemetry gate file, never a fresh
     GVD read ≤ 2 s before the send; and both stop heating at once (a "safety stop") when the car is out of Park.
- **Proposal:** E.2 says: "An edit never sends anything itself. The automation may then **stop** heating it started
  (a stop is always safe, like `relock`, and is not Park-gated). Starts by the Pi's own automation (warm-up and
  battery heat) follow the automation's own rules, which existed before car control and are not changed by it; E.2
  applies to envelope verbs and to `warmup-test-start`/`-stop`." Alternatively, if E.2 must cover automation
  starts, the spec should say so explicitly and the Pi branch changes its battery-heat rule "P or unknown" to E.2's.

## Q17. Two features share the car's manual battery preconditioning

- **Section:** S.5, S.3 `warmup-test-stop`.
- **Issue:** the Pi branch's warm-up and battery heat share one manual preconditioning: "the first one in sends the
  start, the last one out sends the stop" (safety stops always go out). `warmup-test-stop` "ends the heating the
  warm-up is doing now … by sending the off for the method in use": if a battery-heat run also holds manual
  preconditioning, the Pi branch's rule is to let go without sending the stop.
- **Proposal:** S.3: `warmup-test-stop` ends the warm-up's own heating; when another Pi feature still holds the same
  method, no stop is sent and the result is `done`/`ok` with `msg` "Heating continues for a battery-heat
  schedule". S.5 `warmup.state` describes the warm-up only.

## Q18. Warm-up and battery-heat store versus the "control folder"

- **Section:** I.9 ("Schedule store on the Pi … persisted (fsync) in the control folder").
- **Issue:** the Pi branch keeps the warm-up settings in `sentryusb.conf` (which is in the Pi's config backup) and
  the battery-heat schedules in `/mutable/sentryusb-battery-heat.json`. The spec puts the schedule store in the
  control folder, which is excluded from backups (I.1).
- **Proposal:** only the sync counters (list `ver`, per-item `ver`/`origin`/`at_ms`, `n`, the car copy and the
  unconfirmed write of S.3) live in the control folder; the warm-up settings and battery-heat schedules stay where
  the Pi branch keeps them (they are the owner's data and belong in the backup). After a restore, the next start
  sees content that differs from the counters' last snapshot and records it as a new `ver` with origin `pi`.

## Q19. Car schedules the car reports that fail S.3 would drop the whole `sched` message

- **Section:** S.2 car field values, G.6 ("an invalid item drops the **whole** message"), S.3 `charge`/`precond`.
- **Issue:** the Pi branch (`tesla_ble::schedules`) and the car accept schedules the S.3 rules refuse:
  - `days` 0 on a one-time schedule (the Pi page allows it: "pick at least one day, or make it one-time");
  - a charge schedule with neither start nor end enabled (the car can report one; the Pi page refuses to make it);
  - a name with characters the S.3 name rules refuse (Cf, Zl, Zp) or longer than 32 (Q8);
  - for `lc`/`ld`, values outside 0..=1439 if a firmware reports them.
  One such schedule in the car would make SM drop every `sched` the Pi publishes, so the Schedules tab would never
  update.
- **Proposal:** S.2: "The Pi leaves out any car schedule that does not pass the S.3 rules after normalisation and
  counts it in `car_read.unaddressable` (as for id 0)." Normalisation also strips the refused characters from
  `name` before the cut. And S.3 `charge`/`precond`: `days` 0..=127, 0 allowed only with `one_time:true` (the
  car's own rule), so one-time schedules made in the Tesla app are shown.

## Q20. The internal schedule rows' arg rules do not carry the S.3 fields

- **Section:** E.3 internal rows `charge-schedule-add`, `precondition-schedule-add`, S.3 step 2 ("with their arg
  rules (which S.3 reuses)").
- **Issue:** `charge-schedule-add` lists no `name`, but S.3 `charge` has one, so the builder cannot carry it.
  `precondition-schedule-add` is "as for charge schedules (`precondition_time` 0..=1439)", which leaves open whether
  `start`/`end` are allowed with it. Their `days` is 1..=127 (see Q19).
- **Proposal:** the internal rows take exactly the S.3 field set of their type plus `sched_id`: charge = `name`
  (optional), `days`, `start`, `end`, `one_time`, `enabled`, `lat`, `lon`; precond = `name` (optional), `days`,
  `precondition_time`, `one_time`, `enabled`, `lat`, `lon` (no `start`/`end`).

## Q21. Scope of D.1's "negative only in these fields" and of nesting

- **Section:** D.1 payload rules, "Unknown top-level payload keys are ignored".
- **Issue:** the rule names fields (`rssi`, `lat`/`lon`, `delta`, the S temperatures) but not where they may
  appear. Open: a negative integer as the value of an **unknown** top-level key (ignored, or refused?); a negative
  integer inside an array; a field of the same name at another depth (for example a `delta` key inside `before`).
  Nesting depth and string length have no limit beyond the size cap.
- **What the Pi does (conservative):** the strict parser refuses a negative integer unless it is the value of an
  object member whose key is one of the listed names, at any depth; never as an array element; also for unknown
  keys. It refuses nesting deeper than 16 (every payload in the spec is at most 4 deep).
- **Proposal:** write exactly that into D.1, with the depth limit, and add a vector for a negative unknown key.

## Q22. A signed `req` whose body has a missing or mistyped field: drop or `bad_args`?

- **Section:** I.3 (the drop steps and the signed-result steps), D.2.
- **Issue:** I.3 drops silently only up to the `car`/`vin_h` match. It does not say what happens when a verified
  `req` lacks `id` or `seq` (it cannot be answered), or has `verb`, `args`, `tier`, `issued_ms`,
  `exec_deadline_ms` or `actor` missing or of the wrong JSON type (it can be answered, but the clock checks that
  come first need `issued_ms` and `exec_deadline_ms`).
- **What the Pi does (conservative):** a missing or invalid `v`, `car`, `vin_h`, `id` (ULID rule) or `seq`
  (1..=2^53−1) is a silent drop, like a wrong car. A missing or mistyped `issued_ms`, `exec_deadline_ms` or `verb`
  (not a string) is a signed `refused`/`bad_args` decided right after the D.3 persist step, before the clock checks,
  because those checks need them. A missing or mistyped `args`, `tier`, `actor`, `idem` or `cc` keeps its own I.3
  position: it is `bad_args` at the "`actor`/`idem` format and args valid" step, after the clock, deadline, BLOCK,
  registry and window checks (so an expired envelope with bad `args` is `expired`, not `bad_args`).
- **Proposal:** add both rules to I.3.

## Q23. System verbs while the Pi's master switch is off

- **Section:** I.3 order (`control_off` before the group check), I.7 ("`system` verbs are always accepted from the
  paired SM"), B.2 step 4 (pairing is verified by a `ping` `done` while the Pi's master switch is still off).
- **Issue:** as ordered in I.3, `ping` with the master switch off gets `control_off`, so a fresh pairing can never
  reach `verified`. I.7 says system verbs are always accepted.
- **What the Pi does (conservative):** `ping`, `cancel` and `log-sync` skip the master-switch check (none changes
  anything). `rotate-key` does not: it changes which server the Pi trusts, so it needs the master switch on.
- **Proposal:** I.3: "Pi master on (`control_off`; `ping`, `cancel` and `log-sync` are exempt)", and say whether
  `rotate-key` is exempt.

## Q24. Which outcomes record an `idem`?

- **Section:** D.5 ("The same `idem` with a different `id` within 10 min").
- **Issue:** it is not said whether an `idem` counts once its first envelope was verified, once it passed every
  I.3 check (`accepted`), or once it reached `done`. A refused first envelope (for example `busy`) followed by an
  automatic retry under the same key would run or not depending on this.
- **What the Pi does (conservative):** it records `idem → id` only when that envelope passed every I.3 check
  (`accepted`). A refusal ran nothing, so a later envelope with the same `idem` cannot repeat an action. A
  record lives 10 min from its envelope's receipt.
- **Proposal:** state that in D.5.

## Q25. `actor` / `idem` presence and system verbs

- **Section:** D.2 `actor`, `idem`; E.4 system row.
- **Issue:** D.2 says `idem` is present for `u-` and `sched-` actors and absent for `sys`, and that SM issues system
  verbs itself (`sys`). It does not say whether the Pi refuses a mismatch.
- **What the Pi does (conservative):** `bad_args` when `idem` is absent with a `u-`/`sched-` actor or present with
  `sys`. It does not tie verbs to actors.
- **Proposal:** state the presence rule as a Pi check, and say whether system verbs must carry `actor:"sys"` and
  whether `sched-` actors may only send T0/T1 non-S verbs (J.10).

## Q26. Car-code (TOTP) details

- **Section:** B.5 "Verification on the Pi", `cc.json`.
- **Issue:** with ±1 step accepted and "a step is accepted once per slot", open points are: whether a code for an
  older step than the last used one is accepted; whether a reused step counts toward the 5-failure lockout; whether
  a correct code on a locked slot is `car_code_locked`; whether the 15-minute failure window is sliding.
- **What the Pi does (conservative):** the matched step must be **greater** than the slot's last used step (so
  steps only move forward); a reused or older step is `car_code_wrong` and counts as a failure; a locked slot
  answers `car_code_locked` without checking the code; failures are counted in a sliding 15-minute window on the
  Pi's clock, and the lock lasts 15 min from the fifth failure. Unknown slot: `car_code_wrong`, counted nowhere.
- **Proposal:** write these into B.5, with `cc.json` cases for each.

## Q27. Pi caps: which envelopes count

- **Section:** I.4, D.7 `access_used_hour`.
- **Issue:** "All verbs 10/min" would also count `cancel`, `ping` and `log-sync`, so a burst could make a `cancel`
  (the kill path, G.5) refused `rate_limited`. D.7 calls `access_used_hour` "opening-verb **sends**", but I.3
  counts caps at acceptance.
- **What the Pi does (conservative for the car):** counts every accepted envelope, system verbs included, against
  "all verbs", but never refuses a `cancel` `rate_limited`: refusing it can only leave the car acting, letting it
  through cannot make the car do anything. `cancel` is still counted. `ping` and `log-sync` stay capped (a
  `log-sync` from an old `n` is the heaviest thing the Pi does). `access_used_hour` is the opening-verb cap's
  count of accepted envelopes in the last hour.
- **Proposal:** exempt `cancel` (and maybe `ping`, `log-sync`) from "all verbs" and say so; define
  `access_used_hour` as accepted opening-verb envelopes in the last hour.

## Q28. Pi log entries other than `cmd`

- **Section:** D.8.
- **Issue:** only `cmd` and `sched` entries have fields. `dropped`, `kill`, `pair`, `rotate`, `relock`, `car_code`,
  `boot` have none. The example shows `"cc_slot":null` although D.1 says senders omit empty optional fields. It is
  not said whether `items_changed` lists removed ids, whether the D.3 restart answer writes a `cmd` entry, or how
  large one entry may be.
- **What the Pi does (provisional):** every entry has `n`, `prev`, `at_ms`, `kind`; optional fields are omitted
  when empty (no `null`); the other kinds carry:
  - `dropped`: `count`, `from_ms`, `to_ms`, `reasons` (object, reason → count);
  - `kill`: `what` ∈ `master_off`, `queue_dropped`, `cancel` and `ids` (the ids it ended);
  - `pair`: `what` ∈ `paired`, `unpaired`, `pi_key_new`, plus `sm_kid`, `pi_kid`;
  - `rotate`: `old_kid`, `new_kid`, `id` (the `rotate-key` command);
  - `relock`: `id` (the `unlock` it follows), `status`, `code`;
  - `car_code`: `what` ∈ `slot_added`, `slot_removed`, `locked`, `switch_on`, `switch_off`, plus `slot`;
  - `boot`: `version`.
  `items_changed` lists added, changed and removed ids. The D.3 restart answer writes the `cmd` entry for that id,
  with the `verb` and `actor` the Pi stored when it received the id.
  One entry is at most 2 KiB. In a `cmd` entry, `verb` and `actor` are optional: they are omitted when the signed
  body's value is missing or malformed (a `verb` that is not a BLOCK, registry or reserved name of at most 32 bytes,
  an `actor` that fails D.2), so a `bad_args` refusal of a 2 KB `verb` still gets its `cmd` entry and its final.
  `cc_slot` is present only when the car-code check ran. When a refusal locks a car-code slot (B.5), the Pi appends
  `car_code` `what:"locked"` before that command's `cmd` entry. Crash safety: the Pi saves the `cmd` entry it will
  append next to the cached final, before the final; if it restarts between saving the final and appending the
  entry, it appends that saved entry (same `n`) before any other entry, so `log_n` on a re-sent final always names
  that command's `cmd` entry.
- **Proposal:** adopt or amend that list in D.8 (with a `log.json` case for each kind).

## Q29. How much `log-sync` sends

- **Section:** D.8, H.5, C.1 log rate.
- **Issue:** `log-sync {from_n}` gives no upper bound: after a long offline period the Pi could owe thousands of
  entries.
- **What the Pi does:** it sends batches of ≤ 20 entries (fewer when the base64url batch would exceed 24 KiB),
  from `from_n` (or its oldest kept entry) to its newest at the time of the request, at most one batch per second.
- **Proposal:** state a pace (or a maximum per `log-sync`, SM asking again with the next `from_n`).

## Q30. Received-without-final after a restart vs the persisted schedule-store queue

- **Section:** D.3 ("never run again"), I.5 ("Schedule-store queue … FIFO, persisted").
- **Issue:** I.5 persists queued Pi-only edits, which suggests they survive a restart, but D.3 says a received id
  with no final is answered `failed`/`internal` and never run. Also, a QoS redelivery of an id whose command is
  still running in this process is not a restart case.
- **What the Pi does (conservative):** on start, the queue is cleared and every id that was received without a final
  is marked orphaned; a redelivery of an orphaned id gets the D.3 restart answer (cached, logged). A redelivery of
  an id still running or queued in this process re-sends the cached `accepted`.
- **Proposal:** say in I.5 that the queue is persisted only for its bookkeeping and is not resumed after a restart.

## Q31. `sched` `n` reset: "only by pairing" vs "on unpair and at every pairing"

- **Section:** S.2 `n` ("Reset only by pairing"), I.9 ("On unpair and at every local pairing … `n` restarts at 1").
- **Proposal:** S.2: "Reset at unpair and at every local pairing (I.9)."

## Q32. `tz` when the Pi has no IANA zone name

- **Section:** S.2 `tz` (`^[A-Za-z0-9_+/-]{1,64}$`), B.1a.
- **Issue:** the Pi branch evaluates Pi items with the system local time (`chrono::Local`). The zone name comes from
  `/etc/timezone` or the `/etc/localtime` symlink; on an image where neither names a zone (a copied file, a `TZ`
  POSIX string), there is no IANA name to send.
- **Proposal:** the Pi sends `Etc/UTC` only when it really runs on UTC; otherwise, with no name, it does not share
  schedules (`shared:false`) and its page says why. Or the spec allows a POSIX TZ string.

## Q33. ULID values

- **Section:** B.1a ULID.
- **Issue:** a 26-character Crockford string can exceed 128 bits (first character above `7`). The spec only gives
  the character rule.
- **What the Pi does:** checks exactly `^[0-9A-HJKMNP-TV-Z]{26}$` and compares bytes; it does not check the first
  character.
- **Proposal:** confirm, or add "first character `0`..`7`" and a vector.

## Q34. Wake rules that differ from the Pi branch's

- **Section:** E.3 wake column (`sentry-off`: if-asleep; `charge-port-open`/`-close`: if-asleep), I.5.
- **Issue:** the Pi branch's `actions::wakes_car_first` does not wake for `sentry-off` ("a sleeping car has Sentry
  off already") nor for the charge-port verbs. The spec's table wakes for both. Waking a sleeping car to turn off a
  Sentry Mode that is already off costs a wake for nothing.
- **What the Pi does:** follows the spec's table for envelope verbs (the Pi's own keep-awake paths keep their
  rules).
- **Proposal:** `sentry-off`: wake = `none`, and when BCS says asleep, `done`/`already` with `before`
  `{sentry_on:false}` and nothing sent. Charge-port verbs stay if-asleep.

## Q35. The id cache: "the last 512 ids or 24 h"

- **Section:** D.5.
- **Issue:** it is not said which bound wins.
- **What the Pi does:** keeps an entry while it is among the newest 512 **or** younger than 24 h (the union, so
  nothing is evicted early). An entry still in process (received in this process, no final yet, not orphaned) is
  never evicted. Above a hard cap of 4096 entries the oldest evictable entries go first, whatever their age. Older
  ids are covered by `seq` anyway.
- **Proposal:** state the union, with the cap (4096 entries) so a flood cannot grow it without bound.

## Q36. `null` in the D.7 and D.8 examples vs "senders omit empty optional fields"

- **Section:** D.1 "Optional fields", D.7 (`"busy":null`, "`gear` … or `null` when unknown"), D.8 (`"cc_slot":null`).
- **Issue:** D.1 says an absent key and `null` mean the same, and that senders omit empty optional fields (the only
  exception being the values inside `before`/`after`). The D.7 status example and field list show `busy:null` and
  `gear:null`, and the D.8 example shows `cc_slot:null`. Both readings parse the same on a receiver, but the
  normative vectors fix exact bytes, so the two sides must agree on what a sender writes.
- **What the Pi does:** follows D.1: it omits `busy`, `vehicle.gear` (and `gear_age_ms`) and the log entry's
  `cc_slot` when empty, and accepts `null` for each when reading. The Pi's provisional vectors are written that way.
- **Proposal:** state in D.7/D.8 that the examples' `null`s are shown for readability and senders omit them per
  D.1, or list them as further exceptions to D.1 (then the Pi writes `null`). Either way, add a vector.

## Q37. Park gate: "started after `accepted`" and an unreported `user_present`

- **Section:** E.2 "Order on the Pi" steps 2 and 3, `park.json`.
- **Issue:** step 2 says the GVD.Drive read "must have started after `accepted` was sent", but not whether a read
  that started in the same millisecond counts. Step 2's SNA/Invalid/absent rule passes only with BCS
  `user_present = false`, but BCS may not report `user_present` at all; it is not said whether absent counts as
  false. It is also not said whether step 1 (car asleep) passes verbs whose wake rule is not `none`.
- **What the Pi does (conservative):** "started after" is strict (`started_ms > accepted_ms`); an unreported
  `user_present` is not `false`, so SNA/Invalid/absent then refuses `gear_unknown`; step 1 passes only verbs with
  wake `none` (a verb that wakes the car re-reads after the wake and goes on to GVD). A gate read is fresh when it
  finished at most 2000 ms before the send (2000 included).
- **Proposal:** write the three rules into E.2, with `park.json` cases (the Pi's provisional file has them).

## Q38. Car code: success, failures and a later refusal

- **Section:** B.5 "Verification on the Pi", I.3 (car-code check before caps, `idem` and busy).
- **Issue:** B.5 does not say whether a correct code clears the slot's failure count, whether a verified step is
  used up when a later I.3 check (caps, `duplicate_of`, busy) refuses the command, or what a malformed `cc` (slot or
  code not matching B.1a) is answered with.
- **What the Pi does (conservative):** a success does **not** clear earlier failures (they age out of the
  15-minute window); the step is used as soon as it verifies, even if a later check refuses, so a code can never be
  tried twice; a `cc` whose `slot` or `code` does not match the B.1a shape is `bad_args` before any car-code check
  and counts nowhere (inside the TOTP check, a malformed code is a failure like any wrong code).
- **Proposal:** state these in B.5 and add `cc.json` cases.

## Q39. Duplicate id: "the latest cached result" vs "the cached result(s)", and an id still running

- **Section:** I.3 (third checklist item: "`id` in cache: re-publish the cached signed result(s); a `received` id
  with no final gets the D.3 restart answer"), D.5 ("re-publish the **latest** cached signed result"). See Q30.
- **Issue:** D.5 re-sends one result, the I.3 checklist suggests both. The I.3 line also gives the restart answer to
  every `received` id with no final, with no exception for an id received in this process that is still being
  evaluated or running (the received marker is written before `accepted` is signed); D.5 does not cover that case
  either.
- **What the Pi does (conservative):** re-sends only the latest (the final if there is one, else `accepted`); a
  duplicate of an id that has a received marker but no signed result yet, in this process, is dropped silently
  (the first delivery will publish its results); after a restart such an id gets the D.3 restart answer (Q30).
- **Proposal:** make the I.3 line say "the latest cached signed result", and limit the restart answer to ids
  received before the Pi restarted; add the in-progress case to D.5 (and see Q30 for a restart with the id queued).

## Q40. S/B.1a: window ends, float normalisation and "within 20"

- **Section:** B.1a (times of day, `days`), S.2 (`lat`/`lon` normalisation and tolerance), `sched.json`.
- **Issue:** B.1a says a window with `end < start` crosses midnight and its `days` bit names the day it starts, but
  not whether `end` is inclusive. S.2 says `lat`/`lon` = "float degrees × 10^6 rounded half away from zero" but not
  in which precision the product is taken (an f32 product rounds differently from an f64 one). "Within 20
  micro-degrees" does not say whether a difference of exactly 20 is equal.
- **What the Pi does (conservative):** `start` inclusive, `end` exclusive; the product is taken in f64 from the
  exact f32 value the car sent, then rounded half away from zero; a difference of exactly 20 is equal.
- **Proposal:** state the three rules in B.1a/S.2, with `sched.json` cases (the Pi's provisional file has them).

## Q41. Sliding windows when the Pi's clock steps back

- **Section:** I.4 ("Counters are sliding windows over the Pi's clock, persisted so a reboot does not reset them"),
  B.5 (failure window, 15-minute lock), D.5 (`idem` 10 min), I.3 id cache (24 h).
- **Issue:** the spec does not say what happens when the synced clock steps back (a bad NTP or GPS source sets a
  far future time and is then corrected). Every stamp taken at the wrong time is then in the future, so a literal
  sliding window keeps it live until the clock catches up: ten envelopes stamped in 2030 refuse every envelope
  `rate_limited`, and a lock stamped then refuses the slot `car_code_locked`, for years. That fails closed but locks
  the owner out with no way back.
- **What the Pi does (conservative, bounded):** a stamp more than one window ahead of now (cap counters, car-code
  failures, `idem` records, id-cache receipt times) is re-stamped to now, so it stays live for one full window from
  the moment the clock went back and then expires; a car-code lock is cut to at most 15 min from now. A TOTP slot's
  last used step is never moved back (that would allow a replay): after such a step the slot refuses codes until
  the car-code clock reaches it again, and the owner fixes that locally by removing and re-adding the slot.
- **Proposal:** state the rule for a clock that steps back in I.4 (and B.5 for the TOTP step), or require that the
  Pi refuse car control (`clock_unsynced`) after a large backwards step until the owner confirms in the local UI.

## Q42. What unpair and a new pairing reset

- **Section:** I.1 ("Unpair (wipes all of the above except the log)"), B.2 step 2 ("Its control master switch
  stays **off**"), I.4, B.5, Q31.
- **Issue:** I.1's list ("`sm_pub`, `sm_kid`, `car`, `vin_h`, `last_seq`, id cache, car-code slots and the log")
  does not mention the `idem` records, the cap counters, the car-code failure counters and locks, the car-code
  switch, the groups, the opening cap or the master switch. B.2 says the switch "stays" off after pairing, which does
  not say what happens to a switch left on from an earlier pairing.
- **What the Pi does (conservative):** unpair wipes the pairing, `last_seq`, the id cache with its cached results,
  the `idem` records, every car-code slot (secrets included), the car-code switch (it needs a slot) and the
  car-code failure counters and locks, and turns the master switch off. It keeps the log, the Pi key, the I.4 cap
  counters (so unpair and re-pair cannot reset a rate limit), the groups and the opening cap. Every pairing (B.2
  step 2) turns the master switch off, so a new SM never inherits an earlier "on"; the groups, the opening cap and
  anything else not listed are kept. The wipe is crash-safe: a marker file is written first and an interrupted wipe
  is finished on the next start before anything else is read.
- **Proposal:** list in I.1 exactly what unpair wipes and keeps, and in B.2 step 2 say "the master switch is set
  off".
