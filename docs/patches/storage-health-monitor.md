# Patch: footage-drive health monitor for Sentry USB

Add this patch to a Sentry USB (Rust) codebase. It makes the Pi notice and
report a failing or shut-down footage drive (`/backingfiles`, XFS) on its
own, instead of the owner finding out when the Tesla app says the USB drive
isn't plugged in.

The patch is a unified diff against `Sentry-Six/Sentry-USB-Rusty` `main` at
commit `0d1409f` (2026-12-03). It's at the end of this document, and also as
its own file:

- This document: https://raw.githubusercontent.com/skittles-fivem/Sentry-USB-Rusty/claude/inspiring-thompson-g3pghe/docs/patches/storage-health-monitor.md
- The patch: https://raw.githubusercontent.com/skittles-fivem/Sentry-USB-Rusty/claude/inspiring-thompson-g3pghe/docs/patches/storage-health-monitor.patch

**For an AI doing the merge:** read this whole document, then apply the
patch as shown in "How to apply", fix any hunk that doesn't apply by hand
(they're all small), run the checks in "How to check it", and report what
passed.

## The problem it fixes

A real incident: the car reported no USB drive. The Pi's kernel log showed:

```
XFS (mmcblk0p3): Metadata CRC error detected at xfs_refcountbt_read_verify+0x28/0x110 [xfs], xfs_refcountbt block 0x320
XFS (mmcblk0p3): First 128 bytes of corrupted metadata buffer:
XFS (mmcblk0p3): metadata I/O error in "xfs_btree_read_buf_block+0xa0/0x140 [xfs]" at daddr 0x320 len 8 error 74
XFS (mmcblk0p3): Metadata I/O Error (0x1) detected at xfs_trans_read_buf_map+0x1ec/0x3a0 [xfs] (fs/xfs/xfs_trans_buf.c:311).  Shutting down filesystem.
XFS (mmcblk0p3): Internal error xfs_refcount_recover_work at line 555 of file fs/xfs/xfs_refcount_item.c.  Caller xfs_defer_finish_recovery+0x38/0xe8
```

The footage partition was damaged (here during XFS log recovery while
mounting at boot, typical after a power cut), XFS shut it down, and the car
had no drive image. Nothing on the Pi reacted, for three reasons:

1. **The boot check was silent by default.** `storage_repair::boot_check`
   detects "the footage partition didn't mount because it's corrupt", but it
   returned straight away unless the `storage_auto_repair` preference was
   on, which it isn't by default. So: no repair and no alert.
2. **Nothing watched while running.** A drive that XFS shuts down while the
   Pi is up was never noticed.
3. **The health check said "healthy".** A shut-down XFS stays listed in
   `/proc/mounts`, so `GET /api/storage/health` reported `healthy` (and
   Settings → System → Repair Storage showed "Healthy") while the drive was
   dead.

## How the patch fixes it

### New module `crates/api/src/storage_health.rs`

It's started once at server start, and keeps one state (`ok`, `warning` or
`failed`), saved in `/mutable/storage_health.json`. Three sources feed it:

1. **The kernel log.** A thread follows `/dev/kmsg` for the life of the
   process.
   - At start it replays the current boot's messages, so errors from
     mounting the drive at boot count too (the incident above).
   - Records already handled this boot are skipped by kmsg sequence number,
     so a service restart doesn't alert twice.
   - `classify(msg, part, disk)` judges each line. `part` is the footage
     partition, from `/proc/mounts` or the `backingfiles` XFS label (any XFS
     if unknown, since it's the only one). `disk` is the disk it's on.
   - **failed:** `Shutting down filesystem` / `Filesystem has been shut down`.
   - **warning:**
     - XFS on that partition: CRC errors, corrupted metadata, metadata/log
       I/O errors, internal errors, "run xfs_repair";
     - block-layer errors on its disk: `I/O error, dev mmcblk0`,
       `Buffer I/O error on dev sda2`, `mmcblk0: error -110 ...`,
       `[sda] ... FAILED Result`.
   - **ignored:** mount and unmount messages, and other disks and
     filesystems.
2. **A liveness probe every 5 minutes.** It runs `stat` on
   `/backingfiles/cam_disk.bin`. EIO, EUCLEAN or EBADMSG means **failed**,
   because a shut-down XFS answers every access that way. No answer within
   30 seconds is a **warning**.
3. **The boot check** in `storage_repair.rs` (see below).

**Alerts:** a push notification goes through the existing
`notifications::dispatch_and_record` under the `storage_repair` type, so
all configured channels and the notification history get it.
- It sends one per step up (warning, then failed) per boot.
- The same severity repeats at most once a day across boots.
- A new boot keeps the previous problem as `last_incident` and starts fresh.
- Dismissing a problem keeps it as the last incident and re-arms alerts.

It deliberately never runs checks of its own on the drive (no `xfs_scrub`):
the car's USB reads and writes on the same disk must always come first.

### Changes to existing files

| File | Change |
|---|---|
| `crates/api/src/storage_repair.rs` | `decide_boot_action` gets a `NotifyCorrupt` result. With auto repair **off**, a corrupt footage drive now reports `failed` to the monitor (which alerts) instead of returning silently. The mount retry runs whether auto repair is on or off. A healthy drive clears stale markers either way. With auto repair on, nothing changes. `storage_health()` reports a new state, `shut_down`, when the drive is mounted but the monitor says failed, and adds a `monitor` object. Two small `pub(crate)` helpers for the monitor: `backing_device()` and `disk_of()`. |
| `crates/api/src/lib.rs` | `pub mod storage_health;` |
| `crates/api/src/router.rs`, `crates/api/src/degraded.rs` | `POST /api/storage/health/dismiss` in both routers, so it works in degraded mode too. |
| `crates/sentryusb/src/main.rs` | `sentryusb_api::storage_health::spawn()`, next to `spawn_boot_check`, not in dev mode. |
| `web/src/hooks/useStorageHealth.ts` (new) | Reads `monitor` from `GET /api/storage/health` once a minute, and dismisses it. |
| `web/src/pages/Dashboard.tsx` | Red banner when failed ("the car has no USB drive", reboot, then Repair Storage), amber when warning, with Details (Settings → System) and Dismiss. |
| `web/src/components/settings/sections/StorageRepairCard.tsx` | A "Shut down" badge and reboot advice for `shut_down` (no repair button: repair runs after a reboot, in degraded mode). With a warning, it shows the first kernel line instead of "Storage is mounted and healthy". |
| `web/src/components/settings/sections/StorageRepairCard.test.tsx` | The fixture's health response becomes a parameter. Two new tests. |

### API added

- `GET /api/storage/health` now also has `"monitor": {state, since_unix,
  device, reason, first_line, last_line, events, last_incident}`, and its
  `state` can be `shut_down`.
- `POST /api/storage/health/dismiss` clears the current problem, which is
  kept as `last_incident`.

## How to apply

From the repository root, download the patch and apply it:

```bash
curl -fsSL -o storage-health-monitor.patch https://raw.githubusercontent.com/skittles-fivem/Sentry-USB-Rusty/claude/inspiring-thompson-g3pghe/docs/patches/storage-health-monitor.patch
```

```bash
git apply --3way storage-health-monitor.patch
```

If your tree differs from `0d1409f`, any rejected hunks are small to redo by
hand:
- the new `pub mod` line in `lib.rs`;
- one route line after the `/api/storage/health` route in `router.rs` and
  `degraded.rs`;
- the `spawn()` call in `main.rs`.

The new files (`storage_health.rs`, `useStorageHealth.ts`) apply cleanly
anywhere. The module needs these from the existing codebase:
- `crate::notifications::dispatch_and_record`;
- `sentryusb_config::{parse_file, find_config_path}`;
- `sentryusb_drives::storage::is_separate_mount`;
- `chrono`, `serde`, `serde_json`, `tracing`, `tokio`, `axum`.

All of these already exist in `main`.

## How to check it

```bash
cargo test -p sentryusb-api
```

The new tests in `storage_health`:
- the five incident lines above classify as warning, warning, warning,
  failed, warning;
- other devices and normal mount messages are ignored;
- the disk I/O error formats are recognised;
- kmsg parsing;
- an alert goes out once per step up, not again the same day, and again
  after a day;
- dismiss keeps the incident and re-arms alerts;
- the dead-filesystem errnos are recognised;
- long lines are clipped.

In `storage_repair`, the boot decision now notifies with auto repair off.

```bash
cargo clippy -p sentryusb-api -p sentryusb
```

It should show no new warnings.

```bash
cd web && npm run lint && npm test && npm run build
```

Two new Repair Storage tests:
- a shut-down drive shows "Shut down", has no repair button and advises a
  reboot;
- a working drive with errors isn't called healthy.

Checked against `0d1409f`:
- `cargo test -p sentryusb-api`: 360 passed (352 before, plus the 8 new);
- clippy: clean;
- web: `tsc`, eslint and all 234 tests pass.

The patch was not tested on a Pi with an actually corrupted drive. On a
real Pi, after installing it:
- the log should show `[storage-health] watching <partition> for XFS and
  drive errors`;
- the dashboard should show no banner;
- Settings → System → Repair Storage should still say "Healthy".

## The patch

```diff
diff --git a/crates/api/src/degraded.rs b/crates/api/src/degraded.rs
index c655673..640fcf2 100644
--- a/crates/api/src/degraded.rs
+++ b/crates/api/src/degraded.rs
@@ -101,6 +101,7 @@ pub fn build_degraded_router(state: DegradedState) -> Router {
         .route("/api/logs/{name}/page", get(crate::logs::get_log_page))
         .route("/api/logs/{name}/tail", get(crate::logs::get_log_delta))
         .route("/api/storage/health", get(crate::storage_repair::storage_health))
+        .route("/api/storage/health/dismiss", post(crate::storage_health::dismiss))
         .route("/api/storage/repair", get(crate::storage_repair::repair_status).post(crate::storage_repair::storage_repair))
         .route("/api/ws", get(crate::router::ws_handler))
         .route("/api/{*rest}", axum::routing::any(unavailable))
diff --git a/crates/api/src/lib.rs b/crates/api/src/lib.rs
index 183607d..21d5907 100644
--- a/crates/api/src/lib.rs
+++ b/crates/api/src/lib.rs
@@ -48,6 +48,7 @@ pub mod keep_accessory;
 pub mod charging;
 pub mod climate;
 pub mod storage_repair;
+pub mod storage_health;
 pub mod profile;
 pub mod wifi_firmware;
 
diff --git a/crates/api/src/router.rs b/crates/api/src/router.rs
index 572dcc9..eea9cca 100644
--- a/crates/api/src/router.rs
+++ b/crates/api/src/router.rs
@@ -150,6 +150,7 @@ pub fn build_router(state: AppState) -> Router {
         .route("/api/system/wifi-firmware/rollback", post(crate::wifi_firmware::rollback))
         // Storage repair
         .route("/api/storage/health", get(crate::storage_repair::storage_health))
+        .route("/api/storage/health/dismiss", post(crate::storage_health::dismiss))
         .route("/api/storage/repair", get(crate::storage_repair::repair_status).post(crate::storage_repair::storage_repair))
         // Preferences
         .route("/api/config/preference", get(crate::preferences::get_preference).put(crate::preferences::set_preference))
diff --git a/crates/api/src/storage_health.rs b/crates/api/src/storage_health.rs
new file mode 100644
index 0000000..809f199
--- /dev/null
+++ b/crates/api/src/storage_health.rs
@@ -0,0 +1,662 @@
+//! Footage-drive health monitor: notices XFS corruption, a filesystem
+//! shutdown or drive I/O errors on `/backingfiles` while the Pi runs, and
+//! tells the owner, instead of them finding out when the car says the USB
+//! drive is missing.
+//!
+//! Three sources feed one state:
+//! - the kernel log (`/dev/kmsg`), followed for the life of the process.
+//!   At start it replays this boot's messages, so errors from mounting the
+//!   drive at boot (XFS log recovery) count too;
+//! - a liveness probe every 5 minutes: a shut-down XFS answers every access
+//!   with an I/O error, even if its kernel message was missed;
+//! - the boot check in `storage_repair` (the drive didn't mount at boot).
+//!
+//! Severity: `warning` (corruption or I/O errors reported, drive still in
+//! use) or `failed` (XFS shut the drive down, or it didn't mount, so the car
+//! has no USB drive). Each step up alerts once per boot, and the same
+//! severity at most once a day across boots. The state is saved in
+//! /mutable/storage_health.json and shown on the dashboard and in
+//! Settings → System → Repair Storage.
+//!
+//! It never runs checks of its own on the drive (no `xfs_scrub`): the car's
+//! reads and writes on the same disk always come first.
+
+use std::io::BufRead;
+use std::sync::{Mutex, OnceLock};
+use std::time::Duration;
+
+use axum::http::StatusCode;
+use axum::Json;
+use serde::{Deserialize, Serialize};
+
+const STATE_FILE: &str = "/mutable/storage_health.json";
+const KMSG: &str = "/dev/kmsg";
+const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
+const BACKINGFILES: &str = "/backingfiles";
+const PROBE_FILE: &str = "/backingfiles/cam_disk.bin";
+const PROBE_EVERY: Duration = Duration::from_secs(5 * 60);
+const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
+/// The same severity alerts at most this often across boots.
+const REALERT_AFTER_SECS: i64 = 24 * 3600;
+const MAX_LINE: usize = 300;
+
+#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
+#[serde(rename_all = "lowercase")]
+pub enum Severity {
+    #[default]
+    Ok,
+    Warning,
+    Failed,
+}
+
+impl Severity {
+    pub fn as_str(self) -> &'static str {
+        match self {
+            Severity::Ok => "ok",
+            Severity::Warning => "warning",
+            Severity::Failed => "failed",
+        }
+    }
+}
+
+/// A past problem, kept after a reboot or a dismiss so it stays visible.
+#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
+pub struct Incident {
+    pub state: Severity,
+    pub since_unix: i64,
+    pub reason: String,
+    pub first_line: Option<String>,
+}
+
+#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
+pub struct Health {
+    pub state: Severity,
+    /// When the current problem started (0 when ok).
+    pub since_unix: i64,
+    pub updated_unix: i64,
+    /// The footage partition being watched, e.g. "mmcblk0p3".
+    pub device: Option<String>,
+    /// Plain-language reason for the current state.
+    pub reason: String,
+    /// First and newest kernel lines (or probe result) behind it.
+    pub first_line: Option<String>,
+    pub last_line: Option<String>,
+    /// How many error lines this boot.
+    pub events: u64,
+    pub last_incident: Option<Incident>,
+    // Bookkeeping, not shown.
+    #[serde(default)]
+    pub boot_id: String,
+    #[serde(default)]
+    pub kmsg_seq: u64,
+    #[serde(default)]
+    pub alerted_this_boot: Severity,
+    #[serde(default)]
+    pub last_alert: Severity,
+    #[serde(default)]
+    pub last_alert_unix: i64,
+}
+
+impl Health {
+    /// Start of a new boot: the old problem becomes the last incident and
+    /// the kernel log is read again from the beginning.
+    fn new_boot(mut self, boot_id: &str) -> Health {
+        if self.state != Severity::Ok {
+            self.last_incident = Some(Incident {
+                state: self.state,
+                since_unix: self.since_unix,
+                reason: self.reason.clone(),
+                first_line: self.first_line.clone(),
+            });
+        }
+        Health {
+            device: self.device,
+            last_incident: self.last_incident,
+            last_alert: self.last_alert,
+            last_alert_unix: self.last_alert_unix,
+            boot_id: boot_id.to_string(),
+            ..Health::default()
+        }
+    }
+
+    /// Fold one finding in. Returns the severity to alert about, if any.
+    fn record(&mut self, sev: Severity, reason: &str, line: &str, now: i64) -> Option<Severity> {
+        if sev == Severity::Ok {
+            return None;
+        }
+        let line = clip(line);
+        self.events += 1;
+        self.updated_unix = now;
+        if self.first_line.is_none() || self.state == Severity::Ok {
+            self.first_line = Some(line.clone());
+        }
+        self.last_line = Some(line);
+        if sev > self.state {
+            if self.state == Severity::Ok {
+                self.since_unix = now;
+            }
+            self.state = sev;
+            self.reason = reason.to_string();
+        }
+        if sev <= self.alerted_this_boot {
+            return None;
+        }
+        self.alerted_this_boot = sev;
+        if sev <= self.last_alert && now - self.last_alert_unix < REALERT_AFTER_SECS {
+            return None;
+        }
+        self.last_alert = sev;
+        self.last_alert_unix = now;
+        Some(sev)
+    }
+
+    /// The owner dismissed it: keep it as the last incident.
+    fn dismiss(&mut self, now: i64) {
+        if self.state == Severity::Ok {
+            return;
+        }
+        self.last_incident = Some(Incident {
+            state: self.state,
+            since_unix: self.since_unix,
+            reason: self.reason.clone(),
+            first_line: self.first_line.clone(),
+        });
+        self.state = Severity::Ok;
+        self.since_unix = 0;
+        self.reason.clear();
+        self.first_line = None;
+        self.last_line = None;
+        self.events = 0;
+        self.updated_unix = now;
+        // A new error after a dismiss alerts again.
+        self.alerted_this_boot = Severity::Ok;
+        self.last_alert = Severity::Ok;
+    }
+}
+
+fn clip(s: &str) -> String {
+    let s = s.trim();
+    if s.chars().count() <= MAX_LINE {
+        return s.to_string();
+    }
+    s.chars().take(MAX_LINE).collect::<String>() + "…"
+}
+
+/// A kernel message about the footage drive, judged. `part` is the footage
+/// partition (`mmcblk0p3`; empty = any XFS, Sentry USB's only XFS), `disk`
+/// the disk it's on (`mmcblk0`; empty = skip the disk checks).
+pub fn classify(msg: &str, part: &str, disk: &str) -> Option<(Severity, &'static str)> {
+    let l = msg.to_ascii_lowercase();
+    let xfs = if part.is_empty() {
+        l.contains("xfs (")
+    } else {
+        l.contains(&format!("xfs ({part})"))
+    };
+    if xfs {
+        if l.contains("shutting down filesystem")
+            || l.contains("filesystem has been shut down")
+            || l.contains("shut down filesystem")
+        {
+            return Some((
+                Severity::Failed,
+                "XFS found damage and shut the footage drive down, so the car has no USB drive",
+            ));
+        }
+        if l.contains("mounting")
+            || l.contains("ending clean mount")
+            || l.contains("ending clean unmount")
+            || l.contains("quotacheck")
+        {
+            return None;
+        }
+        if l.contains("crc error")
+            || l.contains("corrupt")
+            || l.contains("metadata i/o error")
+            || l.contains("i/o error")
+            || l.contains("internal error")
+            || l.contains("run xfs_repair")
+            || l.contains("log recovery failed")
+        {
+            return Some((
+                Severity::Warning,
+                "XFS reported damage or a read error on the footage drive",
+            ));
+        }
+        return None;
+    }
+    if disk.is_empty() {
+        return None;
+    }
+    let block_error = l.contains(&format!("i/o error, dev {disk}"))
+        || (!part.is_empty() && l.contains(&format!("buffer i/o error on dev {part}")))
+        || (l.starts_with(&format!("{disk}: "))
+            && (l.contains("error") || l.contains("timed out") || l.contains("recovery failed")))
+        || (l.contains(&format!("[{disk}]"))
+            && (l.contains("failed result")
+                || l.contains("i/o error")
+                || l.contains("medium error")));
+    if block_error {
+        return Some((
+            Severity::Warning,
+            "the footage drive reported read or write errors",
+        ));
+    }
+    None
+}
+
+/// `pri,seq,usec,flags;message` → (seq, message). Continuation lines
+/// (starting with a space) carry key=value metadata and are skipped.
+pub fn parse_kmsg(record: &str) -> Option<(u64, &str)> {
+    if record.starts_with(' ') {
+        return None;
+    }
+    let (header, msg) = record.split_once(';')?;
+    let seq = header.split(',').nth(1)?.trim().parse().ok()?;
+    Some((seq, msg.trim_end()))
+}
+
+// ── state ───────────────────────────────────────────────────────────────────
+
+fn state() -> &'static Mutex<Health> {
+    static S: OnceLock<Mutex<Health>> = OnceLock::new();
+    S.get_or_init(|| Mutex::new(load()))
+}
+
+fn load() -> Health {
+    std::fs::read_to_string(STATE_FILE)
+        .ok()
+        .and_then(|s| serde_json::from_str(&s).ok())
+        .unwrap_or_default()
+}
+
+fn save(h: &Health) {
+    let Ok(json) = serde_json::to_vec_pretty(h) else {
+        return;
+    };
+    if !sentryusb_drives::storage::is_separate_mount("/mutable") {
+        return;
+    }
+    let tmp = format!("{STATE_FILE}.tmp");
+    if std::fs::write(&tmp, json).is_ok() {
+        let _ = std::fs::rename(&tmp, STATE_FILE);
+    }
+}
+
+fn now_unix() -> i64 {
+    chrono::Utc::now().timestamp()
+}
+
+/// The current state, for the API.
+pub fn current() -> Health {
+    state().lock().map(|h| h.clone()).unwrap_or_default()
+}
+
+/// Record a finding and send the alert it calls for.
+pub fn report(sev: Severity, reason: &str, line: &str) {
+    let alert = {
+        let Ok(mut h) = state().lock() else { return };
+        let alert = h.record(sev, reason, line, now_unix());
+        save(&h);
+        alert.map(|a| {
+            (
+                a,
+                h.device.clone().unwrap_or_else(|| "footage drive".into()),
+            )
+        })
+    };
+    match sev {
+        Severity::Failed => tracing::error!("[storage-health] {reason}: {line}"),
+        Severity::Warning => tracing::warn!("[storage-health] {reason}: {line}"),
+        Severity::Ok => {}
+    }
+    if let Some((sev, device)) = alert {
+        let (message, summary) = alert_text(sev, reason, &device);
+        if let Ok(rt) = tokio::runtime::Handle::try_current() {
+            rt.spawn(async move { send(&message, &summary).await });
+        } else {
+            tracing::warn!("[storage-health] no runtime to send the alert: {message}");
+        }
+    }
+}
+
+fn alert_text(sev: Severity, reason: &str, device: &str) -> (String, String) {
+    match sev {
+        Severity::Failed => (
+            format!(
+                "The footage drive ({device}) has failed: {reason}. Reboot the Pi. If the drive doesn't come back, open Settings → System → Repair Storage (if automatic storage repair is on, the Pi repairs it at boot by itself)."
+            ),
+            "Footage drive failed: the car has no USB drive. Reboot the Pi.".into(),
+        ),
+        _ => (
+            format!(
+                "The footage drive ({device}) reported errors: {reason}. It's still recording, but the drive may be failing. Make sure the next archive finishes, and if this comes back, replace the SD card or SSD (check its power and cable)."
+            ),
+            "Footage drive errors: it may be failing.".into(),
+        ),
+    }
+}
+
+async fn send(message: &str, summary: &str) {
+    let (active, _) =
+        sentryusb_config::parse_file(sentryusb_config::find_config_path()).unwrap_or_default();
+    let title = active
+        .get("NOTIFICATION_TITLE")
+        .cloned()
+        .filter(|s| !s.trim().is_empty())
+        .unwrap_or_else(|| "SentryUSB".to_string());
+    if crate::notifications::dispatch_and_record(
+        &title,
+        message,
+        Some("storage_repair"),
+        None,
+        None,
+        Some(summary),
+    )
+    .await
+    .is_none()
+    {
+        tracing::info!("[storage-health] alert not sent (storage notifications are off)");
+    }
+}
+
+// ── watchers ────────────────────────────────────────────────────────────────
+
+/// Start the kernel-log watcher and the liveness probe. Called once at
+/// server start (not in dev mode).
+pub fn spawn() {
+    tokio::spawn(async {
+        let part_dev = crate::storage_repair::backing_device().await;
+        let part = part_dev
+            .as_deref()
+            .map(|d| d.strip_prefix("/dev/").unwrap_or(d).to_string())
+            .unwrap_or_default();
+        let disk = if part.is_empty() {
+            String::new()
+        } else {
+            crate::storage_repair::disk_of(&part)
+        };
+        let boot_id = std::fs::read_to_string(BOOT_ID)
+            .unwrap_or_default()
+            .trim()
+            .to_string();
+        if let Ok(mut h) = state().lock() {
+            if h.boot_id != boot_id {
+                *h = std::mem::take(&mut *h).new_boot(&boot_id);
+            }
+            if !part.is_empty() {
+                h.device = Some(part.clone());
+            }
+            save(&h);
+        }
+        tracing::info!(
+            "[storage-health] watching {} for XFS and drive errors",
+            if part.is_empty() {
+                "any XFS filesystem"
+            } else {
+                part.as_str()
+            }
+        );
+        let rt = tokio::runtime::Handle::current();
+        let (p, d) = (part.clone(), disk.clone());
+        let _ = std::thread::Builder::new()
+            .name("storage-health-kmsg".into())
+            .spawn(move || {
+                let _guard = rt.enter();
+                watch_kmsg(&p, &d);
+            });
+        probe_loop().await;
+    });
+}
+
+fn watch_kmsg(part: &str, disk: &str) {
+    loop {
+        let file = match std::fs::File::open(KMSG) {
+            Ok(f) => f,
+            Err(e) => {
+                tracing::warn!("[storage-health] can't read the kernel log ({e}); only the liveness probe runs");
+                return;
+            }
+        };
+        // Each read of /dev/kmsg returns one record; a record overwritten
+        // before we read it gives EPIPE, and reading simply goes on.
+        let reader = std::io::BufReader::with_capacity(16 * 1024, file);
+        for line in reader.split(b'\n') {
+            let Ok(bytes) = line else { continue };
+            let record = String::from_utf8_lossy(&bytes);
+            let Some((seq, msg)) = parse_kmsg(&record) else {
+                continue;
+            };
+            let seen = state().lock().map(|h| h.kmsg_seq).unwrap_or(0);
+            if seq <= seen && seen != 0 {
+                continue;
+            }
+            if let Some((sev, reason)) = classify(msg, part, disk) {
+                if let Ok(mut h) = state().lock() {
+                    h.kmsg_seq = seq;
+                }
+                report(sev, reason, msg);
+            } else if seq % 64 == 0 {
+                if let Ok(mut h) = state().lock() {
+                    h.kmsg_seq = seq;
+                }
+            }
+        }
+        std::thread::sleep(Duration::from_secs(5));
+    }
+}
+
+/// Is this error what a shut-down or failing filesystem answers with?
+pub fn is_dead_fs_error(e: &std::io::Error) -> bool {
+    // EIO, EUCLEAN ("Structure needs cleaning", XFS corruption), EBADMSG.
+    matches!(e.raw_os_error(), Some(5) | Some(117) | Some(74))
+}
+
+async fn probe_loop() {
+    loop {
+        tokio::time::sleep(PROBE_EVERY).await;
+        let mounted = std::fs::read_to_string("/proc/mounts")
+            .map(|m| {
+                m.lines()
+                    .any(|l| l.split_whitespace().nth(1) == Some(BACKINGFILES))
+            })
+            .unwrap_or(false);
+        if !mounted {
+            continue;
+        }
+        let probe = tokio::task::spawn_blocking(|| std::fs::metadata(PROBE_FILE).map(|_| ()));
+        match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
+            Ok(Ok(Err(e))) if is_dead_fs_error(&e) => report(
+                Severity::Failed,
+                "the footage drive answers every read with an error (XFS has shut it down), so the car has no USB drive",
+                &format!("stat {PROBE_FILE}: {e}"),
+            ),
+            Ok(_) => {}
+            Err(_) => report(
+                Severity::Warning,
+                "the footage drive stopped answering for over 30 seconds",
+                &format!("stat {PROBE_FILE}: no answer in {} s", PROBE_TIMEOUT.as_secs()),
+            ),
+        }
+    }
+}
+
+// ── API ─────────────────────────────────────────────────────────────────────
+
+/// The monitor's part of GET /api/storage/health.
+pub fn status_json() -> serde_json::Value {
+    let h = current();
+    serde_json::json!({
+        "state": h.state.as_str(),
+        "since_unix": (h.since_unix > 0).then_some(h.since_unix),
+        "device": h.device,
+        "reason": (!h.reason.is_empty()).then_some(h.reason),
+        "first_line": h.first_line,
+        "last_line": h.last_line,
+        "events": h.events,
+        "last_incident": h.last_incident,
+    })
+}
+
+/// POST /api/storage/health/dismiss — clears a warning (or a failure the
+/// owner has dealt with); it stays listed as the last incident.
+pub async fn dismiss() -> (StatusCode, Json<serde_json::Value>) {
+    if let Ok(mut h) = state().lock() {
+        h.dismiss(now_unix());
+        save(&h);
+    }
+    (StatusCode::OK, Json(status_json()))
+}
+
+/// Whether the footage drive is known to be shut down right now.
+pub fn is_failed() -> bool {
+    current().state == Severity::Failed
+}
+
+#[cfg(test)]
+mod tests {
+    use super::*;
+
+    // The lines from the owner's report (2026-10-11), as the kernel logs them.
+    const REPORT: [&str; 5] = [
+        "XFS (mmcblk0p3): Metadata CRC error detected at xfs_refcountbt_read_verify+0x28/0x110 [xfs], xfs_refcountbt block 0x320",
+        "XFS (mmcblk0p3): First 128 bytes of corrupted metadata buffer:",
+        "XFS (mmcblk0p3): metadata I/O error in \"xfs_btree_read_buf_block+0xa0/0x140 [xfs]\" at daddr 0x320 len 8 error 74",
+        "XFS (mmcblk0p3): Metadata I/O Error (0x1) detected at xfs_trans_read_buf_map+0x1ec/0x3a0 [xfs] (fs/xfs/xfs_trans_buf.c:311).  Shutting down filesystem.",
+        "XFS (mmcblk0p3): Internal error xfs_refcount_recover_work at line 555 of file fs/xfs/xfs_refcount_item.c.  Caller xfs_defer_finish_recovery+0x38/0xe8",
+    ];
+
+    #[test]
+    fn the_reported_incident_warns_then_fails() {
+        let got: Vec<_> = REPORT
+            .iter()
+            .map(|l| classify(l, "mmcblk0p3", "mmcblk0").map(|c| c.0))
+            .collect();
+        assert_eq!(
+            got,
+            vec![
+                Some(Severity::Warning),
+                Some(Severity::Warning),
+                Some(Severity::Warning),
+                Some(Severity::Failed),
+                Some(Severity::Warning),
+            ]
+        );
+        // Unknown device: any XFS counts.
+        assert_eq!(
+            classify(REPORT[3], "", "").map(|c| c.0),
+            Some(Severity::Failed)
+        );
+    }
+
+    #[test]
+    fn other_devices_and_normal_messages_are_ignored() {
+        assert_eq!(classify(REPORT[0], "sda2", "sda"), None);
+        for l in [
+            "XFS (mmcblk0p3): Mounting V5 Filesystem 1234-abcd",
+            "XFS (mmcblk0p3): Ending clean mount",
+            "XFS (mmcblk0p3): Unmounting Filesystem 1234-abcd",
+            "EXT4-fs (mmcblk0p2): mounted filesystem with ordered data mode",
+            "mmc0: new high speed SDXC card at address aaaa",
+            "sd 0:0:0:0: [sda] Write Protect is off",
+        ] {
+            assert_eq!(classify(l, "mmcblk0p3", "mmcblk0"), None, "{l}");
+        }
+    }
+
+    #[test]
+    fn drive_io_errors_warn() {
+        for (l, part, disk) in [
+            ("I/O error, dev mmcblk0, sector 123456 op 0x1:(WRITE) flags 0x800 phys_seg 1 prio class 2", "mmcblk0p3", "mmcblk0"),
+            ("mmcblk0: error -110 transferring data, sector 2048, nr 8, cmd response 0x900, card status 0xc00", "mmcblk0p3", "mmcblk0"),
+            ("Buffer I/O error on dev sda2, logical block 77, async page read", "sda2", "sda"),
+            ("sd 0:0:0:0: [sda] tag#3 FAILED Result: hostbyte=DID_ERROR driverbyte=DRIVER_OK", "sda2", "sda"),
+        ] {
+            assert_eq!(classify(l, part, disk).map(|c| c.0), Some(Severity::Warning), "{l}");
+        }
+        // Errors on another disk don't count.
+        assert_eq!(
+            classify("I/O error, dev sdb, sector 1", "sda2", "sda"),
+            None
+        );
+    }
+
+    #[test]
+    fn kmsg_records_parse() {
+        assert_eq!(
+            parse_kmsg("3,1712,45212345,-;XFS (sda2): Ending clean mount"),
+            Some((1712, "XFS (sda2): Ending clean mount"))
+        );
+        assert_eq!(parse_kmsg(" SUBSYSTEM=block"), None);
+        assert_eq!(parse_kmsg("garbage"), None);
+    }
+
+    #[test]
+    fn alerts_once_per_step_up_and_not_again_the_same_day() {
+        let mut h = Health::default().new_boot("b1");
+        let t = 1_800_000_000;
+        assert_eq!(
+            h.record(Severity::Warning, "w", REPORT[0], t),
+            Some(Severity::Warning)
+        );
+        assert_eq!(h.record(Severity::Warning, "w", REPORT[1], t + 1), None);
+        assert_eq!(
+            h.record(Severity::Failed, "f", REPORT[3], t + 2),
+            Some(Severity::Failed)
+        );
+        assert_eq!(h.record(Severity::Warning, "w", REPORT[4], t + 3), None);
+        assert_eq!((h.state, h.events, h.since_unix), (Severity::Failed, 4, t));
+        assert_eq!(h.first_line.as_deref(), Some(REPORT[0]));
+        assert_eq!(h.reason, "f");
+
+        // Next boot, still broken an hour later: no repeat alert that day.
+        let mut h = h.new_boot("b2");
+        assert_eq!(h.state, Severity::Ok);
+        assert_eq!(
+            h.last_incident.as_ref().map(|i| i.state),
+            Some(Severity::Failed)
+        );
+        assert_eq!(h.record(Severity::Failed, "f", REPORT[3], t + 3600), None);
+        assert_eq!(h.state, Severity::Failed);
+        // A day later it alerts again.
+        let mut h = h.new_boot("b3");
+        assert_eq!(
+            h.record(Severity::Failed, "f", REPORT[3], t + 90_000),
+            Some(Severity::Failed)
+        );
+    }
+
+    #[test]
+    fn dismiss_keeps_the_incident_and_rearms_alerts() {
+        let mut h = Health::default().new_boot("b1");
+        let t = 1_800_000_000;
+        h.record(Severity::Warning, "w", REPORT[0], t);
+        h.dismiss(t + 10);
+        assert_eq!(h.state, Severity::Ok);
+        assert_eq!(
+            h.last_incident.as_ref().map(|i| i.reason.as_str()),
+            Some("w")
+        );
+        assert_eq!(
+            h.record(Severity::Warning, "w", REPORT[1], t + 20),
+            Some(Severity::Warning)
+        );
+    }
+
+    #[test]
+    fn dead_filesystem_errors_are_recognised() {
+        assert!(is_dead_fs_error(&std::io::Error::from_raw_os_error(5)));
+        assert!(is_dead_fs_error(&std::io::Error::from_raw_os_error(117)));
+        assert!(!is_dead_fs_error(&std::io::Error::from_raw_os_error(2)));
+    }
+
+    #[test]
+    fn long_lines_are_clipped() {
+        let mut h = Health::default();
+        assert_eq!(
+            serde_json::to_string(&serde_json::json!({"state": h.state.as_str()})).unwrap(),
+            r#"{"state":"ok"}"#
+        );
+        h.record(Severity::Failed, "r", &"x".repeat(1000), 5);
+        assert!(clip(h.first_line.as_deref().unwrap()).chars().count() <= MAX_LINE + 1);
+    }
+}
diff --git a/crates/api/src/storage_repair.rs b/crates/api/src/storage_repair.rs
index 777e420..0bc28e7 100644
--- a/crates/api/src/storage_repair.rs
+++ b/crates/api/src/storage_repair.rs
@@ -314,6 +314,9 @@ fn clear_marker(path: &str) {
 enum BootAction {
     /// Feature off or storage not eligible — do nothing.
     Skip(&'static str),
+    /// Auto repair is off but the drive is corrupt: tell the owner (the
+    /// health monitor sends it once per incident).
+    NotifyCorrupt,
     /// Storage healthy — clear any stale incident marker.
     ClearMarker,
     /// Corrupt again after a previous auto attempt — notify, never loop.
@@ -329,9 +332,6 @@ fn decide_boot_action(
     mounted: bool,
     marker_present: bool,
 ) -> BootAction {
-    if !auto_enabled {
-        return BootAction::Skip("storage_auto_repair disabled");
-    }
     if !device_found {
         return BootAction::Skip("no backingfiles device found");
     }
@@ -341,6 +341,9 @@ fn decide_boot_action(
     if mounted {
         return BootAction::ClearMarker;
     }
+    if !auto_enabled {
+        return BootAction::NotifyCorrupt;
+    }
     if marker_present {
         return BootAction::NotifyRepeatCorruption;
     }
@@ -494,10 +497,6 @@ async fn boot_check(hub: sentryusb_ws::Hub, marker: &str) {
     let force_allowed =
         crate::notification_center::bool_pref(&prefs, "storage_auto_force_repair", false);
 
-    if !auto_enabled {
-        tracing::info!("[storage-boot] auto repair skipped: storage_auto_repair disabled");
-        return;
-    }
     let permit = match REPAIR_LOCK.try_lock() {
         Ok(permit) => permit,
         Err(_) => {
@@ -520,7 +519,7 @@ async fn boot_check(hub: sentryusb_ws::Hub, marker: &str) {
     let mut mounted = resolve_mount_source(&read_proc_mounts().await, BACKINGFILES).is_some();
 
     // Mount retry: separates "corrupt" from "wasn't there when fstab ran".
-    if auto_enabled && repairable && !mounted {
+    if repairable && !mounted {
         if let Some(d) = &device {
             let r = run_capture(CMD_TIMEOUT, "mount", &[d.as_str(), BACKINGFILES]).await;
             if r.ok {
@@ -536,6 +535,15 @@ async fn boot_check(hub: sentryusb_ws::Hub, marker: &str) {
         BootAction::Skip(reason) => {
             tracing::info!("[storage-boot] auto repair skipped: {reason}");
         }
+        BootAction::NotifyCorrupt => {
+            drop(permit);
+            tracing::warn!("[storage-boot] /backingfiles didn't mount (corrupt); automatic repair is off, telling the owner");
+            crate::storage_health::report(
+                crate::storage_health::Severity::Failed,
+                "it didn't mount at boot because it's damaged, so the car has no USB drive (automatic storage repair is off: open Settings → System → Repair Storage)",
+                "/backingfiles failed to mount at boot, and a retry failed",
+            );
+        }
         BootAction::ClearMarker => {
             clear_marker(marker);
             clear_marker(PREFLIGHT_NOTICE_MARKER);
@@ -588,6 +596,16 @@ async fn root_disk() -> Option<String> {
     Some(parent_disk(&canonicalize_dev(&src)))
 }
 
+/// The footage partition's device (for the health monitor).
+pub(crate) async fn backing_device() -> Option<String> {
+    resolve_backing_device().await
+}
+
+/// The disk a partition is on, e.g. `mmcblk0` for `mmcblk0p3`.
+pub(crate) fn disk_of(part: &str) -> String {
+    parent_disk(part)
+}
+
 /// Resolve the device backing `/backingfiles`. Prefers the live mount; falls
 /// back to the XFS label when the partition is corrupt and unmounted.
 async fn resolve_backing_device() -> Option<String> {
@@ -803,7 +821,7 @@ fn latest_repair_log() -> Option<String> {
 
 #[derive(Serialize)]
 struct StorageHealth {
-    /// `healthy` | `unmounted` | `corrupt` | `missing_images` | `not_repairable`
+    /// `healthy` | `shut_down` | `unmounted` | `corrupt` | `missing_images` | `not_repairable`
     state: String,
     /// Whether `/backingfiles` is on a separate external drive.
     external: bool,
@@ -820,6 +838,8 @@ struct StorageHealth {
     dmesg_errors: Vec<String>,
     /// Filename of the most recent persisted repair transcript, if any.
     last_repair_log: Option<String>,
+    /// The footage-drive health monitor (crate::storage_health).
+    monitor: serde_json::Value,
 }
 
 /// GET /api/storage/health
@@ -850,8 +870,12 @@ pub async fn storage_health() -> (StatusCode, Json<serde_json::Value>) {
         vec![]
     };
 
+    let shut_down = mounted && crate::storage_health::is_failed();
     let state = if !repairable {
         "not_repairable"
+    } else if shut_down {
+        // Still listed in /proc/mounts, but XFS has stopped serving it.
+        "shut_down"
     } else if mounted {
         if cam { "healthy" } else { "missing_images" }
     } else if !dmesg_errors.is_empty() {
@@ -872,6 +896,7 @@ pub async fn storage_health() -> (StatusCode, Json<serde_json::Value>) {
         cam_disk_present: cam,
         dmesg_errors,
         last_repair_log: latest_repair_log(),
+        monitor: crate::storage_health::status_json(),
     };
     (
         StatusCode::OK,
@@ -1660,8 +1685,13 @@ tmpfs /run tmpfs rw 0 0";
     #[test]
     fn decide_boot_action_covers_all_branches() {
         use BootAction::*;
-        // Toggle off → never touch anything.
-        assert_eq!(decide_boot_action(false, true, true, false, false), Skip("storage_auto_repair disabled"));
+        // Toggle off and corrupt → no repair, but tell the owner.
+        assert_eq!(decide_boot_action(false, true, true, false, false), NotifyCorrupt);
+        assert_eq!(decide_boot_action(false, true, true, false, true), NotifyCorrupt);
+        // Toggle off and healthy → only stale markers are cleared.
+        assert_eq!(decide_boot_action(false, true, true, true, false), ClearMarker);
+        // Toggle off, no device or not a data partition → skip, as before.
+        assert_eq!(decide_boot_action(false, false, false, false, false), Skip("no backingfiles device found"));
         // No device (SSD unplugged / setup incomplete) → skip.
         assert_eq!(decide_boot_action(true, false, false, false, false), Skip("no backingfiles device found"));
         // Not a repairable data partition → skip (same gate as the manual card).
diff --git a/crates/sentryusb/src/main.rs b/crates/sentryusb/src/main.rs
index ea61934..93f745b 100644
--- a/crates/sentryusb/src/main.rs
+++ b/crates/sentryusb/src/main.rs
@@ -223,6 +223,9 @@ async fn main() {
     // the server in degraded mode, which is exactly when repair is needed.
     if !args.dev {
         sentryusb_api::storage_repair::spawn_boot_check(hub.clone());
+        // Watches the footage drive for XFS corruption, shutdown and I/O
+        // errors while running, and alerts the owner.
+        sentryusb_api::storage_health::spawn();
     }
 
     // Drive store (SQLite)
diff --git a/web/src/components/settings/sections/StorageRepairCard.test.tsx b/web/src/components/settings/sections/StorageRepairCard.test.tsx
index 258cf63..c7fcb57 100644
--- a/web/src/components/settings/sections/StorageRepairCard.test.tsx
+++ b/web/src/components/settings/sections/StorageRepairCard.test.tsx
@@ -10,7 +10,13 @@ type Card = {
   requests: RequestInit[]
 }
 
-async function withCard(repair: () => Promise<Response>, check: (card: Card) => Promise<void>, saved: unknown = null, persisted = true) {
+const CORRUPT = {
+  state: 'corrupt', external: true, device: '/dev/fixture', fstype: 'xfs',
+  mounted: false, mountpoint: '/backingfiles', cam_disk_present: false,
+  dmesg_errors: [], last_repair_log: null,
+}
+
+async function withCard(repair: () => Promise<Response>, check: (card: Card) => Promise<void>, saved: unknown = null, persisted = true, health: unknown = CORRUPT) {
   const win = new Window({ url: 'http://localhost/settings' })
   const values = { window: win, document: win.document, navigator: win.navigator, IS_REACT_ACT_ENVIRONMENT: true }
   const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
@@ -28,11 +34,7 @@ async function withCard(repair: () => Promise<Response>, check: (card: Card) =>
   }
   globalThis.fetch = async (input, init) => {
     const url = String(input)
-    if (url === '/api/storage/health') return Response.json({
-      state: 'corrupt', external: true, device: '/dev/fixture', fstype: 'xfs',
-      mounted: false, mountpoint: '/backingfiles', cam_disk_present: false,
-      dmesg_errors: [], last_repair_log: null,
-    })
+    if (url === '/api/storage/health') return Response.json(health)
     if (url.startsWith('/api/config/preference?')) return Response.json({ value: false })
     assert.equal(url, '/api/storage/repair')
     if ((init?.method || 'GET') === 'GET') return Response.json({ active: false, record: saved, saved: persisted })
@@ -180,3 +182,28 @@ test('an outcome the Pi could not save says so', async () => {
     assert.ok(card.container.textContent?.includes("won't be shown again after a restart"))
   }, saved, false)
 })
+
+test('a footage drive XFS shut down shows as shut down, not healthy, and offers no repair yet', async () => {
+  await withCard(async () => Response.json({}), async card => {
+    const text = card.container.textContent ?? ''
+    assert.ok(text.includes('Shut down'), text)
+    assert.ok(text.includes('Reboot the Pi'), text)
+    assert.ok(!text.includes('no repair needed'), text)
+    assert.ok(![...card.container.querySelectorAll('button')].some(b => b.textContent?.trim() === 'Repair storage'))
+  }, null, true, {
+    ...CORRUPT, state: 'shut_down', mounted: true, cam_disk_present: true,
+    monitor: { state: 'failed', since_unix: 1, device: 'mmcblk0p3', reason: 'XFS shut it down', first_line: 'XFS (mmcblk0p3): Metadata CRC error', last_line: null, events: 4 },
+  })
+})
+
+test('a drive that reported errors but still works says so instead of "healthy"', async () => {
+  await withCard(async () => Response.json({}), async card => {
+    const text = card.container.textContent ?? ''
+    assert.ok(text.includes('reported errors'), text)
+    assert.ok(text.includes('XFS (mmcblk0p3): Metadata CRC error'), text)
+    assert.ok(!text.includes('no repair needed'), text)
+  }, null, true, {
+    ...CORRUPT, state: 'healthy', mounted: true, cam_disk_present: true,
+    monitor: { state: 'warning', since_unix: 1, device: 'mmcblk0p3', reason: 'XFS reported damage', first_line: 'XFS (mmcblk0p3): Metadata CRC error', last_line: null, events: 1 },
+  })
+})
diff --git a/web/src/components/settings/sections/StorageRepairCard.tsx b/web/src/components/settings/sections/StorageRepairCard.tsx
index 3768982..39adb2c 100644
--- a/web/src/components/settings/sections/StorageRepairCard.tsx
+++ b/web/src/components/settings/sections/StorageRepairCard.tsx
@@ -11,9 +11,11 @@ import {
 import { cn } from "@/lib/utils"
 import { PrefCard } from "@/components/settings/PrefCard"
 import { wsClient } from "@/lib/ws"
+import type { StorageMonitor } from "@/hooks/useStorageHealth"
 
 type HealthState =
   | "healthy"
+  | "shut_down"
   | "unmounted"
   | "corrupt"
   | "missing_images"
@@ -34,6 +36,8 @@ interface StorageHealth {
   cam_disk_present: boolean
   dmesg_errors: string[]
   last_repair_log: string | null
+  /** The footage-drive monitor; absent on older servers. */
+  monitor?: StorageMonitor
 }
 
 /** Mirrors the backend `storage_repair` WS payloads. */
@@ -61,6 +65,7 @@ interface RepairRecord {
 
 const STATE_META: Record<HealthState, { label: string; tone: string }> = {
   healthy: { label: "Healthy", tone: "bg-emerald-500/15 text-emerald-300" },
+  shut_down: { label: "Shut down", tone: "bg-red-500/15 text-red-300" },
   unmounted: { label: "Not mounted", tone: "bg-amber-500/15 text-amber-300" },
   corrupt: { label: "Corrupt", tone: "bg-red-500/15 text-red-300" },
   missing_images: { label: "Images missing", tone: "bg-amber-500/15 text-amber-300" },
@@ -346,7 +351,7 @@ export function StorageRepairCard() {
   return (
     <PrefCard
       icon={<HardDriveIcon className="h-3.5 w-3.5" />}
-      halo={health?.state === "corrupt" ? "red" : "amber"}
+      halo={health?.state === "corrupt" || health?.state === "shut_down" ? "red" : "amber"}
       title="Repair Storage"
       badge={
         meta && (
@@ -396,7 +401,24 @@ export function StorageRepairCard() {
         </details>
       )}
 
-      {health?.state === "healthy" && phase === "idle" && (
+      {health?.state === "shut_down" && phase === "idle" && (
+        <p className="text-[11px] text-red-300/90">
+          XFS found damage and shut the footage drive down, so the car has no USB drive. Reboot the Pi:
+          the drive is checked as it mounts, and if it doesn't come back, Repair Storage is offered here.
+        </p>
+      )}
+
+      {health?.monitor && health.monitor.state === "warning" && phase === "idle" && (
+        <p className="text-[11px] text-amber-300/90">
+          The footage drive reported errors{health.monitor.reason ? `: ${health.monitor.reason}` : ""}.
+          It's still in use, but it may be failing.
+          {health.monitor.first_line && (
+            <span className="mt-1 block font-mono text-[10px] text-slate-400">{health.monitor.first_line}</span>
+          )}
+        </p>
+      )}
+
+      {health?.state === "healthy" && phase === "idle" && health.monitor?.state !== "warning" && (
         <p className="flex items-center gap-1.5 text-[11px] text-emerald-300/90">
           <CheckCircleIcon className="h-3.5 w-3.5" />
           Storage is mounted and healthy — no repair needed.
diff --git a/web/src/hooks/useStorageHealth.ts b/web/src/hooks/useStorageHealth.ts
new file mode 100644
index 0000000..a91658f
--- /dev/null
+++ b/web/src/hooks/useStorageHealth.ts
@@ -0,0 +1,41 @@
+import { useCallback, useEffect, useState } from "react"
+
+/** The footage-drive health monitor (GET /api/storage/health → `monitor`). */
+export interface StorageMonitor {
+  state: "ok" | "warning" | "failed"
+  since_unix: number | null
+  device: string | null
+  reason: string | null
+  first_line: string | null
+  last_line: string | null
+  events: number
+}
+
+/**
+ * Polls the footage-drive monitor once a minute for the dashboard banner.
+ * Older servers have no `monitor` field: the hook then reports nothing.
+ */
+export function useStorageHealth(): { monitor: StorageMonitor | null; dismiss: () => void } {
+  const [monitor, setMonitor] = useState<StorageMonitor | null>(null)
+
+  const refresh = useCallback(() => {
+    fetch("/api/storage/health")
+      .then((r) => (r.ok ? r.json() : null))
+      .then((d) => setMonitor((d?.monitor as StorageMonitor | undefined) ?? null))
+      .catch(() => {})
+  }, [])
+
+  useEffect(() => {
+    refresh()
+    const id = window.setInterval(refresh, 60_000)
+    return () => window.clearInterval(id)
+  }, [refresh])
+
+  const dismiss = useCallback(() => {
+    fetch("/api/storage/health/dismiss", { method: "POST" })
+      .then(() => refresh())
+      .catch(() => {})
+  }, [refresh])
+
+  return { monitor, dismiss }
+}
diff --git a/web/src/pages/Dashboard.tsx b/web/src/pages/Dashboard.tsx
index 0f51cf5..5c01d18 100644
--- a/web/src/pages/Dashboard.tsx
+++ b/web/src/pages/Dashboard.tsx
@@ -24,6 +24,7 @@ import { useKeepAwake } from "@/hooks/useKeepAwake"
 import { useAwayMode } from "@/hooks/useAwayMode"
 import { useUpdateAvailable } from "@/hooks/useUpdateAvailable"
 import { useWifiFirmware } from "@/hooks/useWifiFirmware"
+import { useStorageHealth } from "@/hooks/useStorageHealth"
 import { WifiFirmwareModal } from "@/components/dashboard/WifiFirmwareModal"
 import { fetchCurrentCharge } from "@/api/charging"
 import type { CurrentCharge } from "@/types/charging"
@@ -151,6 +152,7 @@ export default function Dashboard() {
 
   const updateInfo = useUpdateAvailable()
   const wifiFirmware = useWifiFirmware()
+  const storageHealth = useStorageHealth()
   const [wifiFwOpen, setWifiFwOpen] = useState(false)
   const { status: awayStatus } = useAwayMode()
   const { mode: keepAwakeMode } = useKeepAwake()
@@ -437,6 +439,30 @@ export default function Dashboard() {
       sub: rtcWarning,
     })
   }
+  if (storageHealth.monitor && storageHealth.monitor.state !== "ok") {
+    // The footage drive is failing or has shut down: the car may have no USB
+    // drive. Shown until it's dismissed or the Pi restarts healthy.
+    const failed = storageHealth.monitor.state === "failed"
+    banners.push({
+      id: "storage-health",
+      kind: failed ? "error" : "warn",
+      icon: <HardDriveIcon className="h-4 w-4" />,
+      title: failed ? "Footage drive failed: the car has no USB drive" : "Footage drive reported errors",
+      sub: failed
+        ? `${storageHealth.monitor.reason ?? "XFS shut the drive down"}. Reboot the Pi; if the drive doesn't come back, use Repair Storage.`
+        : `${storageHealth.monitor.reason ?? "Errors on the footage drive"}. It's still recording, but the drive may be failing.`,
+      action: (
+        <div className="flex shrink-0 gap-2">
+          <Link to="/settings?tab=System" className="action-chip action-chip--accent">
+            Details <ChevronRightIcon className="h-3.5 w-3.5" />
+          </Link>
+          <button onClick={storageHealth.dismiss} className="action-chip">
+            Dismiss
+          </button>
+        </div>
+      ),
+    })
+  }
   if (wifiFirmware.installing) {
     // Progress has to be reachable even if the modal was closed, otherwise a
     // user who dismissed it assumes the update finished.
```
