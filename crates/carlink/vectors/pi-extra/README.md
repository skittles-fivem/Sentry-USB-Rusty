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
same `in`) were dropped. 727 cases in all:

| File | Cases | Ops | What it adds |
|---|---|---|---|
| `registry.json` | 162 | `args`, `name` | E.3/S.3 validator edges per verb (ranges, enums, unknown keys, wrong types, door names, `key-add` with `form`, names of 40/41), and the blocked, reserved (`nearby-chargers` included) and unknown names. |
| `park.json` | 125 | `park`, `fresh` | The Park gate for each gear, speed, occupancy and failed read, across the verb classes (VCSEC, infotainment, media, `sentry-off`, the Pi-only S cases); `remote-start`'s lock/occupancy table; the Pi's read timings as `fresh` cases. |
| `sched.json` | 329 | `days_active`, `days_to_protocol`, `f_from_dc`, `dc_from_f`, `micro_degrees`, `latlon_equal`, `mirror` | Every window shape (same-day and across midnight, each weekday, both edges), the S.4 mirror table (stored or not × `n`/`ver` below, equal, above × same or other content), coordinates and temperatures. |
| `encoding.json` | 80 | `b64url_encode`, `b64url_decode`, `hex_decode`, `ulid`, `car_slug`, `item_id`, `sched_id`, `json` | Encoding edges, decimal `bh-` ids (v1.2), and the D.1 JSON edges with the v1.2 answers (negatives parse; depth 127 passes, 128 is `too_deep`). |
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
compares these files exactly as well. All 727 cases were run unchanged on Sentry Mate's own crate at
`f2ad7d84729e936c21b9257deb70628d840d5ca1` and pass there.
