# Sentry Mate's review of f03e7a1: everything to fix

This is the whole list. It replaces `pi-message-q118.md`, which you never received: you already built its answers (Q118 to Q121) from the v1.3.2 spec text, and its open fixes are in here (items 2, 5, 9, 10 and 11). We read the code only; we did not build or run it. Line numbers are at f03e7a1. If you disagree with an item, say why instead of building it.

Q118 to Q121 match spec v1.3.2, and your spec copies are identical to ours.

## Q122: yes, accepted as built

Any save that switches the warm-up on while it was off ends an unsynced hold and drops an unsynced `once_done`, whenever it was switched off, also when it was already off as the hold was taken. A plain save that keeps it on does not. It will be in the next spec text. Please have the page say "Heating may start now" when that save lifts a hold.

## Must fix before this goes on a car

### 1. A start with no usable answer counts as "nothing on record"
- **File:** `crates/api/src/carlink/heat.rs` `Session::send` (373-391); `crates/api/src/winter_precondition.rs` `after_action` (1605); `crates/api/src/carlink/exec.rs` `test_start`.
- **Problem:** `SendOutcome::Unknown`, and an op error or timeout, become `Outcome::Failed`, and nothing is recorded. A Stop that waited for that start then finds nothing and answers `done`/`already` with no off. Its hold also blocks the 60 s retry that used to put the heating back on record. If the car did start, no end rule applies, and a second Stop says `already` again.
- **Fix:**
  - Keep "certainly not run" (not sent, refused, not executed) apart from "may have run" (no answer, or an op error or timeout after the frame may have been written). If in doubt, it may have run.
  - Save a "may be heating" mark with the method, across restarts, for every start path: automatic, re-send, Test now, `warmup-test-start`.
  - While the mark is on, a Stop (Sentry Mate's or the page's) does not answer `already`. It takes the normal stop path: BCS read, shared-method rule, Park gate, then the off. A cancel, master off, unpair or the stop flag for an SM test does the same.
  - The mark must not block the automation's normal retry, and must not be shown as confirmed heating.
  - It ends on an accepted off, a release, the car asleep, or a later start of that method answered OK (which is then on record). A later refused or unsent start does not clear it.
  - If the automation will not retry (hold, window over, switched off, or a test), the Pi sends the stop itself. Nothing may heat without an end rule.
- **Test:** "not written" and "written, no answer" separately.

### 2. A cancel, master off, unpair or stop flag during a start is lost
- **File:** `winter_precondition.rs` `end_sm_tests` (2424), `test_started` (2285); `carlink/exec.rs` `test_start` and the `Join`, `AdoptedHeld`, `RestartedHeld` answers (about 1294); `carlink/core.rs` 853-857, 1498-1517, 1674-1679.
- **Problem:** while the `warmup-test-start` frame is out, `end_sm_tests` finds no test and does nothing. `test_started` then records a normal test that runs up to 30 min, with its re-send and no hold. A kill during the BCS read or the turn wait can also still turn a held-back test into a fresh SM test.
- **Fix:** mark the SM start in flight as ended, the way `hold_in` marks it for a Stop. When it returns, record the test as ending, take the hold and send the stop. The final stays `done` if the start ran. Check the cancel flag, under the same lock, before Join, AdoptedHeld and RestartedHeld take effect.

### 3. The page's Stop and Test now run inside the HTTP request
- **File:** `winter_precondition.rs` `test` (3005), routed from `crates/api/src/router.rs` (307).
- **Problem:** if the page closes, the handler can be dropped. The Stop's off is then never sent (its wait is now up to 45 s), or a Test now loses its marker and record after the frame went out. We inferred this from axum/hyper defaults, so please confirm it.
- **Fix:** run both in a spawned task that finishes whatever the client does; the handler only waits for its answer.

## Fix in the same round

### 4. A held-back test gets a re-send once the window ends
- **File:** `winter_precondition.rs` `stop_holds` (1309) and where re-sends are decided.
- **Problem:** `stop_holds()` is false outside the window and nothing else looks at `held_back`. Example: test 07:45, a Stop whose off fails 07:50, window ends 08:00, start sent 08:05.
- **Fix:** `held_back` alone blocks the test's re-sends. Only Q119 lifts it.

### 5. A test's owner is lost at a restart
- **File:** `winter_precondition.rs` `test_from` (1718), not in the saved state (about 1884-1940).
- **Problem:** after a restart, a cancel, master off or unpair no longer ends an SM test.
- **Fix:** save the owner and the command id. Treat an old saved test without them as Sentry Mate's, so off and unpair end it.

### 6. A stale re-send after a Stop outside the window
- **File:** `winter_precondition.rs` `tick` (2469).
- **Problem:** `tick` decides a re-send while a Stop is sending its off, waits for the turn or the BLE, then sends it after the off was accepted.
- **Fix:** re-check under the lock just before sending: the same run is still on record and no Stop came since.

### 7. "Start heating" while an off is on its way
- **File:** `winter_precondition.rs` `test` (about 3050) and the test start plan (about 1449).
- **Problem:** it answers "already, starts over now", and then the older off ends the new test.
- **Fix:** track an off in flight: the start waits for it, then plans again.

### 8. The second wait in `go()` holds the BLE
- **File:** `carlink/exec.rs` `go` (488).
- **Problem:** a manual start can wait there for the turn, not just 5 s for the BLE, and that can hold up a battery-heat stop for about 30 s.
- **Fix:** release the BLE before waiting, or bound that wait to 5 s.

### 9. A fatal storage error does not end the test
- **File:** `carlink/mod.rs` `with_core` (347-366).
- **Problem:** it sets the stop flags and stops the service, but never calls `end_sm_tests`, as master off and unpair do in `core.rs`. D.3 says the test ends and no heating start of any kind is sent.
- **Fix:** end the SM test there, and block every heating start (automatic, re-send, battery heat, tests) while the service is in that failed state. A stop of heating the Pi started still goes out.

### 10. A re-send can wake a sleeping car and start heating again
- **File:** `carlink/heat.rs` `start_on` (about 418-435).
- **Problem:** it wakes the car on ASLEEP for a re-send the same as for a first start.
- **Fix:** tell it which one it is. A re-send that finds the car asleep ends all heating on record and sends nothing.

### 11. `CP_chargeCablePresent` alone still counts as "unplugged"
- **File:** `winter_precondition.rs` `cable` (840-842): `self.cable_connected.or(self.cable_present)`.
- **Problem:** with no reading of `CP_chargeCableState`, a wrong NOT_PRESENT stops heating on a car that is plugged in. 94e61f4 fixed only the case where the state has a reading.
- **Fix:** use the fallback only for "present"; "not present" alone is unknown.

## When done

Items 2, 4, 5, 6, 9, 10 and 11 were there before f03e7a1. Add a test for each item, and shared `pi-extra` cases where they fit the format. Run the full checks again, push to `claude/car-control-pi`, build a new zip, and give the user the commit id. The wire format and the vectors should not change; if something would need to, ask first. Do not install it on a car until Sentry Mate has reviewed the new commit.
