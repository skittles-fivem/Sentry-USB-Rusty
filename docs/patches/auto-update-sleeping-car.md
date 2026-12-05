# Patch: automatic updates install when the car is asleep

Add this patch to a Sentry USB (Rust) codebase. It fixes automatic stable
updates never installing on a Pi that is paired with the car over Bluetooth.

The patch is a unified diff against `Sentry-Six/Sentry-USB-Rusty` `main` at
commit `0d1409f` (2026-12-03). It's at the end of this document, and also as
its own file:

- This document: https://raw.githubusercontent.com/skittles-fivem/Sentry-USB-Rusty/claude/inspiring-thompson-g3pghe/docs/patches/auto-update-sleeping-car.md
- The patch: https://raw.githubusercontent.com/skittles-fivem/Sentry-USB-Rusty/claude/inspiring-thompson-g3pghe/docs/patches/auto-update-sleeping-car.patch

**For an AI doing the merge:** read this whole document, then apply the
patch as shown in "How to apply", fix any hunk that doesn't apply by hand,
run the checks in "How to check it", and report what passed.

## The problem it fixes

A user's Pi (HW3 car, paired over Bluetooth) never installed an automatic
update. Every attempt ended with:

```
Update to v2026.49.2 failed. Check Notifications for details.
Could not confirm Sentry Mode is off; skipping update until next archive: command failed (exit 3): daemon did not respond within 60s
```

The final safety check before an install is `final_install_gate` in
`crates/api/src/auto_update.rs`. On a paired Pi without the Sentry keep-awake
it does this:
1. Stops the archive's keep-awake (`awake_stop`).
2. Asks the car for its Sentry Mode state: `sentryusb-ble-action sentry-state`.
3. Asks the car for its gear: `sentryusb-ble-action drive-state`.
4. Installs only on `Off` and `P`.

Both questions go to the car's infotainment computer (CarServer), which
only answers while the car is awake. Step 1 has just let the car go to
sleep, so the daemon's 60 s limit ran out ("daemon did not respond within
60s"). A query that fails counts as "can't confirm", so the update was
skipped "until next archive". The next archive hit the same check, so it
never installed.

## How the patch fixes it

A sleeping car is parked with Sentry Mode off: Sentry Mode keeps the car
awake, and so does driving. The car's body controller (VCSEC) can say
whether the car is asleep, and it answers over Bluetooth without waking it.
The daemon already uses that query
(`PersistentSession::body_controller_state`) for its quiet-mode poll.

1. **New Bluetooth query `sleep-state`,** which returns `Awake` or `Asleep`:
   - `crates/tesla_ble/src/responses.rs`: `sleep_state_token()` maps
     VehicleSleepStatus_E (1 = AWAKE, 2 = ASLEEP; anything else is unknown).
   - `crates/tesla_telemetry/src/main.rs`: the daemon's IPC socket handles
     the `sleep-state` verb (`Dispatch::SleepState`) on the held session. It
     answers `OK Awake` / `OK Asleep`, or `ERR UNREACHABLE: ...`.
   - `crates/tesla_ble/src/bin/sentryusb_ble_action.rs`: `sleep-state` is
     handled like the other state queries, through the daemon first with a
     direct Bluetooth fallback. It prints the token and exits 0, or exits 3.
   - `crates/tesla_telemetry/src/action_socket.rs`: protocol docs.
2. **`final_install_gate` takes an extra `asleep` query** (closure), wired to
   `sentryusb-ble-action sleep-state` with a 30 s limit.
   - After stopping the keep-awake it asks `asleep` first. If the answer is
     `Asleep`, it installs without asking infotainment at all.
   - Otherwise the Sentry and gear checks run as before. A query that got
     no answer is checked against `asleep` again, in case the car fell
     asleep meanwhile: then it counts as `Off` / `P` (`or_if_asleep`).
   - It stays safe:
     - a real answer (`On`, `D`, `R`, `N`) is never replaced;
     - an unknown or unreachable sleep state still skips the update, as
       before;
     - unpaired Pis are unchanged and never send a Bluetooth query.

## How to apply

From the repository root, download the patch and apply it:

```bash
curl -fsSL -o auto-update-sleeping-car.patch https://raw.githubusercontent.com/skittles-fivem/Sentry-USB-Rusty/claude/inspiring-thompson-g3pghe/docs/patches/auto-update-sleeping-car.patch
```

```bash
git apply --3way auto-update-sleeping-car.patch
```

It touches five files, listed above. If your `final_install_gate` call site
differs, the change there is one extra argument after the `drive-state`
closure:

```rust
|| async {
    sentryusb_shell::run_with_timeout(Duration::from_secs(30),
        "/root/bin/sentryusb-ble-action", &["sleep-state"]).await
},
```

## How to check it

```bash
cargo test -p sentryusb-api -p sentryusb-tesla-ble -p sentryusb-tesla-telemetry
```

New and changed tests:
- In `auto_update.rs`:
  - the existing order test now includes the sleep query first;
  - `a_sleeping_car_is_parked_with_sentry_off`: infotainment is never asked;
  - `a_car_that_falls_asleep_during_the_checks_still_installs`: the
    reported "daemon did not respond within 60s", then `Asleep`, installs;
  - `real_answers_and_unknown_sleep_still_block_the_update`: Sentry On or a
    driving gear blocks, and so does a failed query when the sleep state is
    Awake, unreachable or empty.
- In `responses.rs`: `sleep_state_tokens`.

```bash
cargo clippy -p sentryusb-api -p sentryusb-tesla-ble -p sentryusb-tesla-telemetry --all-targets
```

It should show no new warnings.

Checked against `0d1409f`:
- `sentryusb-api`: 355 tests passed (352 before, plus the 3 new);
- `sentryusb-tesla-ble` and `sentryusb-tesla-telemetry` tests pass;
- clippy: no warnings in the changed files.

The patch was not tested on a real car. On a paired Pi:
- `sudo /root/bin/sentryusb-ble-action sleep-state` should print `Asleep`
  while the car sleeps, and `Awake` when it's awake, without waking it;
- the next automatic update after an archive should install, and the log
  should say "the car is asleep, so it's parked with Sentry Mode off;
  installing".

## The patch

```diff
diff --git a/crates/api/src/auto_update.rs b/crates/api/src/auto_update.rs
index 4de5534..65c6ee3 100644
--- a/crates/api/src/auto_update.rs
+++ b/crates/api/src/auto_update.rs
@@ -56,19 +56,65 @@ async fn final_sentry_check(paired: bool, sentry_keep_awake: bool, query: impl s
     Ok(())
 }
 
-async fn final_install_gate(
+/// The car's body controller (VCSEC) says it's asleep. Asked without waking
+/// the car; any other answer, or none, is "not known to be asleep".
+async fn car_asleep<F, Fut>(asleep: &F) -> bool
+where
+    F: Fn() -> Fut,
+    Fut: std::future::Future<Output = Result<String>>,
+{
+    matches!(asleep().await, Ok(state) if state.trim() == "Asleep")
+}
+
+/// A Sentry or gear query that got no answer stands for "Off" / "P" when the
+/// car is asleep: Sentry Mode keeps a car awake and so does driving, so a
+/// sleeping car is parked with Sentry off. A real answer ("On", "D", ...)
+/// is never replaced.
+async fn or_if_asleep<F, Fut>(
+    query: impl std::future::Future<Output = Result<String>>,
+    asleep: &F,
+    asleep_answer: &str,
+) -> Result<String>
+where
+    F: Fn() -> Fut,
+    Fut: std::future::Future<Output = Result<String>>,
+{
+    match query.await {
+        Ok(state) => Ok(state),
+        Err(e) if car_asleep(asleep).await => {
+            tracing::info!("[auto-update] the car didn't answer ({e:#}) but it's asleep, so it's parked with Sentry Mode off");
+            Ok(asleep_answer.to_string())
+        }
+        Err(e) => Err(e),
+    }
+}
+
+async fn final_install_gate<F, Fut>(
     paired: bool, sentry_keep_awake: bool,
     stop_keep_awake: impl std::future::Future<Output = Result<()>>,
     sentry: impl std::future::Future<Output = Result<String>>,
     gear: impl std::future::Future<Output = Result<String>>,
+    asleep: F,
     archive: impl std::future::Future<Output = Result<()>>,
-) -> Result<()> {
+) -> Result<()>
+where
+    F: Fn() -> Fut,
+    Fut: std::future::Future<Output = Result<String>>,
+{
     // A successful reboot never returns to archiveloop's awake_stop. Perform
     // its normal teardown now, while no installed files have been replaced.
     stop_keep_awake.await?;
-    final_sentry_check(paired, sentry_keep_awake, sentry).await?;
+    // With the keep-awake stopped the car often goes to sleep, and a sleeping
+    // car's infotainment can't answer the Sentry and gear queries (they used
+    // to time out after 60 s every time, so the update was never installed).
+    // Ask the body controller first: asleep means parked with Sentry off.
+    if paired && car_asleep(&asleep).await {
+        tracing::info!("[auto-update] the car is asleep, so it's parked with Sentry Mode off; installing");
+        return archive.await;
+    }
+    final_sentry_check(paired, sentry_keep_awake, or_if_asleep(sentry, &asleep, "Off")).await?;
     // Gear follows the Sentry query; reachability follows both BLE requests.
-    final_drive_check(paired, gear).await?;
+    final_drive_check(paired, or_if_asleep(gear, &asleep, "P")).await?;
     archive.await
 }
 
@@ -212,6 +258,10 @@ async fn coordinate(state: &AppState) -> Result<()> {
         }, async {
             sentryusb_shell::run_with_timeout(Duration::from_secs(65),
                 "/root/bin/sentryusb-ble-action", &["drive-state"]).await
+        }, || async {
+            // Body controller only: answers without waking the car.
+            sentryusb_shell::run_with_timeout(Duration::from_secs(30),
+                "/root/bin/sentryusb-ble-action", &["sleep-state"]).await
         }, recheck(state, &c)).await?;
         let _cycle_lock = tokio::task::spawn_blocking(|| sentryusb_drives::archive_mount_lock::acquire_path(
             Path::new("/tmp/archive-cycle.lock"), Duration::from_secs(5))).await??;
@@ -429,14 +479,61 @@ mod tests {
                 async { calls.borrow_mut().push("stop"); ensure!(fail_at != "stop", "stop failed"); Ok(()) },
                 async { calls.borrow_mut().push("sentry"); Ok(if fail_at == "sentry" { "On" } else { "Off" }.into()) },
                 async { calls.borrow_mut().push("gear"); Ok(if fail_at == "gear" { "D" } else { "P" }.into()) },
+                || async { calls.borrow_mut().push("asleep?"); Ok("Awake".to_string()) },
                 async { calls.borrow_mut().push("archive"); ensure!(fail_at != "archive", "archive lost"); Ok(()) },
             ).await;
             assert_eq!(result.is_ok(), fail_at == "none");
-            let expected = match fail_at { "stop" => 1, "sentry" => 2, "gear" => 3, _ => 4 };
-            assert_eq!(&*calls.borrow(), &["stop", "sentry", "gear", "archive"][..expected]);
+            let expected = match fail_at { "stop" => 1, "sentry" => 3, "gear" => 4, _ => 5 };
+            assert_eq!(&*calls.borrow(), &["stop", "asleep?", "sentry", "gear", "archive"][..expected]);
         }
         final_install_gate(false, false, async { Ok(()) }, async { panic!("unpaired Sentry query") },
-            async { panic!("unpaired gear query") }, async { Ok(()) }).await.unwrap();
+            async { panic!("unpaired gear query") }, || async { panic!("unpaired sleep query") },
+            async { Ok(()) }).await.unwrap();
+    }
+
+    #[tokio::test]
+    async fn a_sleeping_car_is_parked_with_sentry_off() {
+        // The reported case: keep-awake stopped, the car went to sleep, and
+        // the Sentry query timed out every time. Asleep now installs, without
+        // asking infotainment at all.
+        final_install_gate(true, false, async { Ok(()) },
+            async { panic!("must not ask a sleeping car's infotainment") },
+            async { panic!("must not ask a sleeping car's infotainment") },
+            || async { Ok("Asleep\n".to_string()) }, async { Ok(()) }).await.unwrap();
+    }
+
+    #[tokio::test]
+    async fn a_car_that_falls_asleep_during_the_checks_still_installs() {
+        use std::cell::Cell;
+        let asks = Cell::new(0);
+        // Awake at first; the Sentry query then times out because it fell asleep.
+        final_install_gate(true, false, async { Ok(()) },
+            async { anyhow::bail!("command failed (exit 3): daemon did not respond within 60s") },
+            async { anyhow::bail!("UNREACHABLE: car reported no gear (may be asleep)") },
+            || { asks.set(asks.get() + 1); let n = asks.get(); async move { Ok(if n == 1 { "Awake" } else { "Asleep" }.to_string()) } },
+            async { Ok(()) }).await.unwrap();
+        assert_eq!(asks.get(), 3);
+    }
+
+    #[tokio::test]
+    async fn real_answers_and_unknown_sleep_still_block_the_update() {
+        // Sentry On or a driving gear is never overridden, asleep or not.
+        for (sentry, gear) in [("On", "P"), ("Off", "D"), ("Off", "R")] {
+            let r = final_install_gate(true, false, async { Ok(()) },
+                async move { Ok(sentry.to_string()) }, async move { Ok(gear.to_string()) },
+                || async { Ok("Awake".to_string()) }, async { Ok(()) }).await;
+            assert!(r.is_err(), "{sentry}/{gear} must block");
+        }
+        // No answer and the car not known to be asleep: skip, as before.
+        for sleep in [Ok("Awake".to_string()), Err(anyhow::anyhow!("UNREACHABLE")), Ok(String::new())] {
+            let sleep = std::cell::RefCell::new(Some(sleep));
+            let r = final_install_gate(true, false, async { Ok(()) },
+                async { anyhow::bail!("daemon did not respond within 60s") },
+                async { Ok("P".to_string()) },
+                || { let s = sleep.borrow_mut().take().unwrap_or_else(|| Ok("Awake".into())); async move { s } },
+                async { Ok(()) }).await;
+            assert!(r.is_err());
+        }
     }
     #[tokio::test]
     async fn final_ble_check_requires_live_park_when_paired() {
diff --git a/crates/tesla_ble/src/bin/sentryusb_ble_action.rs b/crates/tesla_ble/src/bin/sentryusb_ble_action.rs
index 5822761..8832e73 100644
--- a/crates/tesla_ble/src/bin/sentryusb_ble_action.rs
+++ b/crates/tesla_ble/src/bin/sentryusb_ble_action.rs
@@ -44,6 +44,8 @@
 //!   session-info       - pairing probe (see below)
 //!   drive-state        - current gear query (see below)
 //!   sentry-state       - current Sentry Mode query (Off/On; missing state fails)
+//!   sleep-state        - is the car asleep? (Awake/Asleep, from the body
+//!                        controller, without waking the car)
 //!   pair               - pair as Owner (prompts for NFC tap)
 //!   pair-driver        - pair as Driver (experimental; may restrict functions)
 //!   keygen             - generate the BLE P-256 keypair (replaces tesla-keygen)
@@ -78,7 +80,7 @@ use sentryusb_tesla_ble::{
     keys::KeyPair,
     manager::{PairingStatus, PersistentSession},
     pairing::PairingRole,
-    responses::{shift_state_token, sentry_mode_token},
+    responses::{shift_state_token, sentry_mode_token, sleep_state_token},
 };
 use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
 use tokio::net::UnixStream;
@@ -104,7 +106,7 @@ async fn main() -> ExitCode {
         Some(v) => v,
         None => {
             eprintln!(
-                "usage: sentryusb-ble-action <wake|sentry-on|sentry-off|charge-port-open|charge-port-close|keep-accessory-on|keep-accessory-off|charge-start|charge-stop|set-charging-amps:N|set-charge-limit:N|climate-on|climate-off|climate-set-temp:C|session-info|drive-state|sentry-state|pair|pair-driver|keygen>"
+                "usage: sentryusb-ble-action <wake|sentry-on|sentry-off|charge-port-open|charge-port-close|keep-accessory-on|keep-accessory-off|charge-start|charge-stop|set-charging-amps:N|set-charge-limit:N|climate-on|climate-off|climate-set-temp:C|session-info|drive-state|sentry-state|sleep-state|pair|pair-driver|keygen>"
             );
             return ExitCode::from(1);
         }
@@ -117,7 +119,7 @@ async fn main() -> ExitCode {
     }
     // `drive-state` is a query too — prints the gear token and uses
     // distinct exit codes, so handle it before the action dispatch.
-    if matches!(verb.as_str(), "drive-state" | "sentry-state") {
+    if matches!(verb.as_str(), "drive-state" | "sentry-state" | "sleep-state") {
         return run_state_query(&verb).await;
     }
     // `pair` is a fire-and-forget add-key-to-whitelist request — it has
@@ -571,7 +573,10 @@ async fn run_state_query(verb: &str) -> ExitCode {
     };
     let session = PersistentSession::start(keypair, vin, adapter);
     let result = tokio::time::timeout(Duration::from_secs(60), async {
-        if verb == "sentry-state" {
+        if verb == "sleep-state" {
+            let status = session.body_controller_state().await?;
+            sleep_state_token(status.vehicle_sleep_status).map(str::to_owned).context("car reported no sleep state")
+        } else if verb == "sentry-state" {
             let state = session.get_closures().await?;
             sentry_mode_token(&state).map(str::to_owned).context("car reported no Sentry state")
         } else {
diff --git a/crates/tesla_ble/src/responses.rs b/crates/tesla_ble/src/responses.rs
index b2a37c9..a67f581 100644
--- a/crates/tesla_ble/src/responses.rs
+++ b/crates/tesla_ble/src/responses.rs
@@ -115,10 +115,28 @@ pub fn sentry_mode_token(closures: &ClosuresState) -> Option<&'static str> {
     }
 }
 
+/// The body controller's sleep state as a token: `Awake` or `Asleep`
+/// (VehicleSleepStatus_E: 1 = AWAKE, 2 = ASLEEP). Unknown is `None`. The
+/// body controller (VCSEC) answers without waking the car.
+pub fn sleep_state_token(vehicle_sleep_status: i32) -> Option<&'static str> {
+    match vehicle_sleep_status {
+        1 => Some("Awake"),
+        2 => Some("Asleep"),
+        _ => None,
+    }
+}
+
 #[cfg(test)]
 mod update_state_tests {
     use super::*;
     #[test]
+    fn sleep_state_tokens() {
+        assert_eq!(sleep_state_token(1), Some("Awake"));
+        assert_eq!(sleep_state_token(2), Some("Asleep"));
+        assert_eq!(sleep_state_token(0), None);
+        assert_eq!(sleep_state_token(7), None);
+    }
+    #[test]
     fn sentry_state_never_treats_an_absent_reading_as_off() {
         use crate::proto::car_server::closures_state::{SentryModeState, sentry_mode_state::Type};
         let mut closures = ClosuresState::default();
diff --git a/crates/tesla_telemetry/src/action_socket.rs b/crates/tesla_telemetry/src/action_socket.rs
index f42eb48..c358b92 100644
--- a/crates/tesla_telemetry/src/action_socket.rs
+++ b/crates/tesla_telemetry/src/action_socket.rs
@@ -14,11 +14,13 @@
 //!   `charge-start`, `charge-stop`, `set-charging-amps:<n>`,
 //!   `set-charge-limit:<n>`, `climate-on`, `climate-off`,
 //!   `climate-set-temp:<celsius>`,
-//!   `session-info`, `drive-state`, `sentry-state`,
+//!   `session-info`, `drive-state`, `sentry-state`, `sleep-state`,
 //!   `pair` (Owner), `pair-driver` (experimental Driver).
 //!
 //! `session-info` returns pairing status; `drive-state` returns `P`, `R`, `N`,
-//! or `D`; `sentry-state` returns `Off` or `On`. Unknown state fails.
+//! or `D`; `sentry-state` returns `Off` or `On`; `sleep-state` returns `Awake`
+//! or `Asleep` (from the body controller, without waking the car). Unknown
+//! state fails.
 //! The socket is mode 0600.
 
 use std::time::Duration;
diff --git a/crates/tesla_telemetry/src/main.rs b/crates/tesla_telemetry/src/main.rs
index 7037840..645bb99 100644
--- a/crates/tesla_telemetry/src/main.rs
+++ b/crates/tesla_telemetry/src/main.rs
@@ -1846,6 +1846,7 @@ async fn handle_action_request(
         SessionInfo,
         DriveState,
         SentryState,
+        SleepState,
         Pair(sentryusb_tesla_ble::pairing::PairingRole),
         Action(sentryusb_tesla_ble::actions::ActionPayload),
     }
@@ -1856,6 +1857,7 @@ async fn handle_action_request(
             "session-info" => Dispatch::SessionInfo,
             "drive-state" => Dispatch::DriveState,
             "sentry-state" => Dispatch::SentryState,
+            "sleep-state" => Dispatch::SleepState,
             _ => match action_socket::parse_verb(&verb) {
                 Ok(a) => Dispatch::Action(a),
                 Err(e) => {
@@ -1966,6 +1968,25 @@ async fn handle_action_request(
                 }
             }
         }
+        // Sleep probe: the body controller (VCSEC) answers whether the car
+        // is asleep without waking it (`OK Awake` / `OK Asleep`).
+        Dispatch::SleepState => {
+            let status = session.body_controller_state().await;
+            let elapsed_ms = started.elapsed().as_millis();
+            match status {
+                Ok(s) => match sentryusb_tesla_ble::responses::sleep_state_token(s.vehicle_sleep_status) {
+                    Some(tok) => {
+                        info!("action_socket: verb=sleep-state -> {} ({}ms)", tok, elapsed_ms);
+                        Ok(tok.to_string())
+                    }
+                    None => Err(anyhow::anyhow!("UNREACHABLE: car reported no sleep state")),
+                },
+                Err(e) => {
+                    warn!("action_socket: verb=sleep-state failed after {}ms: {:#}", elapsed_ms, e);
+                    Err(anyhow::anyhow!("UNREACHABLE: {e:#}"))
+                }
+            }
+        }
         Dispatch::SentryState => {
             match session.get_closures().await {
                 Ok(closures) => sentryusb_tesla_ble::responses::sentry_mode_token(&closures)
```
