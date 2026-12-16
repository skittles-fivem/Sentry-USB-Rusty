//! Crash-durable update receipts. Never automatically replay an installation.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io::Write, path::{Path, PathBuf}};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub schema: u32,
    pub id: String,
    pub boot_id: String,
    pub cycle_id: String,
    pub source: String,
    pub target: String,
    pub phase: String,
    pub binary_sha256: String,
    pub detail: String,
    pub delivered: BTreeSet<String>,
    pub history_recorded: bool,
    #[serde(default)]
    pub verifying_boot_id: String,
    #[serde(default)]
    pub timestamp: i64,
    /// Every file was in place when the restart or the startup migration was
    /// cut off, and that migration has not worked since, so it still has to run.
    #[serde(default)]
    pub installed: bool,
    /// The restart could not be carried out, or its receipt not arranged, so
    /// a missing receipt does not speak against this update.
    #[serde(default)]
    pub restart_unconfirmed: bool,
    /// The startup migration worked after an interruption: the update is
    /// complete, though its phase stays "interrupted".
    #[serde(default)]
    pub finished: bool,
    /// Starts whose migration never came to an end, since the last one that
    /// did. Counted in `StartCounter`; on the card only in older records.
    #[serde(default)]
    pub cut_off_starts: u32,
    /// The installed version whose startup migration is taken to bring the Pi
    /// down: neither run nor installed again by itself. Handed on to later
    /// attempts (see `follow`) while that version stays installed.
    #[serde(default)]
    pub given_up: String,
    /// How often in a row automatic updates have installed `target`.
    #[serde(default)]
    pub installs: u32,
    /// The installed version that was installed `MAX_INSTALLS` times without
    /// finishing its startup steps. Handed on like `given_up`, but its steps
    /// are still tried at a start.
    #[serde(default)]
    pub stopped: String,
}

/// After this many starts in a row that were cut off in the migration, it is
/// taken to be what brings the Pi down and is not run again (one more is
/// recorded then). The same for every way a version was installed.
const MAX_CUT_OFF_STARTS: u32 = 5;

/// A release that was installed this often and still has not finished its
/// startup steps (a runtime patch that fails every time, say) is not
/// installed again automatically.
const MAX_INSTALLS: u32 = 3;

/// What the startup migration may do after an automatic update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupPlan {
    /// No automatic update is waiting for it.
    Ordinary,
    /// The update restarted as expected: migrate and verify it.
    Verify,
    /// The files are in place but the restart was not a clean one, or the
    /// migration was cut off: migrate, without calling the update verified.
    Finish,
    Skip,
}

impl StartupPlan {
    /// Whether the marker of an earlier migration of the same version settles
    /// it. Not after an update: the version may have been installed before,
    /// and another one's scripts be in place since.
    pub fn trusts_marker(self) -> bool { self == Self::Ordinary }
}

impl Attempt {
    pub fn new(boot: &str, cycle: &str, source: &str, target: &str) -> Self {
        Self { schema: 1, id: format!("auto-update-{}-{}", chrono::Utc::now().timestamp_millis(), std::process::id()),
            boot_id: boot.into(), cycle_id: cycle.into(), source: source.into(), target: target.into(),
            phase: "preparing".into(), binary_sha256: String::new(), detail: String::new(),
            delivered: BTreeSet::new(), history_recorded: false, verifying_boot_id: String::new(), timestamp: chrono::Utc::now().timestamp(),
            installed: false, restart_unconfirmed: false, finished: false, cut_off_starts: 0,
            given_up: String::new(), installs: 0, stopped: String::new() }
    }
    /// Takes over what must outlive the `previous` record, which this one
    /// replaces. `installed` is the version in place now.
    pub fn follow(&mut self, previous: Option<&Attempt>, installed: &str) {
        let Some(previous) = previous else { return; };
        if previous.given_up == installed { self.given_up = previous.given_up.clone(); }
        else if previous.stopped_trying(installed) { self.stopped = installed.into(); }
        self.installs = if previous.target == self.target && !previous.succeeded() { previous.installs } else { 0 };
    }
    /// `version` is installed but its startup steps could not be completed,
    /// and automatic updates have stopped trying. Only a newer release or an
    /// install by the owner, which removes this record, moves on from it.
    pub fn stopped_trying(&self, version: &str) -> bool {
        !version.is_empty() && (self.given_up == version || self.stopped == version
            || (self.target == version && self.terminal() && !self.succeeded() && self.installs >= MAX_INSTALLS))
    }
    pub fn terminal(&self) -> bool { matches!(self.phase.as_str(), "verified" | "failed" | "interrupted") }
    /// The new version runs and its startup steps are done.
    pub fn succeeded(&self) -> bool { self.phase == "verified" || self.finished }
    /// Why an update asked for now has to wait for this one. `boot` is the
    /// running one: the files are installed in the same boot and nothing else
    /// holds the update lock, so the restart did not happen.
    pub fn blocks_update(&self, boot: Option<&str>) -> Option<&'static str> {
        if self.terminal() { return None; }
        Some(if self.phase == "awaiting_reboot" && boot == Some(self.boot_id.as_str()) { crate::update_restart::NOT_RESTARTED }
            else { "Previous automatic update is being verified at startup" })
    }
    pub fn boot_outcome(&self, boot: &str, binary_matches: bool, migration_ok: bool) -> &'static str {
        if self.phase != "verifying" || self.verifying_boot_id != boot || self.boot_id == boot || !binary_matches { "interrupted" }
        else if !migration_ok { "failed" } else { "verified" }
    }
    /// Records how the startup of the installed `version` went. False if there
    /// was nothing to record.
    pub fn settle(&mut self, boot: &str, binary_matches: bool, version: &str, migration_ok: bool) -> bool {
        if self.terminal() {
            // Later attempts replaced the record of its installs, and its
            // steps were tried once more.
            if !version.is_empty() && self.stopped == version && (migration_ok || self.cut_off_starts > MAX_CUT_OFF_STARTS) {
                self.stopped.clear();
                if !migration_ok { self.given_up = version.into(); }
                self.cut_off_starts = 0;
                return true;
            }
            // An interrupted update whose migration has now run.
            if !self.installed || self.target != version { return false; }
            if migration_ok {
                self.installed = false;
                self.finished = true;
                self.describe();
            } else if self.cut_off_starts > MAX_CUT_OFF_STARTS {
                self.installed = false;
                self.given_up = version.into();
            } else if self.cut_off_starts == 0 {
                return false;
            }
            self.cut_off_starts = 0;
            return true;
        }
        // The restart was not a clean one, or the migration was cut off, but
        // every file was in place: the next start runs the migration if this
        // one could not.
        let in_place = match self.phase.as_str() {
            "awaiting_reboot" => true,
            "installing" => binary_matches && self.target == version,
            "verifying" => self.verifying_boot_id != boot && binary_matches && self.target == version,
            _ => false,
        };
        self.installed = in_place && !migration_ok && self.cut_off_starts <= MAX_CUT_OFF_STARTS;
        if !migration_ok && self.cut_off_starts > MAX_CUT_OFF_STARTS { self.given_up = version.into(); }
        self.finished = in_place && migration_ok;
        self.cut_off_starts = 0;
        self.phase = self.boot_outcome(boot, binary_matches, migration_ok).into();
        self.describe();
        true
    }
    fn describe(&mut self) {
        let outcome = if self.finished { "finished after an interruption" } else { self.phase.as_str() };
        self.detail = format!("Update from {} to {}; startup outcome: {outcome}", self.source, self.target);
    }
    pub fn summary(&self) -> String {
        match self.phase.as_str() {
            _ if self.finished => format!("Updated to {}. It was interrupted and finished at the next start.", self.target),
            "verified" => format!("Updated to {} successfully.", self.target),
            _ if self.stopped_trying(&self.target) => format!("{} is installed, but its startup steps could not be completed. \
                It will not be installed again automatically. Install {} again in Settings, or wait for the next release.", self.target,
                if crate::update::is_developer_build(&self.target) { "its file" } else { "it" }),
            "interrupted" => "Update was interrupted. Check Notifications for details.".into(),
            _ if self.target.is_empty() => "Automatic update check failed. Check Notifications for details.".into(),
            _ => format!("Update to {} failed. Check Notifications for details.", self.target),
        }
    }
}

pub fn directory() -> PathBuf { PathBuf::from(sentryusb_config::mutable_dir()).join("sentryusb-updates") }
pub fn current_path() -> PathBuf { directory().join("attempt.json") }

/// An explicit manual repair can supersede an unreadable automatic receipt.
/// Preserve its exact bytes first; leave the live receipt blocking automatic
/// installation until the manual installer has actually succeeded.
pub fn preserve_before_manual_repair(path: &Path) -> anyhow::Result<Option<PathBuf>> {
    let mut original = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let backup = path.with_extension(format!("manual-repair-{}.json", rand::random::<u64>()));
    let mut saved = std::fs::OpenOptions::new().write(true).create_new(true).open(&backup)?;
    std::io::copy(&mut original, &mut saved)?;
    saved.sync_all()?;
    #[cfg(unix)]
    std::fs::File::open(path.parent().ok_or_else(|| anyhow::anyhow!("Missing receipt directory"))?)?.sync_all()?;
    Ok(Some(backup))
}

/// The owner installed a version: no record of an earlier one holds it back,
/// and its startup steps get all their tries.
pub fn clear_after_manual_repair(path: &Path, counter: &StartCounter) -> anyhow::Result<()> {
    counter.clear()?;
    remove_durably(path)
}

const MIGRATED: &str = ".migrated-";

/// Says that the startup migration of `version` has run; in `opt`
/// (`/opt/sentryusb`).
pub fn migration_marker(opt: &Path, version: &str) -> PathBuf { opt.join(format!("{MIGRATED}{version}")) }

/// `version` is being installed, so its startup migration has to run, also
/// when it ran for an earlier install of it: another version's scripts may be
/// in place since. To be called before the version file is written, or a
/// power cut in between would leave the new version with the old marker.
pub(crate) fn forget_migration(opt: &Path, version: &str) -> std::io::Result<()> {
    match std::fs::remove_file(migration_marker(opt, version)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// `version` is recorded as installed, so no other one's scripts count as in
/// place any more. Going back and then forward again with an older release's
/// installer, which leaves the markers alone, migrates again this way. Not
/// before the version is recorded: until then its predecessor's marker holds.
pub(crate) fn forget_other_migrations(opt: &Path, version: &str) {
    let current = format!("{MIGRATED}{version}");
    let Ok(entries) = std::fs::read_dir(opt) else { return; };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(MIGRATED) && name != *current {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn remove_durably(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {
            #[cfg(unix)]
            std::fs::File::open(path.parent().ok_or_else(|| anyhow::anyhow!("Missing receipt directory"))?)?.sync_all()?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The starts of the installed version that were cut off in its migration,
/// however it was installed.
#[derive(Clone, Serialize, Deserialize)]
struct CutOff {
    version: String,
    starts: u32,
    /// Names the one notice that its steps were given up.
    id: String,
}

/// Keeps [`CutOff`] on the card: in the first file, or the second when the
/// first cannot be written (a full data partition must not keep a new version
/// from its migration).
#[derive(Clone)]
pub struct StartCounter { files: [PathBuf; 2] }

impl StartCounter {
    pub fn new(first: PathBuf, second: PathBuf) -> Self { Self { files: [first, second] } }
    pub fn system() -> Self {
        Self::new(directory().join("startup-steps.json"), "/opt/sentryusb/.startup-steps.json".into())
    }
    #[cfg(test)]
    pub(crate) fn beside(record: &Path) -> Self {
        Self::new(record.with_file_name("startup-steps.json"), record.with_file_name("other-startup-steps.json"))
    }
    fn load(&self, version: &str) -> Option<CutOff> {
        self.files.iter()
            .filter_map(|file| serde_json::from_slice::<CutOff>(&std::fs::read(file).ok()?).ok())
            .filter(|c| c.version == version)
            .max_by_key(|c| c.starts)
    }
    fn save(&self, count: &CutOff) -> anyhow::Result<()> {
        let [first, second] = &self.files;
        let data = serde_json::to_vec(count)?;
        match write_durably(first, &data) {
            Ok(()) => { let _ = self.remove_second(); Ok(()) }
            Err(e) => {
                tracing::warn!("The start could not be counted on the data partition: {e:#}");
                let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
                write_durably(second, &data)
            }
        }
    }
    fn remove_second(&self) -> anyhow::Result<()> {
        if !self.files[1].exists() { return Ok(()); }
        let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
        remove_durably(&self.files[1])
    }
    fn starts(&self, version: &str) -> u32 { self.load(version).map_or(0, |c| c.starts) }
    /// The startup steps of `version` are not run any more.
    pub fn given_up(&self, version: &str) -> bool { self.starts(version) > MAX_CUT_OFF_STARTS }
    /// Counts a run of the migration as cut off until it has ended. False if
    /// it may not run: it was cut off too often, or cannot be counted, so
    /// nothing would ever stop it. `known` is what an older record counted.
    fn begin(&self, version: &str, known: u32) -> bool {
        let mut count = self.load(version).unwrap_or_else(|| CutOff {
            version: version.into(), starts: 0, id: format!("auto-update-start-{:016x}", rand::random::<u64>()),
        });
        if count.starts <= MAX_CUT_OFF_STARTS {
            count.starts = count.starts.max(known).saturating_add(1);
            if let Err(e) = self.save(&count) {
                tracing::warn!("The start could not be counted; the startup steps of {version} wait for the next one: {e:#}");
                return false;
            }
        }
        let may_run = count.starts <= MAX_CUT_OFF_STARTS;
        if !may_run {
            tracing::warn!("The startup steps of {version} were cut off {MAX_CUT_OFF_STARTS} times in a row; not running them again");
        }
        may_run
    }
    /// The migration is not running: a power cut now is not its doing.
    fn pause(&self, version: &str) {
        let Some(mut count) = self.load(version) else { return; };
        count.starts = count.starts.saturating_sub(1);
        if let Err(e) = self.save(&count) { tracing::warn!("The start count could not be saved: {e:#}"); }
    }
    /// Does `work` that changes nothing on the Pi (a download, a wait for the
    /// network) without it counting as a run of the migration: the car may
    /// switch the Pi off at any time of it. Once it has succeeded, the run
    /// after it is counted again; `None` if there is none.
    pub async fn uncounted<T>(&self, version: &str, work: impl Future<Output = Option<T>>) -> Option<T> {
        let (counter, name) = (self.clone(), version.to_string());
        let _ = tokio::task::spawn_blocking(move || counter.pause(&name)).await;
        let done = work.await?;
        let (counter, name) = (self.clone(), version.to_string());
        tokio::task::spawn_blocking(move || counter.begin(&name, 0)).await.unwrap_or(false).then_some(done)
    }
    /// The migration came to an end, even a bad one, or the owner installed a version.
    pub fn clear(&self) -> anyhow::Result<()> {
        remove_durably(&self.files[0])?;
        self.remove_second()
    }
    /// The notice that the steps of `version` were given up, if `record`
    /// does not report it: it was not installed by an automatic update.
    fn notice(&self, version: &str, record: Option<&Attempt>) -> Option<Attempt> {
        let count = self.load(version).filter(|c| c.starts > MAX_CUT_OFF_STARTS)?;
        if record.is_some_and(|a| a.stopped_trying(version)) { return None; }
        let mut notice = Attempt::new("", "", "", version);
        notice.id = count.id;
        notice.phase = "interrupted".into();
        notice.given_up = version.into();
        notice.detail = format!("The Pi went down {MAX_CUT_OFF_STARTS} times in a row during its startup steps, so it now starts without them.");
        Some(notice)
    }
}

/// `version` is installed, but its startup steps were given up.
pub fn gave_up_on(path: &Path, counter: &StartCounter, version: &str) -> bool {
    counter.given_up(version) || load(path).ok().flatten().is_some_and(|a| a.stopped_trying(version))
}

/// Decides about the startup migration of `version`, and counts its run
/// before it begins. `migrated` is whether its marker is there: nothing runs
/// then for an ordinary start.
pub fn startup_plan(
    path: &Path, counter: &StartCounter, boot: &str, running: impl FnOnce() -> anyhow::Result<String>, version: &str, migrated: bool,
) -> StartupPlan {
    let plan = plan_from_record(path, boot, running, version);
    if plan == StartupPlan::Skip || (migrated && plan.trusts_marker()) { return plan; }
    let known = load(path).ok().flatten().filter(|a| a.target == version).map_or(0, |a| a.cut_off_starts);
    if counter.begin(version, known) { plan } else { StartupPlan::Skip }
}

/// Records how the startup of the installed `version` went. Returns what the
/// owner may have to be told: the automatic update's outcome, and that the
/// steps of a version installed by hand were given up.
pub(crate) fn record_start(
    path: &Path, counter: &StartCounter, version: &str, migration_ok: bool,
    boot: Option<&str>, running_new: impl FnOnce(&Attempt) -> bool,
) -> anyhow::Result<[Option<Attempt>; 2]> {
    let mut record = load(path)?;
    if let Some(a) = &mut record {
        a.cut_off_starts = a.cut_off_starts.max(counter.starts(version));
        if a.terminal() {
            if a.settle("", true, version, migration_ok) {
                if migration_ok { tracing::info!("[auto-update] The startup steps of {version} are done"); }
                else { tracing::warn!("[auto-update] The startup steps of {version} are not done; given up: {}", a.stopped_trying(version)); }
                save(path, a)?;
            }
        } else {
            let boot = boot.ok_or_else(|| anyhow::anyhow!("Boot ID unavailable"))?;
            let matches = running_new(a);
            a.settle(boot, matches, version, migration_ok);
            tracing::info!("[auto-update] {} (running the new program: {matches}, startup migration done: {migration_ok})", a.detail);
            save(path, a)?;
        }
    }
    let notice = counter.notice(version, record.as_ref());
    Ok([record, notice])
}

/// What the record of the last automatic update says about the startup
/// migration of `version`, and starts verifying an
/// update whose restart went as expected.
///
/// `running` is the hash of the running program: when it is the attempt's, the
/// files were committed (a failed commit puts the old ones back). Such an
/// update is never skipped for a restart that failed, which would leave the
/// new program with the old scripts. That includes one still "installing":
/// the version file comes after the program and the source the migration
/// unpacks, so with both in place the migration can do the rest. And it
/// includes one whose migration was cut off by the car switching the power
/// off: the migration is safe to run again.
fn plan_from_record(path: &Path, boot: &str, running: impl FnOnce() -> anyhow::Result<String>, version: &str) -> StartupPlan {
    let a = match load(path) {
        Ok(None) => return StartupPlan::Ordinary,
        Ok(Some(a)) => a,
        Err(e) => { tracing::warn!("Cannot verify automatic update receipt: {e:#}"); return StartupPlan::Skip; }
    };
    // Also once a later attempt has replaced the record that gave up on it.
    if a.given_up == version {
        tracing::warn!("The startup steps of {version} were given up; not running them again");
        return StartupPlan::Skip;
    }
    if a.succeeded() || (a.terminal() && a.target != version) {
        // Tried again only with everything it needs, or the stop would end
        // with steps still missing.
        return if a.stopped == version { StartupPlan::Finish } else { StartupPlan::Ordinary };
    }
    if a.target != version { return StartupPlan::Skip; }
    let in_place = a.boot_id != boot && !a.binary_sha256.is_empty()
        && running().is_ok_and(|sha| sha == a.binary_sha256);
    // Versions up to this one called an update failed when only its restart
    // had: a failed one that never began verifying, with its program running.
    if a.phase == "awaiting_reboot" || (a.phase == "failed" && a.verifying_boot_id.is_empty() && in_place) {
        let verifying = if in_place { begin_verification(path, boot) }
            else { Err(anyhow::anyhow!("Running executable does not match staged update")) };
        match verifying {
            Ok(_) => { tracing::info!("Update to {version} restarted; running its startup steps"); return StartupPlan::Verify; }
            Err(e) => tracing::warn!("Automatic update did not complete an expected shutdown: {e:#}"),
        }
    }
    let to_finish = match a.phase.as_str() {
        "installing" | "awaiting_reboot" => true,
        "verifying" => a.verifying_boot_id != boot,
        "interrupted" => a.installed,
        _ => false,
    };
    if in_place && to_finish {
        tracing::info!("All files of {version} are installed; its startup steps are still missing");
        return StartupPlan::Finish;
    }
    tracing::warn!("Previous automatic update is {}; not replaying its migration on a later boot", a.phase);
    StartupPlan::Skip
}

/// Consume the expected-shutdown evidence before migration starts. A crash
/// during migration leaves `verifying`, which another boot can only finish,
/// never verify.
fn begin_verification(path: &Path, boot: &str) -> anyhow::Result<Attempt> {
    let mut a = load(path)?.ok_or_else(|| anyhow::anyhow!("No update attempt"))?;
    let restart_failed = a.phase == "failed" && a.verifying_boot_id.is_empty();
    anyhow::ensure!((a.phase == "awaiting_reboot" || restart_failed) && a.boot_id != boot, "Update did not complete its expected reboot");
    if !restart_failed && !a.restart_unconfirmed {
        let receipt = path.with_file_name(format!("{}.shutdown.json", a.id));
        let proof = std::fs::read(receipt).map_err(|e| anyhow::anyhow!("No shutdown receipt: {e}"))?;
        let proof: serde_json::Value = serde_json::from_slice(&proof)?;
        anyhow::ensure!(proof["id"] == a.id && proof["boot_id"] == a.boot_id, "Invalid expected-shutdown receipt");
        tracing::info!("The shutdown receipt is there: the Pi shut down for this update");
    }
    a.phase = "verifying".into();
    a.verifying_boot_id = boot.into();
    save(path, &a)?;
    Ok(a)
}
pub fn load(path: &Path) -> anyhow::Result<Option<Attempt>> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let a: Attempt = serde_json::from_slice(&data)?;
    anyhow::ensure!(a.id.starts_with("auto-update-") && a.id.len() < 128 && a.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "Invalid update attempt ID");
    anyhow::ensure!(a.schema == 1, "unsupported update receipt schema");
    anyhow::ensure!(matches!(a.phase.as_str(), "preparing"|"installing"|"awaiting_reboot"|"verifying"|"verified"|"failed"|"interrupted"), "unknown update phase");
    Ok(Some(a))
}
pub fn save(path: &Path, attempt: &Attempt) -> anyhow::Result<()> {
    load(path)?; // Do not discard malformed existing evidence.
    write_durably(path, &serde_json::to_vec(attempt)?)
}

pub(crate) fn write_durably(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let parent = path.parent().ok_or_else(|| anyhow::anyhow!("missing parent"))?;
    std::fs::create_dir_all(parent)?;
    let temp = path.with_extension(format!("{}.{}.tmp", std::process::id(), rand::random::<u64>()));
    let result = (|| -> anyhow::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&temp, path)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() { let _ = std::fs::remove_file(temp); }
    result
}

/// `save` for after the files are installed, when nothing may keep the Pi
/// from restarting: a failure is only logged, and a stalled card is not
/// waited for. The next start finishes the update from the older record.
async fn save_or_log(path: &Path, attempt: &Attempt) {
    let (path, attempt) = (path.to_owned(), attempt.clone());
    let saving = tokio::task::spawn_blocking(move || save(&path, &attempt));
    match tokio::time::timeout(std::time::Duration::from_secs(20), saving).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => tracing::warn!("The update record could not be saved: {e:#}"),
        Ok(Err(e)) => tracing::warn!("The update record could not be saved: {e}"),
        Err(_) => tracing::warn!("The update record could not be saved: the card does not answer"),
    }
}

/// Every file is installed: nothing from here on makes the update a failed
/// one or keeps the Pi from restarting. Recorded first, because arming the
/// receipt takes a while and the car can cut the power meanwhile.
pub(crate) async fn installed(path: &Path, attempt: &mut Attempt, arm_receipt: impl Future<Output = anyhow::Result<()>>) {
    attempt.phase = "awaiting_reboot".into();
    attempt.installs = attempt.installs.saturating_add(1);
    tracing::info!("[auto-update] All files of {} are installed", attempt.target);
    save_or_log(path, attempt).await;
    match arm_receipt.await {
        Ok(()) => tracing::info!("[auto-update] The shutdown receipt is armed"),
        Err(e) => {
            tracing::warn!("[auto-update] The shutdown receipt could not be armed: {e:#}");
            attempt.restart_unconfirmed = true;
            save_or_log(path, attempt).await;
        }
    }
}

/// Records that the restart about to happen leaves no shutdown receipt.
pub(crate) async fn expect_no_receipt(path: &Path, attempt: &Attempt) {
    save_or_log(path, &Attempt { restart_unconfirmed: true, ..attempt.clone() }).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The plan at a start without the version's marker, counted beside the record.
    fn startup_plan(path: &Path, boot: &str, running: impl FnOnce() -> anyhow::Result<String>, version: &str) -> StartupPlan {
        super::startup_plan(path, &StartCounter::beside(path), boot, running, version, false)
    }
    /// What the end of a start records; the count goes only once its migration has ended.
    fn start_over(path: &Path, boot: &str, version: &str, ended: Option<bool>) -> [Option<Attempt>; 2] {
        let counter = StartCounter::beside(path);
        if ended.is_some() { counter.clear().unwrap(); }
        record_start(path, &counter, version, ended == Some(true), Some(boot), |_| true).unwrap()
    }

    /// Installed by hand or from a file, with no record or that of an
    /// earlier update: the migration takes the Pi down at every start.
    #[test]
    fn a_manual_installs_migration_that_brings_the_pi_down_is_given_up() {
        for (version, earlier) in [("v2.0.0", false), ("v2.0.0", true), ("2026.49.5d", false)] {
            let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
            let counter = StartCounter::beside(&p);
            if earlier {
                let mut a = Attempt::new("boot-0", "cycle", "v0.9.0", "v1.0.0");
                a.phase = "verified".into();
                save(&p, &a).unwrap();
            }
            let plan = |boot: u32| startup_plan(&p, &format!("boot-{boot}"), || panic!("not asked"), version);
            let mut told = Vec::new();
            for round in 0..2 {
                for boot in 1..=MAX_CUT_OFF_STARTS {
                    assert_eq!(plan(boot), StartupPlan::Ordinary, "{boot}");
                    assert_eq!(counter.starts(version), boot, "saved before the migration runs");
                    assert!(!gave_up_on(&p, &counter, version));
                }
                for boot in 6..9 {
                    assert_eq!(plan(boot), StartupPlan::Skip, "the Pi starts without it");
                    assert!(gave_up_on(&p, &counter, version) && !gave_up_on(&p, &counter, "v1.0.0"));
                    let [_, notice] = start_over(&p, "boot-9", version, None);
                    let notice = notice.unwrap();
                    assert!(notice.summary().contains("will not be installed again automatically"));
                    assert_eq!(notice.summary().contains("its file again"), version.ends_with('d'));
                    let queued = d.path().join("outcome.json");
                    save(&queued, &notice).unwrap();
                    assert!(load(&queued).unwrap().unwrap().stopped_trying(version));
                    told.push(notice.id);
                }
                // A failed check does not bring the steps back, nor the notice.
                let mut next = Attempt::new("boot-9", "cycle", version, "");
                next.follow(load(&p).unwrap().as_ref(), version);
                next.phase = "failed".into();
                save(&p, &next).unwrap();
                assert_eq!(plan(10), StartupPlan::Skip);
                // A newer release is not held back, whoever installs it.
                let other = StartCounter { files: [d.path().join(format!("newer-{round}")), d.path().join("none")] };
                std::fs::copy(&counter.files[0], &other.files[0]).unwrap();
                assert_eq!(super::startup_plan(&d.path().join("no-record"), &other, "b", || panic!("not asked"), "v3.0.0", false), StartupPlan::Ordinary);
                // The owner installs it again: all its tries, and told again if they fail.
                clear_after_manual_repair(&p, &counter).unwrap();
                assert!(!gave_up_on(&p, &counter, version));
            }
            assert!(told[..3].iter().all(|id| *id == told[0]) && told[3..].iter().all(|id| *id == told[3]), "told once");
            assert_ne!(told[0], told[3]);
        }
    }

    #[test]
    fn an_ordinary_install_whose_migration_ends_is_not_held_back() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        let counter = StartCounter::beside(&p);
        // One that fails, for as long as it takes.
        for boot in 0..20 {
            assert_eq!(startup_plan(&p, &format!("boot-{boot}"), || panic!("not asked"), "v2.0.0"), StartupPlan::Ordinary);
            assert!(matches!(start_over(&p, "b", "v2.0.0", Some(boot == 19)), [None, None]));
        }
        assert!(!counter.files[0].exists());
        // Migrated: nothing runs, so nothing is counted.
        assert_eq!(super::startup_plan(&p, &counter, "b", || panic!("not asked"), "v2.0.0", true), StartupPlan::Ordinary);
        assert!(!counter.files[0].exists());
    }

    /// The migration tries again while there is no network. The car switching
    /// the Pi off meanwhile is not its doing, but such a try does not forget
    /// the starts it did cut off either.
    #[tokio::test]
    async fn waiting_for_the_network_is_not_counted() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        let counter = StartCounter::beside(&p);
        for drive in 0..20 {
            assert_eq!(startup_plan(&p, &format!("drive-{drive}"), || panic!("not asked"), "v2.0.0"), StartupPlan::Ordinary);
            let waiting = counter.uncounted("v2.0.0", std::future::pending::<Option<()>>());
            assert!(tokio::time::timeout(std::time::Duration::from_millis(200), waiting).await.is_err());
        }
        assert_eq!(counter.starts("v2.0.0"), 0);
        for boot in 1..=MAX_CUT_OFF_STARTS {
            assert_eq!(startup_plan(&p, &format!("boot-{boot}"), || panic!("not asked"), "v2.0.0"), StartupPlan::Ordinary);
            // Without the source there is no run, and so nothing to count.
            assert!(counter.uncounted("v2.0.0", async { None::<()> }).await.is_none());
            assert_eq!(counter.starts("v2.0.0"), boot - 1);
            assert_eq!(startup_plan(&p, &format!("again-{boot}"), || panic!("not asked"), "v2.0.0"), StartupPlan::Ordinary);
            assert!(counter.uncounted("v2.0.0", async { Some(()) }).await.is_some());
            assert_eq!(counter.starts("v2.0.0"), boot);
        }
        assert_eq!(startup_plan(&p, "boot-6", || panic!("not asked"), "v2.0.0"), StartupPlan::Skip);
    }

    #[test]
    fn a_start_is_counted_elsewhere_when_the_data_partition_is_full() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        // A file where a folder should be: every save there fails.
        std::fs::write(d.path().join("full"), "").unwrap();
        let full = d.path().join("full/startup-steps.json");
        let plan = |counter: &StartCounter| super::startup_plan(&p, counter, "b", || panic!("not asked"), "v2.0.0", false);
        let counter = StartCounter { files: [full.clone(), d.path().join("other.json")] };
        for _ in 1..=MAX_CUT_OFF_STARTS { assert_eq!(plan(&counter), StartupPlan::Ordinary); }
        assert_eq!(plan(&counter), StartupPlan::Skip);
        // Room again: one count goes on, in one place.
        let counter = StartCounter { files: [d.path().join("room.json"), counter.files[1].clone()] };
        counter.pause("v2.0.0");
        assert_eq!(counter.starts("v2.0.0"), MAX_CUT_OFF_STARTS);
        assert!(!counter.files[1].exists());
        // Nowhere to count: nothing would stop it, so it does not run.
        assert_eq!(plan(&StartCounter { files: [full.clone(), full] }), StartupPlan::Skip);
    }

    /// Every kind of plan counts, also the first start of an automatic update
    /// and what the version before counted in the record.
    #[test]
    fn every_plan_counts_before_the_migration() {
        for (phase, known) in [("failed", 0), ("awaiting_reboot", 0), ("verifying", 0), ("verifying", 4)] {
            let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
            let mut a = Attempt::new("boot-0", "cycle", "v1.0.0", "v2.0.0");
            (a.phase, a.binary_sha256, a.cut_off_starts) = (phase.into(), "new-program".into(), known);
            if phase == "verifying" { a.verifying_boot_id = "boot-00".into(); }
            save(&p, &a).unwrap();
            let plan = |boot: u32| startup_plan(&p, &format!("boot-{boot}"), || Ok("new-program".into()), "v2.0.0");
            for boot in known + 1..=MAX_CUT_OFF_STARTS {
                let first_restart = phase == "failed" && boot == 1;
                assert_eq!(plan(boot), if first_restart { StartupPlan::Verify } else { StartupPlan::Finish }, "{phase} {boot}");
                assert_eq!(StartCounter::beside(&p).starts("v2.0.0"), boot);
            }
            assert_eq!(plan(6), StartupPlan::Skip, "{phase}");
            let [record, notice] = start_over(&p, "boot-6", "v2.0.0", None);
            assert!(record.unwrap().stopped_trying("v2.0.0") && notice.is_none(), "the update's own notice says it");
        }
    }
    #[test]
    fn explicit_manual_repair_preserves_invalid_receipt_without_enabling_auto_replay() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        std::fs::write(&p, "damaged original receipt").unwrap();
        assert!(load(&p).is_err());
        let backup = preserve_before_manual_repair(&p).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "damaged original receipt");
        assert!(load(&p).is_err(), "keep blocking auto updates until manual installation succeeds");
        clear_after_manual_repair(&p, &StartCounter::beside(&p)).unwrap(); // successful explicit install supersedes it
        assert!(load(&p).unwrap().is_none());
        assert!(backup.exists());
    }
    #[test]
    fn unfinished_attempt_never_becomes_success_from_version_alone() {
        let mut a = Attempt::new("boot-a", "cycle-a", "v3.10.22", "v4.0.0");
        assert_eq!(a.boot_outcome("boot-b", true, true), "interrupted");
        a.phase = "awaiting_reboot".into();
        assert_eq!(a.boot_outcome("boot-b", true, true), "interrupted", "expected reboot flag alone is not shutdown evidence");
        a.phase = "verifying".into();
        a.verifying_boot_id = "boot-b".into();
        assert_eq!(a.boot_outcome("boot-b", false, true), "interrupted");
        assert_eq!(a.boot_outcome("boot-a", true, true), "interrupted");
        assert_eq!(a.boot_outcome("boot-b", true, false), "failed");
        assert_eq!(a.boot_outcome("boot-b", true, true), "verified");
    }
    #[test]
    fn durable_store_does_not_replace_corrupt_or_future_state() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("attempt.json");
        assert!(load(&p).unwrap().is_none());
        let a = Attempt::new("a", "c", "v1.0.0", "v2.0.0");
        save(&p, &a).unwrap();
        assert_eq!(load(&p).unwrap().unwrap().target, "v2.0.0");
        let mut receipt = a.clone();
        receipt.delivered.insert("pushover".into());
        save(&p, &receipt).unwrap();
        let recovered = load(&p).unwrap().unwrap();
        assert!(recovered.delivered.contains("pushover"));
        assert!(!recovered.delivered.contains("webhook"));
        assert_eq!(recovered.timestamp, a.timestamp);
        std::fs::write(&p, "bad").unwrap();
        assert!(load(&p).is_err());
        assert!(save(&p, &a).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "bad");
    }
    #[test]
    fn shutdown_receipt_is_required_and_verification_is_bound_to_one_boot() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        let mut a = Attempt::new("old-boot", "cycle", "v1.0.0", "v2.0.0");
        a.phase = "awaiting_reboot".into(); save(&p, &a).unwrap();
        assert!(begin_verification(&p, "new-boot").is_err());
        std::fs::write(p.with_file_name(format!("{}.shutdown.json", a.id)),
            serde_json::to_vec(&serde_json::json!({"id":a.id,"boot_id":"old-boot"})).unwrap()).unwrap();
        let verifying = begin_verification(&p, "new-boot").unwrap();
        assert_eq!(verifying.boot_outcome("new-boot", true, true), "verified");
        assert_eq!(verifying.boot_outcome("another-boot", true, true), "interrupted");
        assert!(begin_verification(&p, "another-boot").is_err(), "another boot cannot verify it");
    }

    /// The plan for an attempt left in `phase` by the boot before, and the
    /// phase it is in afterwards.
    fn planned(phase: &str, change: impl FnOnce(&mut Attempt)) -> (StartupPlan, String) {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        let mut a = Attempt::new("old-boot", "cycle", "v1.0.0", "v2.0.0");
        a.phase = phase.into();
        a.binary_sha256 = "new-program".into();
        change(&mut a);
        save(&p, &a).unwrap();
        let plan = startup_plan(&p, "new-boot", || Ok("new-program".into()), "v2.0.0");
        (plan, load(&p).unwrap().unwrap().phase)
    }

    #[test]
    fn a_failed_restart_never_skips_the_startup_migration() {
        // Every way to restart failed; the owner restarted the Pi, or cut its power.
        assert_eq!(planned("awaiting_reboot", |a| a.restart_unconfirmed = true), (StartupPlan::Verify, "verifying".into()));
        // As earlier versions recorded the same.
        assert_eq!(planned("failed", |_| {}), (StartupPlan::Verify, "verifying".into()));
        // Power cut during a restart that hung: no receipt, but every file is there.
        assert_eq!(planned("awaiting_reboot", |_| {}), (StartupPlan::Finish, "awaiting_reboot".into()));
        // ... or right after the last file, before the record said so.
        assert_eq!(planned("installing", |_| {}), (StartupPlan::Finish, "installing".into()));
        // ... and its migration has not worked yet on the boot after that.
        assert_eq!(planned("interrupted", |a| a.installed = true), (StartupPlan::Finish, "interrupted".into()));
    }

    /// The car cut the power while the migration of a clean restart ran. The
    /// record is as earlier versions wrote it too.
    #[test]
    fn a_migration_cut_off_by_a_power_cut_is_run_again() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        let mut a = Attempt::new("boot-1", "cycle", "v1.0.0", "v2.0.0");
        a.phase = "verifying".into();
        a.verifying_boot_id = "boot-2".into();
        a.binary_sha256 = "new-program".into();
        save(&p, &a).unwrap();
        let plan = |boot: &str| startup_plan(&p, boot, || Ok("new-program".into()), "v2.0.0");
        let settle = |boot: &str, ok| { let mut a = load(&p).unwrap().unwrap(); let changed = a.settle(boot, true, "v2.0.0", ok); save(&p, &a).unwrap(); (changed, a) };
        // The server restarted within the same boot: that one stays settled as before.
        assert_eq!(plan("boot-2"), StartupPlan::Skip);
        assert_eq!(plan("boot-3"), StartupPlan::Finish, "cut off again");
        assert_eq!(plan("boot-4"), StartupPlan::Finish);
        let (_, a) = settle("boot-4", false);
        assert!(a.phase == "interrupted" && a.installed && !a.succeeded());
        assert_eq!(plan("boot-5"), StartupPlan::Finish);
        let (_, a) = settle("boot-5", true);
        assert!(a.succeeded() && !a.installed && a.cut_off_starts == 0);
        assert_eq!(plan("boot-6"), StartupPlan::Ordinary);
    }

    #[test]
    fn a_migration_that_brings_the_pi_down_is_given_up() {
        for (phase, installed) in [("awaiting_reboot", false), ("verifying", false), ("interrupted", true)] {
            let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
            let mut a = Attempt::new("boot-0", "cycle", "v1.0.0", "v2.0.0");
            a.phase = phase.into();
            a.installed = installed;
            if phase == "verifying" { a.verifying_boot_id = "boot-00".into(); }
            a.binary_sha256 = "new-program".into();
            save(&p, &a).unwrap();
            let plan = |boot: u32| startup_plan(&p, &format!("boot-{boot}"), || Ok("new-program".into()), "v2.0.0");
            for boot in 1..=MAX_CUT_OFF_STARTS { assert_eq!(plan(boot), StartupPlan::Finish, "{phase} {boot}"); }
            // One that came to its end, even a bad one, starts the count again.
            let [ended, _] = start_over(&p, "boot-5", "v2.0.0", Some(false));
            assert!(ended.is_some_and(|a| a.installed && a.cut_off_starts == 0), "{phase}");
            for boot in 1..=MAX_CUT_OFF_STARTS { assert_eq!(plan(boot), StartupPlan::Finish, "{phase} {boot}"); }
            assert_eq!(plan(6), StartupPlan::Skip, "{phase}");
            let [a, _] = start_over(&p, "boot-6", "v2.0.0", None);
            let a = a.unwrap();
            assert!(!a.installed && !a.succeeded(), "{phase}");
            assert_eq!(plan(7), StartupPlan::Skip, "{phase}");
            assert!(a.stopped_trying("v2.0.0") && !a.stopped_trying("v1.0.0"), "{phase}");
            assert!(a.summary().contains("will not be installed again automatically"), "{}", a.summary());

            // A failed check, or a newer release that could not be installed,
            // replaces the record: v2.0.0 is still in place and given up.
            for target in ["", "v3.0.0"] {
                let mut next = Attempt::new("boot-7", "cycle", "v2.0.0", target);
                next.follow(load(&p).unwrap().as_ref(), "v2.0.0");
                next.phase = "failed".into();
                save(&p, &next).unwrap();
                assert_eq!(plan(8), StartupPlan::Skip, "{phase} {target}");
                assert!(next.stopped_trying("v2.0.0"));
                assert!(!next.summary().contains("startup steps"), "told once, not again for {target:?}");
            }
            // The newer release itself is not held back.
            let mut newer = Attempt::new("boot-8", "cycle", "v2.0.0", "v3.0.0");
            newer.follow(load(&p).unwrap().as_ref(), "v2.0.0");
            (newer.phase, newer.binary_sha256, newer.restart_unconfirmed) = ("awaiting_reboot".into(), "v3-program".into(), true);
            let q = d.path().join("newer.json");
            save(&q, &newer).unwrap();
            assert_eq!(super::startup_plan(&q, &StartCounter { files: [d.path().join("q1"), d.path().join("q2")] }, "boot-9", || Ok("v3-program".into()), "v3.0.0", false), StartupPlan::Verify);

            // The owner installs v2.0.0 again: allowed, and a clean start,
            // but not an endless one.
            assert_eq!(load(&p).unwrap().unwrap().blocks_update(Some("boot-7")), None);
            clear_after_manual_repair(&p, &StartCounter::beside(&p)).unwrap();
            for _ in 1..=MAX_CUT_OFF_STARTS { assert_eq!(plan(10), StartupPlan::Ordinary, "{phase}"); }
            assert_eq!(plan(10), StartupPlan::Skip, "{phase}");
        }
    }

    /// A patch that fails at every start: each round is an installation and
    /// starts whose migration comes to a bad end.
    #[tokio::test]
    async fn a_release_whose_startup_steps_keep_failing_is_installed_only_a_few_times() {
        for clean_restart in [true, false] {
            let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
            for round in 1..=MAX_INSTALLS {
                let previous = load(&p).unwrap();
                assert!(!previous.as_ref().is_some_and(|a| a.stopped_trying("v2.0.0")), "{round}");
                // A download that fails in between is no installation, and does not start the count again.
                let mut broken = Attempt::new("boot-old", "cycle", "v1.0.0", "v2.0.0");
                broken.follow(previous.as_ref(), "v2.0.0");
                broken.phase = "failed".into();
                assert!(!broken.stopped_trying("v2.0.0"), "{round}");
                let mut a = Attempt::new("boot-old", "cycle", "v1.0.0", "v2.0.0");
                a.follow(Some(&broken), "v2.0.0");
                a.binary_sha256 = "new-program".into();
                installed(&p, &mut a, async { Ok(()) }).await;
                assert!(!a.stopped_trying("v2.0.0"), "still being verified");
                if clean_restart { expect_no_receipt(&p, &a).await; }
                for boot in ["boot-1", "boot-2"] {
                    let plan = startup_plan(&p, boot, || Ok("new-program".into()), "v2.0.0");
                    assert_eq!(plan, match (clean_restart, boot) {
                        (true, "boot-1") => StartupPlan::Verify,
                        (true, _) => StartupPlan::Skip,
                        // Still finished at a later start if that works.
                        (false, _) => StartupPlan::Finish,
                    }, "{round}");
                    // The plan that skips runs nothing that could end.
                    start_over(&p, boot, "v2.0.0", (plan != StartupPlan::Skip).then_some(false));
                }
            }
            let mut a = load(&p).unwrap().unwrap();
            assert!(a.stopped_trying("v2.0.0"));
            assert!(a.summary().contains("will not be installed again automatically"));
            // The internet is down at the next check, or a newer release does
            // not download: v2.0.0 still shows as not finished.
            let mut last = a.clone();
            for target in ["", "v3.0.0", ""] {
                let mut next = Attempt::new("boot-2", "cycle", "v2.0.0", target);
                next.follow(Some(&last), "v2.0.0");
                next.phase = "failed".into();
                assert!(next.stopped_trying("v2.0.0") && !next.stopped_trying(target), "{target:?}");
                assert!(!next.summary().contains("startup steps"), "told once");
                last = next;
            }
            let q = d.path().join("later/attempt.json");
            save(&q, &last).unwrap();
            for (boot, ok) in [("boot-3", false), ("boot-4", true)] {
                assert!(gave_up_on(&q, &StartCounter::beside(&q), "v2.0.0"));
                // Tried again, with its patches.
                assert_eq!(startup_plan(&q, boot, || panic!("not asked"), "v2.0.0"), StartupPlan::Finish);
                start_over(&q, boot, "v2.0.0", Some(ok));
            }
            assert!(!gave_up_on(&q, &StartCounter::beside(&q), "v2.0.0"), "its steps are done");
            assert_eq!(startup_plan(&q, "boot-5", || panic!("not asked"), "v2.0.0"), StartupPlan::Ordinary);
            // Gone once another version is installed.
            let mut after = Attempt::new("boot-6", "cycle", "v3.0.0", "");
            after.follow(Some(&last), "v3.0.0");
            assert!(after.stopped.is_empty());
            // A newer release starts its own count.
            let mut newer = Attempt::new("boot-2", "cycle", "v2.0.0", "v3.0.0");
            newer.follow(Some(&a), "v2.0.0");
            assert_eq!(newer.installs, 0);
            if !clean_restart {
                assert!(a.settle("boot-3", true, "v2.0.0", true));
                assert!(a.succeeded() && !a.stopped_trying("v2.0.0"));
            }
        }
    }

    #[test]
    fn a_finished_update_counts_as_a_success() {
        // At the first start, or at a later one.
        for first in [true, false] {
            let mut a = Attempt::new("boot-1", "cycle", "v1.0.0", "v2.0.0");
            a.phase = "awaiting_reboot".into();
            assert!(a.settle("boot-2", true, "v2.0.0", first));
            assert_eq!(a.succeeded(), first);
            if !first {
                assert!(a.summary().contains("interrupted. Check"));
                assert!(a.settle("", true, "v2.0.0", true));
            }
            assert!(a.succeeded() && a.terminal());
            assert!(a.summary().starts_with("Updated to v2.0.0.") && a.detail.contains("finished"), "{} {}", a.summary(), a.detail);
        }
        // A migration that worked does not make up for a program that is not there.
        let mut a = Attempt::new("boot-1", "cycle", "v1.0.0", "v2.0.0");
        a.phase = "installing".into();
        a.settle("boot-2", false, "v2.0.0", true);
        assert!(!a.succeeded());
    }

    #[test]
    fn an_update_waiting_for_its_restart_says_so() {
        let mut a = Attempt::new("boot-1", "cycle", "v1.0.0", "v2.0.0");
        a.phase = "awaiting_reboot".into();
        assert_eq!(a.blocks_update(Some("boot-1")), Some(crate::update_restart::NOT_RESTARTED));
        for boot in [Some("boot-2"), None] {
            assert!(a.blocks_update(boot).unwrap().contains("being verified"), "{boot:?}");
        }
        a.phase = "verifying".into();
        assert!(a.blocks_update(Some("boot-1")).unwrap().contains("being verified"));
        a.phase = "failed".into();
        assert_eq!(a.blocks_update(Some("boot-1")), None);
    }

    #[test]
    fn a_failed_install_or_migration_is_still_not_replayed() {
        for phase in ["failed", "awaiting_reboot", "installing"] {
            let other_program = |a: &mut Attempt| a.binary_sha256 = "rolled-back-program".into();
            assert_eq!(planned(phase, other_program).0, StartupPlan::Skip, "{phase}");
            assert_eq!(planned(phase, |a| a.binary_sha256.clear()).0, StartupPlan::Skip, "{phase}");
            assert_eq!(planned(phase, |a| a.boot_id = "new-boot".into()).0, StartupPlan::Skip, "{phase}");
        }
        // Its migration ran and failed.
        assert_eq!(planned("failed", |a| { a.verifying_boot_id = "boot-between".into(); a.installed = true; }).0, StartupPlan::Skip);
        // Cut off in its migration, and another program runs since.
        assert_eq!(planned("verifying", |a| { a.verifying_boot_id = "boot-between".into(); a.binary_sha256 = "other".into(); }).0, StartupPlan::Skip);
        for phase in ["preparing", "interrupted"] {
            assert_eq!(planned(phase, |_| {}).0, StartupPlan::Skip, "{phase}");
        }
        for phase in ["awaiting_reboot", "installing"] {
            assert_eq!(planned(phase, |a| a.target = "v3.0.0".into()).0, StartupPlan::Skip, "{phase}");
        }
    }

    #[test]
    fn an_unclean_restart_is_migrated_until_it_worked_once() {
        for phase in ["installing", "awaiting_reboot"] {
            let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
            let mut a = Attempt::new("boot-1", "cycle", "v1.0.0", "v2.0.0");
            a.phase = phase.into();
            a.binary_sha256 = "new-program".into();
            save(&p, &a).unwrap();
            // The migration fails on the first start and works on the second.
            for (boot, migrated, next) in [("boot-2", false, true), ("boot-3", true, false)] {
                let plan = startup_plan(&p, boot, || Ok("new-program".into()), "v2.0.0");
                assert_eq!(plan, StartupPlan::Finish, "{phase} {boot}");
                // A marker left from when v2.0.0 was installed before says nothing.
                assert!(!plan.trusts_marker());
                let mut a = load(&p).unwrap().unwrap();
                assert!(a.settle(boot, true, "v2.0.0", migrated));
                assert_eq!((a.phase.as_str(), a.installed), ("interrupted", next), "{phase} {boot}");
                save(&p, &a).unwrap();
            }
            assert_eq!(startup_plan(&p, "boot-4", || Ok("new-program".into()), "v2.0.0"), StartupPlan::Ordinary);
            assert!(!load(&p).unwrap().unwrap().settle("boot-4", true, "v2.0.0", false));
        }
        assert!(StartupPlan::Ordinary.trusts_marker() && !StartupPlan::Verify.trusts_marker());
        // Cut off before all files were there: nothing to finish.
        for (matches, version) in [(false, "v2.0.0"), (true, "v1.0.0")] {
            let mut a = Attempt::new("boot-1", "cycle", "v1.0.0", "v2.0.0");
            a.phase = "installing".into();
            a.settle("boot-2", matches, version, false);
            assert!(a.phase == "interrupted" && !a.installed);
        }
    }

    #[tokio::test]
    async fn installed_files_are_recorded_before_the_receipt_is_armed() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        let mut a = Attempt::new("boot", "cycle", "v1.0.0", "v2.0.0");
        a.phase = "installing".into(); save(&p, &a).unwrap();
        installed(&p, &mut a, async {
            assert_eq!(load(&p).unwrap().unwrap().phase, "awaiting_reboot");
            anyhow::bail!("no systemd")
        }).await;
        assert!(load(&p).unwrap().unwrap().restart_unconfirmed);
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_saved_does_not_stop_the_restart() {
        // A file where the folder should be: every save fails.
        let d = tempfile::tempdir().unwrap(); std::fs::write(d.path().join("full"), "").unwrap();
        let p = d.path().join("full/attempt.json");
        let mut a = Attempt::new("boot", "cycle", "v1.0.0", "v2.0.0");
        assert!(save(&p, &a).is_err());
        let armed = std::cell::Cell::new(false);
        installed(&p, &mut a, async { armed.set(true); Ok(()) }).await;
        expect_no_receipt(&p, &a).await;
        assert!(armed.get() && a.phase == "awaiting_reboot");
    }

    #[test]
    fn a_settled_update_leaves_the_migration_to_its_marker() {
        assert_eq!(planned("verified", |_| {}).0, StartupPlan::Ordinary);
        assert_eq!(planned("failed", |a| a.target = "v3.0.0".into()).0, StartupPlan::Ordinary);
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        assert_eq!(startup_plan(&p, "b", || Ok(String::new()), "v2.0.0"), StartupPlan::Ordinary);
        std::fs::write(&p, "damaged").unwrap();
        assert_eq!(startup_plan(&p, "b", || Ok(String::new()), "v2.0.0"), StartupPlan::Skip);
    }

    #[test]
    fn a_record_from_an_earlier_version_still_loads() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("attempt.json");
        let mut v = serde_json::to_value(Attempt::new("a", "c", "v1.0.0", "v2.0.0")).unwrap();
        for key in ["installed", "restart_unconfirmed", "finished", "cut_off_starts", "given_up", "installs", "stopped"] { v.as_object_mut().unwrap().remove(key); }
        std::fs::write(&p, v.to_string()).unwrap();
        let a = load(&p).unwrap().unwrap();
        assert!(!a.installed && !a.restart_unconfirmed && !a.finished && a.cut_off_starts == 0);
        assert!(a.given_up.is_empty() && a.installs == 0 && !a.stopped_trying("v2.0.0") && !a.stopped_trying(""));
    }
}
