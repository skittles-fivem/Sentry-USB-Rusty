//! Free space management for the backing filesystem.
//!
//! Monitors disk usage and releases old snapshots when space runs low.

use anyhow::Result;
use tracing::{info, warn};

/// The store this run manages (see [`crate::snapshot::set_store`]): only its
/// own snapshots are ever released, never an image, and never another
/// store's snapshots.
fn backingfiles() -> &'static str {
    sentryusb_config::stores::store_root(crate::snapshot::current_store())
}
const MUTABLE: &str = "/mutable";

/// /mutable inode-headroom target: `min(max(20000, table/20), table/4)`.
///
/// Every retained clip costs one symlink inode in /mutable/TeslaCam
/// (the snapshot farm index), and the stock partition's table (~121k at
/// mkfs.ext4 defaults) fills long before a multi-TB /backingfiles feels
/// block-space pressure. The 2026-08-19 field failure ran a full day at
/// 100% inode usage with 71% of the bytes free: every ln and state-file
/// write ENOSPC'd, so new clips were never indexed, mapped, or archived
/// while notifications (network-only) kept working. At the observed
/// ~2.9k links/day the 20k floor is about a week of recovery headroom.
///
/// The CAP is what keeps the target reachable, and it is not optional.
/// Single-disk installs give /mutable a fixed 300 MiB partition whose
/// inode table is sized from the data area (`backingfiles_sectors /
/// 20000`), so a 128 GB card has ~11.8k inodes TOTAL — less than the
/// floor. Shipped v3.20.0-v3.20.8 demanded 20k free from that table,
/// which no amount of eviction can reach, so cleanup deleted every
/// releasable snapshot and then failed on a 60-second loop forever.
/// Two users lost 23 and 45 snapshots of real footage that way.
/// Capping at a quarter of the table keeps the target satisfiable on
/// every geometry while leaving 120,960 and 472,000 byte-identical to
/// the value that fixed the original incident. Matches
/// manage_free_space.sh, archiveloop, and healthcheck.rs.
const INODE_RESERVE_FLOOR: u64 = 20_000;
const INODE_RESERVE_DIVISOR: u64 = 20;
/// Never demand more than `table / INODE_RESERVE_CAP_DIVISOR` free.
const INODE_RESERVE_CAP_DIVISOR: u64 = 4;

/// How many consecutive snapshot releases may fail to free any /mutable
/// inodes (with the block target already met) before we conclude the
/// inode pressure is not from clip symlinks and stop evicting footage.
const MAX_STALE_INODE_RELEASES: u32 = 3;

/// Written when the stall guard trips; holds the free-inode count at
/// the stall. tmpfs on purpose: /mutable itself may be inode-full and
/// the root filesystem is read-only. Shared with manage_free_space.sh.
/// Without it, a 30-second retrying caller would re-enter and delete
/// three more snapshots per attempt against pressure snapshots cannot
/// relieve.
const INODE_STALL_LATCH: &str = "/run/sentryusb_inode_stall";

fn inode_reserve(total_inodes: u64) -> u64 {
    (total_inodes / INODE_RESERVE_DIVISOR)
        .max(INODE_RESERVE_FLOOR)
        .min(total_inodes / INODE_RESERVE_CAP_DIVISOR)
}

/// Whether /mutable is mounted read-write. Inode-driven eviction is
/// only safe then: unmounted, `stat /mutable` measures the root
/// filesystem; ro-remounted (ext4 error), release_snapshot deletes the
/// snapshot but cannot remove its symlinks — permanent footage loss
/// with zero inode recovery. (A write-probe would be wrong: an
/// inode-FULL filesystem also fails writes, and that is exactly the
/// state eviction exists to fix — so check the mount option.)
fn mutable_rw_mounted() -> bool {
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        return false;
    };
    mounts.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let _dev = fields.next();
        if fields.next() != Some("/mutable") {
            return false;
        }
        let _fstype = fields.next();
        fields
            .next()
            .is_some_and(|opts| opts.split(',').any(|o| o == "rw"))
    })
}

/// Consecutive-zero-gain counter behind the stall guard — see
/// [`INODE_STALL_LATCH`]. Counts only successful releases; any release
/// that actually freed /mutable inodes (or ran under block pressure,
/// where eviction is always legitimate) resets it.
struct StallGuard {
    consecutive: u32,
}

impl StallGuard {
    fn new() -> Self {
        Self { consecutive: 0 }
    }

    /// Record one successful release; returns true when the guard trips.
    fn record(
        &mut self,
        block_target_met: bool,
        inodes_before: Option<u64>,
        inodes_after: Option<u64>,
    ) -> bool {
        if !block_target_met {
            self.consecutive = 0;
            return false;
        }
        match (inodes_before, inodes_after) {
            (Some(before), Some(after)) if after <= before => {
                self.consecutive += 1;
                self.consecutive >= MAX_STALE_INODE_RELEASES
            }
            _ => {
                self.consecutive = 0;
                false
            }
        }
    }
}

/// Both eviction targets: block free space on /backingfiles at or above
/// the reserve, and /mutable free inodes strictly above the inode
/// reserve (`None` = /mutable unreadable, e.g. dev containers — treat
/// as satisfied rather than evicting on unknown data; matches the bash
/// script skipping the check when stat fails).
fn targets_met(free: u64, reserve: u64, free_inodes: Option<u64>, ireserve: u64) -> bool {
    free >= reserve && free_inodes.is_none_or(|f| f > ireserve)
}

/// Headroom for one recording cycle and the next snapshot's COW growth.
const FIXED_RESERVE_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB

/// `total/33` is approximately 3.03%.
const RESERVE_PCT_DIVISOR: u64 = 33;

/// Free-space target in BYTES: `10 GiB + total/33`.
///
/// The terms are additive: fixed write headroom plus a capacity-scaled
/// cushion. This must match archiveloop's integer arithmetic.
pub fn default_reserve_bytes(total: u64) -> u64 {
    FIXED_RESERVE_BYTES.saturating_add(total / RESERVE_PCT_DIVISOR)
}

/// Numeric slot of a `snap-NNNNNN` name, if it has one.
fn slot_num(name: &str) -> Option<u32> {
    name.strip_prefix("snap-")
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
}

/// Return release candidates from an oldest-first list.
///
/// Protect both the newest snapshot by age (newest clip time, see
/// `list_snapshots_by_age`) and the highest slot. The latter is monotonic and
/// covers a snapshot whose age had to fall back to an unsynchronized Pi-clock
/// mtime. Normally both protections identify the same item.
fn releasable(mut in_age_order: Vec<String>) -> Vec<String> {
    if in_age_order.len() < 2 {
        return Vec::new();
    }
    // Compute the highest slot before removing the newest item.
    let highest = in_age_order
        .iter()
        .filter_map(|n| slot_num(n).map(|s| (s, n.clone())))
        .max_by_key(|(s, _)| *s)
        .map(|(_, n)| n);
    in_age_order.pop(); // newest by age
    if let Some(highest) = highest {
        in_age_order.retain(|n| *n != highest);
    }
    in_age_order
}

/// Give up on inode-driven eviction and latch the verdict.
///
/// Parity with `halt_inode_eviction` in manage_free_space.sh. Called from the
/// terminal branches when nothing can be released and the BLOCK target is
/// already met, so inode pressure is the only thing driving eviction and no
/// further attempt can help. Latching stops the caller re-entering every 30
/// seconds, and keeps the advice honest: the CAM_SIZE remedy is for block
/// pressure and cannot add inodes to an existing filesystem.
fn halt_inode_eviction(free_inodes: Option<u64>) {
    let _ = std::fs::write(INODE_STALL_LATCH, free_inodes.unwrap_or(0).to_string());
    warn!(
        "clip index (/mutable inodes) is low but no snapshot can be released to \
         relieve it; cleanup cannot add inodes to an existing filesystem. \
         Not retrying automatically."
    );
}

/// Whether the backing filesystem already meets the targets
/// [`manage_free_space`] enforces with the default reserve: the block
/// reserve, and the /mutable inode reserve while /mutable is rw-mounted.
/// A standing inode stall latch counts as not met. Optional snapshots (the
/// Clips refresh) start only when this holds, so they never push the Pi
/// into cleanup; archiveloop's freespacemanager keeps enforcing the rest.
pub fn meets_default_reserve_for(store: sentryusb_config::stores::Store) -> Result<bool> {
    let (total, free) = get_space(sentryusb_config::stores::store_root(store))?;
    let mutable_inodes = if mutable_rw_mounted() { get_inodes(MUTABLE).ok() } else { None };
    let ireserve = mutable_inodes.map_or(0, |(t, _)| inode_reserve(t));
    let stalled = std::path::Path::new(INODE_STALL_LATCH).exists();
    Ok(!stalled && targets_met(free, default_reserve_bytes(total), mutable_inodes.map(|(_, f)| f), ireserve))
}

/// Cleanup stopped early and should simply run again shortly: the oldest
/// snapshot is being read (outside emergency mode a newer one is never
/// released ahead of it), or the space of a released snapshot is still
/// coming back. `sentryusb space manage` exits 75 (EX_TEMPFAIL) for it, which
/// archiveloop treats as "retry in 30 s", not as a failure.
#[derive(Debug)]
pub struct SpaceRetry(pub String);

impl std::fmt::Display for SpaceRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SpaceRetry {}

/// Options for one cleanup pass.
#[derive(Debug, Default, Clone, Copy)]
pub struct ManageOptions {
    /// Free-space target in bytes; `None` = [`default_reserve_bytes`].
    pub reserve_bytes: Option<u64>,
    /// Emergency mode: a snapshot being read no longer holds cleanup up. The
    /// ones not in use go first; if that is not enough, the ones in use are
    /// released too (lazy unmount). archiveloop asks for it only when free
    /// space is critically low, so the car's own writes never fail for want
    /// of space.
    pub allow_busy: bool,
}

/// Release old snapshots until `free >= reserve`.
///
/// `reserve_bytes` is the caller's target (archiveloop forwards its
/// computed reserve through the `manage_free_space.sh` wrapper); `None`
/// falls back to [`default_reserve_bytes`] for the same filesystem, so
/// every entry point enforces one policy.
pub async fn manage_free_space(reserve_bytes: Option<u64>) -> Result<()> {
    manage_free_space_with(ManageOptions { reserve_bytes, allow_busy: false }, &mut |_| {}).await
}

/// [`manage_free_space`] with options, reporting each step it takes (a
/// release, a skipped snapshot in use) through `report` as one plain line.
/// `sentryusb space manage` prints these, and archiveloop writes them to
/// archiveloop.log.
pub async fn manage_free_space_with(opts: ManageOptions, report: &mut dyn FnMut(String)) -> Result<()> {
    // Serialize the entire release loop. A busy lock is a typed error
    // (`SnapshotLockBusy`): the CLI exits 75 for it, a retry, not a failure.
    let _lock = super::snapshot::lock_snapshots_dir()?;

    let (total, free) = get_space(backingfiles())?;

    let (reserve, source) = match opts.reserve_bytes {
        Some(r) => (r, "arg"),
        None => (default_reserve_bytes(total), "default"),
    };
    // Reject impossible targets before deleting anything.
    if reserve >= total {
        anyhow::bail!(
            "reserve {} bytes (source={}) >= filesystem capacity {} — refusing to release snapshots",
            reserve,
            source,
            total
        );
    }

    // /mutable inode headroom — see INODE_RESERVE_DIVISOR. Anything
    // that makes the inode data untrustworthy or eviction unsafe (not
    // rw-mounted, unreadable stats, a standing stall latch) disables
    // the inode policy only: block-space eviction must keep working.
    let mutable_inodes = if mutable_rw_mounted() { get_inodes(MUTABLE).ok() } else { None };
    let mut ireserve = mutable_inodes.map_or(0, |(t, _)| inode_reserve(t));
    let mut free_inodes = mutable_inodes.map(|(_, f)| f);

    // Defence in depth against an unreachable inode target. `inode_reserve`
    // caps at a quarter of the table so this cannot fire today, but a future
    // edit to the formula must never again be able to demand more free inodes
    // than the filesystem physically has: that is what made shipped v3.20.x
    // delete every releasable snapshot on single-disk installs and then fail
    // forever. Disable the inode policy instead of evicting toward a target
    // no amount of deletion can reach; block-space eviction is unaffected.
    if let Some((total_inodes, _)) = mutable_inodes {
        if ireserve >= total_inodes {
            warn!(
                "inode reserve {} >= /mutable inode table {} — target unreachable,                  disabling inode-driven eviction (no snapshots will be released for inodes)",
                ireserve, total_inodes
            );
            ireserve = 0;
            free_inodes = None;
        }
    }

    // Honor a previous stall verdict: resume inode-driven eviction only
    // after free inodes actually rose above the latched value.
    if let Some(latched) = read_stall_latch() {
        match free_inodes {
            Some(now) if now > latched => {
                let _ = std::fs::remove_file(INODE_STALL_LATCH);
            }
            _ => {
                if free_inodes.is_some() {
                    info!(
                        "inode-driven eviction suspended (stalled at {} free; see {})",
                        latched, INODE_STALL_LATCH
                    );
                }
                ireserve = 0;
                free_inodes = None;
            }
        }
    }

    info!(
        "Disk space: {} free / {} total bytes; reserve={} (source={}, formula=10GiB+total/33); \
         /mutable inodes free={:?} reserve={}",
        free, total, reserve, source, free_inodes, ireserve
    );

    // Byte equality satisfies the target; do not evict a snapshot at the boundary.
    if targets_met(free, reserve, free_inodes, ireserve) {
        return Ok(());
    }

    if free < reserve {
        info!("Free space below reserve ({} bytes), releasing old snapshots...", reserve);
    } else {
        info!(
            "/mutable free inodes {:?} at or below reserve {}, releasing old snapshots...",
            free_inodes, ireserve
        );
    }

    // Release by footage age (car clock), not slot number or Pi-clock mtime.
    let snapshots = super::snapshot::list_snapshots_by_age();
    if snapshots.is_empty() {
        if free >= reserve {
            halt_inode_eviction(free_inodes);
            anyhow::bail!("clip index low but no snapshots exist to release");
        }
        anyhow::bail!(
            "low space for new snapshots, but no snapshots exist — \
             use a larger storage medium or reduce CAM_SIZE"
        );
    }

    // A clock rollback can make the highest-slot snapshot appear oldest.
    let total_snaps = snapshots.len();
    let snapshots = releasable(snapshots);
    if snapshots.is_empty() {
        if free >= reserve {
            halt_inode_eviction(free_inodes);
            anyhow::bail!(
                "clip index low but the only {} snapshot(s) present are the \
                 protected newest/highest",
                total_snaps
            );
        }
        anyhow::bail!(
            "low space for new snapshots, but the only {} snapshot(s) present are the \
             protected newest/highest — use a larger storage medium or reduce CAM_SIZE",
            total_snaps
        );
    }

    let mut ops = SystemOps { inode_policy_on: ireserve > 0 };
    let targets = Targets { reserve, ireserve, allow_busy: opts.allow_busy };
    release_oldest(&mut ops, &snapshots, targets, report).await
}

/// How long to wait for XFS to hand back the blocks of a released snapshot
/// before judging whether another one must go. XFS frees an unlinked file's
/// extents in the background (inode inactivation), and a heavily reflinked
/// 1 TB image takes a while; reading free space at once would make one
/// low-space event release several hours of footage instead of one.
///
/// `SETTLE_MAX_POLLS` is the budget for a whole pass, not per release: the
/// pass holds the snapshots lock, and `make_snapshot` waits only 30 s for it.
/// When the budget runs out with the target unmet, the pass ends with
/// [`SpaceRetry`] (outside emergency mode) and the next one judges again.
const SETTLE_POLL: std::time::Duration = std::time::Duration::from_secs(1);
const SETTLE_MAX_POLLS: u32 = 20;
/// Polls in a row without a rise in free space that end the wait.
const SETTLE_STABLE_POLLS: u32 = 3;

/// What the release loop needs from the system, so tests can drive it.
trait ReleaseOps {
    /// Free bytes on /backingfiles.
    fn free_bytes(&mut self) -> Result<u64>;
    /// Free /mutable inodes; `None` when the inode policy is off or unreadable.
    fn free_inodes(&mut self) -> Option<u64>;
    /// Whether the snapshot is being read (still mounted after a plain umount).
    async fn in_use(&mut self, name: &str) -> bool;
    /// Lazily detach a snapshot that is in use (emergency mode only).
    async fn detach(&mut self, name: &str);
    /// Release a snapshot. With `idle_only`, check again right before the
    /// release and fail with [`super::snapshot::SnapshotInUse`] if it is
    /// being read, so a reader that came back since [`Self::in_use`] keeps it.
    async fn release(&mut self, name: &str, idle_only: bool) -> Result<()>;
    async fn sleep(&mut self, d: std::time::Duration);
}

struct SystemOps {
    inode_policy_on: bool,
}

impl ReleaseOps for SystemOps {
    fn free_bytes(&mut self) -> Result<u64> {
        Ok(get_space(backingfiles())?.1)
    }
    fn free_inodes(&mut self) -> Option<u64> {
        if self.inode_policy_on { get_inodes(MUTABLE).ok().map(|(_, f)| f) } else { None }
    }
    async fn in_use(&mut self, name: &str) -> bool {
        super::snapshot::snapshot_in_use(name).await
    }
    async fn detach(&mut self, name: &str) {
        super::snapshot::detach_snapshot_mounts(name).await
    }
    async fn release(&mut self, name: &str, idle_only: bool) -> Result<()> {
        if idle_only && super::snapshot::snapshot_in_use(name).await {
            return Err(super::snapshot::SnapshotInUse.into());
        }
        super::snapshot::release_snapshot_locked(name).await
    }
    async fn sleep(&mut self, d: std::time::Duration) {
        tokio::time::sleep(d).await
    }
}

#[derive(Debug, Clone, Copy)]
struct Targets {
    reserve: u64,
    ireserve: u64,
    allow_busy: bool,
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// Wait for free space to stop rising after a release (see [`SETTLE_POLL`]).
/// Returns the settled free bytes. Stops early once the block target is met,
/// and takes its polls from the pass's `budget`.
async fn settle_free_space<O: ReleaseOps>(ops: &mut O, mut free: u64, reserve: u64, budget: &mut u32) -> Result<u64> {
    let mut stable = 0;
    while *budget > 0 {
        if free >= reserve {
            break;
        }
        *budget -= 1;
        ops.sleep(SETTLE_POLL).await;
        let now = ops.free_bytes()?;
        if now > free {
            stable = 0;
        } else {
            stable += 1;
        }
        free = free.max(now);
        if stable >= SETTLE_STABLE_POLLS {
            break;
        }
    }
    Ok(free)
}

/// What became of one release attempt.
#[derive(Debug, PartialEq, Eq)]
enum Released {
    /// Released, and both targets are met.
    Met,
    /// Released (or failed and was skipped); the targets are not met yet.
    NotMet,
    /// Not released: it turned out to be in use at the last moment.
    InUse,
}

fn in_use_retry(snap: &str, report: &mut dyn FnMut(String)) -> anyhow::Error {
    let msg = format!(
        "{} is being read (archive copy, viewer or share); it is the oldest snapshot left, \
         so no newer one is released ahead of it; will retry",
        snap
    );
    info!("{}", msg);
    report(msg.clone());
    SpaceRetry(msg).into()
}

/// Release `candidates` (oldest first, protected ones already removed) until
/// both targets are met, strictly oldest first: a snapshot being read stops
/// the pass with [`SpaceRetry`] rather than releasing newer footage ahead of
/// it. In emergency mode (`allow_busy`) the ones in use are skipped instead,
/// and released afterwards, oldest first, if the others were not enough.
async fn release_oldest<O: ReleaseOps>(
    ops: &mut O,
    candidates: &[String],
    t: Targets,
    report: &mut dyn FnMut(String),
) -> Result<()> {
    let mut guard = StallGuard::new();
    let mut budget = SETTLE_MAX_POLLS;
    let mut busy: Vec<&String> = Vec::new();

    for snap in candidates {
        if ops.in_use(snap).await {
            if !t.allow_busy {
                return Err(in_use_retry(snap, report));
            }
            let msg = format!("{} is in use (being read), skipping it", snap);
            info!("{}", msg);
            report(msg);
            busy.push(snap);
            continue;
        }
        match release_one(ops, snap, t, !t.allow_busy, &mut guard, &mut budget, report).await? {
            Released::Met => return Ok(()),
            Released::InUse => return Err(in_use_retry(snap, report)),
            Released::NotMet => {}
        }
        if budget == 0 && !t.allow_busy {
            let msg = format!(
                "space from released snapshots is still coming back ({} free, target {}); will check again",
                gb(ops.free_bytes().unwrap_or(0)),
                gb(t.reserve)
            );
            info!("{}", msg);
            report(msg.clone());
            return Err(SpaceRetry(msg).into());
        }
    }
    for snap in busy {
        let msg = format!(
            "ERROR: {} is in use, releasing it anyway: free space is critically low and the car's recording comes first",
            snap
        );
        warn!("{}", msg);
        report(msg);
        ops.detach(snap).await;
        if release_one(ops, snap, t, false, &mut guard, &mut budget, report).await? == Released::Met {
            return Ok(());
        }
    }
    anyhow::bail!(
        "free space still below reserve ({} bytes) with only the newest snapshot retained",
        t.reserve
    )
}

/// Release one snapshot, wait for its space to come back, and say whether
/// both targets are now met. A failed release is reported and skipped.
async fn release_one<O: ReleaseOps>(
    ops: &mut O,
    snap: &str,
    t: Targets,
    idle_only: bool,
    guard: &mut StallGuard,
    budget: &mut u32,
    report: &mut dyn FnMut(String),
) -> Result<Released> {
    let inode_policy_on = t.ireserve > 0;
    let inodes_before = if inode_policy_on { ops.free_inodes() } else { None };
    let free_before = ops.free_bytes().unwrap_or(0);
    if let Err(e) = ops.release(snap, idle_only).await {
        if e.downcast_ref::<super::snapshot::SnapshotInUse>().is_some() {
            return Ok(Released::InUse);
        }
        let msg = format!("could not release {}: {}", snap, e);
        warn!("{}", msg);
        report(msg);
        return Ok(Released::NotMet);
    }

    let first = ops.free_bytes()?;
    let new_free = settle_free_space(ops, first, t.reserve, budget).await?;
    let new_free_inodes = if inode_policy_on { ops.free_inodes() } else { None };
    info!(
        "After releasing {}: {} bytes free (reserve {}); /mutable inodes free={:?} (reserve {})",
        snap, new_free, t.reserve, new_free_inodes, t.ireserve
    );
    report(format!(
        "Released {}: {} free now, {} gained (target {})",
        snap,
        gb(new_free),
        gb(new_free.saturating_sub(free_before)),
        gb(t.reserve)
    ));

    if targets_met(new_free, t.reserve, new_free_inodes, t.ireserve) {
        return Ok(Released::Met);
    }

    // Stall guard, mirroring manage_free_space.sh: releasing a
    // snapshot only relieves /mutable inode pressure when it still
    // owns clip symlinks there. If the block target is already met
    // and several releases in a row free no inodes, the table is
    // being eaten by something else — latch that verdict (so
    // retrying callers don't drain the snapshot store three at a
    // time) and stop.
    if inode_policy_on && guard.record(new_free >= t.reserve, inodes_before, new_free_inodes) {
        if let Some(f) = new_free_inodes {
            let _ = std::fs::write(INODE_STALL_LATCH, f.to_string());
        }
        anyhow::bail!(
            "inode pressure on /mutable ({:?} free, reserve {}) not relieved by \
             releasing snapshots — something other than clip symlinks is \
             consuming inodes",
            new_free_inodes,
            t.ireserve
        );
    }
    Ok(Released::NotMet)
}

/// Get total and free bytes for a filesystem.
fn get_space(path: &str) -> Result<(u64, u64)> {
    let output = std::process::Command::new("stat")
        .args(["--file-system", "--format=%b %S %f", path])
        .output()?;

    if !output.status.success() {
        anyhow::bail!("stat failed for {}", path);
    }

    // Malformed filesystem data is an error, not an empty filesystem.
    let s = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 3 {
        anyhow::bail!("unexpected stat output for {}: {:?}", path, s.trim());
    }
    let parse = |i: usize, what: &str| -> Result<u64> {
        parts[i]
            .parse::<u64>()
            .map_err(|e| anyhow::anyhow!("bad {} in stat output for {}: {}", what, path, e))
    };
    let blocks = parse(0, "block count")?;
    let block_size = parse(1, "block size")?;
    let free_blocks = parse(2, "free block count")?;
    if blocks == 0 || block_size == 0 {
        anyhow::bail!("stat reported zero capacity for {}", path);
    }
    Ok((
        blocks.saturating_mul(block_size),
        free_blocks.saturating_mul(block_size),
    ))
}

/// Free-inode count recorded by a previous stall, if any.
fn read_stall_latch() -> Option<u64> {
    std::fs::read_to_string(INODE_STALL_LATCH).ok()?.trim().parse().ok()
}

/// Get total and free inode counts for a filesystem.
///
/// Same fail-closed parsing as [`get_space`]: malformed stat output is
/// an error, not (0, 0) — a zero total would silently disable the
/// inode-headroom policy at the call site.
fn get_inodes(path: &str) -> Result<(u64, u64)> {
    let output = std::process::Command::new("stat")
        .args(["--file-system", "--format=%c %d", path])
        .output()?;

    if !output.status.success() {
        anyhow::bail!("stat failed for {}", path);
    }

    let s = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 2 {
        anyhow::bail!("unexpected stat output for {}: {:?}", path, s.trim());
    }
    let total = parts[0]
        .parse::<u64>()
        .map_err(|e| anyhow::anyhow!("bad inode total in stat output for {}: {}", path, e))?;
    let free = parts[1]
        .parse::<u64>()
        .map_err(|e| anyhow::anyhow!("bad free inode count in stat output for {}: {}", path, e))?;
    if total == 0 {
        anyhow::bail!("stat reported zero inode capacity for {}", path);
    }
    Ok((total, free))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    /// The 2026-08-19 field failure in numbers: the stock /mutable
    /// partition has 120,960 inodes at mkfs.ext4 defaults, and clip
    /// symlinks consumed all of them while 71% of the bytes were free.
    /// The 20k floor (≈ a week of links at ~2.9k/day) governs small
    /// tables; the /20 term takes over only on denser ones, so the
    /// reserve tracks recovery time instead of table size.
    #[test]
    fn inode_reserve_is_floored_at_a_week_of_links() {
        assert_eq!(inode_reserve(120_960), 20_000); // stock table: floor wins
        assert_eq!(inode_reserve(472_000), 23_600); // dense table: /20 wins
        assert_eq!(inode_reserve(0), 0);
    }

    /// THE v3.20.x REGRESSION. Single-disk installs size /mutable's inode
    /// table from the data area, so real cards carry far fewer inodes than
    /// the 20k floor: a 128 GB card measures 11,856 total. Shipped v3.20.0
    /// demanded 20,000 FREE from that table, which no amount of eviction can
    /// reach, so cleanup deleted every releasable snapshot and then failed on
    /// a 60-second loop forever (two users lost 23 and 45 snapshots).
    ///
    /// The invariant that matters is not any particular number: the reserve
    /// must always be strictly reachable on the table it is measured on.
    #[test]
    fn inode_reserve_is_always_reachable_on_real_geometries() {
        // Measured on affected hardware / reproduced with mkfs.ext4.
        for &total in &[11_856_u64, 19_200, 22_000, 24_000, 73_488, 120_960, 131_072, 472_000] {
            let r = inode_reserve(total);
            assert!(
                r < total,
                "reserve {} must be reachable on a {}-inode table",
                r,
                total
            );
            // Reachable is not enough: an empty filesystem must comfortably
            // satisfy it, or the device evicts from the moment it boots.
            assert!(
                r <= total / 4,
                "reserve {} exceeds a quarter of the {}-inode table",
                r,
                total
            );
        }
    }

    /// The cap must not disturb the geometries the original 2026-08-19 fix
    /// was calibrated against — a hotfix for small tables must not quietly
    /// weaken the large-table protection that motivated the feature.
    #[test]
    fn inode_reserve_unchanged_on_large_tables() {
        assert_eq!(inode_reserve(120_960), 20_000);
        assert_eq!(inode_reserve(131_072), 20_000);
        assert_eq!(inode_reserve(472_000), 23_600);
    }

    /// Small tables get a proportional, satisfiable target instead of the
    /// impossible flat floor.
    #[test]
    fn inode_reserve_scales_down_on_small_tables() {
        assert_eq!(inode_reserve(11_856), 2_964); // 128 GB single-disk card
        assert_eq!(inode_reserve(19_200), 4_800); // 300 MiB mkfs default
    }

    /// Zero-gain releases only count against the guard while the block
    /// target is met (inode-only eviction); block-pressure releases and
    /// any release that actually freed inodes reset it.
    #[test]
    fn stall_guard_trips_after_three_zero_gain_releases() {
        let mut g = StallGuard::new();
        assert!(!g.record(true, Some(100), Some(100)));
        assert!(!g.record(true, Some(100), Some(100)));
        assert!(g.record(true, Some(100), Some(100)));
    }

    #[test]
    fn stall_guard_resets_on_progress_or_block_pressure() {
        let mut g = StallGuard::new();
        assert!(!g.record(true, Some(100), Some(100)));
        assert!(!g.record(true, Some(100), Some(100)));
        // Progress: the release freed inodes.
        assert!(!g.record(true, Some(100), Some(5_000)));
        assert!(!g.record(true, Some(100), Some(100)));
        // Block pressure: eviction is legitimate regardless of inodes.
        assert!(!g.record(false, Some(100), Some(100)));
        assert!(!g.record(true, Some(100), Some(100)));
        assert!(!g.record(true, Some(100), Some(100)));
        assert!(g.record(true, Some(100), Some(100)));
    }

    /// Unreadable inode counts must not accumulate toward a trip.
    #[test]
    fn stall_guard_ignores_unreadable_inode_counts() {
        let mut g = StallGuard::new();
        for _ in 0..5 {
            assert!(!g.record(true, None, None));
            assert!(!g.record(true, Some(100), None));
        }
    }

    /// Byte target met but inode target not: eviction must continue —
    /// this is exactly the state the 2026-08-19 incident sat in for a
    /// day (block-space policy satisfied, index unusable).
    #[test]
    fn targets_not_met_when_inodes_low_despite_free_bytes() {
        assert!(!targets_met(100 * GIB, 10 * GIB, Some(5_000), 20_160));
    }

    /// Both satisfied → done. Inodes use strict `>` (bash `-gt` parity).
    #[test]
    fn targets_met_needs_inodes_strictly_above_reserve() {
        assert!(targets_met(100 * GIB, 10 * GIB, Some(20_161), 20_160));
        assert!(!targets_met(100 * GIB, 10 * GIB, Some(20_160), 20_160));
    }

    /// Unreadable /mutable (dev containers) disables the inode check
    /// rather than blocking block-space eviction — and must never make
    /// a low-bytes state look satisfied.
    #[test]
    fn targets_ignore_inodes_when_mutable_unreadable() {
        assert!(targets_met(100 * GIB, 10 * GIB, None, 0));
        assert!(!targets_met(GIB, 10 * GIB, None, 0));
    }

    /// The monotonic slot protects a new snapshot from a rolled-back clock.
    #[test]
    fn releasable_protects_highest_slot_when_clock_rolled_back() {
        let age_order = vec![
            "snap-000042".to_string(), // just created, past-dated mtime
            "snap-000010".to_string(),
            "snap-000011".to_string(),
            "snap-000012".to_string(), // newest by mtime
        ];
        let out = releasable(age_order);
        assert!(
            !out.contains(&"snap-000042".to_string()),
            "highest slot number must never be released: {:?}",
            out
        );
        assert!(
            !out.contains(&"snap-000012".to_string()),
            "newest by mtime must never be released: {:?}",
            out
        );
        assert_eq!(out, vec!["snap-000010".to_string(), "snap-000011".to_string()]);
    }

    /// A healthy clock normally makes the highest slot mtime-newest.
    #[test]
    fn releasable_normal_clock_withholds_only_the_newest() {
        let age_order = vec![
            "snap-000414".to_string(), // stale reflash leftover, truly oldest
            "snap-000010".to_string(),
            "snap-000421".to_string(), // newest by mtime AND highest slot
        ];
        assert_eq!(
            releasable(age_order),
            vec!["snap-000414".to_string(), "snap-000010".to_string()],
        );
    }

    #[test]
    fn releasable_empty_when_one_or_zero_snapshots() {
        assert!(releasable(vec![]).is_empty());
        assert!(releasable(vec!["snap-000001".to_string()]).is_empty());
    }

    /// The reserve must match archiveloop, including integer truncation.
    #[test]
    fn reserve_matches_archiveloop_formula() {
        let small = 226 * GIB;
        let large = 7448 * GIB;
        assert_eq!(default_reserve_bytes(small), 10 * GIB + small / 33);
        assert_eq!(default_reserve_bytes(large), 10 * GIB + large / 33);

        assert_eq!(default_reserve_bytes(small) / GIB, 16);
        assert_eq!(default_reserve_bytes(large) / GIB, 235);

        assert_eq!(default_reserve_bytes(0), 10 * GIB);
    }

    /// The additive reserve is stricter on small media and looser on large media.
    #[test]
    fn reserve_is_looser_than_5pct_on_large_and_stricter_on_small() {
        let five_pct = |t: u64| t / 20;
        let small = 226 * GIB;
        let large = 7448 * GIB;
        assert!(
            default_reserve_bytes(small) > five_pct(small),
            "small drives must reserve MORE than the old flat 5%",
        );
        assert!(
            default_reserve_bytes(large) < five_pct(large),
            "large drives must reserve LESS than the old flat 5% (keep more history)",
        );
    }

    /// A fake system for the release loop. Each release frees its size in
    /// `steps` (XFS hands blocks back in the background), one step per poll.
    struct FakeOps {
        free: u64,
        pending: Vec<u64>,
        sizes: std::collections::HashMap<String, Vec<u64>>,
        busy: Vec<String>,
        detached: Vec<String>,
        released: Vec<String>,
        busy_at_release: Vec<String>,
        polls: u32,
    }

    impl FakeOps {
        fn new(free: u64) -> Self {
            Self { free, pending: Vec::new(), sizes: Default::default(), busy: Vec::new(),
                detached: Vec::new(), released: Vec::new(), busy_at_release: Vec::new(), polls: 0 }
        }
        fn snap(mut self, name: &str, steps: &[u64]) -> Self {
            self.sizes.insert(name.to_string(), steps.to_vec());
            self
        }
    }

    impl ReleaseOps for FakeOps {
        fn free_bytes(&mut self) -> Result<u64> {
            Ok(self.free)
        }
        fn free_inodes(&mut self) -> Option<u64> {
            None
        }
        async fn in_use(&mut self, name: &str) -> bool {
            self.busy.iter().any(|b| b == name)
        }
        async fn detach(&mut self, name: &str) {
            self.detached.push(name.to_string());
        }
        async fn release(&mut self, name: &str, idle_only: bool) -> Result<()> {
            if idle_only && self.busy_at_release.iter().any(|b| b == name) {
                return Err(crate::snapshot::SnapshotInUse.into());
            }
            let mut steps = self.sizes.remove(name).unwrap_or_default().into_iter();
            // The first part is free at once, the rest comes back per poll.
            self.free += steps.next().unwrap_or(0);
            self.pending.extend(steps);
            self.released.push(name.to_string());
            Ok(())
        }
        async fn sleep(&mut self, _d: std::time::Duration) {
            self.polls += 1;
            if !self.pending.is_empty() {
                self.free += self.pending.remove(0);
            }
        }
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }

    fn targets(reserve: u64, allow_busy: bool) -> Targets {
        Targets { reserve, ireserve: 0, allow_busy }
    }

    /// One low-space event must not release several hours: the first
    /// release's blocks come back over a few seconds, and the loop waits
    /// for them before judging whether another snapshot must go.
    #[test]
    fn waits_for_released_space_before_releasing_another() {
        let mut ops = FakeOps::new(50 * GIB)
            .snap("snap-000001", &[2 * GIB, 10 * GIB, 10 * GIB, 20 * GIB])
            .snap("snap-000002", &[40 * GIB]);
        let mut lines = Vec::new();
        let r = run(release_oldest(&mut ops, &names(&["snap-000001", "snap-000002"]),
            targets(80 * GIB, false), &mut |l| lines.push(l)));
        assert!(r.is_ok(), "{:?}", r);
        assert_eq!(ops.released, vec!["snap-000001"]);
        assert_eq!(ops.free, 92 * GIB);
        assert!(lines.iter().any(|l| l.starts_with("Released snap-000001: 92.0 GB free now, 42.0 GB gained")), "{:?}", lines);
    }

    /// Free space that stops rising ends the wait; a release that frees
    /// nothing more (its blocks are shared with newer snapshots) moves on.
    #[test]
    fn settle_stops_when_free_space_stops_rising() {
        let mut ops = FakeOps::new(10 * GIB)
            .snap("snap-000001", &[GIB])
            .snap("snap-000002", &[30 * GIB]);
        let r = run(release_oldest(&mut ops, &names(&["snap-000001", "snap-000002"]),
            targets(30 * GIB, false), &mut |_| {}));
        assert!(r.is_ok(), "{:?}", r);
        assert_eq!(ops.released, vec!["snap-000001", "snap-000002"]);
        // Three polls without a rise after the first release, none after the second.
        assert_eq!(ops.polls, SETTLE_STABLE_POLLS);
    }

    #[test]
    fn settle_is_bounded() {
        let mut ops = FakeOps::new(GIB);
        ops.pending = vec![1; 100];
        let mut budget = SETTLE_MAX_POLLS;
        let free = run(settle_free_space(&mut ops, GIB, 100 * GIB, &mut budget)).unwrap();
        assert_eq!(ops.polls, SETTLE_MAX_POLLS);
        assert_eq!(budget, 0);
        assert_eq!(free, GIB + u64::from(SETTLE_MAX_POLLS));
    }

    /// The wait budget is per pass (the pass holds the snapshots lock, and
    /// make_snapshot waits only 30 s for it): once spent with the target
    /// still unmet, the pass ends with a retry instead of releasing more.
    #[test]
    fn settle_budget_is_per_pass_and_ends_in_a_retry() {
        let mut ops = FakeOps::new(GIB)
            .snap("snap-000001", &[GIB; 24])
            .snap("snap-000002", &[40 * GIB]);
        let mut lines = Vec::new();
        let r = run(release_oldest(&mut ops, &names(&["snap-000001", "snap-000002"]),
            targets(80 * GIB, false), &mut |l| lines.push(l)));
        let e = r.unwrap_err();
        assert!(e.downcast_ref::<SpaceRetry>().is_some(), "{:?}", e);
        assert_eq!(ops.released, vec!["snap-000001"]);
        assert_eq!(ops.polls, SETTLE_MAX_POLLS);
        assert!(lines.last().unwrap().contains("still coming back"), "{:?}", lines);
    }

    /// A snapshot being read (archive copy, viewer) is never jumped: no
    /// newer snapshot is released ahead of it, and the pass ends with a retry
    /// (exit 75, no alert) rather than a failure.
    #[test]
    fn snapshot_in_use_stops_the_pass_with_a_retry() {
        let mut ops = FakeOps::new(5 * GIB)
            .snap("snap-000001", &[40 * GIB])
            .snap("snap-000002", &[40 * GIB]);
        ops.busy = names(&["snap-000001"]);
        let mut lines = Vec::new();
        let r = run(release_oldest(&mut ops, &names(&["snap-000001", "snap-000002"]),
            targets(20 * GIB, false), &mut |l| lines.push(l)));
        let e = r.unwrap_err();
        assert!(e.downcast_ref::<SpaceRetry>().is_some(), "{:?}", e);
        assert!(ops.released.is_empty());
        assert!(ops.detached.is_empty());
        assert!(lines[0].starts_with("snap-000001 is being read"), "{:?}", lines);
    }

    /// Older snapshots not in use still go; the first one in use stops it.
    #[test]
    fn releases_up_to_the_first_snapshot_in_use() {
        let mut ops = FakeOps::new(5 * GIB)
            .snap("snap-000001", &[2 * GIB])
            .snap("snap-000002", &[40 * GIB])
            .snap("snap-000003", &[40 * GIB]);
        ops.busy = names(&["snap-000002"]);
        let r = run(release_oldest(&mut ops, &names(&["snap-000001", "snap-000002", "snap-000003"]),
            targets(20 * GIB, false), &mut |_| {}));
        assert!(r.unwrap_err().downcast_ref::<SpaceRetry>().is_some());
        assert_eq!(ops.released, vec!["snap-000001"]);
    }

    /// A reader that comes back between the check and the release keeps
    /// the snapshot (the release checks again), and nothing newer goes.
    #[test]
    fn snapshot_read_again_at_release_time_is_kept() {
        let mut ops = FakeOps::new(5 * GIB)
            .snap("snap-000001", &[40 * GIB])
            .snap("snap-000002", &[40 * GIB]);
        ops.busy_at_release = names(&["snap-000001"]);
        let r = run(release_oldest(&mut ops, &names(&["snap-000001", "snap-000002"]),
            targets(20 * GIB, false), &mut |_| {}));
        assert!(r.unwrap_err().downcast_ref::<SpaceRetry>().is_some());
        assert!(ops.released.is_empty());
    }

    /// Emergency mode (free space critically low): the snapshots not in use
    /// go first; only if that is not enough is a snapshot in use detached
    /// and released, logged as an ERROR.
    #[test]
    fn emergency_mode_releases_a_snapshot_in_use_last() {
        let mut ops = FakeOps::new(GIB)
            .snap("snap-000001", &[40 * GIB])
            .snap("snap-000002", &[5 * GIB]);
        ops.busy = names(&["snap-000001"]);
        let mut lines = Vec::new();
        let r = run(release_oldest(&mut ops, &names(&["snap-000001", "snap-000002"]),
            targets(20 * GIB, true), &mut |l| lines.push(l)));
        assert!(r.is_ok(), "{:?}", r);
        assert_eq!(ops.released, vec!["snap-000002", "snap-000001"]);
        assert_eq!(ops.detached, vec!["snap-000001"]);
        assert!(lines.iter().any(|l| l.starts_with("ERROR: snap-000001 is in use, releasing it anyway")), "{:?}", lines);
    }

    #[test]
    fn emergency_mode_does_not_touch_a_snapshot_in_use_when_others_suffice() {
        let mut ops = FakeOps::new(GIB)
            .snap("snap-000001", &[40 * GIB])
            .snap("snap-000002", &[40 * GIB]);
        ops.busy = names(&["snap-000001"]);
        let r = run(release_oldest(&mut ops, &names(&["snap-000001", "snap-000002"]),
            targets(20 * GIB, true), &mut |_| {}));
        assert!(r.is_ok(), "{:?}", r);
        assert_eq!(ops.released, vec!["snap-000002"]);
        assert!(ops.detached.is_empty());
    }

    #[test]
    fn unmet_target_after_every_candidate_is_an_error() {
        let mut ops = FakeOps::new(GIB).snap("snap-000001", &[GIB]);
        let r = run(release_oldest(&mut ops, &names(&["snap-000001"]), targets(20 * GIB, false), &mut |_| {}));
        assert!(r.unwrap_err().to_string().contains("with only the newest snapshot retained"));
    }

    #[test]
    fn reserve_saturates_on_absurd_capacity() {
        assert_eq!(default_reserve_bytes(u64::MAX), 10 * GIB + u64::MAX / 33);
    }
}
