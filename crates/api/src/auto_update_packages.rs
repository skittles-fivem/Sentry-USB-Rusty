//! "Install after archiving": Raspberry Pi OS packages, installed by
//! themselves after an archive (Settings > Updates > Operating system).
//!
//! It follows Sentry USB's own automatic update: the same archives, the same
//! questions to the car, and the same conditions for the restart that ends an
//! install. The check and the install are those of the page's buttons
//! (`system_packages.rs`). The archive loop waits for the answer, so no
//! archive, verification or new cycle starts while dpkg runs.
//!
//! One archive takes it as far as the conditions allow; the next one goes on
//! from there: the check, the install, the restart. A failed run is tried
//! again after a day, one that was cut off (a power cut) after the next
//! archive, but only once a day.
use super::*;
use crate::system_packages::{self as os, Install, PackagesState};
use serde::Serialize;

/// "enabled" when on. Off until the owner turns it on.
const SETTING: &str = "auto_install_os_packages";
const RUN_FILE: &str = "/mutable/system-packages/auto.json";
const DAY: i64 = 24 * 60 * 60;

/// The last automatic run, on the card before it does anything.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct Run {
    /// Unix time of the last check, install or failure.
    at: i64,
    /// The check found packages, but the car was no longer ready.
    #[serde(default)]
    waiting: bool,
    /// The run was already one to finish another that was cut off.
    #[serde(default)]
    finishing: bool,
    /// The last install that succeeded: Unix time (0: none yet) and packages.
    #[serde(default)]
    installed_at: i64,
    #[serde(default)]
    installed: usize,
    #[serde(default)]
    waits: Option<Waits>,
}

/// Why the install, or the restart after one, waits for a later archive.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Waits {
    restart: bool,
    reason: String,
}

/// What the page says about automatic installs.
pub(crate) fn for_page(state: &AppState, page: &PackagesState) -> serde_json::Value {
    shown(&load_from(Path::new(RUN_FILE)), enabled(state).unwrap_or(false), page)
}

fn shown(run: &Run, on: bool, page: &PackagesState) -> serde_json::Value {
    // (one for a restart is over once the Pi has restarted)
    let waits = run.waits.as_ref().filter(|w| on && w.restart == (page.state == "restart_needed"));
    serde_json::json!({"installed_at": run.installed_at, "installed": run.installed, "waits": waits})
}

#[derive(Debug, PartialEq)]
enum Next {
    Nothing,
    Check,
    Install,
    Finish,
    Restart,
}

/// What this archive is for. `interrupted`: the last install, automatic or
/// not, was cut off.
fn next(run: &Run, page: &PackagesState, interrupted: bool, now: i64) -> Next {
    // (a time in the future was saved with a wrong clock)
    let within_a_day = (0..DAY).contains(&(now - run.at));
    if page.state == "restart_needed" {
        // The owner's own install waits for the owner's restart.
        return if page.auto_install { Next::Restart } else { Next::Nothing };
    }
    if page.auto_install {
        return if !within_a_day || (interrupted && !run.finishing) { Next::Finish } else { Next::Nothing };
    }
    if interrupted {
        // The owner's, perhaps with a kernel in it: theirs to finish.
        return Next::Nothing;
    }
    if !within_a_day {
        Next::Check
    } else if run.waiting && os::automatic_count(&page.pending) > 0 {
        Next::Install
    } else {
        Next::Nothing
    }
}

/// What a run needs of the Pi. A trait so tests can play it through.
trait Pi: Sync {
    /// Keeps other apt runs and self-updates out until dropped.
    type Apt: Send;
    /// Keeps the Pi as it was found until the restart.
    type Hold: Send;
    fn now(&self) -> i64;
    fn page(&self) -> (PackagesState, bool);
    fn load(&self) -> Run;
    fn save(&self, run: &Run) -> Result<()>;
    /// The setting is on, and the archive and the car allow an install.
    fn ready(&self) -> impl Future<Output = Result<()>> + Send;
    fn take_apt(&self) -> Result<Self::Apt>;
    fn refresh_lists(&self) -> impl Future<Output = Result<()>> + Send;
    fn check(&self) -> impl Future<Output = Result<Vec<os::Pending>>> + Send;
    fn install(&self, kind: Install) -> impl Future<Output = Result<usize>> + Send;
    /// The last look before a restart, as Sentry USB's own update takes it.
    fn hold_for_restart(&self) -> impl Future<Output = Result<Self::Hold>> + Send;
    fn snapshot_running(&self) -> bool;
    /// Returns only if the Pi would not restart.
    fn restart(&self) -> impl Future<Output = anyhow::Error> + Send;
}

pub(super) async fn after_archive(state: &AppState, cycle: &Cycle) -> Result<()> {
    if !enabled(state)? || !os::apt_available() {
        return Ok(());
    }
    let result = run(&System { state, cycle }).await;
    if let Err(e) = &result {
        tracing::error!("[auto-update] Raspberry Pi OS packages: {e:#}");
    }
    result
}

fn enabled(state: &AppState) -> Result<bool> {
    Ok(prefs(state)?.get(SETTING).and_then(|v| v.as_str()) == Some("enabled"))
}

/// Not an error: the next archive goes on from here. The page says why.
fn wait<P: Pi>(pi: &P, restart: bool, reason: &anyhow::Error) {
    let what = if restart { "the restart" } else { "the install" };
    tracing::info!("[auto-update] Raspberry Pi OS packages: {what} waits for a later archive: {reason:#}");
    let run = pi.load();
    let waits = Some(Waits { restart, reason: reason.to_string() });
    if run.waits != waits {
        note(pi, &Run { waits, ..run });
    }
}

/// Saves what is only for the page.
fn note<P: Pi>(pi: &P, run: &Run) {
    if let Err(e) = pi.save(run) {
        tracing::warn!("[auto-update] Raspberry Pi OS packages: {e:#}");
    }
}

async fn run<P: Pi>(pi: &P) -> Result<()> {
    let (page, interrupted) = pi.page();
    let last = pi.load();
    let next = next(&last, &page, interrupted, pi.now());
    if next == Next::Nothing {
        if last.waits.is_some() {
            note(pi, &Run { waits: None, ..last });
        }
        return Ok(());
    }
    if let Err(reason) = pi.ready().await {
        wait(pi, next == Next::Restart, &reason);
        return Ok(());
    }
    if next == Next::Restart {
        return restart(pi).await;
    }
    let apt = match pi.take_apt() {
        Ok(apt) => apt,
        Err(reason) => {
            wait(pi, false, &reason);
            return Ok(());
        }
    };
    let result = install(pi, next, &page).await;
    if result.is_err() {
        // A day from the failure, not from the start.
        pi.save(&Run { at: pi.now(), waiting: false, ..pi.load() })?;
    }
    drop(apt);
    if result? { restart(pi).await } else { Ok(()) }
}

/// The check and the install; whether something was installed.
async fn install<P: Pi>(pi: &P, next: Next, page: &PackagesState) -> Result<bool> {
    let finishing = next == Next::Finish;
    // Saved first: a power cut must not make the next archive start over.
    pi.save(&Run { at: pi.now(), waiting: false, finishing, waits: None, ..pi.load() })?;
    if next == Next::Check {
        let found = os::automatic_count(&pi.check().await?);
        if found == 0 {
            tracing::info!("[auto-update] Raspberry Pi OS packages: nothing to install automatically");
            return Ok(false);
        }
        // The car may have left during the check.
        if let Err(reason) = pi.ready().await {
            wait(pi, false, &reason);
            pi.save(&Run { waiting: true, ..pi.load() })?;
            return Ok(false);
        }
    }
    // What is left of an older install may no longer be on the servers.
    if finishing && !(0..DAY).contains(&(pi.now() - page.checked_at)) {
        pi.refresh_lists().await?;
    }
    tracing::info!("[auto-update] Raspberry Pi OS packages: {}", if finishing { "finishing the last install" } else { "installing" });
    let installed = pi.install(if finishing { Install::FinishAutomatic } else { Install::Automatic }).await?;
    tracing::info!("[auto-update] Raspberry Pi OS packages: {installed} installed");
    note(pi, &Run { installed_at: pi.now(), installed, ..pi.load() });
    Ok(true)
}

/// The system partition stays writable until then.
async fn restart<P: Pi>(pi: &P) -> Result<()> {
    let hold = match pi.hold_for_restart().await {
        Ok(_) if pi.snapshot_running() => Err(anyhow::anyhow!("A snapshot is being made")),
        held => held,
    };
    match hold {
        // Held until the Pi goes down.
        Ok(_hold) => Err(pi.restart().await),
        Err(reason) => {
            wait(pi, true, &reason);
            Ok(())
        }
    }
}

struct System<'a> {
    state: &'a AppState,
    cycle: &'a Cycle,
}

impl Pi for System<'_> {
    type Apt = (os::Running, sentryusb_config::health_hold::Hold);
    type Hold = (crate::update::UpdateGuard, sentryusb_drives::archive_control::UpdateWorkGuard,
        sentryusb_drives::archive_mount_lock::ArchiveMountGuard);

    fn now(&self) -> i64 {
        chrono::Utc::now().timestamp()
    }
    fn page(&self) -> (PackagesState, bool) {
        (os::current_state(), os::install_interrupted())
    }
    fn load(&self) -> Run {
        load_from(Path::new(RUN_FILE))
    }
    fn save(&self, run: &Run) -> Result<()> {
        save_to(Path::new(RUN_FILE), run)
    }
    async fn ready(&self) -> Result<()> {
        ensure!(enabled(self.state)?, "Install after archiving was turned off");
        still_eligible(self.state, self.cycle).await?;
        let (config, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path())?;
        car_is_ready(Path::new("/root/.ble/paired").try_exists()?, sentry_keep_awake(&config),
            ble("sentry-state"), ble("drive-state"), &ble_asleep, plugged_in_now).await
    }
    fn take_apt(&self) -> Result<Self::Apt> {
        let running = os::take_running().map_err(anyhow::Error::msg)?;
        // No stuck-Pi restart in the middle of dpkg.
        Ok((running, sentryusb_config::health_hold::take("os-packages", Duration::from_secs(30 * 60))))
    }
    async fn refresh_lists(&self) -> Result<()> {
        os::refresh_lists().await
    }
    async fn check(&self) -> Result<Vec<os::Pending>> {
        os::run_check(&self.state.hub).await
    }
    async fn install(&self, kind: Install) -> Result<usize> {
        os::run_whole_install(&self.state.hub, &self.state.keep_awake, kind).await
    }
    async fn hold_for_restart(&self) -> Result<Self::Hold> {
        let update = crate::update::acquire_update().await?;
        let work = sentryusb_drives::archive_control::UpdateWorkGuard::try_acquire().context("Background work is still active")?;
        let (config, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path())?;
        final_install_gate(Path::new("/root/.ble/paired").try_exists()?, sentry_keep_awake(&config), stop_keep_awake(self.cycle),
            ble("sentry-state"), ble("drive-state"), ble_asleep, plugged_in_now, still_eligible(self.state, self.cycle)).await?;
        Ok((update, work, lock_cycle(self.cycle).await?))
    }
    fn snapshot_running(&self) -> bool {
        use sentryusb_config::stores::Store;
        [Store::Sd, Store::Usb].into_iter().any(sentryusb_gadget::snapshot::snapshots_dir_busy_for)
    }
    async fn restart(&self) -> anyhow::Error {
        tracing::info!("[auto-update] Raspberry Pi OS packages: restarting to finish the install");
        crate::update_restart::restart(async {}).await
    }
}

fn load_from(path: &Path) -> Run {
    std::fs::read(path).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default()
}

fn save_to(path: &Path, run: &Run) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(path.parent().context("no folder")?)?;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(run)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path).context("Could not save the last automatic package install")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const NOW: i64 = 1_800_000_000;
    const HOUR: i64 = 3600;

    fn pending(names: &[&str]) -> Vec<os::Pending> {
        names.iter().map(|n| os::Pending { name: n.to_string(), from: "1".into(), to: "2".into(), boot: os::is_boot_package(n) }).collect()
    }

    fn page(state: &str, auto_install: bool) -> PackagesState {
        PackagesState { state: state.into(), auto_install, checked_at: NOW - HOUR, ..PackagesState::default() }
    }

    /// A Pi and a car that do as told and write down what was asked of them.
    struct Fake {
        now: i64,
        page: PackagesState,
        interrupted: bool,
        saved: Mutex<Run>,
        /// Answers of `ready`, first to last; ready once they are used up.
        ready: Mutex<Vec<Result<(), &'static str>>>,
        apt_busy: bool,
        found: Result<Vec<os::Pending>, &'static str>,
        install: Result<usize, &'static str>,
        restart_allowed: bool,
        snapshot: bool,
        apt_held: std::sync::Arc<Mutex<bool>>,
        did: Mutex<Vec<String>>,
    }

    struct Apt(std::sync::Arc<Mutex<bool>>);
    impl Drop for Apt {
        fn drop(&mut self) {
            *self.0.lock().unwrap() = false;
        }
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                now: NOW,
                page: page("idle", false),
                interrupted: false,
                saved: Mutex::default(),
                ready: Mutex::default(),
                apt_busy: false,
                found: Ok(pending(&["openssl", "linux-image-rpi-2712"])),
                install: Ok(1),
                restart_allowed: true,
                snapshot: false,
                apt_held: Default::default(),
                did: Mutex::default(),
            }
        }
        fn note(&self, what: &str) {
            self.did.lock().unwrap().push(what.into());
        }
        /// What one archive led to.
        async fn archive(&self) -> (Vec<String>, Result<()>) {
            let result = run(self).await;
            assert!(!*self.apt_held.lock().unwrap());
            (std::mem::take(&mut self.did.lock().unwrap()), result)
        }
    }

    impl Pi for Fake {
        type Apt = Apt;
        type Hold = ();
        fn now(&self) -> i64 { self.now }
        fn page(&self) -> (PackagesState, bool) { (self.page.clone(), self.interrupted) }
        fn load(&self) -> Run { self.saved.lock().unwrap().clone() }
        fn save(&self, run: &Run) -> Result<()> {
            *self.saved.lock().unwrap() = run.clone();
            Ok(())
        }
        async fn ready(&self) -> Result<()> {
            let mut answers = self.ready.lock().unwrap();
            if answers.is_empty() { Ok(()) } else { answers.remove(0).map_err(anyhow::Error::msg) }
        }
        fn take_apt(&self) -> Result<Apt> {
            ensure!(!self.apt_busy, "Sentry USB is installing smartmontools");
            *self.apt_held.lock().unwrap() = true;
            Ok(Apt(self.apt_held.clone()))
        }
        async fn refresh_lists(&self) -> Result<()> {
            self.note("refresh");
            Ok(())
        }
        async fn check(&self) -> Result<Vec<os::Pending>> {
            assert!(*self.apt_held.lock().unwrap());
            assert_eq!(self.load().at, self.now, "saved before it starts");
            self.note("check");
            self.found.clone().map_err(anyhow::Error::msg)
        }
        async fn install(&self, kind: Install) -> Result<usize> {
            assert!(*self.apt_held.lock().unwrap());
            assert_eq!(self.load().at, self.now, "saved before it starts");
            self.note(&format!("{kind:?}"));
            self.install.map_err(anyhow::Error::msg)
        }
        async fn hold_for_restart(&self) -> Result<()> {
            assert!(!*self.apt_held.lock().unwrap(), "the update lock would be refused");
            ensure!(self.restart_allowed, "Vehicle is not confirmed in Park");
            Ok(())
        }
        fn snapshot_running(&self) -> bool { self.snapshot }
        async fn restart(&self) -> anyhow::Error {
            self.note("restart");
            anyhow::anyhow!("still up")
        }
    }

    #[test]
    fn the_next_step_follows_from_what_the_last_archive_left() {
        let ran = |hours: i64| Run { at: NOW - hours * HOUR, ..Run::default() };
        let of = |run: &Run, page: &PackagesState, interrupted| next(run, page, interrupted, NOW);
        let idle = page("idle", false);
        // One check a day.
        assert_eq!(of(&Run::default(), &idle, false), Next::Check);
        assert_eq!(of(&ran(23), &idle, false), Next::Nothing);
        assert_eq!(of(&ran(24), &idle, false), Next::Check);
        assert_eq!(of(&ran(-48), &idle, false), Next::Check, "saved with a wrong clock");
        // Found, but the car had left.
        let waiting = Run { waiting: true, ..ran(2) };
        let found = PackagesState { pending: pending(&["openssl"]), ..idle.clone() };
        assert_eq!(of(&waiting, &found, false), Next::Install);
        assert_eq!(of(&waiting, &idle, false), Next::Nothing, "the owner installed them");
        let kernel = PackagesState { pending: pending(&["linux-image-rpi-2712"]), ..idle };
        assert_eq!(of(&waiting, &kernel, false), Next::Nothing);
        // Only an automatic install is restarted automatically.
        assert_eq!(of(&ran(1), &page("restart_needed", true), false), Next::Restart);
        assert_eq!(of(&ran(90), &page("restart_needed", false), false), Next::Nothing);
        // A failed install: a day later.
        assert_eq!(of(&ran(23), &page("failed", true), false), Next::Nothing);
        assert_eq!(of(&ran(25), &page("failed", true), false), Next::Finish);
        // A power cut: after the next archive, but not over and over.
        assert_eq!(of(&ran(1), &page("failed", true), true), Next::Finish);
        let again = Run { finishing: true, ..ran(1) };
        assert_eq!(of(&again, &page("failed", true), true), Next::Nothing);
        assert_eq!(of(&Run { finishing: true, ..ran(25) }, &page("failed", true), true), Next::Finish);
        // The owner's own install that was cut off is left to the owner.
        assert_eq!(of(&ran(90), &page("failed", false), true), Next::Nothing);
    }

    #[tokio::test]
    async fn one_archive_checks_installs_and_restarts() {
        let pi = Fake::new();
        let (did, result) = pi.archive().await;
        assert_eq!(did, ["check", "Automatic", "restart"]);
        assert!(result.is_err(), "it did not restart");
        assert_eq!(pi.load(), Run { at: NOW, installed_at: NOW, installed: 1, ..Run::default() });
    }

    #[tokio::test]
    async fn only_the_kernel_pending_installs_nothing() {
        let pi = Fake { found: Ok(pending(&["linux-image-rpi-2712", "rpi-eeprom", "linux-dtb-current-rockchip64"])), ..Fake::new() };
        let (did, result) = pi.archive().await;
        assert_eq!(did, ["check"]);
        result.unwrap();
        assert!(pi.archive().await.0.is_empty(), "not checked again today");
    }

    #[tokio::test]
    async fn nothing_starts_while_the_car_is_not_ready_or_apt_is_busy() {
        let pi = Fake { ready: Mutex::new(vec![Err("Vehicle is not parked")]), ..Fake::new() };
        let (did, result) = pi.archive().await;
        assert!(did.is_empty() && result.is_ok());
        let waits = Some(Waits { restart: false, reason: "Vehicle is not parked".into() });
        assert_eq!(pi.load(), Run { waits, ..Run::default() }, "the next archive tries again");
        assert_eq!(pi.archive().await.0[0], "check");
        assert_eq!(pi.load().waits, None, "it no longer waits");

        let busy = Fake { apt_busy: true, ..Fake::new() };
        let (did, result) = busy.archive().await;
        assert!(did.is_empty() && result.is_ok());
        assert_eq!(busy.load().at, 0);
    }

    #[tokio::test]
    async fn a_car_that_leaves_during_the_check_gets_the_install_later_without_another() {
        let mut pi = Fake { ready: Mutex::new(vec![Ok(()), Err("Archive is no longer reachable")]), ..Fake::new() };
        let (did, result) = pi.archive().await;
        assert_eq!(did, ["check"]);
        result.unwrap();
        pi.now += 2 * HOUR;
        pi.page.pending = pending(&["openssl"]);
        assert_eq!(pi.archive().await.0, ["Automatic", "restart"]);
    }

    #[tokio::test]
    async fn a_failure_is_reported_and_not_repeated_for_a_day() {
        let mut pi = Fake { found: Err("Check failed: Temporary failure resolving 'deb.debian.org'"), ..Fake::new() };
        let (did, result) = pi.archive().await;
        assert_eq!(did, ["check"]);
        assert!(result.unwrap_err().to_string().contains("resolving"));
        pi.page = page("failed", false);
        pi.now += 23 * HOUR;
        assert!(pi.archive().await.0.is_empty());
        pi.now += 2 * HOUR;
        assert_eq!(pi.archive().await.0, ["check"]);

        let mut pi = Fake { install: Err("Install failed: No space left"), ..Fake::new() };
        let (did, result) = pi.archive().await;
        assert_eq!(did, ["check", "Automatic"], "no restart");
        assert!(result.is_err());
        pi.page = page("failed", true);
        pi.now += 23 * HOUR;
        assert!(pi.archive().await.0.is_empty());
        // Finished with fresh lists by then.
        pi.now += 2 * HOUR;
        assert_eq!(pi.archive().await.0, ["refresh", "FinishAutomatic"]);
    }

    #[tokio::test]
    async fn an_install_cut_off_by_a_power_cut_is_finished_after_the_next_archive() {
        let pi = Fake { page: page("failed", true), interrupted: true, install: Ok(0), ..Fake::new() };
        pi.save(&Run { at: NOW - HOUR, ..Run::default() }).unwrap();
        assert_eq!(pi.archive().await.0, ["FinishAutomatic", "restart"]);
        assert!(pi.load().finishing);
        // Cut off again: not before tomorrow.
        assert!(pi.archive().await.0.is_empty());
    }

    #[tokio::test]
    async fn the_restart_waits_for_the_car_and_for_a_snapshot() {
        let mut pi = Fake { page: page("restart_needed", true), restart_allowed: false, ..Fake::new() };
        let (did, result) = pi.archive().await;
        assert!(did.is_empty() && result.is_ok());
        (pi.restart_allowed, pi.snapshot) = (true, true);
        let (did, result) = pi.archive().await;
        assert!(did.is_empty() && result.is_ok());
        pi.snapshot = false;
        *pi.ready.lock().unwrap() = vec![Err("Archive cycle no longer eligible for automatic update")];
        assert!(pi.archive().await.0.is_empty());
        assert_eq!(pi.archive().await.0, ["restart"]);
    }

    #[test]
    fn the_page_says_what_waits_and_what_was_installed() {
        let run = Run { installed_at: NOW, installed: 3, waits: Some(Waits { restart: true, reason: "Vehicle is not parked".into() }), ..Run::default() };
        let v = shown(&run, true, &page("restart_needed", true));
        assert_eq!(v["waits"], serde_json::json!({"restart": true, "reason": "Vehicle is not parked"}));
        // Restarted since, by whoever: only the result is left.
        let v = shown(&run, true, &page("idle", false));
        assert_eq!((v["waits"].is_null(), v["installed"].as_u64(), v["installed_at"].as_i64()), (true, Some(3), Some(NOW)));
        assert!(shown(&run, false, &page("restart_needed", true))["waits"].is_null(), "turned off");
    }

    #[tokio::test]
    async fn a_reason_to_wait_is_forgotten_once_nothing_waits() {
        let pi = Fake::new();
        pi.save(&Run { at: NOW - HOUR, waits: Some(Waits { restart: true, reason: "x".into() }), ..Run::default() }).unwrap();
        assert!(pi.archive().await.0.is_empty());
        assert_eq!(pi.load(), Run { at: NOW - HOUR, ..Run::default() });
    }

    #[test]
    fn the_last_run_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("system-packages/auto.json");
        assert_eq!(load_from(&path), Run::default());
        let run = Run { at: NOW, waiting: true, finishing: true, installed_at: 5, installed: 2, waits: Some(Waits { restart: true, reason: "x".into() }) };
        save_to(&path, &run).unwrap();
        assert_eq!(load_from(&path), run);
        std::fs::write(&path, "half a fi").unwrap();
        assert_eq!(load_from(&path), Run::default());
    }

    #[test]
    fn its_lines_go_to_the_update_log() {
        assert!(crate::update_log::is_update_target(module_path!().strip_suffix("::tests").unwrap()));
    }
}
