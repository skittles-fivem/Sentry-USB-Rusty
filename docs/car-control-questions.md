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
- **Since 2026-12-14** there are no fixed caps, and `cancel`, `ping`, `log-sync`, `lock`,
  `trunk-stop`, `tonneau` `stop` and `warmup-test-stop` are neither limited nor counted (Q126).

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
  counters (so unpair and re-pair cannot reset a rate limit) and the opening cap. Unpair and every pairing (B.2
  step 2) turn the master switch **and every group** off, so a new SM never inherits an earlier "on" (see Q63, which
  replaced the earlier "groups are kept"); the opening cap and anything else not listed are kept. The wipe is crash-safe: a marker file is written first and an interrupted wipe
  is finished on the next start before anything else is read.
- **Proposal:** list in I.1 exactly what unpair wipes and keeps, and in B.2 step 2 say "the master switch is set
  off".

## Q43. Where the Pi gets the VIN at pairing

- **Section:** B.2 step 2 ("The Pi reads the VIN from the car (BLE) and shows `vin_h`").
- **Issue:** the BLE protocol has no plain "read VIN" step before a session; the Pi's car key is paired for one
  VIN (`TESLA_BLE_VIN` in its config), and every authenticated session is bound to that VIN.
- **What the Pi does (conservative):** computes `vin_h` from its configured BLE VIN and refuses pairing when none is
  set ("Set up Bluetooth with the car first"). If the configured VIN later changes, the local page says the pairing
  no longer matches and asks for a re-pair; the stored `vin_h` is never changed silently.
- **Proposal:** B.2: "The Pi computes `vin_h` from the VIN its car key is paired with".

## Q44. The car slug is not in B.2's list of pasted values

- **Section:** B.2 step 2 ("pastes the broker URL, username, password and `smk1:` text"; the Pi "stores `{sm_pub,
  sm_kid, car, vin_h, …}`").
- **Issue:** the Pi must store `car` (topics, envelopes), but step 2 does not list it among the pasted values. It
  appears inside the login name `carlink-<car>-<8 hex>`, which B.2 does not make normative.
- **What the Pi does:** the owner types the car slug shown in SM's dialog; the page pre-fills it from a user name of
  the form `carlink-<car>-<8 hex>`. The slug must match B.1a.
- **Proposal:** add the car slug to step 2's list (or make the login name format normative).

## Q45. The TLS pin: format and meaning

- **Section:** B.2 step 1 ("the TLS SPKI SHA-256 of SM's certificate, for an optional pin"), I.2 ("System trust by
  default; optional SPKI pin").
- **Issue:** the text format (hex, colon hex, base64 as in HPKP) is not given, nor whether a pin replaces CA and
  name validation (needed for a self-signed SM) or is checked in addition.
- **What the Pi does:** accepts 64 hex digits (colons and spaces ignored) or base64 of 32 bytes and stores lowercase
  hex. With a pin it accepts only a leaf certificate whose DER SubjectPublicKeyInfo hashes to the pin, whatever its
  name or issuer (the TLS handshake signature is still verified). Without a pin it uses its bundled web PKI roots
  and checks the host name.
- **Proposal:** fix one text format in B.2 (the Pi suggests lowercase hex) and say that a pin replaces CA and name
  checks.

## Q46. "Resend on DUP" with `clean_session=1`

- **Section:** I.2 ("Publish res/status/log/sched QoS 1 with PUBACK and resend on DUP"), C.2 ("Clean session is
  already forced").
- **Issue:** MQTT 3.1.1 redelivery with DUP is defined for sessions that survive a reconnect; with a clean session
  the broker forgets in-flight packet ids. It is not said whether the Pi resends within a connection, what it
  resends after a reconnect, or for how long it keeps unacknowledged messages.
- **What the Pi does (conservative):** no resend within a connection; a PUBACK missing for 30 s closes the
  connection. On the next connection it re-publishes the unacknowledged `res` and `log` messages, in order, with
  DUP = 1 and new packet ids. Unacknowledged statuses are not re-sent (each connection signs its own, with its
  `conn`). The outbox is memory only, bounded to 64 messages or 512 KiB (oldest `log` dropped first, then oldest
  `res`), and does not survive a Pi restart. SM never re-publishes a `req` (A) and the broker keeps no session, so
  no duplicate id would ever fetch a lost final from the D.5 cache: the Pi itself re-publishes, at its next start,
  every cached final the broker had not acknowledged (Q59). Log entries are recovered through `log-sync`.
- **Proposal:** state those rules in I.2, or the ones SM prefers.

## Q47. A command whose receipt cannot be saved

- **Section:** D.3 (persist `last_seq` and the `received` entry in one fsynced write before acting), I.2.
- **Issue:** not said what the Pi does on the broker side when that write fails (full or failing storage).
- **What the Pi does:** publishes nothing for it, does not send the PUBACK, closes the connection and reconnects with
  backoff; the local page shows the storage error. It never acts on an envelope it could not record.
- **Proposal:** add to D.3: "If the write fails the Pi neither answers nor acknowledges the PUBLISH."

## Q48. Which names the status `allow` lists

- **Section:** D.7 (`allow`), I.7 ("Group names are the E.4 names exactly; status `allow` uses them"), E.4
  (`basic` is derived, `system` is always allowed).
- **Issue:** not said whether `allow` lists the derived `basic` and the always-on `system`.
- **What the Pi does:** lists only the switchable groups the owner turned on (`charging`, `comfort`, `security`,
  `access`, `alerts`, `media`, `software`, `admin`, `schedules`), in that order; never `basic` or `system`.
- **Proposal:** say so in D.7 (SM derives `basic` by the E.4 rule for display).

## Q49. Status fields a Pi build without the BLE executor cannot fill

- **Section:** D.7 (`ble`, `session`, `vehicle`), I.0.
- **Issue:** a build that answers only system verbs (the Pi's piece 2) has no command session and does not read
  BCS itself. D.7 has no value for "not read" in `ble` or `session`.
- **What the Pi does:** `session` both `false`; `ble` = `no_key` without a usable car key, `connected` when the
  Pi's BLE health check for its existing controls passes, else `error`; `rssi` absent; `vehicle` carries only `gear`
  and `gear_age_ms` from the Pi's telemetry when it has a P/R/N/D reading, and omits `asleep`, `user_present` and
  `bcs`. `verbs` lists only the system verbs, so SM shows no car command for it.
- **Proposal:** state in D.7 that `vehicle` members are absent when the Pi has not read them.

## Q50. How often the Pi writes a `dropped` entry

- **Section:** I.3 ("drops are silent, with a local log at most 1/min"), D.8 (`dropped` is a "counted summary").
- **Issue:** the pace of `dropped` entries (which are also published on `…/log`) is not given.
- **What the Pi does:** at most one `dropped` entry per minute, only when something was dropped, with the counts by
  reason since the previous one; the same summary is its local log line.
- **Proposal:** state the pace in D.8.

## Q51. A `log-sync` while another is still sending

- **Section:** D.8, Q29.
- **Issue:** with the Pi pacing batches (Q29), a second `log-sync` can arrive before the first finished.
- **What the Pi does:** answers each with its own final; the newest request replaces the batches still owed to the
  older one.
- **Proposal:** add to D.8 or Q29's answer.

## Q52. `rotate-key` details

- **Section:** B.3, D.2 (`rotate-key`), Q23.
- **Issue:** not said what the Pi does when `new_pub` is the key it already trusts, what happens to the old kid's
  `last_seq`, and whether a rotation touches the master switch, the groups, car codes, `idem` or the id cache.
- **What the Pi does:** the same key → `done`/`already`, nothing changed. Otherwise it writes `last_seq` 0 for the
  new kid, then pins the new key, then forgets the old kid's `last_seq` (only the pinned key is ever accepted); it
  keeps the master switch, groups, opening cap, car codes, `idem` records and the id cache; it appends a `rotate`
  entry, then the command's `cmd` entry and final. Once the new key is pinned, a redelivery of the `rotate-key`
  envelope (signed with the old key) is dropped silently at the `kid` check, before the id is looked up, so no
  restart answer or cached `done` can be fetched that way. A crash after the pin is covered by the Pi's own
  answers at start instead (Q58 for a missing final, Q59 for an unacknowledged one); see Q60.
- **Proposal:** adopt in B.3.

## Q53. "NTPSynchronized = yes since boot"

- **Section:** D.4.
- **Issue:** "since boot" can mean "has been synced at least once since boot" or "is synced now". The Pi's telemetry
  steps the system clock from the car's clock when they differ by more than 5 minutes (no internet), which clears
  the kernel's synced flag until NTP syncs again.
- **What the Pi does (conservative):** reads the kernel NTP state for every envelope and every status, by the
  rule `timedatectl show -p NTPSynchronized` uses (Q61), so it refuses `clock_unsynced` whenever the clock is not
  synced now, including after such a step.
- **Proposal:** D.4: "until the clock is synced (`NTPSynchronized=yes`), checked for each envelope".

## Q54. The link and status while the master switch is off

- **Section:** B.2 steps 2 and 4, G.5, I.7.
- **Issue:** B.2 needs a connection and a `ping` while the master switch is still off; the spec does not say
  whether the Pi stays connected (and publishes status) whenever it is paired, or only while the switch is on.
- **What the Pi does:** connects whenever it is paired; with the master switch off it publishes status
  (`control_on:false`) and answers only `ping`, `cancel` and `log-sync` (Q23). Unpaired, it never connects.
- **Proposal:** I.7: "While paired, the Pi stays connected; the master switch governs commands only."

## Q55. The Pi key at a repeat pairing

- **Section:** B.2 step 2 ("On save, the Pi generates its key"), B.3 (New Pi key), I.1, Q42 (unpair keeps the key).
- **Issue:** read literally, every pairing save makes a new Pi key; B.3 has a separate "New Pi key" action and Q42
  keeps the key across unpair.
- **What the Pi does:** creates the key on the first pairing and keeps it on later pairings; the owner replaces it
  with New Pi key.
- **Proposal:** B.2: "On save, the Pi generates its key if it has none".

## Q56. No single pairing text to paste

- **Section:** B.2 steps 1 and 2 (SM's dialog shows the broker URL, user name, password, car slug, `vin_h`, `smk1:`
  text, fingerprint and SPKI SHA-256; the owner "pastes the broker URL, username, password and `smk1:` text").
- **Issue:** the spec defines no combined text (one blob holding every value) that SM could offer for a single paste;
  each value is shown and pasted on its own.
- **What the Pi does:** its page has one field per value (broker URL, user name, password, car slug per Q44, the
  `smk1:` key, the optional pin per Q45) and accepts nothing else; it fills in the car slug from a `carlink-<car>-<8
  hex>` user name. It invents no combined format.
- **Proposal:** keep separate values, or define one text format (prefix, field order, encoding) in B.2 that both sides
  parse with the B.1a rules.

## Q57. Which `conn` becomes the next `prev_conn`

- **Section:** C.2 (a replaced connection is a reconnect when the new connection's first verified status names it
  as `prev_conn`), D.7 (`prev_conn` "the `conn` of this Pi's previous connection").
- **Issue:** SM learns a connection's `conn` only from a verified status. A connection that subscribed but died
  before its first status reached the broker (a flapping uplink) has a `conn` SM never saw. If the Pi names it as
  the next `prev_conn`, SM cannot match it to anything and counts a takeover; three in 10 minutes set `auto_off`.
  D.7 does not say whether "previous connection" means the last attempt, the last subscribed connection or the last
  one SM could have seen.
- **What the Pi does:** saves a connection's `conn` as the next `prev_conn` only once the broker acknowledged
  (PUBACK) that connection's first status; until then the earlier one stays. So `prev_conn` is always a `conn` whose
  signed status reached the broker. Nothing else depends on it.
- **Proposal:** D.7: "`prev_conn`: the `conn` of this Pi's latest connection whose first status the broker
  acknowledged". SM should match `prev_conn` against the last `conn` it verified for the car, not the replaced TCP
  connection's (which it may never have heard from).

## Q58. The D.3 restart answer when SM never sends the id again

- **Section:** D.3 ("An `id` found as `received` with no final (the Pi restarted mid-command) is answered with a
  signed final `failed`/`internal`"), A ("SM never re-publishes a `req`"), D.8 (`cmd`: exactly one per verified
  command id).
- **Issue:** D.3 is written as an answer to a repeat of the id, which A rules out (and the broker keeps no
  session). Read that way, a command the Pi received just before a restart never gets a final, and never a `cmd`
  entry in the log.
- **What the Pi does (conservative):** at start, after repairing its log and before taking any request, it decides
  the D.3 restart answer for every id received in an earlier run with no final: `failed`/`internal`, msg "Pi
  restarted during the command; it may have happened", signed, cached, logged as its `cmd` entry, and published on
  the first connection. A later repeat of the id gets that cached final (D.5). Its `at_ms` is the Pi's clock at
  start, which may not be synced yet.
- **Proposal:** D.3: "At start, the Pi answers every id it received with no final with the restart answer, without
  waiting for a repeat."

## Q59. Finals that were never acknowledged before a restart

- **Section:** I.2 ("resend on DUP"), C.1 (`res`: "plus cached re-sends (D.5)"), D.6 ("After `accepted`, exactly one
  final follows"), Q46.
- **Issue:** with a clean session and no `req` re-publish, a final still in the Pi's outbox (or sent but not
  acknowledged) when the Pi loses power is lost for good, although it is cached on disk. For `rotate-key` SM then
  never learns that the Pi pinned the new key (B.3).
- **What the Pi does:** keeps a mark per cached final until the broker's PUBACK for it arrives. At start it
  re-publishes, oldest first and with DUP = 1, every cached final (still inside the D.5 window) whose mark is still
  there, verbatim from the cache. A new Pi key, a new pairing and unpair forget the marks (those finals must not go
  out again). SM ignores an identical repeat (D.5).
- **Proposal:** add to I.2: "A cached final whose PUBACK did not arrive is re-published after a restart".

## Q60. How SM learns a rotation it never got the `done` for

- **Section:** B.3 ("SM keeps the old key until every paired car has acknowledged … A car that never acknowledges
  must be re-paired locally"), D.2 `rotate-key`, Q52.
- **Issue:** after the Pi pins the new key, it drops every envelope signed with the old key at the `kid` check,
  including SM's own resend of the `rotate-key` request. If the `done` is lost, SM's only other evidence is the
  status: its `sm_kid` is the new kid from then on.
- **What the Pi does:** re-publishes an unacknowledged `done` at its next start (Q59) and reports `sm_kid` in every
  status; nothing else.
- **Proposal:** B.3: "SM also treats a verified status whose `sm_kid` is the new kid as the car's acknowledgement."

## Q61. Which kernel state is "NTPSynchronized", and the Pi's hourly clock step

- **Section:** D.4 ("until `timedatectl show -p NTPSynchronized` = `yes` since boot"), Q53.
- **Issue:** systemd (239 and later) reports `NTPSynchronized=yes` when `adjtimex()` succeeds and the kernel's
  maximum error is below 16 s; it ignores `STA_UNSYNC`. Any step of the clock (`settimeofday`) sets the maximum error
  to 16 s until the NTP daemon next disciplines the clock, which can take up to its longest poll (about 17 minutes
  with `ntpd`). This image runs `ntpd`, and its archive loop also steps the clock with `ntpdig -S` once an hour
  whenever a time server answers, so the Pi can count as not synced for minutes of every hour.
- **What the Pi does (conservative):** uses exactly systemd's rule (call worked, maximum error < 16 s), read for
  every envelope and every status, and refuses `clock_unsynced` whenever it fails; the local page says the clock
  was just set and waits for NTP. **Fixed in this build:** nothing Sentry USB runs steps a synced clock any more
  (the NTP daemon itself may still step after a large offset, see below). The
  archive loop's `set_time` (at boot, after each archive and hourly) and its startup `restore_clock_from_checkpoint`
  skip while `timedatectl show -p NTPSynchronized` says `yes` (tests `test/archiveloop-set-time.test.sh`,
  `test/archiveloop-clock-checkpoint.test.sh`); the telemetry service's clock-from-car correction
  (`tesla_telemetry/src/clock_sync.rs`) checks the same `adjtimex` rule. What remains steps only an unsynced clock:
  fake-hwclock and the Pi 5 RTC unit at boot (and fake-hwclock never moves the clock back). The NTP daemon itself
  steps only after a large offset, which is rare. A daemon always runs: on Debian 12 setup installs `ntp` (ntpsec,
  which replaces systemd-timesyncd); Debian 13 has no `ntp` package, and installing it together with
  busybox-syslogd used to fail both, so setup now installs them apart and keeps systemd-timesyncd (shipped with
  Raspberry Pi OS) enabled when `ntp` is missing, with its state folder `/var/lib/systemd/timesync` on a tmpfs like
  `/var/lib/ntp`, so it can start on the read-only root. Both set the kernel's maximum error on each update, so the
  `adjtimex` rule reads synced while a time server is reachable. Not yet checked on a Debian 13 Pi after the root
  goes read-only (`systemctl status systemd-timesyncd`, `timedatectl`); a unit set up before this build without
  busybox-syslogd needs setup run again.
- **Proposal:** D.4: name the rule ("the kernel's maximum error is below 16 s, as `timedatectl` reports") and say
  whether a short loss after a step is expected.

## Q62. A storage failure after the receipt is saved

- **Section:** D.3 (persist the receipt before acting), D.6 ("After `accepted`, exactly one final follows"), Q47.
- **Issue:** Q47 covers a receipt that cannot be saved. Not said: what the Pi does when a later write fails (the
  cached `accepted`, the final, the key pin of `rotate-key`) after the receipt was saved, so a final is owed.
- **What the Pi does:** stops car control at once (the link closes, nothing more is answered) and tries to open its
  state again every minute; the next successful start answers the id with the D.3 restart answer (Q58). It never
  answers it twice and never runs it again.
- **Proposal:** add to D.3: "A write failure after the receipt is treated like a restart."

## Q63. Group switches after unpair or a new pairing

- **Section:** I.7 ("Settings for groups … all default off"), I.1 (unpair), B.2 step 2, Q42.
- **Issue:** Q42 first kept the groups across unpair and re-pair. A pairing with another SM (or the same one later)
  then started with groups on from before, which the page did not show while unpaired, and turning one off needed
  the master switch on first.
- **What the Pi does (conservative):** unpair and every pairing turn the master switch and every group off; the
  opening cap and the I.4 counters are kept. A group can always be turned off on the page, master on or not.
- **Proposal:** I.1 and B.2 step 2: "Unpair and pairing set the master switch and every group off."

## Q64. A control state that cannot be read

- **Section:** I.1 (state in a persistent folder; "New Pi key. Unpair" are local actions), P2.4 (fail closed).
- **Issue:** not said what the owner can do when the Pi's control state is damaged (an SD card after a power cut):
  with the state unreadable, Unpair and New Pi key cannot run either.
- **What the Pi does:** stays off (fail closed) and tries to open the state again every minute. Its page offers a
  confirmed, login-only "Reset Sentry Mate control" while the state cannot be opened: it removes the pairing, the
  broker login, every switch (back to defaults, all off), the car codes, the command records and their cached
  results, then opens the state again, unpaired. The log and the Pi key stay; either is renamed aside (never
  deleted) if it cannot be read. The reset is logged as an unpair. The I.4 counters are lost with the damaged
  `state.json`.
- **Proposal:** I.1: "A local reset is available when the state cannot be read; it is an unpair plus a reset of the
  switches."


---

Entries Q65 to Q85 come from piece 3 (the BLE executor and the car verbs, `docs/car-control-pi-design.md` P3).

## Q65. What `attempts` counts

- **Section:** D.6 ("`attempts` = BLE action sends made, 0 when none"), D.3, E.2.
- **Issue:** not said whether the automatic wake before an `if-asleep` verb is an "action send", nor whether a send
  the car answered with "session stale, retry" (a SessionInfo refresh) or WAIT counts.
- **What the Pi does:** counts every frame of the verb's own action that was written to the car (answered OK,
  refused, answered "not executed", or unanswered). The automatic wake is not counted (`woke:true` reports it); for
  the `wake` verb its wake sends are the action and are counted. A send stopped before the write (deadline, stale
  gate read, cancel, no connection) is not counted.
- **Proposal:** D.6: "`attempts` counts the verb's own action frames written to the car; the automatic wake is
  reported by `woke`, not counted."

## Q66. Which failures are retried, and how often

- **Section:** I.5 ("retries only while the deadline allows"), D.3, E.2 ("re-run before every retry").
- **Issue:** the spec bounds retries by the deadline only. Resending after an unanswered send can run a command
  twice (two honks, two HomeLink presses, a media toggle undone, a PIN attempt burned, a software update moved). It
  also does not say which car answers mean "not run".
- **What the Pi does (conservative):** at most 3 action sends per command. A send the car answered as not run
  (SessionInfo refresh, OPERATIONSTATUS_WAIT, MessageFault BUSY, INVALID_SIGNATURE, INVALID_TOKEN_OR_COUNTER,
  INCORRECT_EPOCH, TIME_EXPIRED, REPEATED_COUNTER) or that never reached the car is retried for every verb.
  MessageFault TIMEOUT and INTERNAL count as "no usable answer", like no reply at all: the car may have run the
  command. A send with no usable answer is retried only for the verbs whose registry resend class is `safe` (E.3); the
  verbs whose class is `once` (every powered motion among them) are never sent again after it and end `failed`
  (`timeout` or `ble_error`, "it may have happened"). Any other MessageFault is the car's refusal (`car_refused`,
  "fault <n>: <name>"). Every retry waits 1 s (400 ms after a WAIT) and re-runs the gate.
- **Proposal:** I.5: state the cap, the "not run" answers and the verbs that are never resent after an unanswered
  send.
- **Accepted by Sentry Mate, wording for I.5 ("it may have happened"):** "Once a try of the command had no usable answer, 'it may have
  happened' holds for the whole command. Every final that is not `done` ends its `msg` with it, also an `expired`,
  `refused` or `cancelled` one; its status and code stay as they are. A later try that was refused, not run or not
  sent does not take it back." The Pi does this now ("<cause>; a send got no usable reply; it may have happened"; for
  a `once` verb and for a cancel right after such a send the I.5 texts). The wait for the key card (`key-add`,
  `key-temporary`) keeps its own words. The `wake` verb does the same for its one frame: a `wake` with no usable
  answer that ends `wake_failed` or `expired` says so, and a cancel after it ends `failed`; a cancel after a `wake`
  the car answered OK ends `done`.
- **Agreed change of I.6, for the same reason:** the auto-relock after `unlock` and the re-lock after `remote-start`
  also start when the command did not end `done` but may have run (a written try with no usable answer), with the same
  window, end conditions and `relock` entry as after `done`. A command that certainly did not run starts none.

## Q67. `already`: is the command still sent?

- **Section:** D.6 (`done`/`already`: "`before` was the target"), I.5 order.
- **Issue:** not said whether the Pi skips the send when `before` already shows the target, or sends anyway.
- **What the Pi does:** always sends (the I.5 order has no skip step, and the car's own answer decides `done`); the
  code is `already` when `before` equals the verb's target on every target key, or when the car answered with an
  "already" reason that fits the verb (any reason containing "already", `is_charging` on a `charge-start`,
  `not_charging` on a `charge-stop`; see Q95: `complete` is not one). The one exception
  is `wake`: a car BCS reports awake gets `done`/`already` with nothing sent, because waking an awake car does nothing.
- **Proposal:** D.6: "`already` reports the state; it never skips the send (except `wake`)."

## Q68. `cancel` after a send the car accepted

- **Section:** I.5 ("Return `cancelled` for the in-flight command"), G.5 ("A late `done` from the Pi is still
  stored").
- **Issue:** a cancel can arrive while the action's only send is on the air or already answered OK. Reporting
  `cancelled` then would say a command that ran did not.
- **What the Pi does:** the cancel flag stops every later send (a retry, the action after a wake) and the command
  then ends `cancelled`. A command whose send the car already answered OK ends `done`; one whose send is unanswered
  ends with that send's outcome.
- **Proposal:** I.5: "`cancelled` means no further send was made; a command the car already ran reports `done`."

## Q69. A failed drive read right after a wake

- **Section:** E.2 step 3 ("A failed read refuses with `gear_unknown`").
- **Issue:** the infotainment computer often misses its first reply for a few seconds after reporting AWAKE, so the
  gate's first GVD.Drive read after a wake can time out, and every woken command would be refused `gear_unknown`.
- **What the Pi does:** within 5 s after a wake, a drive read that failed for lack of a reply (connect or timeout)
  is made once more after 1 s if the deadline allows; a second failure refuses `gear_unknown`. The gate never passes
  on a missing read.
- **Proposal:** E.2 step 3: allow one re-read of a failed read before refusing.

## Q70. Which `speed` the gate reads

- **Section:** E.2 step 2 (`SNA`/`Invalid`/absent pass "only if `speed` is absent or 0").
- **Issue:** `DriveState` has `speed` (uint32, field 102) and `speed_float` (field 106). A car may send only the
  float, and a slow car can round to 0.
- **What the Pi does:** uses field 102 when present, otherwise field 106 rounded away from zero (any non-zero float is
  at least 1), so a moving car never reads as 0.
- **Proposal:** E.2: name the field and the rounding.

## Q71. `charge-cable-unlatch`: the message and "plugged in"

- **Section:** E.3 (`charge-cable-unlatch`, P1, "the Pi requires plugged in (GVD.Charge) else `precondition`").
- **Issue:** the row says the Pi already has the verb (P1); it does not. The BLE protocol has no unlatch message: Tesla
  documents the charge-port-open command as also releasing a plugged-in cable. "Plugged in" is not defined.
- **What the Pi does:** sends `ChargePortDoorOpen` (VA#62) only after a GVD.Charge read for this command shows
  `charging_state` NoPower, Starting, Charging, Complete, Stopped or Calibrating; Disconnected, Unknown or an
  unreadable state refuses `precondition`. The `after` value `cable_latched` (from `charge_port_latch`) shows whether it
  worked.
- **Proposal:** E.3: name the message and the plugged-in rule, and change the phase to P2.

## Q72. `door-open` / `door-close`: which door is `fl`

- **Section:** E.3 (`door` ∈ fl,fr,rl,rr), D.7 (`doors_open` bit 0 fl … bit 3 rr).
- **Issue:** VCSEC names the doors `frontDriverDoor`, `frontPassengerDoor`, `rearDriverDoor`, `rearPassengerDoor`. On
  a right-hand-drive car the driver's door is front right, so a fixed fl = driver mapping opens the wrong door there,
  and BLE gives the Pi no reliable way to know the drive side.
- **What the Pi does (conservative):** `door-open` and `door-close` are not supported by this build (absent from
  `verbs`, refused `unknown_verb`). For `doors_open` (status and `auto-secure`) it uses driver = left (bit 0
  `frontDriverDoor`, 1 `frontPassengerDoor`, 2 `rearDriverDoor`, 3 `rearPassengerDoor`); the relock watch counts any
  open door, so the mapping does not matter there.
- **Proposal:** E.3/D.7: use `driver_front`, `passenger_front`, `driver_rear`, `passenger_rear` (the car's own names)
  for the arg and the bitmask.

## Q73. `key-add`: form factor and the card tap

- **Section:** E.3 (`key-add`: `pub`, `role`; "needs a key-card tap in the car"), I.5.
- **Issue:** the whitelist message needs a key form factor (`KeyMetadata.keyFormFactor`), which the args do not carry.
  Two flows exist: a signed `addKeyToWhitelistAndAddPermissions` from the Pi's owner key, and the unsigned add-key
  request that waits for a card tap; the row says a tap is needed but not which flow, nor how long the Pi waits (the
  tap can take longer than the 90 s window, and the car answers WAIT meanwhile).
- **What the Pi does:** not supported by this build (refused `unknown_verb`, absent from `verbs`).
- **Proposal:** E.3: add `form` ∈ ios_device, android_device, cloud_key (the Pi's own pairing uses cloud_key), name the
  flow, and say whether `done` means "request delivered" or "key enrolled".

## Q74. `key-temporary`: which role

- **Section:** E.3 (`key-temporary`: `pub`, `seconds`).
- **Issue:** `addImpermanentKey` carries a `PermissionChange` with `keyRole`; the args have no role, and the same
  form-factor question as Q73 applies.
- **What the Pi does:** not supported by this build.
- **Proposal:** E.3: add `role` (driver, charging_manager, vehicle_monitor) and `form` to the args.

## Q75. `key-remove`: "SM's listed owner keys"

- **Section:** E.3 (`key-remove`: "The Pi refuses its own key and SM's listed owner keys (`precondition`)").
- **Issue:** the Pi has no list of SM's owner keys.
- **What the Pi does (conservative):** reads the car's whitelist over VCSEC (GET_WHITELIST_INFO, then
  GET_WHITELIST_ENTRY_INFO per slot) for this command and refuses `precondition` when the key is the Pi's own BLE
  key, its role on the car is not one known not to be an owner key (see Q93), it is not on the whitelist, or the
  whitelist cannot be read.
- **Proposal:** E.3: "refuses its own key and any key whose role on the car is owner or fleet manager".

## Q76. `nearby-chargers`: where the answer goes

- **Section:** E.3 (`nearby-chargers`: `count`, `radius_km`; state keys "—"; confirm "reply only"), D.6.
- **Issue:** D.6 has no field that can carry a list of chargers (`msg` is 200 characters of text, `after` only bool,
  integer and short enum values), and the car's `GetNearbyChargingSites.radius` does not say its unit.
- **What the Pi does:** not supported by this build.
- **Proposal:** add a D.6 field for the reply (or drop the verb from v1) and name the radius unit.

## Q77. `auto-secure`: how the Pi knows the car is a Model X

- **Section:** E.3 (`auto-secure`: "Model X only; Pi refuses `unknown_verb` on others").
- **Issue:** the Pi learns nothing about the model over BLE.
- **What the Pi does:** treats the car as a Model X when the 4th character of its configured VIN (`TESLA_BLE_VIN`) is
  `X`; otherwise `auto-secure` is unsupported (absent from `verbs`, `unknown_verb`).
- **Proposal:** E.3: state the VIN rule.

## Q78. `battery-precondition`: which message

- **Section:** E.3 (`battery-precondition`, `on`, P1, confirm `UI_batteryPreconditioningRequest`).
- **Issue:** the Pi has two candidates: manual battery preconditioning (`ManualPreconditioningAction`, VA#731429, the
  Pi's `manual-precondition-start/stop`) and max preconditioning (`HvacSetPreconditioningMaxAction`, VA#12), which is
  already `defrost-max`.
- **What the Pi does:** `ManualPreconditioningAction` start/stop; `precond_on` from `ChargeState.manual_precon_status`
  (Heating, KeepHot → true; Idle → false). The car refuses it on software before 2026.44 (`car_refused`).
- **Proposal:** E.3: name the message.

## Q79. State keys with no BLE source, and the value encodings

- **Section:** D.6 (`before`/`after` values), E.3 state keys.
- **Issue:** `guest_on`, `keep_acc`, `low_power` and `p2d_on` are not in any vehicle-data reply the BLE protocol
  offers (`VehicleData` has no `VehicleState`, and there is no pin-to-drive, low-power or keep-accessory field).
  Several other keys need a mapping the spec does not give.
- **What the Pi does:** those four are always `null`. Mappings: closures (`frunk_open`, `trunk_open`, `tonneau_open`,
  `charge_port_open`, `doors_open`) are open for OPEN, AJAR, OPENING, CLOSING and `null` for UNKNOWN or FAILED_UNLATCH
  (a field the car leaves out decodes as CLOSED, proto3's default); `defrost_on` is `defrost_mode == Max`; `keeper`
  maps Off/On/Dog/Party to off/keep/dog/camp; `cop` is off/on/fan_only; `set_dc` is the driver setpoint ×10;
  `limit_mph` and `volume` (×10) are rounded; `windows_open` is true when any window is open; `update_state` is
  installing/scheduled/available/wifi_wait/downloading; `charging` is true for Starting and Charging;
  `charge_port_open` comes from BCS, not GVD.Charge.
- **Proposal:** E.3: list the value of each state key, and drop the four keys or mark them "not readable over BLE".

## Q80. `manual_override` in the climate messages

- **Section:** E.3 (`climate-*`, `defrost-max`, `climate-keeper`, `bioweapon-mode`).
- **Issue:** these messages carry a `manual_override` flag the args do not set.
- **What the Pi does:** always `false`, as the Pi's existing climate and defrost commands do (the Tesla app's
  behaviour).
- **Proposal:** E.3: "`manual_override` is always false".

## Q81. Auto-relock details

- **Section:** I.6 (auto-relock), I.7 (local settings).
- **Issue:** not said: what "respects the local master switch and cancel" does to a running watch; whether a failed
  relock is retried; what happens when BCS cannot be read when the window ends; where "the car leaves P" is read; where
  the 30..300 s setting lives; whether a watch survives a Pi restart.
- **What the Pi does:** master off, unpair, or a `cancel` naming the unlock's id (or `all`) end the watch with no lock
  sent (the `kill` entry records it). At the end of the window an unreadable BCS does not stop the lock. A lock that
  gets no answer or a "not run" answer is resent every 2 s for at most 30 s; one `relock` entry records the outcome.
  "Leaves P" is a GVD.Drive reading (made only while BCS says awake) or the telemetry gate file (≤ 10 s old) showing
  R, N or D. BCS reading locked also ends the watch. The seconds are a Pi setting (`relock_s`, default 60), not in
  SM's status. A restart no longer ends the watch (Q98).
- **Proposal:** I.6: state each of these, especially whether master off and cancel should leave an unlocked car
  unlocked.

## Q82. Remote-start re-lock details

- **Section:** I.6 ("if CAN or GVD does not show D within 120 s, send `lock` again and log it").
- **Issue:** the Pi has no CAN; not said whether this lock passes the Park gate, how it is logged, or what ends it.
- **What the Pi does:** GVD.Drive every 5 s (and the gate file); D ends the watch. At 120 s it sends RKE LOCK without
  the Park gate (I.6: side effects that send only `lock` skip it), with the relock retry rule (Q81), and writes a
  `relock` entry with the remote-start's id. Master off, unpair or a cancel naming it end the watch.
- **Proposal:** I.6: say the entry kind and that the gate is skipped.

## Q83. The Sentry hold

- **Section:** I.6 (Sentry hold), E.3 (`sentry-off`: "sets the persistent Pi hold").
- **Issue:** not said: when the hold is written (before or after the car's answer); what happens to it when the
  command fails; whether only Sentry Mate's `sentry-on` clears it; whether keep-awake's own start (which turns Sentry
  on for SENTRY_CASE 1/2) must respect it; how a clear is logged (D.8 has no kind for it).
- **What the Pi does:** writes the hold after the gate passed and before the first send (so keep-awake cannot turn
  Sentry back on in between), and removes the existing keep-awake flag as every SentryUSB `sentry-off` does. It removes
  the hold again when nothing was sent or the car refused, but only a hold this command wrote (Q91); any other outcome
  keeps it. Only Sentry Mate's `sentry-on`
  (`done`), the Pi page and a reading of R/N/D clear it. While it exists, keep-awake's start sends no `sentry-on` and
  keeps the car awake as SENTRY_CASE 3 does, the daemon's in-band hold and `sentry-ensure` send nothing. A clear is
  logged locally only.
- **Proposal:** I.6: state each rule; add a D.8 kind (`hold`) if SM wants the clears in the chain.

## Q84. Where `before` and `after` come from

- **Section:** I.5 ("`before` read, then `send_checked` …, then `after` read (BCS or GVD per verb)").
- **Issue:** the order of the `before` read against the wake and the gate, which reply each key comes from, and
  whether `after` is read when the command did not end `done` are not said.
- **What the Pi does:** wake → `before` → gate → send(s) → `after`. Lock and closure keys (and `charge_port_open`) come
  from BCS, everything else from the GVD sub-state of P3.2. `after` is read whenever at least one action frame was
  sent, whatever the final, so SM sees the state after a timeout too.
- **Proposal:** I.5: state the order and the source per key.

## Q85. The Pi's own BLE health before a command

- **Section:** D.6 failure codes, I.5.
- **Issue:** the Pi's other controls (Home Assistant, the dashboard) refuse at once when the BLE health check fails or
  no BLE key is paired; the spec does not say what car control does.
- **What the Pi does:** checks the health gate of the Pi's wake-capable controls (climate, charge limit) before
  opening a BLE lease: no key → `failed`/`no_session`; a failing health check or no BLE service → `failed`/`ble_down`.
  Nothing is sent to the car. That gate passes the quiet "delayed" and "idle" states (a parked car polled every few
  minutes, a sleeping car) and still blocks faults, a needed re-pair and keep-awake/archive radio pauses; the strict
  gate of the other controls (an authenticated reply within 60 s) would refuse `wake` and every command to a sleeping
  car (the E.2 asleep-VCSEC path could never run). The status `ble: connected` follows the same gate.
- **Proposal:** D.6: map these two cases to `no_session` and `ble_down`.

## Q86. A VCSEC `CommandStatus` of OPERATIONSTATUS_WAIT

- **Section:** D.6 ("the car's answer decides"), I.5 (retries), E.2.
- **Issue:** a VCSEC command (lock, unlock, closures, `remote-start`, `auto-secure`, `key-remove`) can be answered
  with `CommandStatus.operationStatus = WAIT`. The spec does not say whether that means "done", "not run, resend" or
  "still running". The Pi's other controls count it as success; Tesla's vehicle-command resends after it.
- **What the Pi does (conservative):** a WAIT is not an OK reply, so it is never `done`. It is classed as "sent, no
  usable answer" (`Unknown`): resent only for verbs where a second identical command cannot do more than the first
  (P3.2 Rep `S`), never for `remote-start` or `auto-secure`, which end `failed`/`ble_error` ("it may have happened").
  The routable-level OPERATIONSTATUS_WAIT (a status-only reply) stays "not run" (Q66).
- **Proposal:** I.5: say how a VCSEC WAIT is read.

## Q87. A damaged Sentry hold file

- **Section:** I.6 (Sentry hold).
- **Issue:** the hold file is JSON (`{"v":1,"set_ms":…,"id":…}`); not said what keep-awake does when it exists but
  does not parse (a power cut mid-write, a manual edit).
- **What the Pi does (conservative):** the hold is in effect while the file exists at all (or cannot be checked);
  only a missing file releases it, so a damaged file never lets keep-awake turn Sentry back on. The Pi page's release
  button removes it.
- **Proposal:** I.6: "the hold is the file's presence".

## Q88. The `wake` verb when BCS cannot tell whether the car sleeps

- **Section:** E.3 `wake`, D.6 `already`.
- **Issue:** BCS `vehicleSleepStatus` can be UNKNOWN. The `wake` row only says an awake car is `already`.
- **What the Pi does:** only a BCS reading of AWAKE gives `done`/`already` with nothing sent; ASLEEP or UNKNOWN sends
  the wake (it is what was asked, and a wake cannot do more than wake), then polls until AWAKE. `before.asleep` is
  `null` for UNKNOWN.
- **Proposal:** E.3: "`already` only when BCS reports AWAKE".

## Q89. What the three-send cap counts

- **Section:** I.5 (retries), D.6 `attempts`.
- **Issue:** Q66 caps an action at three sends. A send can also end with nothing written: the connect or handshake
  failed (`NotSent::Connect`/`Handshake`), or the session refused to write because the gate read went stale or the
  deadline came near (`NotSent::Guard`). Not said whether these use the cap.
- **What the Pi does:** connect and handshake failures count towards the three tries (so a car out of range ends
  `failed`/`ble_down` or `no_session`, not `expired`), but not towards `attempts` (nothing was written). A guard
  refusal is not a try: the executor reads afresh and asks the gate again, at most three times, then ends
  `failed`/`ble_error`. When the cap ends a command after "not run" answers, the code is `ble_error` with the car's
  words.
- **Proposal:** I.5: name the outcomes the cap counts.

## Q90. The relock entry when the lock could not be sent, and a cancelled command's watch

- **Section:** I.6 (auto-relock, remote-start re-lock), D.8 `relock`.
- **Issue:** I.6 logs `relock` for a lock the Pi sent. Not said: (a) a relock that could not reach the car for its
  whole 30 s retry window; (b) a car answer "already locked" to the relock; (c) whether an `unlock` that ended `done`
  after its `cancel` arrived (Q68) starts the watch.
- **What the Pi does:** (a) logs `relock {status: failed, code: ble_down}` (or `timeout`/`ble_error`/`no_session`), so
  the owner sees the car was not locked again; (b) logs `done`/`ok`; (c) starts no watch: the cancel named the
  unlock's id, and I.6 says a cancel naming it ends the watch. A watch stopped by master off, unpair or cancel after
  a lock was written but not confirmed logs `failed` with the last code.
- **Proposal:** I.6: list the `relock` outcomes.

Entries Q91 to Q98 come from the review of piece 3.

## Q91. Which Sentry hold a `sentry-off` that was not run removes

- **Section:** I.6 (Sentry hold: "only `sentry-on`, the Pi UI or leaving P clear it"), Q83.
- **Issue:** Q83 removes the hold again when the `sentry-off` sent nothing or the car refused it. A hold from an
  earlier `sentry-off` that worked can already be there; I.6 gives no rule that lets a later, failed `sentry-off`
  remove it, and doing so lets keep-awake turn Sentry back on although Sentry Mate turned it off.
- **What the Pi does (conservative):** a `sentry-off` writes the hold only when there is none (an existing hold keeps
  its id and `set_ms`), and removes it after "not run" only when the file's id is its own. A hold that cannot be
  written ends the command `failed`/`internal` with nothing sent, and keep-awake's own flag is left alone.
- **Proposal:** I.6: "a failed `sentry-off` never removes a hold an earlier one set".

## Q92. Which readings count as "the car left P", and the relock's last check

- **Section:** I.6 (auto-relock ends when "the car leaves P"; the hold clears when the car leaves P), owner rule
  "never from cached data".
- **Issue:** the telemetry gate file is accepted by age alone (≤ 10 s for a watch, ≤ 30 s for the hold), so a
  reading made before the unlock or the `sentry-off` (the car was just parked) ended the watch or cleared the hold.
  I.6 also does not say whether the relock's retries (Q81) re-check the end conditions.
- **What the Pi does:** a gate-file reading counts only when it was made after the watch started (for the hold: after
  its `set_ms`); any such reading of R/N/D ends the watch (or clears the hold), even if a later poll reads P again. The
  relock reads BCS (and the drive state when awake) on the same lease right before every lock try, and stops with no
  send when a door, the trunk or the frunk is open, someone is in the car, or the car left P; a reading of locked
  then ends it (`done`/`ok` if a lock was written before, nothing logged otherwise). An unreadable BCS still does not
  stop the lock (Q81).
- **Proposal:** I.6: "only readings made after the unlock count; every relock send is preceded by a fresh check".

## Q93. `key-remove`: which roles are removable

- **Section:** E.3 (`key-remove`), Q75.
- **Issue:** the whitelist entry's `keyRole` is a proto3 enum: a car that leaves it out reports ROLE_NONE (0), so
  "refuse OWNER and FM" lets an owner key whose role the car does not report be removed. SERVICE (1) and role numbers
  this build does not know are not owner-free either.
- **What the Pi does (conservative):** removes only keys whose role on the car is DRIVER (3), VEHICLE_MONITOR (5),
  CHARGING_MANAGER (6) or GUEST (8); every other value (NONE, SERVICE, OWNER, FM, unknown) is refused `precondition`
  ("the car does not report this key as a non-owner key", or "an owner key cannot be removed").
- **Proposal:** E.3: list the removable roles.

## Q94. Waking the car for an action that cannot be sent in time

- **Section:** D.3 (before every BLE send, the wake included, `now + est_ms ≤ exec_deadline_ms`), E.2 step 1.
- **Issue:** D.3 checks the wake against its own estimate (3000 ms). With less time left than the action's estimate
  (5000 ms for an infotainment verb), the Pi already knows the action cannot be sent, but the wake check passes and the
  car is woken for nothing.
- **What the Pi does (conservative):** the automatic wake is sent only when `now + max(3000, est_ms(verb)) ≤
  exec_deadline_ms`; otherwise the command ends `expired` with `woke:false` and nothing sent.
- **Proposal:** D.3: "an automatic wake is sent only when the action itself still fits the deadline".

## Q95. Which car reasons mean "already"

- **Section:** D.6 (`done`/`already`: "`before` was the target"), Q67.
- **Issue:** the infotainment refusal reasons `is_charging`, `not_charging` and `complete` were taken as "already" for
  every verb. `charge-start` on a car whose charge is complete is answered `complete`: reporting `done`/`already` says
  the car is charging when it is not, and `is_charging` or `not_charging` given for another verb is not that verb's
  target at all.
- **What the Pi does (conservative):** a reason containing "already" is `already` for any verb; `is_charging` only for
  `charge-start`; `not_charging` only for `charge-stop`; anything else (`complete` included) is `refused`/`car_refused`
  with the car's words. The car's words are kept in `msg` for `already` too. A VCSEC `NominalError` (for example
  GENERICERROR_CLOSURES_OPEN) is the car's refusal (`car_refused`, "vehicle security: GENERICERROR_…"), not an
  unreadable reply.
- **Proposal:** D.6/E.3: list the "already" reasons per verb.

## Q96. A late `cancel` of a `remote-start` the car ran

- **Section:** I.6 (remote-start re-lock), Q68, Q90 (c).
- **Issue:** Q90 (c) starts no relock watch for an `unlock` whose `cancel` arrived after the car ran it. Not said
  whether the same holds for `remote-start`, where the watch is the re-lock after a drive-enabled start.
- **What the Pi does (conservative):** a `remote-start` that ends `done` always starts its 120 s re-lock watch, also
  after a late `cancel` naming it (the start cannot be undone, the re-lock keeps the car secured). Master off and
  unpair still keep any watch from starting (G.5: no BLE send then).
- **Proposal:** I.6: say whether a late cancel drops the re-lock.

## Q97. "A lock arrives" and the auto-relock

- **Section:** I.6 (auto-relock: the watch ends when "a lock arrives").
- **Issue:** read as "a `lock` was accepted", the watch ends before that lock runs; a lock that then fails (gate,
  deadline, the car's refusal, Bluetooth) leaves the car unlocked with no relock.
- **What the Pi does (conservative):** the unlock watch ends when a `lock` from Sentry Mate ends `done` (or when a poll
  reads the car locked); an accepted lock that fails leaves the watch running.
- **Proposal:** I.6: "a lock that succeeds".

## Q98. Auto-relock across a restart of the Pi's service

- **Section:** I.6 (auto-relock, remote-start re-lock), Q81 ("a restart ends the watch").
- **Issue:** Q81 let a restart (self-update, crash) end the watch, which leaves the car unlocked against the owner's
  rule "lock again if no door opens within 60 s".
- **What the Pi does:** before the `unlock` (or `remote-start`) is sent it saves a record (id, kind) in the control
  folder; when the watch starts the record gets the window's end; it is removed when the watch ends, or when the
  command ends without starting one. At service start a record resumes its watch for what is left of the window (a
  whole window when the command was cut off mid-way), with the usual end conditions and the usual `relock` entry, and
  only while the master switch is on and the Pi is paired (otherwise the record is dropped and a warning logged). A
  record that cannot be saved ends the command `failed`/`internal` with nothing sent.
- **Proposal:** I.6: "watches survive a restart of the Pi's service".

---

# Questions on v1.2 (2026-12-11)

## Q99. Checking the copied vectors without fetching Sentry Mate

- **Section:** I.8, B.1a "Vector files", `vectors/README.md` ("the Pi's CI fails when a copied file differs from
  that commit"), answer Q1.
- **Issue:** the Sentry Mate repository was private (it is public now) and the Pi's CI has no credentials for it, so
  CI could not fetch the commit named in `vectors/SOURCE` and compare. A check made only against files in the Pi repo proves the files were
  not edited after the copy, not that the copy was right.
- **What the Pi does:** two checks. **Online (now that the Sentry Mate repository is public):**
  `tools/check-carlink-vectors.sh` fetches the commit in `vectors/SOURCE` from
  `https://github.com/skittles-fivem/Sentry-Mate.git` with no credentials (`git fetch --depth 1`) and compares the
  folder file by file (`diff -r`, `SOURCE` and `pi-extra/` excepted on the Pi's side, `pi-extra/` on Sentry Mate's);
  any difference, missing file or extra file fails. CI runs it in the Test job after `cargo test`; it also takes a
  local Sentry Mate checkout as its argument. **Offline:** a committed manifest outside the copied folder
  (`crates/carlink/tests/vectors.sha256`: the `SOURCE` commit, then the SHA-256 of `README.md` and of each of the 10
  `.json` files) and a test that fails when `SOURCE` differs from the manifest's commit, when a hash differs, or when
  a file is added to or missing from the folder (`SOURCE` and `pi-extra/` excepted). The manifest is written only by
  an ignored test run while re-copying, so a hand edit of a vector file fails CI.
- **Proposal:** settled by the direct comparison above, as `vectors/README.md` asks; nothing is needed from Sentry
  Mate. (A `vectors/SHA256SUMS` from Sentry Mate is no longer needed.)
- **Answered in v1.3:** the repository is public, so CI compares with the `SOURCE` commit itself, and the commit must be on Sentry Mate's `main`; SM also publishes `vectors/SHA256SUMS`. The Pi checks the copy three ways: `vectors_match_sha256sums` (every copied file against `SHA256SUMS`), `vectors_match_source` (the copied files, `SHA256SUMS` included, against `tests/vectors.sha256` with the `SOURCE` commit) and `tools/check-carlink-vectors.sh` (the bytes, and the commit on `main`).

## Q100. `registry.json` `verb` keys that only describe Sentry Mate

- **Section:** `vectors/README.md` "Ops" (`verb`), "compare at least `result`/`code`/…", E.3, H.3.
- **Issue:** the `verb` op's `out` has `can` and `evidence` (SM's confirm engine, H.3), `was` (SM's own history of
  the row), and per arg a `rule` string in Sentry Mate's Rust `Debug` format (`Int(60, 604800)`,
  `Enum(["driver", …])`). The Pi has no confirm engine, and copying a Rust `Debug` spelling would tie the Pi to
  Sentry Mate's internal types.
- **What the Pi does:** compares `tier` (the row's highest, E.3), `group`, `wake`, `window_s`, `state_keys`, `phase`,
  `internal`, `backend`, `s_verb`, `admin_only_verb`, and each arg's `name` and `required`; it checks the arg rules
  through the `args` cases. It does not compare `can`, `evidence`, `was` or `rule`.
- **Proposal:** README: mark `can`, `evidence`, `was` and `args[].rule` as informative (like `message` and
  `field`/`why`).
- **Answered in v1.3:** accepted; `can`, `evidence`, `was` and `args[].rule` are informative (`vectors/README.md` "Informative keys"). The Pi's runner leaves them out, as before.

## Q101. Copying the Pi's `pi-extra/` cases into Sentry Mate

- **Section:** I.8, `vectors/pi-extra/README.md`, answer Q1.
- **Issue:** the Pi's own cases now sit in `crates/carlink/vectors/pi-extra/` in the shared case format (1,001 cases in
  `registry.json`, `park.json`, `sched.json`, `encoding.json`, `hash.json`, `fp.json` and `log.json`, rewritten from
  the Pi's v1.1 stand-ins for v1.2 and with every case that repeats a shared case dropped). Each `out` carries the
  informative keys as well (`field`/`why`, `message`), since Sentry Mate's `pi_extra_vectors_pass` compares whole
  objects; the Pi compares these files exactly too. 727 came from the stand-ins; 274 more cover the S verbs, the
  `sched` message and the status `warmup` block. All 1,001 pass on the Pi, and they were also run unchanged on a
  scratch copy of Sentry Mate's crate at `f2ad7d84729e936c21b9257deb70628d840d5ca1`, where every `out` matches,
  the informative `field`/`why` words included.
- **What the Pi does:** keeps them outside the copy check and runs them in `pi_extra_vectors_pass`. Where a case's
  `out` differs from what Sentry Mate computes, the Pi changes nothing until the difference is answered here.
- **Proposal:** once the Pi commit that adds them lands, Sentry Mate opens the PR that copies `pi-extra/*.json` (and
  the README section listing them) into its `vectors/pi-extra/` and reports any case its implementation answers
  differently.
- **Answered in v1.3:** SM copied 727 cases from `8756fd7` and all agree; the Pi repo stays the source of `pi-extra/`, and a re-copy leaves it out. Five Pi cases changed with v1.3 (Q105, Q110; listed in `pi-extra/README.md`). With v1.3.4 four changed and 13 are new (1,014 cases).

## Q102. `update_state` when the car answers `Unknown`

- **Section:** E.3 "State key values" (`update_state`: `none` (no update), `available`, `scheduled`, `wifi_wait`,
  `downloading`, `installing`; null when unreadable).
- **Issue:** GVD.SwUpdate has two "nothing to report" shapes: no status field at all, and the car's own
  `Unknown` status value. The table names `none` for "no update" and null for "unreadable", but not which one the
  car's `Unknown` is.
- **What the Pi does:** no status field → `none`; the car's `Unknown` → null (the Pi read the car but cannot say
  what the state is, so it does not claim "no update").
- **Proposal:** E.3: "the car's `Unknown` status is null".
- **Answered in v1.3:** `null`, as the Pi does; `none` only when the read worked and carries no status.

## Q103. The `control_off` text when the Pi has no BLE car key at all

- **Section:** I.1 (checklist "Pairing needs the car key"), answer Q43.
- **Issue:** I.1 gives the text "The Pi's car key is for a different car; pair again" for a BLE VIN whose `vin_h`
  differs from the paired one. It does not say what the Pi answers when it has no BLE VIN at all after pairing (the
  key or `TESLA_BLE_VIN` was removed). The Pi fails closed and treats that as a mismatch, but "for a different car"
  is then untrue.
- **What the Pi does:** the same gate (`refused`/`control_off` for every verb but `ping`/`cancel`/`log-sync`,
  `control_on:false` in the status), with msg "The Pi has no BLE car key; set one up for this car". The Pi's page
  shows the same text.
- **Proposal:** I.1: "With no BLE VIN at all the same gate applies, msg 'The Pi has no BLE car key; set one up for
  this car'".
- **Answered in v1.3:** accepted, with msg "The Pi has no BLE car key; set one up for this car" (the Pi already sends it).

## Q104. Reading the car's answer to the unsigned key-card request

- **Section:** E.3 `key-add`/`key-temporary` ("the car's refusal → `car_refused`"; "a car answer WAIT means waiting
  for the tap").
- **Issue:** the request is a bare `ToVCSECMessage` with no routing address or request uuid, so the car's answer
  cannot be matched to it the way a routed reply is (a late or unrelated VCSEC frame could be read as the answer).
  Tesla's own `tesla-control` writes this request and does not read an answer. So the Pi cannot yet tell a refusal
  (whitelist full, bad request) from a WAIT; a refused request would end `failed`/`timeout` after the whole window.
- **What the Pi does:** writes the request once and polls the whitelist every 5 s (E.3). Both verbs stay unsupported
  in this build (`unknown_verb`), so this cannot happen yet; they will not be enabled before this is settled and
  field-tested.
- **Proposal:** either (a) E.3: "the Pi reads the first VCSEC `FromVCSECMessage` within 5 s of the write: a
  `CommandStatus` ERROR or a `NominalError` → `refused`/`car_refused`; WAIT, OK or nothing → keep polling", which
  the Pi would verify on a car before enabling the verbs, or (b) drop "the car's refusal → `car_refused`" for these
  two verbs.
- **Answered in v1.3:** option (b), the whitelist alone decides and `car_refused` is dropped for `key-add`/`key-temporary`. Applies when the verbs are built; they stay off in this build.

## Q105. A heating stop when BCS says the car is asleep

- **Section:** E.2 (stop rule), `park.json` `heat_stop`, S.3 test end.
- **Issue:** `heat_stop` answers `send` when BCS says asleep, but "a stop of heating the Pi itself started ... never
  wakes the car". Every heating off (`manual-precondition-stop`, `climate-off`, `precondition-max-off`) is an
  infotainment send, which needs the car awake.
- **What the Pi does:** a stop that finds the car asleep sends nothing and records the heating as ended.
- **Proposal:** E.2: "a stop that finds BCS asleep sends nothing; a sleeping car is not heating, so the heating is
  recorded as ended" (`heat_stop` keeps `send` for asleep, meaning "nothing to release").
- **Answered in v1.3:** accepted. `park::heat_stop` has a third answer, `nothing`, for a positive ASLEEP read, for every method; UNKNOWN or a failed read is not asleep. The Pi's heating stops send nothing then, never wake, and end every heating on record. v1.3.4 added `retry` and `give_up` for a Climate or Max stop that can't read the gear.

## Q106. Car-schedule edits made on the Pi's own Schedules page

- **Section:** S.3 step 2, E.2, I.9 ("no write of the car without a fresh read"), S.2 ("never wakes the car just to
  read").
- **Issue:** S.3 and E.2 describe Sentry Mate's commands. The Pi page's car edits are the owner's local action and
  are not Park-gated today. The page also has an explicit "Wake and load" button.
- **What the Pi does:** Pi-page car edits stay ungated. They take the BLE slot (at most 2 s, else 409) and the
  store lock, then do the fresh read (it wakes the car, as a page edit always has; a failed read sends nothing), the
  B.1a new id against that read, the read-back and an unconfirmed write (origin `pi`) exactly as S.3 step 2. The
  page's explicit wake stays. A list read the page takes without the store lock is not recorded when a car write
  started after it began.
- **Proposal:** I.9: "edits from the Pi's own page are not Park-gated; they follow S.3 step 2 otherwise, with
  `origin:"pi"`"; S.2: "never wakes the car just to read" applies to the Pi's own re-reads, not to an owner's
  explicit wake on the Pi page.
- **Answered in v1.3:** not as proposed. Car-schedule edits on the Pi's own page are Park-gated, follow S.3 step 2 with the page's `ver` and a 75 s deadline; "Wake and load" stays. The Pi does this now: the page sends its list `ver`, and `schedules::edit_car` checks it before the wake and after the fresh read, gates on fresh reads and sends nothing after 75 s.

## Q107. `warmup.plugged_in` with only an old plug reading

- **Section:** S.5.
- **Issue:** the warm-up distinguishes a current plug reading, a last-known one (too old to act on) and none.
  S.5 says `null` when unknown.
- **What the Pi does:** `true`/`false` only from a current reading; a last-known reading is `null`.
- **Proposal:** S.5: "`plugged_in` is `null` unless the reading is current enough for the warm-up to act on".
- **Answered in v1.3:** accepted; `null` unless the reading is current (the Pi already does this).

## Q108. A stored battery-heat schedule that fails S.3 after migration

- **Section:** S.2 (`items`, G.6 strictness), I.9, B.1a.
- **Issue:** a hand-edited entry (`days` 0, `target_dc < start_below_dc`, a minute over 1439) cannot be published:
  one bad item drops the whole message. `unaddressable` counts only car items.
- **What the Pi does:** it keeps the entry in the file, never runs it, leaves it out of `items` and shows it on its
  page as "Needs fixing".
- **Proposal:** S.2: "a Pi item that fails S.3 is left out of `items`". Optionally add a top-level `pi_invalid`
  count (≥ 1 when present, like `unaddressable`), so SM can say "N battery-heat schedules on the Pi need fixing".
- **Answered in v1.3:** accepted; the count is required as top-level `pi_invalid` (at least 1, absent rather than 0, absent while not shared), hidden schedules count towards the limit of 20. The Pi sends it, publishes a fresh `sched` (same `ver`) when only the count changes, and counts hidden schedules in the add limit.

## Q109. `lc` and `ld` share one car field

- **Section:** S.1, S.3 step 2, E.3 `scheduled-charging`/`scheduled-departure`.
- **Issue:** the car keeps one scheduled-charging mode (Off, StartAt, DepartBy). Enabling `lc` disables `ld` and the
  other way round, so the read-back of an `lc` edit also shows a changed `ld`. S.3 says a command makes exactly one
  new `ver`, and does not say whether the other item's change is `sm` or `car`. "Present only when the car reports
  them" is also not defined.
- **What the Pi does (this build):** nothing yet: `lc`/`ld` are not read, published or written (see Q114). The
  design for when they are built: compare only the edited item for success, record the change to the other legacy
  item in the same `origin:"sm"` `ver`, and treat `lc`/`ld` as present when GVD.Charge carries the
  scheduled-charging fields.
- **Proposal:** S.3: "a legacy edit's effect on the other legacy item is part of the same `sm` version"; S.1: "the
  legacy items are present when GVD.Charge carries the scheduled-charging fields".
- **Answered in v1.3:** accepted, plus one conflict rule for the pair and both published together or not at all. Applies when `lc`/`ld` are built (not in this build, Q114).

## Q110. Test-verb answers that need no car read

- **Section:** E.3 `warmup-test-start`/`-stop` (wake `if_asleep`), E.2 "Order on the Pi", S.3.
- **Issue:** `done`/`already` (warm-up heating or a test already running, the warm-up not heating), the join with a
  battery-heat run, and "Heating continues for a battery-heat schedule" are decided from the Pi's own record. By the
  order wake → pre-reads → gate → action, the Pi would wake a sleeping car just to answer `already`.
- **What the Pi does (provisional, `// SPEC-Q110`):** it follows the spec order (wake first).
- **Proposal:** E.3: "answers decided from the Pi's own heating record are given before the wake, with nothing sent
  (`woke:false`, `attempts:0`)".
- **Answered in v1.3:** accepted with a guard. With heating on record the Pi reads BCS first (never wakes): asleep ends every heating on record (a Stop is `done`/`already`, a start goes on as a new start); a failed read is `gear_unknown`. A Stop with no warm-up heating on record is answered from the record before the Bluetooth check. `warmup-test-stop`'s wake rule is now `none_already_if_asleep`; both verbs always report `warmup_state`.

## Q111. Automatic heating after "Stop heating"

- **Section:** S.3 `warmup-test-stop` ("Automatic heating may start again at its next trigger under the Pi's own
  rules").
- **Issue:** in keep-in-range mode the next trigger is "pack at or below `low_dc`", which may still hold at the next
  30 s pass, so a Stop could be undone within a minute. Today the page's Stop is a one-shot send and the automation
  re-sends its start within 20 min.
- **What the Pi does (provisional, `// SPEC-Q111`):** after a Stop of automatic heating, no new automatic start
  until the window's next occurrence. Test runs and the page's Test now still work.
- **Proposal:** S.3: "a Stop ends automatic heating for the current window occurrence".
- **Answered in v1.3:** accepted and made stricter: the hold lasts until the window's next occurrence, also for test runs, from the moment the Stop is taken, across a restart; status `warmup.held`. The Pi saves the hold (fsync) right after `accepted` (on the page: at the click), also when a cancel or kill switch ends a test run, blocks automatic starts and re-sends until the next occurrence, keeps a failed Stop's state `heating`, and sends `warmup.held`.

## Q112. Car-item S verbs: the conflict check before the wake

- **Section:** S.3 step 2 (wake, Park gate, fresh read, then the conflict rule under the store lock), E.2 "Order on
  the Pi", E.3 S rows (wake `if_asleep`).
- **Issue:** by the spec order a `sched-edit`/`sched-delete` of a car item whose `meta[item].ver` is already above
  `base_version` (or which is no longer in the store) wakes a sleeping car, reads its list, and only then answers
  `changed_on_pi`. That answer cannot change because of the read: a read only records new versions, all above
  `base_version`, so the car is woken for nothing. The same holds for "Too many schedules" on `sched-add`, except
  that a fresh read could have shown that the car or the Tesla app deleted a schedule meanwhile.
- **What the Pi does (provisional, `// SPEC-Q112` in `crates/api/src/carlink/exec.rs`):** it runs the conflict rule
  and the item limits against the store before the wake. A conflict or "Too many schedules" ends there, with nothing
  read or sent and `sched:{ver, item}` on a conflict. If the check passes, it follows the spec order and runs the
  conflict rule again under the store lock after the fresh read.
- **Proposal:** S.3 step 2: "a conflict found from the Pi's own record before the wake is answered at once, with no
  BLE"; also say whether "Too many schedules" may be answered before the fresh read, or must wait for it.
- **Answered in v1.3:** accepted (the conflict, "Too many schedules" and a `base_version` above the Pi's `ver` before the wake, checked again after the fresh read). The Pi already does this.

## Q113. `tz` when the Pi has never been able to name its zone

- **Section:** S.2 (`tz` required even when `shared` is false; "Etc/UTC only when the zone really is UTC").
- **Issue:** a Pi with no `timedatectl` zone, no `/etc/timezone` and no named `/etc/localtime` link cannot name its
  zone. It never shares then (`group_off`, `shared:false`), but S.2 still requires a valid `tz`, and the only
  values allowed are real zone names.
- **What the Pi does (provisional, `// SPEC-Q113` in `crates/api/src/carlink/sched/mod.rs`):** it sends the last
  zone it knew; with none ever known it sends `tz:"Etc/UTC"` with `shared:false`. SM never uses `tz` for an
  unshared list, so nothing is computed from it.
- **Proposal:** S.2: "`tz` is required; while `shared` is false it may be a placeholder (`Etc/UTC`) when the Pi
  cannot name its zone, and SM ignores it", or make `tz` optional while `shared` is false.
- **Answered in v1.3:** accepted; while not shared `tz` is a placeholder SM ignores (the last known zone, or `Etc/UTC`).

## Q114. This build has no legacy scheduled charging/departure (`lc`/`ld`)

- **Section:** S.1 ("present only when the car reports them"), S.2 re-read (GVD.Charge for `lc`/`ld`), S.3 step 2
  (`scheduled-charging`/`scheduled-departure`), I.9.
- **Issue:** reading `lc`/`ld` needs the scheduled-charging fields of GVD.Charge in every read path, including the
  Pi page's read through `sentryusb-ble-action schedules` (a path without them would remove the items again at each
  page read), plus the two builders and Q109's rule. None of this is in this build.
- **What the Pi does:** `sched` never carries `lc`/`ld`, so SM's mirror never shows them and SM never sends an
  edit of them; a `sched-edit` of `lc`/`ld` that still arrives is answered `changed_on_pi` (the item is not in the
  Pi's list) with nothing read or sent. Cars whose firmware still has VA#41/42 cannot see or change these two items
  from SM yet (the car and the Tesla app still can).
- **Proposal:** accept this for the first schedules release, and add `lc`/`ld` in a later Pi update once Q109 is
  answered (no protocol change: their absence is already valid, S.1).
- **Answered in v1.3:** accepted; `lc`/`ld` may stay out of the first release, and an edit of them is `changed_on_pi` with nothing read or sent.

## Q115. Re-sends of a test started after a Stop's hold

- **Section:** S.3 `warmup-test-stop` ("The hold ... no new start and no 20-min re-send until the window's next
  occurrence"; "not for an explicit Start heating / Test now"), S.5 `held`.
- **Issue:** the hold blocks automatic starts and re-sends, and a Stop whose off failed must not be re-sent. It does
  not say whether a test run the owner starts *after* the Stop (an explicit "Start heating" or Test now, in the same
  window occurrence) gets its own 20-min re-sends while the hold is still on.
- **Proposal:** S.3: "the hold does not apply to a test run started after it was taken".
- **Answered in v1.3.2** (S.3 "The hold", I.8, I.9; first answered by Sentry Mate before the spec text): accepted.
  The hold does not apply to a test run started after it was taken. A test run that was on record when the hold was taken gets no re-send.
- **What the Pi does:** exactly that. A test on record when the hold is taken is marked held back (`test_held_back`
  in the saved run state, fsync); a test started afterwards (the page's Test now or `warmup-test-start`) is not held
  back and re-sends every 20 min, each re-send through the E.2 gate on fresh reads and a current "plugged in". Both
  survive a restart. Test runs are not automatic, so a hold taken on an unsynced clock (Q116) does not block them
  either.

## Q116. The hold of a Stop and a wrong wall clock

- **Section:** S.3 `warmup-test-stop` ("until the window's next occurrence"), I.9.
- **Issue:** a window occurrence is a local calendar day, and the Pi has no real-time clock: until NTP or archiveloop
  sets it, the clock can be hours or days off. A hold taken then names the wrong day, so once the clock is corrected
  it no longer matches and automatic heating may start again in the same real window; the reverse can hold a later
  day. `once_done` (Warm once) has the same weakness.
- **Proposal:** S.3: "a hold taken while the Pi's clock is not synced also holds until the window is next out of
  session on the monotonic clock". Or say the occurrence rule applies only to a synced clock.
- **Answered in v1.3.2** (S.3 "A hold taken while the Pi's clock is not synced", S.5, I.8, I.9): a hold taken while
  the clock is not synced blocks every
  automatic start until the clock syncs, including across a restart. At sync, move it to the window occurrence that
  contains the synced time. If that time is in no window, the hold ends. Treat a `once_done` saved while unsynced
  the same way.
- **What the Pi does:** "synced" is the D.4 rule (`adjtimex` maximum error below 16 s, `carlink::env`), read when
  the hold or `once_done` is saved and at every warm-up pass. A hold taken unsynced is saved with
  `stoppedUnsynced` (fsync), is taken with warm-up heating on record even where the wrong clock says "no window",
  and blocks every automatic start and re-send whatever occurrence the clock names. A `once_done` saved unsynced is
  saved with `onceUnsynced` and keeps warm once "done" for any occurrence. At the first pass with a synced clock both
  move to the occurrence containing the synced time, or end (the hold) / are dropped (`once_done`) when that time is
  in no window, and the run state is saved again. The page says "Stopped until the Pi's clock syncs over the internet" (status
  `heldUntilClockSet`); S.5 `held` is `true` while it holds.

## Q117. "Start heating" after a Stop whose off failed

- **Section:** S.3 `warmup-test-start` ("already" when heating is on record), `warmup-test-stop` (the hold), Q14.
- **Issue:** after a Stop whose off failed, the warm-up's automatic heating stays on record and the hold blocks its
  re-sends. An explicit "Start heating" or Test now then answers `already` (heating on record), but nothing turns the
  heating into a test run, so it still gets no re-sends. The owner asked for heating and gets heating that is not
  kept up.
- **Proposal:** S.3: "a test start while automatic heating is on record under a hold makes that heating the test
  run's (with its 30-min end and its re-sends)".
- **Answered in v1.3.2** (S.3 `warmup-test-start`, S.5, I.8): accepted. "Start heating" while automatic heating is on
  record under a hold answers "already", sends nothing at that moment, and makes that heating the test run's: its
  30-minute end starts now and its re-sends are allowed, each with the normal fresh gate and plug checks. The hold
  itself stays for automatic heating.
- **What the Pi does:** exactly that, for `warmup-test-start` (final `done`/`already`, `attempts:0`; the heating
  becomes that job's test, so a `cancel` naming the job ends it) and the page's Test now ("Heating was already on, so
  nothing was sent. It now runs as a test and stops by itself within 30 minutes"). The adoption is saved at once.
  When the test ends, automatic heating stays held until the next window. Without a hold, automatic heating stays
  automatic as before.

## Q118. The first re-send after Q117's adoption

- **Section:** S.3 `warmup-test-start` (Q117's answer: "sends nothing at that moment ... its re-sends are allowed").
- **Issue:** under the hold the automatic heating got no re-send, so by the time "Start heating" makes it the test
  run's, its 20-min re-send is usually overdue. The answer says nothing is sent "at that moment" but does not say
  when the first re-send may go: at the next pass (seconds later), or 20 min after the adoption.
- **What the Pi does (provisional, `// SPEC-Q118`):** the cautious reading: the adoption counts as a send for the
  re-send timer, so the first re-send goes 20 min after it, through the E.2 gate on fresh reads and the plug check.
  Nothing goes out inside the command or in the seconds after an answer that says nothing was sent. The heating's
  start time is kept, so the Pi's 2 h cap still counts from the run's start (adopted heating 110 min into its run
  stops at 120 min, with the cooldown, before the test's own 30 min).
- **Proposal:** S.3: "after the adoption the 20-min re-send timer starts again; the first re-send goes 20 min later,
  never inside the command". Or, if Sentry Mate prefers the heating kept up at once: "a re-send already due goes out
  at the next pass".
- **Answered in v1.3.2** (S.3 `warmup-test-start`): accepted as the Pi built it. The takeover starts the 20-min
  re-send timer again, so the first re-send goes 20 min later; nothing goes out inside the command. The 2-hour cap
  still counts from the heating's real start, so it can end the test before its 30 min.
- **What the Pi does now:** unchanged; the `// SPEC-Q118` marker is replaced by an "answered in v1.3.2" note.

## Q119. "Start heating" while a held-back test runs

- **Section:** S.3 `warmup-test-start` ("already" while a test runs), Q115 and Q117's answers.
- **Issue:** Q117 covers automatic heating under a hold; Q115 says a test that was on record when the hold was taken
  gets no re-send. After a Stop whose off failed on a *test* run, that test stays on record, held back. A new "Start
  heating" then answers `already` (a test runs), and the owner again gets heating that is not kept up, the same
  problem Q117 fixes for automatic heating.
- **What the Pi does (provisional, `// SPEC-Q119`):** answers `already` and leaves the test held back (no re-send),
  with its own 30-min end unchanged, as Q115's answer reads.
- **Proposal:** S.3: "a test start while a held-back test runs makes it a test started now (its 30-min end starts
  now and its re-sends are allowed)", like Q117.
- **Answered in v1.3.2** (S.3 `warmup-test-start`): accepted as proposed. It becomes a test started now: its 30-min
  end starts now, its re-sends are allowed, and it belongs to the new command's `id`; the answer is still `already`.
  Q118's timer and the 2-hour cap apply. Not for a test that is already ending because of a `cancel` or an off switch.
- **What the Pi does now:** exactly that (`restart_held_test`, `TestPlan::RestartedHeld`), for `warmup-test-start`
  (final `done`/`already`, `attempts:0`, nothing sent; a `cancel` naming the new id ends it, one naming the old id
  does not) and the page's Test now ("A test was already on, so nothing was sent. It starts over now and stops by
  itself within 30 minutes"). The first re-send goes 20 min later through the E.2 gate on fresh reads and the plug
  check; the 2 h cap counts from the heating's real start. A test marked as ending (a `cancel`, master off, unpair,
  the stop flag) is left as it is and answers `already`. Saved at once (fsync).

## Q120. An unsynced hold that never ends, and a clock set from the car

- **Section:** S.3 `warmup-test-stop` (Q116's answer), D.4 (the synced rule), I.9.
- **Issue:** by D.4 any step of the clock counts as unsynced, including the Pi setting its clock from the car's
  time, and a Pi with no internet loses "synced" by itself (the kernel's maximum error grows to 16 s in about 9 h
  without an NTP update). In a car with no internet, one Stop taken unsynced then holds automatic warm-up until the
  Pi next gets internet time, which can be days, and a Warm once "done" saved unsynced keeps Warm once done every
  day. Q116's answer gives no way for the owner to end it: saving the warm-up settings or switching it off and on
  does not (the Q111 hold survives those too). Related: a Stop taken unsynced outside every real window still blocks
  the window the synced time later falls in (Stop at 23:00 real time, sync at 05:30: that morning is held, though a
  synced Stop at 23:00 holds nothing).
- **What the Pi does (provisional, `// SPEC-Q120`):** exactly Q116's answer: only a sync ends or moves it. The page
  says "Stopped until the Pi's clock syncs over the internet", so the owner knows what it waits for.
- **Proposal:** S.3: "an explicit save of the warm-up settings (`warmup-set` or the Pi page) or switching the warm-up
  off and on ends a hold taken while the clock was not synced, and drops a `once_done` saved unsynced". Optionally
  D.4: "a clock set from the car's own time counts as synced for the warm-up's occurrence".
- **Answered in v1.3.2** (S.3 "A hold taken while the Pi's clock is not synced"): switching the warm-up off and then
  on ends a hold taken while the clock was not synced, and drops a `once_done` saved while unsynced. A plain save
  does not (it could undo a Stop by accident). The car's own time does not count as synced; D.4 stays the one rule.
  A hold taken with a synced clock keeps its rules.
- **What the Pi does now:** a save that switches the warm-up on while it was off (the Pi page's save, or `warmup-set`
  with `on:true` while the saved setting is off) ends an unsynced hold (`stoppedUnsynced`, and its occurrence) and
  drops an unsynced `once_done` (`onceUnsynced`), saved at once (fsync). A save that keeps it on, or one that only
  switches it off, changes nothing. A hold or `once_done` saved on a synced clock is never touched. The page's text
  for an unsynced hold says "... until the Pi's clock syncs over the internet, or until you switch the warm-up off
  and on". No clock is read for this; the car's time never counts as synced.

## Q121. Going back to an older Pi build with an unsynced hold saved

- **Section:** I.9 (the saved run state).
- **Issue:** a build from before Q116 ignores `stoppedUnsynced`/`onceUnsynced` and reads `stoppedOccurrence` /
  `once_done` as they are, which for an unsynced save can be no occurrence (a hold taken where the wrong clock said
  "no window") or a wrong day. After such a downgrade the hold can be lost and automatic heating start again in that
  occurrence (still behind the Park gate on fresh reads and the plug checks), or warm once be done on a wrong day.
- **What the Pi does:** accepts it: downgrades are not a supported path and no safety rule is affected. No code
  marker (nothing to change in this build).
- **Proposal:** none needed in the spec unless Sentry Mate wants downgrades covered; noted for the record.
- **Answered in v1.3.2** ("Changes in v1.3.2", item 5): accepted, nothing needed. Downgrades are not a supported
  path, and the Park gate and the plug checks still apply.

## A Stop while a start is being sent (found by Sentry Mate, no question number)

- **Section:** S.3 `warmup-test-stop` (v1.3.2: "A heating start that is being sent counts as heating on record").
- **Answered in v1.3.2:** a start being sent counts as heating on record, an automatic one too. The Stop takes the
  hold, waits for the start to return, then sends the off. It never answers "nothing on record" because of a start
  whose answer is not here yet.
- **What the Pi does now:** every warm-up start is marked as being sent from the moment it is decided (under the
  same lock, or before its plan is asked for) until its outcome is recorded: the warm-up's automatic starts and
  20-min re-sends, the page's Test now, and `warmup-test-start`. While one is out, the warm-up counts as having
  heating on record. A Stop (the page's or `warmup-test-stop`) takes the hold at once (for `warmup-test-stop` right
  after `accepted`, before it waits for the BLE), then waits for the start to return without holding the BLE (so
  that start can still send), takes the hold again, then looks at the record: heating on record goes through the normal
  stop (the shared-method rule, `park::heat_stop`, the sleeping-car rule); a start that came back failed leaves
  nothing on record, so `done`/`already` with nothing sent. A test that such a start records was on record when the
  hold was taken, so it is held back (Q115); a test whose start began after the hold is not. The wait is bounded: for `warmup-test-stop` by `exec_deadline_ms`
  (then `expired`, nothing read or sent) and by a `cancel` (then `cancelled`); for the page's Stop by 45 s (then
  409 "A start is still being sent to the car. Automatic heating is held back. Press Stop heating again in a
  moment.", nothing sent; without "Automatic heating is held back." when no hold was taken). The hold stays
  whatever the final.

## Q122. "Off and then on" when the warm-up was already off when the hold was taken

- **Section:** S.3 "A hold taken while the Pi's clock is not synced" (Q120's answer).
- **Issue:** a hold can be taken while the warm-up switch is off (a Stop of a test run on an unsynced clock). Then
  the owner only switches it on: is that "off and then on"? Read strictly, the off must come after the hold.
- **Answered by Sentry Mate** (`docs/sentry-mate-review-f03e7a1.md`, before the spec text): accepted as built. Any
  save that switches the warm-up on while it was off ends an unsynced hold and drops an unsynced `once_done`,
  whenever it was switched off; a plain save that keeps it on does not. The page says "Heating may start now" when
  a save lifts a hold.
- **What the Pi does:** any save that switches the warm-up on while it was off counts,
  whenever the off happened. Automatic starts only run with the switch on, so switching it on is the owner asking
  for automatic heating; a plain save that keeps it on still never ends the hold. Every start stays behind the Park
  gate on fresh reads and the plug checks. The answer of the page's save says whether it lifted a hold (`holdLifted`).
- **Proposal:** S.3: "a save that switches the warm-up on (it was off) ends such a hold", or say the off must come
  after the hold.

## Q123. "May be heating" when the car refuses the off

- **Section:** S.3, E.2, and item 1 of `docs/sentry-mate-review-f03e7a1.md` ("It ends on an accepted off, a release,
  the car asleep, or a later start of that method answered OK").
- **Issue:** the review's list has no end for a mark whose every off the car refuses. A refusal does not prove that
  the car is not heating, so it must not end the mark; but then the Pi would ask for ever.
- **What the Pi does:** as item 1 says: a refused off leaves the mark, whoever sent it. The Pi asks again every
  10 min, and a Stop (the page's or `warmup-test-stop`) always sends an off at once, whatever was refused before.
  Normal starts are not held back by this: after a battery heat run that was stopped, Run now and the next due start
  begin as usual while the Pi goes on asking. Only a start that the car's own readings refuse (unplugged, out of Park)
  waits a minute, as always.
- **The one difference from item 1, the bound at the cap:** once 2 h have passed since the start that had no answer,
  the first off of the Pi's own that the car refuses ends the mark (with the 30 min rest after the cap). A refused
  Stop does not. The 30 min rest follows whatever that off was sent for (the cap, unplugged, out of Park). For battery
  heat the bound is 2 h + 30 min after the start, whatever limit the schedule has: the Pi then gives up, never without
  an off tried first, and a run whose off never got through ends in an error ("the Pi could not confirm that the
  heating stopped, check the car").
- **Accepted by Sentry Mate**, with the 2 h + 30 min for battery heat (in the spec since v1.3.4, S.3).
- **Since v1.3.4** a Climate or Max off that can't be sent because the gear can't be read ends the mark at the cap too,
  with no off and as an error (E.2 `give_up`).
- **Unchanged:** a refused off of heating that is on record. A refused Stop leaves it with its end rules (S.3); a
  refused off of the Pi's own rules counts as stopped.
- **Proposal:** add the bound to item 1's rule in the spec text.

## Q124. Three optional additions to the status: `ble_why`, `sched_off`, `vehicle.state`

- **Section:** D.7, D.1 (unknown keys are ignored at the top level and in `vehicle`).
- **Issue:** `ble` `error` does not say what is wrong, a missing `schedules` in `allow` does not say that only the
  time zone is missing, and the car's state was only known after a command.
- **Accepted by Sentry Mate:** all three are optional and additive. A server that does not know them ignores them
  (D.1), so `v` stays 1 and no vector changes.
- **`ble_why`** (top level, a string, only with `ble` `error`):
  - `telemetry_off`: Bluetooth telemetry is switched off on the Pi.
  - `no_answer_yet`: the Pi has no answer from the car on record yet.
  - `repair_required`: the car no longer accepts the Pi's key; pair again.
  - `paused`: keep-awake or archiving holds the radio.
  - `reconnecting`: the car could not be reached or the link dropped; the Pi is retrying.
  - Absent: the Pi has no word for the fault.
- **`sched_off`** (top level, a string, only while `allow` has no `schedules`): `tz_unknown`, the Schedules switch is
  on but the Pi cannot name its time zone.
- **`vehicle.state`**: `{"<state key>":{"v":…,"age_ms":…}}`, the E.3 state keys the Pi has a reading of, each with
  its own true age (no 10 min cut). A key without a reading is left out, never guessed. Left out as a whole when
  there is none, or when the status would pass its size cap.
- **Reader:** a word or state key it does not know counts as absent and never fails the status.
- **Proposal:** add the three to D.7 as optional fields.
- **Answered in v1.3.4** (D.7): `ble_why` and `sched_off` are in the spec, as the Pi sends them.

## Q125. "Check the car" when the warm-up is switched off

- **Section:** E.2 (`give_up`), S.5 (`state`).
- **Issue:** E.2 ends a given-up heating with an error that tells the owner to check the car. S.5 says `off` is
  "warm-up off and no test running". A test, or heating that was on when the warm-up was switched off, can end this
  way with the warm-up off. `off` carries no `msg`, so the owner would never hear of it. `not_configured` and
  `not_in_park` hide it the same way.
- **What the Pi does:** for 15 min after giving up it sends `error` with the text, before every state but `heating`.
- **Proposal:** S.5: "`error` after a given-up stop (E.2) goes before `off`, `not_configured` and `not_in_park`".
- **Accepted by Sentry Mate** as proposed.

## Q126. No limits unless the owner sets one

- **Section:** I.4 (all of it), I.3 step 19, I.1 (unpair), G.3, and row 2 of the risk table ("Pi caps opening verbs at
  3 an hour either way").
- **Decided by the owner on 2026-12-14:** "no limits unless manually set". This is a decision, not a question. It
  replaces Q27's fixed caps; Q41's clock rule stays.
- **Agreed with Sentry Mate on 2026-12-14:** the limits in the signed status (D.7 `limits`), and the seven commands that
  no limit refuses and none counts. Both are below.
- **What the Pi does** (`crates/carlink/src/caps.rs`): every fixed cap is gone (10 a minute, `wake`, `honk`/`flash`,
  openings, T2, S edits, test starts). The Pi's page has three limits, each "No limit" until the owner types a number.
- **The new I.4, for Sentry Mate to put into the spec** (heading "Pi limits (set by the owner, persisted counters)"):
  - **By default there is no limit.** The Pi refuses `rate_limited` only where the owner set a limit on the Pi's page.
    Nothing from Sentry Mate can set or change the limits. The signed status shows them (D.7 `limits`).
  - **Opening verbs per hour**, 0..=100: `unlock`, `frunk-open`, `trunk-open`, `door-open`, `tonneau` `open`,
    `windows-vent`, `sunroof` `open`/`vent`, `homelink`, `remote-start`. 0 refuses every one.
  - **Risky verbs per hour**, 0..=100: every command with `tier(verb, args)` = 2, the opening ones included. 0 refuses
    every one.
  - **All verbs per minute**, 1..=100: every command but the seven below. `rotate-key` counts.
  - A command that counts for more than one limit is refused when any one of them is reached.
  - **Never refused by a limit, and not counted in any:** `lock`, `trunk-stop`, `tonneau` `stop`, `warmup-test-stop`,
    `cancel`, `ping`, `log-sync`. Every other check still holds for them as before (master switch, group, busy,
    duplicate, Park gate, each where it applies).
  - Counted are the other accepted envelopes (I.3), with a limit set or not, so a limit that was just set also sees the
    commands before it. Sliding windows over the Pi's clock, kept over a restart. The clock-step rule (Q41) is as before.
  - `access_used_hour` (D.7) is a pure count of the opening verbs accepted in the last hour. It stops at 1000.
  - D.7, new top-level `limits`: `{"opening_per_h": n, "risky_per_h": n, "all_per_min": n}`, whole numbers of 0 or more.
    A member that is "No limit" is left out; with none set it is `"limits": {}`. This build always sends it, with the
    limits really in force; a status of an older build has none. A wrong type is refused, an unknown member skipped. A
    changed limit is sent at once (with the 2 s between two statuses). The largest possible status is 6095 of the 6144
    bytes (it was 6006), still with `state`.
  - I.3 step 19: "The owner's limits (I.4): `rate_limited` (never for the seven commands above)." Same place, same code.
  - I.1: unpair and a new pairing keep the limits and the counters. "Reset Sentry Mate control" removes both.
  - D.5: at most 4096 `idem` records are kept; above that the oldest goes, as in the id cache.
- **Unchanged, as they are no limits on use:** the car-code lockout (B.5), `busy` and the depth 8 of the schedule-store
  queue (I.5), duplicates and replays (D.5), the size caps (D.1), and the bounds of heating (E.2, S.3).
- **Why the seven are safe:** `ping` and `log-sync` do nothing to the car, and Sentry Mate sends them itself. `lock` only
  locks, `cancel` sends nothing, and the three stops can only stop a motion or heating.
  None can open, start or move anything. Refusing one could only leave the car open, moving or heating. A
  flood of them reaches the car one at a time (I.5), as with every other verb.
- **What a flood can do without a per-minute limit.** Only Sentry Mate's key can cause one; anything else is dropped
  with nothing written. `cancel` was never limited, so this was already possible.
  `cancel`, `ping` and `log-sync` can flood the Pi with a per-minute limit set too. Commands are handled one at a time.
  - Memory and stored time stamps: at most 1000 (openings) and 100 (each other limit). Ids: 4096, as before. `idem`:
    4096 (new; the 10 a minute kept it small until now). The outbox: 64 messages or 512 KB, as before.
  - SD card: each command writes `state.json` once (`ping`, `cancel`, `log-sync`, with a limit set or not: only
    their receipt; and every refusal) or twice (the others), plus its cached results and one log line.
    `state.json` is at most about 1.1 MB, with 4096 ids and as many `idem` records. The log keeps 2 files of 10 MB. So the space is bounded, and the
    rate only by the card's own speed, as it already was for refused commands. The Pi does not refuse for that.
  - `log-sync`: finding its first entry read the whole log (up to 20 MB) each time; it now reads one line. One batch a
    second and one request at a time, as before.
  - `wake`, `honk` and the rest reach the car as often as Sentry Mate sends them. That can keep the car awake and use
    its battery. The risky limit also slowed down guessing a PIN of the car (`speed-limit-deactivate` and the like);
    without one only the car's own rules do.
- **Saved settings:** up to test.61 the Pi saved 0 to 3 openings per hour, and 3 was the default. 3 is read as "No
  limit". 0, 1 and 2 were set by hand and stay. Everything else in the file stays.
- **Back to test.61 or older:** the older version can always read the saved settings, so battery heating and everything
  else there goes on. With no limit set, or only 0 to 2 openings, it has its own fixed caps again (3 openings an hour,
  or the 0 to 2). With any other limit set it shows control as off, because it does not know that limit (that limit and
  the real switch are in a file of their own, `limits.json`, which it does not read). The owner can turn control on
  there; then its own fixed caps hold, with at most the openings allowed here, but not the limits it does not know.
  When the newer version is back, the limits hold again, and control is on again as before if nothing was changed on
  the older version's page. If something was changed or paired there, the switch stays as it was left there.
- **For Sentry Mate:** G.3 is its own and still limits what the owner can do from there (8 a minute, 3 risky in 10
  minutes and 6 an hour, `wake`, `honk`/`flash`, S edits, test starts). Its reason "so the Pi's 10 / min are never
  reached" is gone. A set limit can now be lower than G.3, so `rate_limited` from the Pi is a normal answer: "The limit
  set on the Pi is reached".
- **Vectors:** `caps_ok:false` in `checks.json` means "a set limit is used up". Sentry Mate will deliver cases with it
  that are accepted (`ping`, `cancel`, `log-sync`, `lock`, `trunk-stop`, `tonneau` `stop`, `warmup-test-stop`) and
  `tonneau` `close` refused `rate_limited`. Until then one case of the present file fails, as it still has the old rule:
  "ping with the caps reached" (`rate_limited` there). The new cases are in the Pi's own test
  `decide_with_caps_ok_false`.

## Q127. `log-push-now` and the 1-hour and 6-hour holds of the log uploads

- **Section:** `docs/sentry-usb-logs.md` v1.0 section 3 (status table, "Waiting between tries"), section 6.
- **Issue:** section 6 says `log-push-now` means "send everything you have now". Section 3 says `400 bad_input`,
  `403 csrf`, `415 bad_type` and `409 moved` try again in an hour, and `404`/`405` in 6 hours or at the next
  connection of the link. It names `log-push-now` only as restarting the waiting between tries, and `Retry-After` as
  always kept. It does not say whether the verb also ends those holds.
- **What the Pi does** (`crates/api/src/carlink/pilogs/mod.rs`, `SPEC-Q127`): it follows section 3's text. The verb
  restarts the waiting between tries (5 s again), ends the archive pause, and asks for a new report. It keeps
  `Retry-After` and the 1-hour and 6-hour holds. A `401` hold ends anyway: the verb is a correctly signed `req`.
- **Proposal:** section 6: "`log-push-now` ends a `401` hold (it is a signed `req`) and the `404`/`405` hold (SM lists
  the verb only when it takes logs). The 1-hour holds and `Retry-After` stay."
- **Answered in sentry-usb-logs.md v1.0.1** (Sentry Mate `78d828c`): `log-push-now` ends every 1-hour and 6-hour wait at once, for one try; the same answer again starts the wait anew. It never ends a `Retry-After`. The Pi now does this.

## Q128. A `Retry-After` without a bound

- **Section:** `docs/sentry-usb-logs.md` v1.0 section 3 (`429`, `503`, "`Retry-After` is always kept to").
- **Issue:** anything that answers `503` (a proxy, a captive portal) can send a `Retry-After` of days or more. The
  Pi keeps to it, so its uploads stop for that long. A new network does not end it either.
- **What the Pi does** (`SPEC-Q128`): it keeps to every `Retry-After` (the sum cannot overflow), and has no cap.
- **Proposal:** "The Pi keeps to `Retry-After` up to 1 hour; a longer one counts as 1 hour. A new network ends it."
- **Answered in v1.0.1:** `Retry-After` is capped at 1 hour, and a new network ends it. The Pi now does this.

## Q129. `kernel.log` on this Pi is one file over the boots, cut by a rewrite

- **Section:** `docs/sentry-usb-logs.md` v1.0 section 4 ("kept anew per boot (`kernel.log`, the journal)").
- **Issue:** archiveloop's kernel mirror appends to `/mutable/kernel.log` over every boot. Each boot starts with a
  line `===== boot <ISO time> =====`. When the file passes 2 MB it is rewritten with its last 8000 lines under a new
  inode.
- **What the Pi does** (`crates/api/src/carlink/pilogs/book.rs`): a new generation begins at each boot's
  `===== boot ` line. Lines of the old boot written after the restart stay in the old generation. The rewrite is a
  new file, so it is a new generation from 0: lines Sentry Mate holds already are sent again under that number,
  and nothing is lost.
- **Question:** is this the generation per boot that section 4 means? If Sentry Mate prefers, the Pi can stop
  starting generations at the boot line.
- **Answered in v1.0.1:** yes, each boot in `kernel.log` is a generation, and so is the rewrite; some lines may arrive twice, none may be missing. Unchanged on the Pi.

## Q130. "ISO 8601 with a zone in every log it controls"

- **Section:** `docs/sentry-usb-logs.md` v1.0 section 4 ("Times").
- **Issue:** section 4 says the Pi writes ISO 8601 with a zone in every log it controls. The same section lists
  `date`'s own format (`Sat Dec 19 18:29:04 CST 2026`) as a format Sentry Mate reads, using `tz_min` for zone letters.
  `archiveloop.log` has many writers (the script, and about ten Rust modules), and all of them write `date`'s format
  with zone letters. The web UI and a shell test rely on that format.
- **What the Pi does:** `keep-accessory.log` (it was `[YYYY-MM-DD HH:MM:SS ZONE]`, with no time at the start of the
  line) and `kernel.log`'s boot line now write ISO 8601 with an offset. `dmesg` lines were ISO already.
  `archiveloop.log` keeps `date`'s format.
- **Question:** is `date`'s format with zone letters enough for `archiveloop.log`? Lines written during a DST change
  are the only ones `tz_min` can read wrong. If it is not enough, every writer moves to ISO 8601 in a change of its own.
- **Answered in v1.0.1:** `archiveloop.log` may keep `date`'s own format. Unchanged on the Pi.

## Q131. What counts as "a state version that can't be sent"

- **Section:** `docs/sentry-usb-logs.md` v1.0 section 7 ("A state version that can't be sent three times in a row is
  skipped until its content changes").
- **Issue:** the rule does not say which failures count. If header refusals (`400 bad_input`, `403`, `415`,
  `409 moved`) or outages counted, rarely changing files would be skipped after three hours of a bug on one side, and
  never sent until their content changed.
- **What the Pi does** (`SPEC-Q131`): it counts only answers about the version itself: `bad_part` for that part,
  `400 bad_upload` when the file was sent alone, `408` and `413`. Broken connections, `401`, `404`/`405`, `429`,
  `503` and the header refusals do not count.
- **Proposal:** write that list into section 7.
- **Answered in v1.0.1:** only answers about the version count: a `bad_part` for it, and `400 bad_upload`, `408` or `413` when it was sent alone. The Pi now counts `408`/`413` only for a part sent alone, and `bad_upload` for any upload of one file.

## Q132. The URL's port: "web port" or the broker URL's

- **Section:** `docs/sentry-usb-logs.md` v1.0 section 2 (`POST https://<host>:<web port>/…` and "Host and port are the
  ones of the broker URL").
- **Issue:** the line names the web port, and the next sentence names the broker URL's port.
- **What the Pi does:** it uses the broker URL's host and port. Sentry Mate serves MQTT on its web port
  (`docs/car-control.md`), so the two are the same.
- **Proposal:** write `<broker port>` in the request line, or say that the two are the same.
- **Answered in v1.0.1:** the broker URL's port, Sentry Mate's one web port. Unchanged on the Pi.
