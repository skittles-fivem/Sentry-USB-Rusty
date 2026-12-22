//! Archive verification status for the Snapshots page, and its settings.
//!
//! archiveloop checks every clip it archives by SHA-256 (the Pi's snapshot
//! copy against the archive server's copy) and records the result in
//! `/mutable/archive_verified.tsv`, one line per check:
//!
//! ```text
//! <archive relpath>\t<size>\t<sha256>\t<unix>\t<status>\t<times verified>\t<Pi source>
//! ```
//!
//! `status` is `ok`, `ok_quick` (SMB/NFS quick check: size, moov index and
//! video slices match; counts as verified), `ok_basic` / `converted_basic`
//! (ARCHIVE_VERIFY_MODE=basic: size and frames match, the latter on Sentry
//! Manager's re-encode; both count as verified), `converted`, `converted_unconfirmed`, `mismatch`,
//! `missing` or `nosource`. `converted`: Sentry Manager re-encoded the server
//! copy in place (H.265/AV1) and the original is confirmed by Manager's
//! checksum record or an earlier match; it counts as verified.
//! `converted_unconfirmed`: re-encoded before anything confirmed the
//! original; kept on the server but never counted as verified; `times verified`
//! counts consecutive `ok` checks of the same bytes. Clips waiting to be
//! checked are listed in `/mutable/archive_verify_pending`.
//!
//! This module matches those results against each snapshot's TOC
//! (`snap.bin.toc`, `"<size> <path>"` per file) so the Snapshots page can tag
//! a snapshot "Verified on archive". The matching rules are the same ones
//! archiveloop's `snapshot_verified_twice` uses before auto-deleting, so the
//! page shows exactly what auto-delete will decide.
//!
//!   * `GET  /api/archive-verify/settings` — the two toggles + context
//!   * `POST /api/archive-verify/settings` — `{"verify"?: bool, "auto_delete"?: bool}`
//!   * `POST /api/archive-verify/now` — "Verify now": only check, without
//!     archiving; run the second check at once (no waiting out ARCHIVE_VERIFY_RECHECK_SECONDS) and release the
//!     snapshots it fully verifies

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::router::AppState;

pub const LEDGER: &str = "/mutable/archive_verified.tsv";
pub const QUEUE: &str = "/mutable/archive_verify_pending";
/// One-shot request read by archiveloop's verify_archived_clips.
pub const VERIFY_NOW_FLAG: &str = "/mutable/archive_verify_now";
/// Relpaths archiveloop has moved to the archive (one per line). A clip on
/// this list with no ledger line was sent before verification existed (or
/// while it was off) and is queued for its first check at the next cycle.
pub const ARCHIVED: &str = "/mutable/sentry_files_archived";
/// archiveloop's default and maximum for ARCHIVE_VERIFY_PARALLEL.
const DEFAULT_PARALLEL: u32 = 32;
const MAX_PARALLEL: u32 = 126;
/// The archive skips `.mp4` files below this size as short recordings.
const SHORT_RECORDING_BYTES: u64 = 100_000;

/// Archive-related settings, read from the ACTIVE lines of sentryusb.conf
/// only. A commented-out sample line (`#export ARCHIVE_RECENTCLIPS=true`)
/// is not a setting archiveloop sees, so it must not count here either.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ArchiveSettings {
    pub archive_system: String,
    pub verify: bool,
    pub auto_delete: bool,
    /// Count `converted_unconfirmed` clips as verified (opt-in).
    pub trust_unconfirmed: bool,
    /// ARCHIVE_VERIFY_MODE=basic: compare size and frames only (SMB/NFS).
    pub basic: bool,
    /// ARCHIVE_VERIFY_PARALLEL: clips checked at once (1-126, default 32),
    /// clamped like archiveloop's archive_verify_parallel.
    pub parallel: u32,
    pub saved: bool,
    pub sentry: bool,
    pub recent: bool,
    pub track: bool,
}

fn flag(config: &sentryusb_config::SetupConfig, key: &str, default: bool) -> bool {
    match config.get(key).map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if matches!(v.as_str(), "true" | "yes" | "1" | "on") => true,
        Some(v) if matches!(v.as_str(), "false" | "no" | "0" | "off") => false,
        _ => default,
    }
}

impl ArchiveSettings {
    /// Defaults match archiveloop's `${VAR:-default}` expansions.
    pub fn from_config(active: &sentryusb_config::SetupConfig) -> Self {
        Self {
            archive_system: active
                .get("ARCHIVE_SYSTEM")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "none".to_string()),
            verify: flag(active, "ARCHIVE_VERIFY", true),
            auto_delete: flag(active, "ARCHIVE_AUTO_DELETE_VERIFIED", false),
            trust_unconfirmed: flag(active, "ARCHIVE_TRUST_UNCONFIRMED_CONVERSIONS", false),
            basic: active
                .get("ARCHIVE_VERIFY_MODE")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("basic")),
            parallel: active
                .get("ARCHIVE_VERIFY_PARALLEL")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map_or(DEFAULT_PARALLEL, |n| n.clamp(1, MAX_PARALLEL as u64) as u32),
            saved: flag(active, "ARCHIVE_SAVEDCLIPS", true),
            sentry: flag(active, "ARCHIVE_SENTRYCLIPS", true),
            recent: flag(active, "ARCHIVE_RECENTCLIPS", false),
            track: flag(active, "ARCHIVE_TRACKMODECLIPS", true),
        }
    }

    pub fn read() -> Option<Self> {
        Self::read_at(sentryusb_config::find_config_path())
    }

    fn read_at(path: &str) -> Option<Self> {
        sentryusb_config::parse_file(path)
            .ok()
            .map(|(active, _)| Self::from_config(&active))
    }

    /// Verification only runs with a real archive destination.
    pub fn verifying(&self) -> bool {
        self.verify && self.archive_system != "none"
    }

    fn archives(&self, category: &str) -> bool {
        match category {
            "SavedClips" => self.saved,
            "SentryClips" => self.sentry,
            "RecentClips" => self.recent,
            "TeslaTrackMode" => self.track,
            _ => false,
        }
    }
}

/// One snapshot's footage, as seen by the archive server.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Coverage {
    /// `verified` — every clip verified on the archive server;
    /// `pending` — sent, checksum check still queued;
    /// `partial` — some clips verified, others not yet archived;
    /// `failed` — a clip's server copy didn't match or was missing (it is
    ///   being re-sent); `unverified` — nothing verified yet;
    /// `nothing` — no clips in this snapshot.
    pub state: &'static str,
    /// Clips (`.mp4` of at least 100000 bytes) in the snapshot.
    pub clips: usize,
    /// Clips whose server copy matched by SHA-256 at least once.
    pub verified: usize,
    /// Clips verified at least twice (what auto-delete requires).
    pub verified_twice: usize,
    /// Of `verified`, clips Sentry Manager re-encoded in place on the server
    /// (H.265/AV1), with the original confirmed by checksum.
    pub converted: usize,
    /// Of `verified`, clips matched by the SMB/NFS quick check (size, moov
    /// index and video slices) rather than a full SHA-256 comparison.
    pub quick: usize,
    /// Of `verified`, clips matched by the basic check (size, codec, frame
    /// count, duration and frame sizes), including Manager's re-encodes
    /// whose frame count and duration match.
    pub basic: usize,
    /// Clips Sentry Manager re-encoded before the Pi or Manager's checksum
    /// record could confirm the original. Not verified; they keep the
    /// snapshot from being auto-deleted.
    pub unconfirmed: usize,
    /// Clips sent and waiting for their checksum check.
    pub pending: usize,
    /// Clips whose latest check failed (mismatch or missing).
    pub failed: usize,
    /// Clips in folders this device doesn't archive (never verifiable).
    pub not_archived: usize,
    /// True when auto-delete would release this snapshot (it never releases
    /// the newest one; the caller clears this flag for it).
    pub ready_to_delete: bool,
    /// When the most recent check of one of these clips ran.
    pub last_checked_unix: Option<i64>,
}

#[derive(Clone, Debug)]
struct LedgerEntry {
    size: u64,
    status: String,
    times: u32,
    unix: i64,
}

/// Map an archive relpath or a TOC path to the key both share.
/// TOC paths are CAM-filesystem paths (`TeslaCam/RecentClips/<file>`); the
/// archive groups RecentClips by day (`RecentClips/<date>/<file>`).
pub fn clip_key(path: &str) -> String {
    let p = path.strip_prefix("TeslaCam/").unwrap_or(path);
    if let Some(rest) = p.strip_prefix("RecentClips/") {
        let name = rest.rsplit('/').next().unwrap_or(rest);
        return format!("RecentClips/{name}");
    }
    p.to_string()
}

/// Latest ledger entry per clip key.
fn parse_ledger(text: &str) -> HashMap<String, LedgerEntry> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 6 {
            continue;
        }
        map.insert(
            clip_key(f[0]),
            LedgerEntry {
                size: f[1].parse().unwrap_or(0),
                status: f[4].to_string(),
                times: f[5].parse().unwrap_or(0),
                unix: f[3].parse().unwrap_or(0),
            },
        );
    }
    map
}

/// Clip keys from the queue (`relpath\t…` lines) or the archived list
/// (bare relpath lines): the key is the text before the first tab.
fn parse_queue(text: &str) -> HashSet<String> {
    text.lines()
        .filter_map(|l| l.split('\t').next())
        .filter(|r| !r.is_empty())
        .map(clip_key)
        .collect()
}

/// Coverage of one snapshot from its TOC text.
fn coverage(
    toc: &str,
    ledger: &HashMap<String, LedgerEntry>,
    queue: &HashSet<String>,
    archived: &HashSet<String>,
    settings: &ArchiveSettings,
) -> Coverage {
    let mut c = Coverage {
        state: "nothing",
        clips: 0,
        verified: 0,
        verified_twice: 0,
        converted: 0,
        quick: 0,
        basic: 0,
        unconfirmed: 0,
        pending: 0,
        failed: 0,
        not_archived: 0,
        ready_to_delete: false,
        last_checked_unix: None,
    };
    for line in toc.lines() {
        let Some((size, path)) = line.split_once(' ') else { continue };
        let Ok(size) = size.parse::<u64>() else { continue };
        if !path.to_ascii_lowercase().ends_with(".mp4") || size < SHORT_RECORDING_BYTES {
            continue;
        }
        let p = path.strip_prefix("TeslaCam/").unwrap_or(path);
        let category = p.split('/').next().unwrap_or("");
        c.clips += 1;
        if !settings.archives(category) {
            c.not_archived += 1;
            continue;
        }
        let key = clip_key(path);
        match ledger.get(&key) {
            // The server copy must be at least as large as this snapshot's:
            // an older snapshot can hold a clip the car was still writing.
            Some(e)
                if matches!(e.status.as_str(), "ok" | "ok_quick" | "converted" | "ok_basic" | "converted_basic")
                    && e.size >= size =>
            {
                c.verified += 1;
                if e.status == "ok_quick" {
                    c.quick += 1;
                }
                if e.status == "ok_basic" || e.status == "converted_basic" {
                    c.basic += 1;
                }
                if e.status == "converted" {
                    c.converted += 1;
                }
                if e.times >= 2 {
                    c.verified_twice += 1;
                }
                c.last_checked_unix = c.last_checked_unix.max(Some(e.unix));
            }
            // Opt-in: trusted like a confirmed conversion. There is no
            // original to check again, so it also counts as checked twice.
            Some(e) if e.status == "converted_unconfirmed" && settings.trust_unconfirmed && e.size >= size => {
                c.verified += 1;
                c.verified_twice += 1;
                c.converted += 1;
                c.last_checked_unix = c.last_checked_unix.max(Some(e.unix));
            }
            Some(e) if e.status == "converted_unconfirmed" => {
                c.unconfirmed += 1;
                c.last_checked_unix = c.last_checked_unix.max(Some(e.unix));
            }
            Some(e) if (e.status == "mismatch" || e.status == "missing") && !queue.contains(&key) => {
                c.failed += 1;
                c.last_checked_unix = c.last_checked_unix.max(Some(e.unix));
            }
            _ if queue.contains(&key) => c.pending += 1,
            // Sent before verification existed; its first check is queued
            // at the next archive cycle.
            None if archived.contains(&key) => c.pending += 1,
            _ => {}
        }
    }
    c.state = if c.clips == 0 {
        "nothing"
    } else if c.failed > 0 {
        "failed"
    } else if c.verified == c.clips {
        "verified"
    } else if c.verified + c.pending == c.clips {
        "pending"
    } else if c.verified > 0 || c.pending > 0 {
        "partial"
    } else {
        "unverified"
    };
    c.ready_to_delete = settings.auto_delete && c.clips > 0 && c.verified_twice == c.clips;
    c
}

/// What the computed coverage depends on: file identities plus settings.
type CacheKey = (Vec<(PathBuf, Option<(SystemTime, u64)>)>, ArchiveSettings);

fn identity(path: &Path) -> Option<(SystemTime, u64)> {
    std::fs::metadata(path).ok().and_then(|m| Some((m.modified().ok()?, m.len())))
}

/// The last computed coverage and what it was computed from.
type CoverageCache = Mutex<Option<(CacheKey, HashMap<String, Coverage>)>>;

fn cache() -> &'static CoverageCache {
    static CACHE: OnceLock<CoverageCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Coverage for each snapshot id under `snapshots_dir`, or `None` when
/// verification isn't running on this device. Blocking; call from
/// `spawn_blocking`. Cached until a TOC, the ledger, the queue or the
/// settings change.
pub fn coverage_for(snapshots_dir: &Path, ids: &[String]) -> Option<HashMap<String, Coverage>> {
    let settings = ArchiveSettings::read()?;
    coverage_with(snapshots_dir, Path::new(LEDGER), Path::new(QUEUE), Path::new(ARCHIVED), ids, settings)
}

/// The TOC of snapshot `id`; `usb/snap-NNNNNN` is on the removable USB drive.
fn toc_path(snapshots_dir: &Path, id: &str) -> PathBuf {
    use sentryusb_config::stores::{self, Store};
    match id.strip_prefix(stores::log_prefix(Store::Usb)) {
        Some(name) => Path::new(stores::snapshots_dir(Store::Usb)).join(name),
        None => snapshots_dir.join(id),
    }
    .join("snap.bin.toc")
}

fn coverage_with(
    snapshots_dir: &Path,
    ledger_path: &Path,
    queue_path: &Path,
    archived_path: &Path,
    ids: &[String],
    settings: ArchiveSettings,
) -> Option<HashMap<String, Coverage>> {
    if !settings.verifying() {
        return None;
    }
    let mut files: Vec<PathBuf> = ids.iter().map(|id| toc_path(snapshots_dir, id)).collect();
    files.push(ledger_path.to_path_buf());
    files.push(queue_path.to_path_buf());
    files.push(archived_path.to_path_buf());
    let key: CacheKey = (files.iter().map(|p| (p.clone(), identity(p))).collect(), settings.clone());
    if let Ok(guard) = cache().lock() {
        if let Some((k, v)) = guard.as_ref() {
            if *k == key {
                return Some(v.clone());
            }
        }
    }

    let ledger = parse_ledger(&std::fs::read_to_string(ledger_path).unwrap_or_default());
    let queue = parse_queue(&std::fs::read_to_string(queue_path).unwrap_or_default());
    let archived = parse_queue(&std::fs::read_to_string(archived_path).unwrap_or_default());
    let mut out = HashMap::new();
    for id in ids {
        // No TOC: the snapshot isn't complete (or is being made); say nothing.
        if let Ok(toc) = std::fs::read_to_string(toc_path(snapshots_dir, id)) {
            out.insert(id.clone(), coverage(&toc, &ledger, &queue, &archived, &settings));
        }
    }
    if let Ok(mut guard) = cache().lock() {
        *guard = Some((key, out.clone()));
    }
    Some(out)
}

#[derive(Serialize)]
struct SettingsBody {
    verify: bool,
    auto_delete: bool,
    trust_unconfirmed: bool,
    /// "basic" (size and frames) or "full" (SHA-256 where the server or
    /// Sentry Manager's record has it, else the SMB/NFS quick check).
    mode: &'static str,
    /// Clips checked at once (1-126).
    parallel: u32,
    archive_system: String,
    /// False when RecentClips aren't archived: snapshots holding them can
    /// never be fully verified, so auto-delete keeps them.
    recent_clips_archived: bool,
}

fn settings_body(s: &ArchiveSettings) -> SettingsBody {
    SettingsBody {
        verify: s.verify,
        auto_delete: s.auto_delete,
        trust_unconfirmed: s.trust_unconfirmed,
        mode: if s.basic { "basic" } else { "full" },
        parallel: s.parallel,
        archive_system: s.archive_system.clone(),
        recent_clips_archived: s.recent,
    }
}

/// GET /api/archive-verify/settings
pub async fn get_settings(State(_s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    match tokio::task::spawn_blocking(ArchiveSettings::read).await {
        Ok(Some(s)) => (StatusCode::OK, Json(serde_json::json!(settings_body(&s)))),
        _ => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not read the configuration"),
    }
}

/// What "Verify now" does, given the settings and whether a cycle runs.
#[derive(Debug, PartialEq, Eq)]
enum VerifyNow {
    Refuse(&'static str),
    Start,
    AfterCurrentCycle,
}

fn verify_now_plan(s: &ArchiveSettings, cycle_active: bool, travel_mode: bool) -> VerifyNow {
    if s.archive_system.is_empty() || s.archive_system == "none" {
        return VerifyNow::Refuse("No archive server is set up");
    }
    if !s.verify {
        return VerifyNow::Refuse("Turn on archive verification first");
    }
    if !s.auto_delete {
        return VerifyNow::Refuse("Turn on \"Delete snapshots once verified twice\" first");
    }
    if travel_mode {
        return VerifyNow::Refuse("Turn off Travel Mode first. Checking reads clips back over the mobile link");
    }
    if cycle_active { VerifyNow::AfterCurrentCycle } else { VerifyNow::Start }
}

/// POST /api/archive-verify/now — check clips verified once a second time
/// straight away, then release the snapshots that are fully verified twice.
/// Leaves a one-shot flag that archiveloop's wait at home picks up within a
/// second or so. It never starts an archive. While a cycle runs, or the server
/// is out of reach, the flag waits: only the check at home uses it up, so the
/// flag being gone is what says that checking started.
pub async fn verify_now(State(_s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    let Ok(Some(settings)) = tokio::task::spawn_blocking(ArchiveSettings::read).await else {
        return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not read the configuration");
    };
    let active = sentryusb_drives::archive_control::ArchiveControl::default().active_cycle().is_some();
    let travel_mode = tokio::task::spawn_blocking(crate::travel_mode::is_enabled).await.unwrap_or(false);
    let plan = verify_now_plan(&settings, active, travel_mode);
    if let VerifyNow::Refuse(why) = plan {
        return crate::json_error(StatusCode::BAD_REQUEST, why);
    }
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Err(e) = std::fs::write(VERIFY_NOW_FLAG, format!("{now}\n")) {
        return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not save the request: {e}"));
    }
    let mut started = false;
    if plan == VerifyNow::Start {
        for _ in 0..12 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            started = !Path::new(VERIFY_NOW_FLAG).exists();
            if started {
                break;
            }
        }
    }
    (StatusCode::OK, Json(serde_json::json!({
        "success": true,
        "started": started,
        "message": if started {
            "Verifying now, without archiving. Snapshots verified twice are removed from the Pi when it finishes."
        } else if plan == VerifyNow::AfterCurrentCycle {
            "An archive or check is running. Verifying starts when it finishes."
        } else if sentryusb_drives::archive_control::ArchiveControl::default().active_cycle().is_some() {
            "Connecting to the archive server. Verifying starts when that works."
        } else {
            "Saved. Verifying starts when the car is home and the Pi can reach the archive server."
        },
    })))
}

#[derive(Deserialize)]
pub struct SettingsUpdate {
    #[serde(default)]
    verify: Option<bool>,
    #[serde(default)]
    auto_delete: Option<bool>,
    #[serde(default)]
    trust_unconfirmed: Option<bool>,
    /// "basic" or "full".
    #[serde(default)]
    mode: Option<String>,
    /// Clips checked at once, 1-126.
    #[serde(default)]
    parallel: Option<u32>,
}

/// POST /api/archive-verify/settings —
/// `{"verify"?: bool, "auto_delete"?: bool, "trust_unconfirmed"?: bool, "mode"?: "basic" | "full", "parallel"?: 1-126}`.
///
/// Writes `ARCHIVE_VERIFY` / `ARCHIVE_AUTO_DELETE_VERIFIED` to sentryusb.conf.
/// archiveloop reads both fresh each cycle, so no restart is needed.
/// Turning verification off also turns auto-delete off: auto-delete must
/// never act on results that are no longer being kept up to date.
pub async fn set_settings(
    State(_s): State<AppState>,
    Json(body): Json<SettingsUpdate>,
) -> (StatusCode, Json<serde_json::Value>) {
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<ArchiveSettings> {
        let path = sentryusb_config::find_config_path();
        let (mut active, _) = sentryusb_config::parse_file(path)?;
        if let Some(v) = body.verify {
            active.insert("ARCHIVE_VERIFY".into(), v.to_string());
            if !v {
                active.insert("ARCHIVE_AUTO_DELETE_VERIFIED".into(), "false".into());
            }
        }
        // ARCHIVE_VERIFY_MODE: "basic", or unset (SHA-256 where the server
        // or Sentry Manager's record gives one, else the SMB/NFS quick
        // check). The old "full" value (read every clip back whole) is gone:
        // Sentry Manager checks the clips it receives itself. archiveloop
        // treats a leftover "full" as unset, and choosing a mode clears it.
        if let Some(mode) = body.mode.as_deref() {
            match mode {
                "basic" => {
                    active.insert("ARCHIVE_VERIFY_MODE".into(), "basic".into());
                }
                "full" => {
                    active.remove("ARCHIVE_VERIFY_MODE");
                }
                other => anyhow::bail!("Unknown verification mode {other:?}"),
            }
        }
        if let Some(n) = body.parallel {
            anyhow::ensure!((1..=MAX_PARALLEL).contains(&n), "Clips checked at once must be 1 to {MAX_PARALLEL}");
            active.insert("ARCHIVE_VERIFY_PARALLEL".into(), n.to_string());
        }
        if let Some(v) = body.trust_unconfirmed {
            active.insert("ARCHIVE_TRUST_UNCONFIRMED_CONVERSIONS".into(), v.to_string());
        }
        if let Some(v) = body.auto_delete {
            let verify_on = flag(&active, "ARCHIVE_VERIFY", true);
            anyhow::ensure!(!v || verify_on, "Turn on archive verification before auto-delete");
            active.insert("ARCHIVE_AUTO_DELETE_VERIFIED".into(), v.to_string());
        }
        {
            // The config is on the read-only root: writable only for the write.
            let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
            sentryusb_config::write_file(path, &active)?;
        }
        ArchiveSettings::read_at(path).ok_or_else(|| anyhow::anyhow!("config unreadable after write"))
    })
    .await;
    match result {
        Ok(Ok(s)) => (StatusCode::OK, Json(serde_json::json!(settings_body(&s)))),
        Ok(Err(e)) => crate::json_error(StatusCode::BAD_REQUEST, &format!("{e}")),
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("config task failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(recent: bool, auto_delete: bool) -> ArchiveSettings {
        ArchiveSettings {
            archive_system: "cifs".into(),
            verify: true,
            auto_delete,
            trust_unconfirmed: false,
            basic: false,
            parallel: 32,
            saved: true,
            sentry: true,
            recent,
            track: true,
        }
    }

    fn ledger(lines: &[&str]) -> HashMap<String, LedgerEntry> {
        parse_ledger(&lines.join("\n"))
    }

    const TOC: &str = "150000 TeslaCam/RecentClips/2026-11-07_10-00-00-front.mp4\n\
                       150000 TeslaCam/SentryClips/ev/2026-11-07_10-00-00-back.mp4\n\
                       500 TeslaCam/RecentClips/2026-11-07_10-05-00-front.mp4\n\
                       900 TeslaCam/SentryClips/ev/event.json\n";

    #[test]
    fn keys_match_between_archive_and_toc_paths() {
        assert_eq!(
            clip_key("RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4"),
            clip_key("TeslaCam/RecentClips/2026-11-07_10-00-00-front.mp4")
        );
        assert_eq!(clip_key("TeslaCam/SentryClips/ev/a.mp4"), "SentryClips/ev/a.mp4");
        assert_eq!(clip_key("TeslaTrackMode/a.mp4"), "TeslaTrackMode/a.mp4");
    }

    #[test]
    fn all_clips_verified_twice_is_verified_and_ready() {
        let l = ledger(&[
            "RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\t150000\th\t10\tok\t2\tx",
            "SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t2\tx",
        ]);
        let c = coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &settings(true, true));
        assert_eq!(c.state, "verified");
        assert_eq!((c.clips, c.verified, c.verified_twice), (2, 2, 2), "short clip and json ignored");
        assert!(c.ready_to_delete);
        assert_eq!(c.last_checked_unix, Some(20));
        // Same data with auto-delete off: verified, never "ready".
        assert!(!coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &settings(true, false)).ready_to_delete);
    }

    #[test]
    fn verify_now_needs_verify_and_auto_delete() {
        let mut s = settings(false, true);
        s.archive_system = "cifs".into();
        assert_eq!(verify_now_plan(&s, false, false), VerifyNow::Start);
        assert_eq!(verify_now_plan(&s, true, false), VerifyNow::AfterCurrentCycle);
        assert!(matches!(verify_now_plan(&s, false, true), VerifyNow::Refuse(why) if why.contains("Travel Mode")));
        s.auto_delete = false;
        assert!(matches!(verify_now_plan(&s, false, false), VerifyNow::Refuse(_)));
        s.auto_delete = true;
        s.verify = false;
        assert!(matches!(verify_now_plan(&s, false, false), VerifyNow::Refuse(_)));
        s.verify = true;
        s.archive_system = "none".into();
        assert!(matches!(verify_now_plan(&s, false, false), VerifyNow::Refuse(_)));
    }

    #[test]
    fn verified_once_is_not_ready_to_delete() {
        let l = ledger(&[
            "RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\t150000\th\t10\tok\t1\tx",
            "SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t2\tx",
        ]);
        let c = coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &settings(true, true));
        assert_eq!(c.state, "verified");
        assert!(!c.ready_to_delete);
    }

    #[test]
    fn unarchived_folder_blocks_verified_and_auto_delete() {
        let l = ledger(&["SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t2\tx"]);
        let c = coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &settings(false, true));
        assert_eq!(c.state, "partial");
        assert_eq!(c.not_archived, 1);
        assert!(!c.ready_to_delete);
    }

    #[test]
    fn failed_pending_and_short_copies() {
        let failed = ledger(&["SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tmismatch\t0\tx"]);
        assert_eq!(coverage(TOC, &failed, &HashSet::new(), &HashSet::new(), &settings(true, false)).state, "failed");

        // Re-queued after the failure: being re-sent, not failed.
        let queue = parse_queue("RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\tsrc\n\
                                 SentryClips/ev/2026-11-07_10-00-00-back.mp4\tsrc\n");
        assert_eq!(coverage(TOC, &failed, &queue, &HashSet::new(), &settings(true, false)).state, "pending");

        // A server copy smaller than this snapshot's doesn't cover it.
        let small = ledger(&[
            "RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\t100\th\t10\tok\t2\tx",
            "SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t2\tx",
        ]);
        let c = coverage(TOC, &small, &HashSet::new(), &HashSet::new(), &settings(true, true));
        assert_eq!((c.state, c.verified), ("partial", 1));
        assert!(!c.ready_to_delete);

        assert_eq!(coverage("", &small, &HashSet::new(), &HashSet::new(), &settings(true, true)).state, "nothing");
        assert_eq!(coverage(TOC, &HashMap::new(), &HashSet::new(), &HashSet::new(), &settings(true, true)).state, "unverified");
    }

    #[test]
    fn clips_archived_before_verification_show_as_pending() {
        // Both clips sent before verification existed: on the archived
        // list, no ledger line yet. They're "sent, check queued", never
        // "not archived".
        let archived = parse_queue("RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\n\
                                    SentryClips/ev/2026-11-07_10-00-00-back.mp4\n");
        let c = coverage(TOC, &HashMap::new(), &HashSet::new(), &archived, &settings(true, true));
        assert_eq!((c.state, c.pending, c.verified), ("pending", 2, 0));
        assert!(!c.ready_to_delete);
        // Once checked, the ledger decides, not the archived list.
        let l = ledger(&["SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tmismatch\t0\tx"]);
        assert_eq!(coverage(TOC, &l, &HashSet::new(), &archived, &settings(true, true)).state, "failed");
    }

    #[test]
    fn clips_re_encoded_by_sentry_manager_count_as_verified() {
        let l = ledger(&[
            "RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\t150000\th\t10\tconverted\t2\tx",
            "SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t2\tx",
        ]);
        let c = coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &settings(true, true));
        assert_eq!((c.state, c.verified, c.converted, c.verified_twice), ("verified", 2, 1, 2));
        assert!(c.ready_to_delete);
    }

    #[test]
    fn clips_re_encoded_before_any_check_are_not_verified() {
        let l = ledger(&[
            "RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\t150000\th\t10\tconverted_unconfirmed\t0\tx",
            "SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t2\tx",
        ]);
        let c = coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &settings(true, true));
        assert_eq!((c.state, c.verified, c.unconfirmed), ("partial", 1, 1));
        assert!(!c.ready_to_delete);
    }

    #[test]
    fn trusting_earlier_conversions_counts_them_as_verified() {
        let l = ledger(&[
            "RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\t150000\th\t10\tconverted_unconfirmed\t0\tx",
            "SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t2\tx",
        ]);
        let off = coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &settings(true, true));
        assert_eq!((off.state, off.unconfirmed), ("partial", 1));
        let on = ArchiveSettings { trust_unconfirmed: true, ..settings(true, true) };
        let c = coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &on);
        assert_eq!((c.state, c.verified, c.converted, c.unconfirmed), ("verified", 2, 1, 0));
        assert!(c.ready_to_delete);
    }

    #[test]
    fn basic_check_matches_count_as_verified() {
        let l = ledger(&[
            "RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\t150000\tbasic:mp4:x\t10\tok_basic\t2\tx",
            "RecentClips/2026-11-07/2026-11-07_10-01-00-front.mp4\t150000\tbasic:mp4:y\t10\tconverted_basic\t1\tx",
        ]);
        let toc = "150000 TeslaCam/RecentClips/2026-11-07_10-00-00-front.mp4\n150000 TeslaCam/RecentClips/2026-11-07_10-01-00-front.mp4\n";
        let c = coverage(toc, &l, &HashSet::new(), &HashSet::new(), &settings(true, true));
        assert_eq!((c.state, c.verified, c.basic, c.verified_twice), ("verified", 2, 2, 1));
        assert!(!c.ready_to_delete);
    }

    #[test]
    fn parallel_is_read_and_clamped_like_archiveloop() {
        let mut cfg = sentryusb_config::SetupConfig::new();
        assert_eq!(ArchiveSettings::from_config(&cfg).parallel, 32);
        for (v, want) in [("8", 8), ("0", 1), ("500", 126), ("126", 126), ("64", 64), ("x", 32), (" 16 ", 16)] {
            cfg.insert("ARCHIVE_VERIFY_PARALLEL".into(), v.into());
            assert_eq!(ArchiveSettings::from_config(&cfg).parallel, want, "value {v:?}");
        }
    }

    #[test]
    fn verify_mode_is_read_from_the_config() {
        let mut cfg = sentryusb_config::SetupConfig::new();
        cfg.insert("ARCHIVE_VERIFY_MODE".into(), "Basic".into());
        let s = ArchiveSettings::from_config(&cfg);
        assert!(s.basic);
        assert_eq!(settings_body(&s).mode, "basic");
        // A leftover "full" (the removed whole read-back) reads as the
        // default mode.
        cfg.insert("ARCHIVE_VERIFY_MODE".into(), "full".into());
        let s = ArchiveSettings::from_config(&cfg);
        assert!(!s.basic);
        assert_eq!(settings_body(&s).mode, "full");
    }

    #[test]
    fn quick_check_matches_count_as_verified() {
        let l = ledger(&[
            "RecentClips/2026-11-07/2026-11-07_10-00-00-front.mp4\t150000\th\t10\tok_quick\t2\tx",
            "SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t2\tx",
        ]);
        let c = coverage(TOC, &l, &HashSet::new(), &HashSet::new(), &settings(true, true));
        assert_eq!((c.state, c.verified, c.quick, c.verified_twice), ("verified", 2, 1, 2));
        assert!(c.ready_to_delete);
    }

    #[test]
    fn latest_ledger_line_wins() {
        let l = ledger(&[
            "SentryClips/ev/a.mp4\t150000\th\t10\tmismatch\t0\tx",
            "SentryClips/ev/a.mp4\t150000\th\t20\tok\t1\tx",
        ]);
        assert_eq!(l["SentryClips/ev/a.mp4"].status, "ok");
    }

    #[test]
    fn settings_read_active_lines_only_with_archiveloop_defaults() {
        let mut active = sentryusb_config::SetupConfig::new();
        active.insert("ARCHIVE_SYSTEM".into(), "rsync".into());
        let s = ArchiveSettings::from_config(&active);
        assert!(s.verify && !s.auto_delete && !s.recent && s.saved && s.sentry && s.track);
        assert!(s.verifying());
        active.insert("ARCHIVE_VERIFY".into(), "false".into());
        assert!(!ArchiveSettings::from_config(&active).verifying());
        let none = ArchiveSettings::from_config(&sentryusb_config::SetupConfig::new());
        assert!(!none.verifying(), "no archive system, nothing to verify");
    }

    #[test]
    fn coverage_files_are_read_and_cached() {
        let d = tempfile::tempdir().unwrap();
        let snaps = d.path().join("snapshots");
        std::fs::create_dir_all(snaps.join("snap-000001")).unwrap();
        std::fs::create_dir_all(snaps.join("snap-000002")).unwrap();
        std::fs::write(snaps.join("snap-000001/snap.bin.toc"), TOC).unwrap();
        let ledger_path = d.path().join("ledger");
        let queue_path = d.path().join("queue");
        std::fs::write(&ledger_path, "SentryClips/ev/2026-11-07_10-00-00-back.mp4\t150000\th\t20\tok\t1\tx\n").unwrap();
        let ids = vec!["snap-000001".to_string(), "snap-000002".to_string()];
        let out = coverage_with(&snaps, &ledger_path, &queue_path, &d.path().join("archived"), &ids, settings(true, false)).unwrap();
        assert_eq!(out["snap-000001"].state, "partial");
        assert!(!out.contains_key("snap-000002"), "no TOC, no claim");
        let off = ArchiveSettings { verify: false, ..settings(true, false) };
        assert!(coverage_with(&snaps, &ledger_path, &queue_path, &d.path().join("archived"), &ids, off).is_none());
    }
}
