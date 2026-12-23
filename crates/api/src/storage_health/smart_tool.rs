//! Installs smartmontools (`smartctl`) on a Pi that doesn't have it, so the
//! drive health percentage (`disk_wear`) works without the owner doing
//! anything. Setup and the image build install it; a Pi set up before that
//! gets it from here after its next update.
//!
//! - Only once setup has finished (setup installs it itself), never while
//!   setup, an archive, or a Settings > Updates check or install runs: it
//!   takes the same apt busy flag (`system_packages::Busy`), so those wait
//!   for it and it waits for them.
//! - First try 5 minutes after boot (the network is likely up by then) and
//!   at least a minute after the server started; then at most every 6 hours
//!   until it works, or every 30 minutes while the Pi was offline. The last
//!   try is kept in `/mutable`, so restarts don't reset that.
//! - apt's lists and downloads go to their own folder on the footage
//!   partition (`/backingfiles/apt-smartmontools`), so a Settings > Updates
//!   check's lists are left alone; the folder is removed after every try.
//! - Steps: `apt-get update` and a download of the package, with the system
//!   partition read-only (these can be stopped when they take too long);
//!   then, with it writable and the car asked to stay awake, `dpkg
//!   --configure -a` (finishes an install a power cut interrupted) and the
//!   install from the download. dpkg is never stopped part way. Last,
//!   `systemctl disable smartmontools.service`: Sentry USB reads SMART
//!   itself, rarely, and smartd would poll the drives.
//! - A failure is logged and shown on the drive health line; the owner is
//!   never alerted for it.
//!
//! Turned off with `export AUTO_INSTALL_SMARTMONTOOLS=no` in sentryusb.conf.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::keep_awake::KeepAwakeManager;
use crate::system_packages;

const PACKAGE: &str = "smartmontools";
const CONFIG_KEY: &str = "AUTO_INSTALL_SMARTMONTOOLS";
/// apt's lists and downloads for this install only, on the footage partition.
const WORK_DIR: &str = "/backingfiles/apt-smartmontools";
/// The last try, kept across restarts.
const STATE_FILE: &str = "/mutable/system-packages/smartmontools.json";
/// The first try waits until the Pi has been up this long...
const FIRST_AFTER_BOOT: Duration = Duration::from_secs(5 * 60);
/// ...and the server this long (a server restarted by an update long after
/// boot tries soon, but not in the middle of starting up).
const FIRST_AFTER_START: Duration = Duration::from_secs(60);
/// After a failed try.
const RETRY_EVERY: Duration = Duration::from_secs(6 * 3600);
/// After a try that failed because the Pi was offline.
const RETRY_OFFLINE: Duration = Duration::from_secs(30 * 60);
/// How often the conditions are looked at again.
const TICK: Duration = Duration::from_secs(60);
/// `apt-get update`, and the download: stopped (safely, the system
/// partition is read-only then) when they take longer.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(8 * 60);
/// dpkg is never stopped; past this it is only logged.
const SLOW_WARNING: Duration = Duration::from_secs(40 * 60);
/// How long the car is asked to stay awake around the install.
const KEEP_AWAKE: Duration = Duration::from_secs(15 * 60);
const KEEP_AWAKE_MODE: &str = "disk-health-tool";

/// What the scheduler looks at on each tick.
#[derive(Clone, Copy, Debug)]
pub struct Inputs {
    /// Not turned off in sentryusb.conf.
    pub enabled: bool,
    /// smartctl is there.
    pub installed: bool,
    /// apt-get and the footage partition are there.
    pub apt_available: bool,
    /// Setup has finished on this Pi (it installs smartmontools itself).
    pub setup_finished: bool,
    pub since_boot: Duration,
    pub since_start: Duration,
    /// Time since the last try ended, if there was one.
    pub since_last_try: Option<Duration>,
    /// The last try failed because the Pi was offline.
    pub last_try_offline: bool,
    pub archiving: bool,
    pub setup_running: bool,
    /// A Settings > Updates check or install (or another apt run) is going on.
    pub packages_busy: bool,
    /// A Sentry USB self-update is installing (it ends in a reboot).
    pub update_running: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Installed, turned off, no apt, or setup not finished: nothing to do.
    NotNeeded,
    /// Too soon after boot or start, or after the last try.
    NotYet,
    /// It's time, but something else is running; asked again next tick.
    Blocked(&'static str),
    Try,
}

/// Whether to try the install now.
pub fn decide(i: &Inputs) -> Verdict {
    if i.installed || !i.enabled || !i.apt_available {
        return Verdict::NotNeeded;
    }
    if i.setup_running {
        return Verdict::Blocked("setup is running");
    }
    if !i.setup_finished {
        return Verdict::NotNeeded;
    }
    let due = match i.since_last_try {
        Some(since) => since >= if i.last_try_offline { RETRY_OFFLINE } else { RETRY_EVERY },
        None => i.since_boot >= FIRST_AFTER_BOOT && i.since_start >= FIRST_AFTER_START,
    };
    if !due {
        return Verdict::NotYet;
    }
    if i.archiving {
        return Verdict::Blocked("an archive is running");
    }
    if i.packages_busy {
        return Verdict::Blocked("a package check or install is running");
    }
    if i.update_running {
        return Verdict::Blocked("a Sentry USB update is installing");
    }
    Verdict::Try
}

/// Time since the last try: this run's own clock when it tried, else the
/// saved wall-clock time. A saved time in the future (the clock went back,
/// or was wrong when it was saved) doesn't count.
pub fn since_last_try(this_run: Option<Duration>, saved_unix: Option<i64>, now_unix: i64) -> Option<Duration> {
    if this_run.is_some() {
        return this_run;
    }
    let ago = now_unix.checked_sub(saved_unix?)?;
    u64::try_from(ago).ok().map(Duration::from_secs)
}

/// Whether apt's error means the Pi couldn't reach the package servers.
pub fn looks_offline(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    [
        "temporary failure resolving",
        "could not resolve",
        "could not connect",
        "network is unreachable",
        "connection timed out",
        "connection refused",
        "no route to host",
        "unable to connect",
    ]
    .iter()
    .any(|s| e.contains(s))
}

/// The last try, in `STATE_FILE`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct Saved {
    /// Unix seconds.
    last_try: i64,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    offline: bool,
}

fn read_saved() -> Option<Saved> {
    std::fs::read_to_string(STATE_FILE).ok().and_then(|s| serde_json::from_str(&s).ok())
}

fn write_saved(s: Option<&Saved>) {
    match s {
        Some(s) => {
            let _ = std::fs::create_dir_all(std::path::Path::new(STATE_FILE).parent().unwrap_or(std::path::Path::new("/")));
            if let Ok(text) = serde_json::to_string(s) {
                let tmp = format!("{STATE_FILE}.tmp");
                if std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, STATE_FILE)).is_err() {
                    warn!("[disk-health] could not save the smartmontools install state");
                }
            }
        }
        None => {
            let _ = std::fs::remove_file(STATE_FILE);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
enum Status {
    #[default]
    Idle,
    Installing,
    Failed(String),
}

fn status() -> &'static Mutex<Status> {
    static S: std::sync::OnceLock<Mutex<Status>> = std::sync::OnceLock::new();
    S.get_or_init(|| Mutex::new(Status::Idle))
}

fn set_status(s: Status) {
    if let Ok(mut g) = status().lock() {
        *g = s;
    }
}

/// `{state: installed|missing|installing|failed, error?, auto}` for the
/// disk health API.
pub fn tool_json(installed: bool) -> Value {
    let auto = enabled();
    if installed {
        return json!({"state": "installed", "auto": auto});
    }
    match status().lock().map(|g| g.clone()).unwrap_or_default() {
        Status::Installing => json!({"state": "installing", "auto": auto}),
        Status::Failed(e) => json!({"state": "failed", "error": e, "auto": auto}),
        Status::Idle => json!({"state": "missing", "auto": auto}),
    }
}

/// Off only with an active `AUTO_INSTALL_SMARTMONTOOLS=no` (or false/0/off)
/// line; a commented-out sample line doesn't count.
fn enabled() -> bool {
    let Ok((active, _)) = sentryusb_config::parse_file(sentryusb_config::find_config_path()) else {
        return true;
    };
    !active
        .get(CONFIG_KEY)
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "no" | "false" | "0" | "off"))
}

/// A failed try: what to show, and whether it was the network.
struct Failure {
    message: String,
    offline: bool,
}

impl Failure {
    fn new(message: String) -> Self {
        let offline = looks_offline(&message);
        Failure { message, offline }
    }
}

/// Starts the scheduler, for the life of the server.
pub fn spawn(keep_awake: Arc<KeepAwakeManager>) {
    tokio::spawn(run(keep_awake));
}

async fn run(keep_awake: Arc<KeepAwakeManager>) {
    let started = tokio::time::Instant::now();
    let mut last_try: Option<tokio::time::Instant> = None;
    let mut saved = read_saved();
    if let Some(s) = &saved {
        // The reason survives a restart; smartctl being there by now (setup
        // re-ran, or the owner installed it) is checked on each tick.
        if let Some(e) = &s.error {
            set_status(Status::Failed(e.clone()));
        }
    }
    let mut last_blocked: Option<&'static str> = None;
    loop {
        tokio::time::sleep(TICK).await;
        let installed = super::disk_wear::smartctl_installed();
        if installed && saved.is_some() {
            saved = None;
            write_saved(None);
            set_status(Status::Idle);
        }
        // Unreadable: wait, as if setup were running.
        let (setup_finished, setup_running) = crate::setup::background_view().unwrap_or((false, true));
        let inputs = Inputs {
            // The config is read only while smartctl is missing.
            enabled: installed || enabled(),
            installed,
            apt_available: system_packages::apt_available(),
            setup_finished,
            since_boot: crate::push_retry::system_uptime(),
            since_start: started.elapsed(),
            since_last_try: since_last_try(
                last_try.map(|t| t.elapsed()),
                saved.as_ref().map(|s| s.last_try),
                chrono::Utc::now().timestamp(),
            ),
            last_try_offline: saved.as_ref().is_some_and(|s| s.offline),
            archiving: crate::drives_handler::is_archiving(),
            setup_running,
            packages_busy: system_packages::busy(),
            update_running: crate::update::update_running(),
        };
        match decide(&inputs) {
            Verdict::Try => {}
            Verdict::Blocked(why) => {
                if last_blocked != Some(why) {
                    info!("[disk-health] smartmontools install waits: {why}");
                    last_blocked = Some(why);
                }
                continue;
            }
            Verdict::NotNeeded | Verdict::NotYet => continue,
        }
        last_blocked = None;
        // Taken here, so a check or an install started from Settings since
        // the tick above still can't run apt alongside. Released only once
        // every apt and dpkg it started has ended.
        let Some(busy) = system_packages::Busy::try_take_for_background() else { continue };
        set_status(Status::Installing);
        info!("[disk-health] installing {PACKAGE} so drive health can be read");
        let result = install(&keep_awake).await;
        drop(busy);
        last_try = Some(tokio::time::Instant::now());
        let now = chrono::Utc::now().timestamp();
        match result {
            Ok(()) if super::disk_wear::smartctl_installed() => {
                info!("[disk-health] {PACKAGE} installed; reading drive health");
                saved = None;
                write_saved(None);
                set_status(Status::Idle);
                super::disk_wear::refresh().await;
            }
            Ok(()) => {
                warn!("[disk-health] {PACKAGE} install finished but smartctl isn't there; trying again in 6 hours");
                let error = "smartctl wasn't found after the install".to_string();
                saved = Some(Saved { last_try: now, error: Some(error.clone()), offline: false });
                write_saved(saved.as_ref());
                set_status(Status::Failed(error));
            }
            Err(f) => {
                let error = short(&f.message);
                if f.offline {
                    warn!("[disk-health] {PACKAGE} install failed, the Pi seems offline ({error}); trying again in 30 minutes");
                } else {
                    warn!("[disk-health] {PACKAGE} install failed: {error}; trying again in 6 hours");
                }
                saved = Some(Saved { last_try: now, error: Some(error.clone()), offline: f.offline });
                write_saved(saved.as_ref());
                set_status(Status::Failed(error));
            }
        }
    }
}

/// One line, at most 200 characters, for the UI.
fn short(e: &str) -> String {
    let line = e.lines().find(|l| !l.trim().is_empty()).unwrap_or("unknown error").trim();
    if line.chars().count() > 200 {
        format!("{}…", line.chars().take(200).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Removes the lists and downloads when dropped, however the try ends.
struct RemoveWhenDone(&'static str);

impl Drop for RemoveWhenDone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0);
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// Runs a command that must not be stopped part way (dpkg): no timeout,
/// only a warning in the log once it has run long.
async fn run_to_end(cmd: tokio::process::Command, what: &'static str) -> anyhow::Result<()> {
    let slow = tokio::spawn(async move {
        tokio::time::sleep(SLOW_WARNING).await;
        warn!("[disk-health] {what} is still running after {} minutes; waiting for it", SLOW_WARNING.as_secs() / 60);
    });
    let r = system_packages::run_to_log(cmd, Duration::MAX, None, |_| {}).await;
    slow.abort();
    r
}

async fn install(keep_awake: &Arc<KeepAwakeManager>) -> Result<(), Failure> {
    let _cleanup = RemoveWhenDone(WORK_DIR);
    for dir in ["lists/partial", "cache/archives/partial"] {
        std::fs::create_dir_all(format!("{WORK_DIR}/{dir}")).map_err(|e| Failure::new(format!("{WORK_DIR}: {e}")))?;
    }

    // Network steps, with the system partition read-only: safe to stop.
    // `--error-on=any`: a list that failed to download is an error, not a
    // warning followed by "Unable to locate package".
    system_packages::run_to_log(system_packages::apt_command_in(WORK_DIR, &strings(&["--error-on=any", "update"])), NETWORK_TIMEOUT, None, |_| {})
        .await
        .map_err(|e| Failure::new(format!("apt-get update failed: {e}")))?;
    // dpkg's lock lives on the read-only system partition; the download
    // only touches this folder, which the busy flag keeps to this run.
    let download = strings(&["-y", "--no-install-recommends", "--download-only", "-oDebug::NoLocking=true", "install", PACKAGE]);
    system_packages::run_to_log(system_packages::apt_command_in(WORK_DIR, &download), NETWORK_TIMEOUT, None, |_| {})
        .await
        .map_err(|e| Failure::new(format!("download failed: {e}")))?;

    // A car going to sleep can cut the Pi's power; dpkg cut off part way is
    // what `dpkg --configure -a` repairs, but a writable system partition
    // shouldn't lose power at all. Not started over the owner's own session.
    let ours = keep_awake.status().await["state"] == "idle";
    if ours {
        keep_awake.start(KEEP_AWAKE_MODE.into(), KEEP_AWAKE).await;
    }
    let result = install_downloaded().await;
    if ours && keep_awake.status().await["mode"] == KEEP_AWAKE_MODE {
        keep_awake.stop().await;
    }
    let _ = sentryusb_shell::run("sync", &[]).await;
    result
}

/// dpkg's part, from the download: never stopped part way.
async fn install_downloaded() -> Result<(), Failure> {
    // Writable only while dpkg runs; read-only again when dropped, after
    // every command below has ended.
    let _writable = sentryusb_config::rootfs::WritableRoot::acquire();

    // Finishes an install that a power cut interrupted; apt refuses to
    // install anything until it has run.
    let mut finish = tokio::process::Command::new("dpkg");
    finish.args(["--configure", "-a", "--force-confdef", "--force-confold"]).env("DEBIAN_FRONTEND", "noninteractive");
    run_to_end(finish, "dpkg --configure -a")
        .await
        .map_err(|e| Failure::new(format!("dpkg --configure -a failed: {e}")))?;

    let args = strings(&[
        "-y",
        "--no-install-recommends",
        "--no-download",
        // Another apt (apt-daily, an SSH session) holding the lock briefly
        // is waited for rather than failing the try.
        "-oDPkg::Lock::Timeout=300",
        "-oDpkg::Options::=--force-confdef",
        "-oDpkg::Options::=--force-confold",
        "-oDpkg::Use-Pty=0",
        "install",
        PACKAGE,
    ]);
    run_to_end(system_packages::apt_command_in(WORK_DIR, &args), "apt-get install smartmontools")
        .await
        .map_err(|e| Failure::new(format!("apt-get install failed: {e}")))?;

    // smartd would poll the drives (and wake sleeping hard drives).
    // smartd.service is an alias of smartmontools.service.
    if let Err(e) = sentryusb_shell::run("systemctl", &["disable", "--now", "smartmontools.service"]).await {
        warn!("[disk-health] could not disable smartmontools.service: {e}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    fn fresh() -> Inputs {
        Inputs {
            enabled: true,
            installed: false,
            apt_available: true,
            since_boot: 10 * MIN,
            since_start: 10 * MIN,
            setup_finished: true,
            since_last_try: None,
            last_try_offline: false,
            archiving: false,
            setup_running: false,
            packages_busy: false,
            update_running: false,
        }
    }

    #[test]
    fn nothing_to_do_when_installed_turned_off_or_without_apt() {
        assert_eq!(decide(&Inputs { installed: true, ..fresh() }), Verdict::NotNeeded);
        assert_eq!(decide(&Inputs { enabled: false, ..fresh() }), Verdict::NotNeeded);
        assert_eq!(decide(&Inputs { apt_available: false, ..fresh() }), Verdict::NotNeeded);
        assert_eq!(decide(&fresh()), Verdict::Try);
    }

    #[test]
    fn the_first_try_waits_five_minutes_after_boot_and_a_minute_after_start() {
        assert_eq!(decide(&Inputs { since_boot: 4 * MIN, ..fresh() }), Verdict::NotYet);
        assert_eq!(decide(&Inputs { since_boot: 5 * MIN, since_start: 5 * MIN, ..fresh() }), Verdict::Try);
        // A server restarted by an update long after boot tries a minute in.
        assert_eq!(decide(&Inputs { since_boot: 600 * MIN, since_start: Duration::from_secs(30), ..fresh() }), Verdict::NotYet);
        assert_eq!(decide(&Inputs { since_boot: 600 * MIN, since_start: MIN, ..fresh() }), Verdict::Try);
        // Unknown uptime reads as long ago.
        assert_eq!(decide(&Inputs { since_boot: Duration::MAX, ..fresh() }), Verdict::Try);
    }

    #[test]
    fn a_failed_try_is_repeated_after_six_hours() {
        let after = |since| decide(&Inputs { since_last_try: Some(since), since_start: 2000 * MIN, ..fresh() });
        assert_eq!(after(MIN), Verdict::NotYet);
        assert_eq!(after(359 * MIN), Verdict::NotYet);
        assert_eq!(after(360 * MIN), Verdict::Try);
        // Once it worked, nothing more.
        assert_eq!(decide(&Inputs { since_last_try: Some(MIN), installed: true, ..fresh() }), Verdict::NotNeeded);
    }

    #[test]
    fn an_offline_try_is_repeated_after_thirty_minutes() {
        let after = |since| {
            decide(&Inputs { since_last_try: Some(since), last_try_offline: true, since_start: 2000 * MIN, ..fresh() })
        };
        assert_eq!(after(29 * MIN), Verdict::NotYet);
        assert_eq!(after(30 * MIN), Verdict::Try);
        assert!(looks_offline("apt-get update failed: Temporary failure resolving 'deb.debian.org'"));
        assert!(looks_offline("Could not connect to archive.raspberrypi.com:80 (1.2.3.4), connection timed out"));
        assert!(!looks_offline("apt-get install failed: Unable to locate package smartmontools"));
        assert!(!looks_offline("Failed to fetch http://deb.debian.org/x  404  Not Found"));
    }

    #[test]
    fn the_last_try_survives_a_restart_but_not_a_clock_jump_back() {
        let now = 1_800_000_000;
        // Saved 2 hours ago: 4 hours still to wait, not a fresh first try.
        assert_eq!(since_last_try(None, Some(now - 7200), now), Some(Duration::from_secs(7200)));
        assert_eq!(decide(&Inputs { since_last_try: since_last_try(None, Some(now - 7200), now), ..fresh() }), Verdict::NotYet);
        // This run's own (monotonic) clock wins once it has tried.
        assert_eq!(since_last_try(Some(MIN), Some(now - 7200), now), Some(MIN));
        // In the future (the clock went back): ignored.
        assert_eq!(since_last_try(None, Some(now + 60), now), None);
        assert_eq!(since_last_try(None, None, now), None);
    }

    #[test]
    fn setup_installs_it_itself() {
        assert_eq!(decide(&Inputs { setup_finished: false, ..fresh() }), Verdict::NotNeeded);
        // Setup running (started elsewhere, or a re-run after it finished).
        assert_eq!(decide(&Inputs { setup_finished: false, setup_running: true, ..fresh() }), Verdict::Blocked("setup is running"));
        assert_eq!(decide(&Inputs { setup_running: true, since_boot: MIN, ..fresh() }), Verdict::Blocked("setup is running"));
    }

    #[test]
    fn archives_setup_and_package_updates_come_first() {
        assert_eq!(decide(&Inputs { archiving: true, ..fresh() }), Verdict::Blocked("an archive is running"));
        assert_eq!(decide(&Inputs { setup_running: true, ..fresh() }), Verdict::Blocked("setup is running"));
        assert_eq!(decide(&Inputs { packages_busy: true, ..fresh() }), Verdict::Blocked("a package check or install is running"));
        // A self-update reboots when it is done: dpkg must not be running then.
        assert_eq!(decide(&Inputs { update_running: true, ..fresh() }), Verdict::Blocked("a Sentry USB update is installing"));
        // Not due yet beats an archive: nothing is logged before it's time.
        assert_eq!(decide(&Inputs { archiving: true, since_boot: MIN, ..fresh() }), Verdict::NotYet);
    }

    // (one test: the flags are process-wide, and tests run side by side)
    #[tokio::test]
    async fn the_busy_flag_is_shared_with_settings_updates_and_the_self_update() {
        let held = system_packages::Busy::try_take_for_background().expect("free");
        assert!(system_packages::busy());
        assert!(system_packages::Busy::try_take_for_background().is_none());
        // A self-update (which reboots) is refused while apt runs, and does
        // not keep its flag set.
        let refused = crate::update::acquire_update().await.err().expect("refused while apt runs");
        assert!(refused.to_string().contains("OS package"), "{refused}");
        assert!(!crate::update::update_running());
        drop(held);
        assert!(!system_packages::busy());
        // And no apt run starts while an update installs.
        crate::update::running_flag().store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(system_packages::Busy::try_take_for_background().is_none());
        assert!(!system_packages::busy());
        // Nor is a USB drive prepared then: the restart would cut it off.
        let request = serde_json::from_value(serde_json::json!({
            "id": "usb-none", "size_bytes": 1, "cam_size": "1100G", "confirm": "ERASE"
        }))
        .unwrap();
        let answer = crate::usb_store::prepare(axum::Json(request)).await;
        assert_eq!(answer.0, axum::http::StatusCode::CONFLICT);
        assert!(answer.1.0.to_string().contains("software update"), "{}", answer.1.0);
        assert!(!crate::usb_store::preparing());
        crate::update::running_flag().store(false, std::sync::atomic::Ordering::SeqCst);
        // And the other way round.
        let slot = crate::usb_store::PreparingSlot::take().expect("free");
        let refused = crate::update::acquire_update().await.err().expect("refused while a drive is prepared");
        assert!(refused.to_string().contains("USB drive"), "{refused}");
        assert!(!crate::update::update_running());
        drop(slot);
    }

    #[test]
    fn errors_are_one_short_line() {
        assert_eq!(short("\nUnable to locate package smartmontools\nmore"), "Unable to locate package smartmontools");
        assert_eq!(short(&"x".repeat(300)).chars().count(), 201);
        assert_eq!(short(""), "unknown error");
    }
}
