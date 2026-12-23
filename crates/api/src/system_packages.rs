//! Operating-system package updates (apt), from Settings > Updates.
//!
//! Checking never unlocks the system partition: apt's package lists and its
//! download cache are pointed at the footage partition, which is writable and
//! has the room (a full upgrade can be a few hundred megabytes, more than
//! `/mutable` holds).
//!
//! Installing does unlock it, for as long as dpkg runs. Packages replace
//! libraries that running programs still have open, so the partition often
//! cannot be locked again until those programs restart; the install therefore
//! always ends by asking for a restart, and the lock comes back with it.
//!
//! Packages that can stop the Pi from starting or from reaching the network
//! (kernel, device firmware, boot firmware) are a separate, opt-in group. The
//! Wi-Fi firmware Sentry USB installs itself is pinned with `dpkg-divert`
//! (see `wifi_firmware`), so upgrading `firmware-brcm80211` leaves it alone.
//!
//! A power cut mid-install leaves dpkg half done. Every install starts with
//! `dpkg --configure -a`, so running it again finishes what was interrupted.
//! An automatic one also fetches what the unpacked packages still lack
//! (`apt --fix-broken install`), since nobody is there to do it.
//!
//! With "Install after archiving" on, `auto_update_packages.rs` runs the same
//! check and install after an archive, never for the kernel and firmware.

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{info, warn};

use crate::router::AppState;

/// apt's lists and downloads: on the footage partition, never the system one.
const WORK_DIR: &str = "/backingfiles/apt";
const STATE_DIR: &str = "/mutable/system-packages";
const STATE_FILE: &str = "/mutable/system-packages/state.json";
const LOG_FILE: &str = "/mutable/system-packages/last.log";
/// The kernel and firmware packages an install has put on hold, written
/// before the hold and removed once it is released: an install cut off
/// part way (power cut, restart) leaves them here, and the next check or
/// install releases them (else they would pass for the owner's own holds).
const HELD_FILE: &str = "/mutable/system-packages/held-by-install";
/// Where dpkg looks for programs first during an automatic install (see [`keep_initramfs`]).
const KEEP_INITRAMFS_DIR: &str = "/mutable/system-packages/bin";
/// How long the car is asked to stay awake for an install (ended as soon as
/// the install is: only a session the install started itself).
const KEEP_AWAKE: Duration = Duration::from_secs(2 * 60 * 60);
/// The keep-awake mode of an install.
const KEEP_AWAKE_MODE: &str = "system-update";
const CHECK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// When a dpkg step (never stopped part way) is logged as slow.
const SLOW_WARNING: Duration = Duration::from_secs(40 * 60);
/// A check older than this is forgotten and its lists deleted: they take
/// footage space, and what they say is pending is out of date by then.
const CHECK_KEPT: i64 = 24 * 60 * 60;

/// One apt run at a time: a Settings > Updates check or install, or the
/// background install of a package Sentry USB needs (see [`Busy`]).
pub(crate) static RUNNING: AtomicBool = AtomicBool::new(false);
/// Set while the busy flag is held by a background install, so a check
/// or install from Settings can say what it is waiting for.
static BACKGROUND: AtomicBool = AtomicBool::new(false);

/// Holds the apt busy flag that the Settings > Updates check and install
/// also take, so a background install and those never run apt together.
/// Released when dropped.
pub(crate) struct Busy(());

impl Busy {
    /// None while a check or an install (from Settings or another
    /// background install) is running.
    pub(crate) fn try_take_for_background() -> Option<Busy> {
        if !take_unless(&RUNNING, crate::update::running_flag()) {
            return None;
        }
        BACKGROUND.store(true, Ordering::SeqCst);
        Some(Busy(()))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BACKGROUND.store(false, Ordering::SeqCst);
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// Sets `own` unless it or `other` is set. Each side sets its own flag first
/// and only then looks at the other's, so of two started together at least
/// one sees the other and backs off. apt runs and a Sentry USB self-update
/// (which reboots when it is done, killing dpkg part way) use it both ways.
pub(crate) fn take_unless(own: &AtomicBool, other: &AtomicBool) -> bool {
    if own.swap(true, Ordering::SeqCst) {
        return false;
    }
    if other.load(Ordering::SeqCst) {
        own.store(false, Ordering::SeqCst);
        return false;
    }
    true
}

/// The busy flag of a check or an install. Released when dropped.
pub(crate) struct Running(());

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// Takes the busy flag for a check or an install, or says why not.
pub(crate) fn take_running() -> Result<Running, &'static str> {
    if take_unless(&RUNNING, crate::update::running_flag()) {
        return Ok(Running(()));
    }
    if crate::update::update_running() && !RUNNING.load(Ordering::SeqCst) {
        return Err("A Sentry USB update is installing. Try again after it restarts.");
    }
    Err(busy_message())
}

/// Whether any apt run (check, install or background install) is going on.
pub(crate) fn busy() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

fn busy_message() -> &'static str {
    if BACKGROUND.load(Ordering::SeqCst) {
        "Sentry USB is installing smartmontools (drive health). Try again in a few minutes."
    } else {
        "A check or an install is already running."
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Pending {
    pub name: String,
    pub from: String,
    pub to: String,
    /// Kernel, device firmware or boot firmware.
    pub boot: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PackagesState {
    /// idle | checking | installing | restart_needed | failed
    pub state: String,
    pub message: String,
    pub progress: u8,
    pub updated_at: i64,
    /// Unix time of the last finished check; 0 before the first.
    pub checked_at: i64,
    pub pending: Vec<Pending>,
    /// The last install was an automatic one, and the restart that finishes
    /// it has not happened yet. A check leaves this as it is.
    #[serde(default)]
    pub auto_install: bool,
    /// The boot an install ended in, which the restart has to end.
    #[serde(default)]
    pub boot_id: Option<String>,
}

impl Default for PackagesState {
    fn default() -> Self {
        PackagesState { state: "idle".into(), message: String::new(), progress: 0, updated_at: 0, checked_at: 0, pending: Vec::new(), auto_install: false, boot_id: None }
    }
}

fn read_state() -> PackagesState {
    std::fs::read_to_string(STATE_FILE).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn write_state(hub: &sentryusb_ws::Hub, s: &PackagesState) {
    let _ = std::fs::create_dir_all(STATE_DIR);
    if let Ok(json) = serde_json::to_string(s) {
        let tmp = format!("{STATE_FILE}.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            let _ = std::fs::rename(&tmp, STATE_FILE);
        }
    }
    hub.broadcast("system_packages_status", s);
}

fn step(hub: &sentryusb_ws::Hub, base: &PackagesState, state: &str, progress: u8, message: &str) -> PackagesState {
    let s = PackagesState {
        state: state.into(),
        message: message.into(),
        progress,
        updated_at: chrono::Utc::now().timestamp(),
        ..base.clone()
    };
    write_state(hub, &s);
    info!("[packages] {state} {progress}% {message}");
    s
}

/// Kernel, device firmware and boot firmware: the packages that can keep the
/// Pi from starting or from joining Wi-Fi.
pub fn is_boot_package(name: &str) -> bool {
    const PREFIXES: [&str; 9] = [
        "linux-image", "linux-headers", "linux-base", "linux-kbuild", "firmware-",
        "raspi-firmware", "raspberrypi-bootloader", "raspberrypi-kernel", "rpi-eeprom",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p)) || matches!(name, "bluez-firmware" | "wireless-regdb")
}

/// What an automatic install leaves for the button: [`is_boot_package`], and
/// what other boards (Armbian) start from.
pub fn never_automatic(name: &str) -> bool {
    const PREFIXES: [&str; 5] = ["linux-dtb", "linux-u-boot", "u-boot", "armbian-firmware", "armbian-bsp"];
    is_boot_package(name) || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// How many of the pending packages an automatic install would upgrade.
pub(crate) fn automatic_count(pending: &[Pending]) -> usize {
    pending.iter().filter(|p| !never_automatic(&p.name)).count()
}

/// The packages in a simulated run, new ones too, that an automatic install
/// must not touch.
fn kept_for_the_button(simulation: &str) -> Vec<&str> {
    simulation
        .lines()
        .filter_map(|l| l.strip_prefix("Inst ")?.split_whitespace().next())
        .filter(|name| never_automatic(name))
        .collect()
}

/// The upgrades in `apt-get -s --with-new-pkgs upgrade` output (what `apt
/// upgrade` does: a kernel update arrives as a new package its meta-package
/// now depends on). An upgrade line reads
/// `Inst name [old] (new origin [arch])`; a line without `[old]` is a newly
/// installed dependency, which is not listed.
pub fn parse_simulation(output: &str) -> Vec<Pending> {
    let mut out: Vec<Pending> = output
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("Inst ")?;
            let (name, rest) = rest.split_once(' ')?;
            let rest = rest.strip_prefix('[')?;
            let (from, rest) = rest.split_once(']')?;
            let to = rest.trim_start().strip_prefix('(')?.split_whitespace().next()?;
            Some(Pending { name: name.to_string(), from: from.to_string(), to: to.to_string(), boot: is_boot_package(name) })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name);
    out
}

/// apt's lists and download cache under `dir` (on the footage partition).
fn apt_dirs_in(dir: &str) -> Vec<String> {
    vec![
        format!("-oDir::State::lists={dir}/lists"),
        format!("-oDir::Cache={dir}/cache"),
        format!("-oDir::Cache::archives={dir}/cache/archives"),
    ]
}

fn apt_command(args: &[String]) -> tokio::process::Command {
    apt_command_in(WORK_DIR, args)
}

/// `apt-get` with its lists and downloads under `dir`, non-interactive.
pub(crate) fn apt_command_in(dir: &str, args: &[String]) -> tokio::process::Command {
    let mut c = tokio::process::Command::new("apt-get");
    c.args(apt_dirs_in(dir)).args(args);
    c.env("DEBIAN_FRONTEND", "noninteractive")
        .env("APT_LISTCHANGES_FRONTEND", "none")
        .env("NEEDRESTART_MODE", "l")
        .env("LC_ALL", "C");
    c
}

pub(crate) fn apt_available() -> bool {
    std::path::Path::new("/usr/bin/apt-get").exists() && std::path::Path::new("/backingfiles").is_dir()
}

/// Runs a command to its end, appending its output to the install log and
/// handing each line to `on_line`.
async fn run_logged(cmd: tokio::process::Command, timeout: Duration, on_line: impl FnMut(&str)) -> anyhow::Result<()> {
    run_to_log(cmd, timeout, Some(LOG_FILE), on_line).await
}

/// Runs a command to its end, appending its output to `log_file` (if any)
/// and handing each line to `on_line`. A failure carries apt's last `E:`
/// line, else its last line on stderr. When `timeout` runs out the command
/// is killed; pass `Duration::MAX` for a step that must never be (dpkg).
pub(crate) async fn run_to_log(
    mut cmd: tokio::process::Command,
    timeout: Duration,
    log_file: Option<&str>,
    mut on_line: impl FnMut(&str),
) -> anyhow::Result<()> {
    use std::io::Write;
    let mut log = log_file.and_then(|f| std::fs::OpenOptions::new().create(true).append(true).open(f).ok());
    // Error lines go to the log as they come, so the live view shows them.
    let mut err_log = log_file.and_then(|f| std::fs::OpenOptions::new().append(true).open(f).ok());
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()?;
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let errors = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut kept = Vec::new();
        while let Ok(Some(l)) = lines.next_line().await {
            if let Some(f) = err_log.as_mut() {
                let _ = writeln!(f, "{l}");
            }
            kept.push(l);
        }
        kept
    });
    let work = async {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if let Some(f) = log.as_mut() {
                let _ = writeln!(f, "{l}");
            }
            on_line(&l);
        }
        child.wait().await
    };
    let status = tokio::time::timeout(timeout, work).await.map_err(|_| anyhow::anyhow!("It took too long and was stopped."))??;
    let errors = errors.await.unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    let last = errors.iter().rev().find(|l| l.starts_with("E:")).or(errors.last()).cloned().unwrap_or_else(|| format!("apt ended with {status}"));
    anyhow::bail!(last.trim_start_matches("E:").trim().to_string())
}

async fn simulate() -> anyhow::Result<Vec<Pending>> {
    Ok(parse_simulation(&simulation().await?))
}

async fn simulation() -> anyhow::Result<String> {
    simulation_of(&["--with-new-pkgs", "upgrade"]).await
}

async fn simulation_of(args: &[&str]) -> anyhow::Result<String> {
    let args: Vec<String> = std::iter::once("-s").chain(args.iter().copied()).map(String::from).collect();
    let out = apt_command(&args).stdin(Stdio::null()).output().await?;
    if !out.status.success() {
        anyhow::bail!(String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("apt could not work out the upgrades").to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether an install was cut off (a power cut, a restart) and nothing has
/// run since.
pub(crate) fn install_interrupted() -> bool {
    !busy() && read_state().state == "installing"
}

/// What the page shows: the saved state, corrected for an install that a
/// restart or a power cut ended.
pub(crate) fn current_state() -> PackagesState {
    let mut s = read_state();
    let busy = matches!(s.state.as_str(), "checking" | "installing");
    if busy && !RUNNING.load(Ordering::SeqCst) {
        if s.state == "installing" {
            s.state = "failed".into();
            s.message = "The install was interrupted. Install again to finish it.".into();
        } else {
            s.state = "idle".into();
            s.message.clear();
        }
    }
    if s.state == "restart_needed" && restarted(&s, crate::update::read_boot_id().as_deref(), boot_time()) {
        s = after_restart(s);
    }
    // (kept while an automatic install still has to be finished)
    if s.state == "idle" && !s.auto_install && s.checked_at > 0 && chrono::Utc::now().timestamp() - s.checked_at > CHECK_KEPT && !RUNNING.load(Ordering::SeqCst) {
        let _ = std::fs::remove_dir_all(WORK_DIR);
        let _ = std::fs::remove_file(STATE_FILE);
        s = PackagesState::default();
    }
    s
}

/// Whether the restart that finishes an install has happened. The time is
/// only for a state saved without the boot: a Pi without network time can
/// start with a clock from before the install.
fn restarted(s: &PackagesState, boot_id: Option<&str>, boot_time: Option<i64>) -> bool {
    match (s.boot_id.as_deref(), boot_id) {
        (Some(then), Some(now)) => then != now,
        _ => boot_time.is_some_and(|b| b > s.updated_at),
    }
}

/// An automatic install leaves the kernel and firmware on the page.
fn after_restart(s: PackagesState) -> PackagesState {
    if !s.auto_install {
        return PackagesState::default();
    }
    PackagesState { checked_at: s.checked_at, pending: s.pending, ..PackagesState::default() }
}

fn boot_time() -> Option<i64> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    s.lines().find_map(|l| l.strip_prefix("btime ")).and_then(|v| v.trim().parse().ok())
}

/// GET /api/system/packages
pub async fn get_status(State(app): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    let s = current_state();
    let mut v = serde_json::to_value(&s).unwrap_or_default();
    v["automatic"] = crate::auto_update::packages_for_page(&app, &s);
    v["supported"] = apt_available().into();
    (StatusCode::OK, Json(v))
}

/// The most lines `GET /api/system/packages/log` returns.
const LOG_TAIL_LINES: usize = 400;

/// The last `max` lines of `text`, and whether lines before them were left out.
pub fn log_tail(text: &str, max: usize) -> (Vec<String>, bool) {
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(max);
    (all[start..].iter().map(|l| l.to_string()).collect(), start > 0)
}

/// GET /api/system/packages/log: the end of the check and install output,
/// as it is written, for the live view on the Updates page.
pub async fn get_log(State(_s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    let bytes = tokio::fs::read(LOG_FILE).await.unwrap_or_default();
    // Only the end is shown, so a very long log is cut before it is split.
    let from = bytes.len().saturating_sub(256 * 1024);
    let text = String::from_utf8_lossy(&bytes[from..]);
    let (lines, mut cut) = log_tail(&text, LOG_TAIL_LINES);
    cut |= from > 0;
    (StatusCode::OK, Json(serde_json::json!({"lines": lines, "truncated": cut, "running": RUNNING.load(Ordering::SeqCst)})))
}

/// POST /api/system/packages/check
pub async fn check(State(s): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    if !apt_available() {
        return crate::json_error(StatusCode::BAD_REQUEST, "This system has no apt package manager.");
    }
    let running = match take_running() {
        Ok(running) => running,
        Err(why) => return crate::json_error(StatusCode::CONFLICT, why),
    };
    let hub = s.hub.clone();
    tokio::spawn(async move {
        let _ = run_check(&hub).await;
        drop(running);
    });
    (StatusCode::ACCEPTED, Json(serde_json::json!({"started": true})))
}

/// Downloads the package lists, to the footage partition.
pub(crate) async fn refresh_lists() -> anyhow::Result<()> {
    for dir in ["lists/partial", "cache/archives/partial"] {
        std::fs::create_dir_all(format!("{WORK_DIR}/{dir}"))?;
    }
    let _ = std::fs::create_dir_all(STATE_DIR);
    let _ = std::fs::write(LOG_FILE, "");
    run_logged(apt_command(&["update".into()]), CHECK_TIMEOUT, |_| {}).await
}

/// The check, from the button or after an archive. The caller holds the busy
/// flag. What it found or why it failed is on the page when it returns.
pub(crate) async fn run_check(hub: &sentryusb_ws::Hub) -> anyhow::Result<Vec<Pending>> {
    let base = current_state();
    let base = step(hub, &base, "checking", 0, "Checking");
    // Holds an install cut off left would keep their upgrades off the list.
    if !recorded_holds(HELD_FILE).is_empty() {
        let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
        let _ = release_leftover_holds(HELD_FILE).await;
    }
    let result = async {
        refresh_lists().await?;
        simulate().await
    }
    .await;
    match result {
        Ok(pending) => {
            if pending.is_empty() {
                // Nothing to install, so the lists have no further use.
                let _ = std::fs::remove_dir_all(WORK_DIR);
            }
            let done = PackagesState { pending: pending.clone(), checked_at: chrono::Utc::now().timestamp(), ..base };
            step(hub, &done, "idle", 0, "");
            Ok(pending)
        }
        Err(e) => {
            warn!("[packages] check failed: {e}");
            let message = format!("Check failed: {e}");
            step(hub, &base, "failed", 0, &message);
            anyhow::bail!(message)
        }
    }
}

/// What asked for an install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Install {
    Button { include_boot: bool },
    /// After an archive. Never the kernel, device firmware or boot firmware.
    Automatic,
    /// The same, for an automatic one that was cut off or failed: it is done
    /// too when no package is left to upgrade.
    FinishAutomatic,
}

impl Install {
    fn include_boot(self) -> bool {
        self == Install::Button { include_boot: true }
    }
    fn automatic(self) -> bool {
        !matches!(self, Install::Button { .. })
    }
}

#[derive(Deserialize, Default)]
struct InstallRequest {
    /// Also install kernel, device firmware and boot firmware.
    #[serde(default)]
    include_boot: bool,
}

/// POST /api/system/packages/install
pub async fn install(State(s): State<AppState>, body: String) -> (StatusCode, Json<serde_json::Value>) {
    let req: InstallRequest = serde_json::from_str(&body).unwrap_or_default();
    if !apt_available() {
        return crate::json_error(StatusCode::BAD_REQUEST, "This system has no apt package manager.");
    }
    if crate::drives_handler::is_archiving() {
        return crate::json_error(StatusCode::CONFLICT, "An archive is running. Install after it finishes.");
    }
    let running = match take_running() {
        Ok(running) => running,
        Err(why) => return crate::json_error(StatusCode::CONFLICT, why),
    };
    let hub = s.hub.clone();
    let keep_awake = s.keep_awake.clone();
    tokio::spawn(async move {
        let _ = run_whole_install(&hub, &keep_awake, Install::Button { include_boot: req.include_boot }).await;
        drop(running);
    });
    (StatusCode::ACCEPTED, Json(serde_json::json!({"started": true})))
}

/// The install, from the button or after an archive, with the car kept awake.
/// The caller holds the busy flag. How it went is on the page when it returns.
pub(crate) async fn run_whole_install(
    hub: &sentryusb_ws::Hub,
    keep_awake: &std::sync::Arc<crate::keep_awake::KeepAwakeManager>,
    kind: Install,
) -> anyhow::Result<usize> {
    let base = PackagesState { auto_install: kind.automatic(), ..current_state() };
    {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(LOG_FILE) {
            let _ = writeln!(f, "===== Install started {} =====", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        }
    }
    // A session already on (the owner's, or another feature's) is made
    // to last the install, never shortened or taken over; only one the
    // install started itself is ended.
    let ours = keep_awake.start_or_extend_to_at_least(KEEP_AWAKE_MODE.into(), KEEP_AWAKE).await;
    let result = run_install(hub, &base, kind).await;
    if keep_awake_is_ours_to_stop(ours, &keep_awake.status().await) {
        keep_awake.stop().await;
    }
    match result {
        Ok((installed, pending)) => {
            let done = PackagesState { pending, boot_id: crate::update::read_boot_id(), ..base };
            step(hub, &done, "restart_needed", 100, &installed_message(installed));
            Ok(installed)
        }
        Err(e) => {
            warn!("[packages] install failed: {e}");
            let message = format!("Install failed: {e}");
            step(hub, &base, "failed", 0, &message);
            anyhow::bail!(message)
        }
    }
}

/// None are counted when only the end of an interrupted install was missing.
fn installed_message(installed: usize) -> String {
    if installed == 0 { "Installed. Restart to finish.".into() } else { format!("{installed} installed. Restart to finish.") }
}

/// `dpkg --configure -a`: finishes an install that a power cut interrupted.
async fn configure(path: Option<&str>) -> anyhow::Result<()> {
    let mut cmd = tokio::process::Command::new("dpkg");
    cmd.args(["--configure", "-a", "--force-confdef", "--force-confold"]).env("DEBIAN_FRONTEND", "noninteractive");
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    run_dpkg_logged(cmd, "dpkg --configure -a", SLOW_WARNING, |_| {}).await
}

/// The `PATH` for dpkg in an automatic install. `dir` is first in it, with an
/// `update-initramfs` that does nothing: ordinary packages (udev, kmod) ask
/// for it, and it writes straight over the file the Pi starts from, so a
/// power cut then could leave the Pi not starting. The old one goes with the
/// kernel, which stays as well.
fn keep_initramfs(dir: &str) -> anyhow::Result<String> {
    let link = std::path::Path::new(dir).join("update-initramfs");
    if std::fs::read_link(&link).ok().as_deref() != Some(std::path::Path::new("/bin/true")) {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/bin/true", &link)?;
    }
    Ok(format!("{dir}:/usr/sbin:/usr/bin:/sbin:/bin"))
}

/// An `apt-get` that installs, with `path` for dpkg (apt sets its own).
fn installing_apt_command(args: &[&str], path: Option<&str>) -> tokio::process::Command {
    let mut all: Vec<String> =
        ["-y", "-oDpkg::Options::=--force-confdef", "-oDpkg::Options::=--force-confold", "-oDpkg::Use-Pty=0"].map(String::from).to_vec();
    all.extend(path.map(|p| format!("-oDPkg::Path={p}")));
    all.extend(args.iter().map(|a| a.to_string()));
    let mut cmd = apt_command(&all);
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    cmd
}

/// Installs what the packages a power cut left unpacked still need: with only
/// one of two that go together unpacked, every other apt run refuses to
/// start. Never removes a package. Returns how many it upgraded.
async fn fix_broken(path: Option<&str>) -> anyhow::Result<usize> {
    const ARGS: [&str; 3] = ["--no-remove", "--fix-broken", "install"];
    let plan = simulation_of(&ARGS).await?;
    let found = kept_for_the_button(&plan);
    anyhow::ensure!(found.is_empty(), "The interrupted install can't be finished without the kernel and firmware ({}).", found.join(", "));
    if !plan.lines().any(|l| l.starts_with("Inst ")) {
        return Ok(0);
    }
    run_dpkg_logged(installing_apt_command(&ARGS, path), "apt --fix-broken install", SLOW_WARNING, |_| {}).await?;
    Ok(parse_simulation(&plan).len())
}

/// Lists and downloads are a few hundred megabytes of footage space. The
/// lists stay while something is `left` for the button, which needs them.
async fn clean_up(left: &[Pending]) {
    if left.is_empty() {
        let _ = std::fs::remove_dir_all(WORK_DIR);
    } else {
        let _ = apt_command(&["clean".into()]).stdin(Stdio::null()).output().await;
    }
    let _ = sentryusb_shell::run("sync", &[]).await;
}

/// How many were installed, and what an automatic install left for the button.
async fn run_install(hub: &sentryusb_ws::Hub, base: &PackagesState, kind: Install) -> anyhow::Result<(usize, Vec<Pending>)> {
    let include_boot = kind.include_boot();
    step(hub, base, "installing", 1, "Preparing");
    // Held to the end of the function; the partition is locked again by the
    // restart, since replaced libraries stay open in running programs.
    let _writable = sentryusb_config::rootfs::WritableRoot::acquire();

    let path = if kind.automatic() { Some(keep_initramfs(KEEP_INITRAMFS_DIR)?) } else { None };
    let path = path.as_deref();
    let configured = configure(path).await;
    if !kind.automatic() {
        configured.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    // And the holds it had made, before the simulation: a held package has
    // no `Inst` line, so it would be missing from `pending` and not held
    // again below, and the upgrade would install it.
    // (Stopped if they can't be: the file still names them, and this run's
    // unhold would remove it with them still held.)
    let leftover = recorded_holds(HELD_FILE);
    if !release_leftover_holds(HELD_FILE).await {
        anyhow::bail!("Could not release the kernel and firmware holds an interrupted install left.");
    }

    let mut repaired = 0;
    if kind.automatic() {
        repaired = fix_broken(path).await?;
        if configured.is_err() {
            configure(path).await?;
        }
    }

    let mut pending = simulate().await?;
    let mut left = Vec::new();
    if kind.automatic() {
        left = pending.iter().filter(|p| never_automatic(&p.name)).cloned().collect();
        for p in &mut pending {
            p.boot = never_automatic(&p.name);
        }
    }
    let wanted = pending.iter().filter(|p| include_boot || !p.boot).count();
    if wanted == 0 && kind == Install::FinishAutomatic {
        clean_up(&left).await;
        return Ok((repaired, left));
    }
    if wanted == 0 {
        anyhow::bail!("Nothing to install. Check again.");
    }

    // The kernel and firmware group is skipped by holding it for the length
    // of the upgrade. Naming the other packages to `apt-get install` is not
    // the same thing: that resolves like a full upgrade and can ask to
    // remove packages, which a plain upgrade never does.
    let held = if include_boot { Vec::new() } else { hold_boot_packages(&pending, &leftover, HELD_FILE).await? };
    let result = async {
        if kind.automatic() {
            // The holds can fail, and an upgrade can bring in a new package.
            let simulation = simulation().await?;
            let found = kept_for_the_button(&simulation);
            anyhow::ensure!(found.is_empty(), "The kernel and firmware could not be left out ({}).", found.join(", "));
        }
        upgrade(hub, base, wanted, path).await
    }
    .await;
    if !held.is_empty() {
        let mut args = vec!["unhold"];
        args.extend(held.iter().map(String::as_str));
        match sentryusb_shell::run("apt-mark", &args).await {
            Ok(_) => {
                let _ = std::fs::remove_file(HELD_FILE);
            }
            // (still recorded: the next check or install releases them)
            Err(e) => warn!("[packages] could not release the holds on {held:?}: {e}"),
        }
    }
    let installed = result?;

    // An automatic install brought no kernel, so it leaves the old ones too.
    if !kind.automatic() {
        step(hub, base, "installing", 99, "Removing old kernels");
        if let Err(e) = remove_old_kernels().await {
            warn!("[packages] old kernels were left in place: {e}");
        }
    }

    clean_up(&left).await;
    Ok((repaired + installed, left))
}

/// A kernel package of one specific version, such as
/// `linux-image-6.18.50+rpt-rpi-2712`. The meta-packages that follow the
/// newest kernel (`linux-image-rpi-2712`) are not.
pub fn is_versioned_kernel_package(name: &str) -> bool {
    ["linux-image-", "linux-headers-", "linux-base-", "linux-kbuild-"]
        .iter()
        .any(|p| name.strip_prefix(p).is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit())))
}

/// The packages a simulated run would take off the system (`Remv` or `Purg` lines).
pub fn parse_removals(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|l| l.strip_prefix("Remv ").or_else(|| l.strip_prefix("Purg ")))
        .filter_map(|rest| rest.split_whitespace().next().map(str::to_string))
        .collect()
}

/// Removes kernels no longer needed. Each kernel update installs a new
/// versioned kernel beside the old ones, and nothing removes those: on the
/// small system partition they add up. What goes is what `apt autoremove`
/// itself would remove, which keeps the running kernel and the newest one,
/// narrowed to kernel packages so nothing else is touched. If removing them
/// would take anything else with it, nothing is removed.
async fn remove_old_kernels() -> anyhow::Result<()> {
    let out = apt_command(&["-s".into(), "autoremove".into()]).stdin(Stdio::null()).output().await?;
    let old: Vec<String> = parse_removals(&String::from_utf8_lossy(&out.stdout)).into_iter().filter(|n| is_versioned_kernel_package(n)).collect();
    if old.is_empty() {
        return Ok(());
    }
    let mut args: Vec<String> = vec!["-oAPT::Get::AutomaticRemove=false".into(), "purge".into()];
    args.extend(old.iter().cloned());

    let mut dry = vec!["-s".to_string()];
    dry.extend(args.iter().cloned());
    let plan = apt_command(&dry).stdin(Stdio::null()).output().await?;
    let would_go = parse_removals(&String::from_utf8_lossy(&plan.stdout));
    if !plan.status.success() || would_go.iter().any(|n| !old.contains(n)) {
        anyhow::bail!("removing {old:?} would also remove {would_go:?}");
    }

    let mut run = vec!["-y".to_string()];
    run.extend(args);
    run_dpkg_logged(apt_command(&run), "removing old kernels", SLOW_WARNING, |_| {}).await?;
    info!("[packages] removed {} old kernel packages", old.len());
    Ok(())
}

/// Holds the pending kernel and firmware packages and returns the ones this
/// call held, leaving alone any the owner had already put on hold. The names
/// are recorded in `record` first: an error if they cannot be, since a hold
/// nothing remembers would never be released.
async fn hold_boot_packages(pending: &[Pending], leftover: &[String], record: &str) -> anyhow::Result<Vec<String>> {
    let already = sentryusb_shell::run("apt-mark", &["showhold"]).await.unwrap_or_default();
    let already: Vec<&str> = already.lines().map(str::trim).collect();
    let names = boot_names_to_hold(pending, leftover, &already);
    if names.is_empty() {
        return Ok(names);
    }
    record_holds(record, &names).map_err(|e| anyhow::anyhow!("Could not record the kernel and firmware holds: {e}"))?;
    let mut args = vec!["hold"];
    args.extend(names.iter().map(String::as_str));
    match sentryusb_shell::run("apt-mark", &args).await {
        Ok(_) => Ok(names),
        Err(e) => {
            // (left recorded: some may be held all the same)
            warn!("[packages] could not hold {names:?}: {e}");
            Ok(Vec::new())
        }
    }
}

/// The kernel and firmware packages an install without them holds: the
/// pending ones, and those an interrupted install had held (released just
/// before, so they are left out again whether or not the simulation saw
/// them), except any the owner holds (`already`).
fn boot_names_to_hold(pending: &[Pending], leftover: &[String], already: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = pending
        .iter()
        .filter(|p| p.boot)
        .map(|p| p.name.clone())
        .chain(leftover.iter().filter(|n| is_boot_package(n)).cloned())
        .filter(|n| !already.contains(&n.as_str()))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Writes the names about to be held to `path` (fsync, then renamed in).
fn record_holds(path: &str, names: &[String]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Earlier names not yet released stay recorded beside the new ones.
    let mut all = recorded_holds(path);
    all.extend(names.iter().cloned());
    all.sort();
    all.dedup();
    let tmp = format!("{path}.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(format!("{}\n", all.join("\n")).as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// The names recorded in `path` (none when there is no file).
fn recorded_holds(path: &str) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// Releases the holds an install cut off left (see [`HELD_FILE`]). The root
/// must be writable. Kept recorded if `apt-mark` fails, to try again (false).
async fn release_leftover_holds(path: &str) -> bool {
    let names = recorded_holds(path);
    if !names.is_empty() {
        let mut args = vec!["unhold"];
        args.extend(names.iter().map(String::as_str));
        if let Err(e) = sentryusb_shell::run("apt-mark", &args).await {
            warn!("[packages] could not release the holds an interrupted install left on {names:?}: {e}");
            return false;
        }
        info!("[packages] released the holds an interrupted install left on {names:?}");
    }
    let _ = std::fs::remove_file(path);
    true
}

/// Whether an install ends the keep-awake: only the one it started, while
/// it is still that one (the owner may have started their own since).
fn keep_awake_is_ours_to_stop(ours: bool, status: &serde_json::Value) -> bool {
    ours && status["state"] != "idle" && status["mode"] == KEEP_AWAKE_MODE
}

/// [`run_logged`] for a step that runs dpkg: never stopped part way (a
/// half-configured kernel can keep the Pi from starting), only logged as
/// slow once it has run `slow`. apt has its own network timeouts.
async fn run_dpkg_logged(
    cmd: tokio::process::Command,
    what: &'static str,
    slow: Duration,
    on_line: impl FnMut(&str),
) -> anyhow::Result<()> {
    let warning = tokio::spawn(async move {
        tokio::time::sleep(slow).await;
        warn!("[packages] {what} is still running after {} minutes; waiting for it", slow.as_secs() / 60);
    });
    let r = run_logged(cmd, Duration::MAX, on_line).await;
    warning.abort();
    r
}

/// The count on apt's summary line, `N upgraded, ...`.
pub fn upgraded_count(line: &str) -> Option<usize> {
    let (n, rest) = line.trim().split_once(' ')?;
    rest.starts_with("upgraded,").then(|| n.parse().ok()).flatten()
}

/// Runs the upgrade (what `apt upgrade` does) and returns how many packages it upgraded.
async fn upgrade(hub: &sentryusb_ws::Hub, base: &PackagesState, expected: usize, path: Option<&str>) -> anyhow::Result<usize> {
    // Each package is fetched, unpacked and set up: three lines of progress.
    let total = (expected * 3).max(1);
    let mut seen = 0usize;
    let mut shown = 1u8;
    let upgraded = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(expected));
    let counted = upgraded.clone();
    let hub2 = hub.clone();
    let base2 = base.clone();
    run_dpkg_logged(installing_apt_command(&["--with-new-pkgs", "upgrade"], path), "the upgrade", SLOW_WARNING, move |line| {
        if let Some(n) = upgraded_count(line) {
            counted.store(n, Ordering::SeqCst);
        }
        let phase = if line.starts_with("Get:") {
            "Downloading"
        } else if line.starts_with("Unpacking ") {
            "Unpacking"
        } else if line.starts_with("Setting up ") {
            "Setting up"
        } else {
            return;
        };
        seen += 1;
        let percent = (2 + seen * 96 / total).min(98) as u8;
        if percent > shown {
            shown = percent;
            step(&hub2, &base2, "installing", percent, phase);
        }
    })
    .await?;
    Ok(upgraded.load(Ordering::SeqCst))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_tail_keeps_the_last_lines() {
        let (lines, cut) = log_tail("a\nb\nc\n", 2);
        assert_eq!(lines, vec!["b", "c"]);
        assert!(cut);
        let (lines, cut) = log_tail("a\nb", 5);
        assert_eq!(lines, vec!["a", "b"]);
        assert!(!cut);
        assert_eq!(log_tail("", 5), (Vec::<String>::new(), false));
    }

    const SIMULATION: &str = "\
Reading package lists...
Building dependency tree...
The following NEW packages will be installed:
  linux-image-6.18.65+rpt-rpi-2712
The following packages will be upgraded:
  openssl rsync linux-image-rpi-2712 firmware-brcm80211
Inst libssl3t64 [3.5.1-1] (3.5.4-1~deb13u1 Debian-Security:13/stable-security [arm64])
Inst openssl [3.5.1-1] (3.5.4-1~deb13u1 Debian-Security:13/stable-security [arm64])
Inst linux-image-6.18.65+rpt-rpi-2712 (1:6.18.65-1+rpt1 Raspberry Pi Foundation:stable [arm64])
Inst linux-image-rpi-2712 [1:6.18.60-1+rpt1] (1:6.18.65-1+rpt1 Raspberry Pi Foundation:stable [arm64])
Inst firmware-brcm80211 [1:20260519-1~bpo13+1+rpt2] (1:20260519-1~bpo13+1+rpt4 Raspberry Pi Foundation:stable [all])
Inst rsync [3.4.1+ds1-5] (3.4.1+ds1-5+deb13u1 Debian:13.2/stable [arm64])
Conf openssl (3.5.4-1~deb13u1 Debian-Security:13/stable-security [arm64])
";

    #[test]
    fn upgrades_are_listed_and_new_dependencies_are_not() {
        let pending = parse_simulation(SIMULATION);
        let names: Vec<&str> = pending.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["firmware-brcm80211", "libssl3t64", "linux-image-rpi-2712", "openssl", "rsync"]);
        let rsync = pending.iter().find(|p| p.name == "rsync").unwrap();
        assert_eq!((rsync.from.as_str(), rsync.to.as_str(), rsync.boot), ("3.4.1+ds1-5", "3.4.1+ds1-5+deb13u1", false));
    }

    #[test]
    fn kernel_and_firmware_are_the_opt_in_group() {
        for name in [
            "linux-image-rpi-2712", "linux-image-rpi-v8", "linux-headers-rpi-2712", "linux-base-rpi-v8", "firmware-brcm80211",
            "firmware-realtek", "bluez-firmware", "rpi-eeprom", "wireless-regdb", "raspi-firmware",
        ] {
            assert!(is_boot_package(name), "{name}");
        }
        for name in ["openssl", "rsync", "libc6", "sudo", "wpasupplicant", "linux-libc-dev", "raspi-utils-eeprom", "rpieepromab"] {
            assert!(!is_boot_package(name), "{name}");
        }
    }

    #[test]
    fn an_automatic_install_leaves_out_what_the_pi_starts_from() {
        let pending = parse_simulation(SIMULATION);
        assert_eq!(automatic_count(&pending), 3, "libssl3t64, openssl and rsync");
        // The new kernel has no `[old]`, so only this list shows it.
        assert_eq!(kept_for_the_button(SIMULATION), ["linux-image-6.18.65+rpt-rpi-2712", "linux-image-rpi-2712", "firmware-brcm80211"]);
        assert!(kept_for_the_button("Inst openssl [1] (2 x [arm64])\nConf linux-image-rpi-2712 (1 x [arm64])\n").is_empty());
        for name in ["linux-dtb-current-rockchip64", "linux-u-boot-rock-4cplus-current", "armbian-firmware", "rpi-eeprom", "linux-image-current-rockchip64"] {
            assert!(never_automatic(name), "{name}");
        }
        for name in ["openssl", "linux-libc-dev", "libc6"] {
            assert!(!never_automatic(name), "{name}");
        }
    }

    #[test]
    fn only_the_button_can_include_the_kernel() {
        for kind in [Install::Automatic, Install::FinishAutomatic, Install::Button { include_boot: false }] {
            assert!(!kind.include_boot(), "{kind:?}");
        }
        assert!(Install::Button { include_boot: true }.include_boot());
        // Checked with the holds in place, right before the upgrade.
        let body = source_of("run_install");
        let hold = body.find("hold_boot_packages(").unwrap();
        let guard = body.find("kept_for_the_button(").unwrap();
        let upgrade = body.find("upgrade(hub, base, wanted, path)").unwrap();
        assert!(hold < guard && guard < upgrade);
        let kernels = body.find("remove_old_kernels()").unwrap();
        assert!(body[..kernels].trim_end().contains("if !kind.automatic() {"));
    }

    /// The arguments of `cmd` after the lists and cache folders.
    fn args_of(cmd: &tokio::process::Command) -> Vec<String> {
        cmd.as_std().get_args().skip(3).map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn only_an_automatic_install_repairs_what_a_power_cut_left() {
        let body = source_of("run_install");
        let button_stops = body.find("if !kind.automatic() {\n        configured.").expect("the button stops at a failed dpkg");
        let repair = body.find("if kind.automatic() {\n        repaired = fix_broken(path).await?;").expect("repairs");
        let release = body.find("release_leftover_holds(HELD_FILE)").unwrap();
        let simulate = body.find("simulate().await").unwrap();
        assert!(button_stops < release && release < repair && repair < simulate, "a broken system fails the simulation");
        // Looked at first: nothing removed, no kernel.
        let body = source_of("fix_broken");
        let guard = body.find("kept_for_the_button(&plan)").unwrap();
        assert!(body.find("simulation_of(&ARGS)").unwrap() < guard && guard < body.find("run_dpkg_logged(").unwrap());
        assert!(body.contains(r#"["--no-remove", "--fix-broken", "install"]"#));
    }

    #[test]
    fn an_automatic_install_leaves_the_initramfs_alone() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let path = keep_initramfs(bin.to_str().unwrap()).unwrap();
        assert_eq!(keep_initramfs(bin.to_str().unwrap()).unwrap(), path, "again over the first");
        // What a package's script would run.
        let out = std::process::Command::new("/bin/sh").args(["-c", "command -v update-initramfs && update-initramfs -u"]).env("PATH", &path).output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), bin.join("update-initramfs").to_str().unwrap());

        let cmd = installing_apt_command(&["--with-new-pkgs", "upgrade"], Some(&path));
        assert!(args_of(&cmd).contains(&format!("-oDPkg::Path={path}")));
        // The button's upgrade is the one it always was.
        let cmd = installing_apt_command(&["--with-new-pkgs", "upgrade"], None);
        assert_eq!(args_of(&cmd), ["-y", "-oDpkg::Options::=--force-confdef", "-oDpkg::Options::=--force-confold", "-oDpkg::Use-Pty=0", "--with-new-pkgs", "upgrade"]);
        assert!(cmd.as_std().get_envs().all(|(k, _)| k != "PATH"));
        assert!(source_of("run_install").contains("if kind.automatic() { Some(keep_initramfs("));
    }

    #[test]
    fn the_finishing_restart_is_known_by_its_boot() {
        let s = PackagesState { state: "restart_needed".into(), updated_at: 1000, boot_id: Some("a".into()), ..PackagesState::default() };
        assert!(!restarted(&s, Some("a"), Some(2000)), "a clock set forward is no restart");
        assert!(restarted(&s, Some("b"), Some(500)), "started with an old clock");
        // Saved by an older version.
        let s = PackagesState { boot_id: None, ..s };
        assert!(restarted(&s, Some("b"), Some(2000)));
        assert!(!restarted(&s, Some("b"), Some(500)));
    }

    #[test]
    fn the_kernel_an_automatic_install_left_is_still_listed_after_the_restart() {
        let kernel = boot("linux-image-rpi-2712");
        let s = PackagesState { state: "restart_needed".into(), message: "3 installed. Restart to finish.".into(), checked_at: 9, pending: vec![kernel.clone()],
            auto_install: true, boot_id: Some("a".into()), ..PackagesState::default() };
        let after = after_restart(s.clone());
        assert_eq!((after.state.as_str(), after.message.as_str(), after.checked_at, after.auto_install), ("idle", "", 9, false));
        assert_eq!(after.pending, [kernel]);
        // The owner's own install ends as before.
        let after = after_restart(PackagesState { auto_install: false, ..s });
        assert_eq!((after.checked_at, after.pending.len()), (0, 0));
    }

    #[test]
    fn a_state_saved_before_automatic_installs_is_the_owners() {
        let old = r#"{"state":"restart_needed","message":"3 installed. Restart to finish.","progress":100,"updated_at":5,"checked_at":4,"pending":[]}"#;
        assert!(!serde_json::from_str::<PackagesState>(old).unwrap().auto_install);
        assert_eq!(installed_message(3), "3 installed. Restart to finish.");
        assert_eq!(installed_message(0), "Installed. Restart to finish.");
    }

    #[test]
    fn the_installed_count_comes_from_apts_summary() {
        assert_eq!(upgraded_count("49 upgraded, 2 newly installed, 0 to remove and 18 not upgraded."), Some(49));
        assert_eq!(upgraded_count("0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded."), Some(0));
        assert_eq!(upgraded_count("Setting up openssl (3.5.4-1~deb13u1) ..."), None);
    }

    #[test]
    fn only_versioned_kernels_count_as_old_kernels() {
        for name in [
            "linux-image-6.18.50+rpt-rpi-2712", "linux-headers-6.18.50+rpt-rpi-v8", "linux-headers-6.18.50+rpt-common-rpi",
            "linux-base-6.18.50+rpt-rpi-2712", "linux-kbuild-6.18.50+rpt",
        ] {
            assert!(is_versioned_kernel_package(name), "{name}");
        }
        // The meta-packages, and everything that is not a kernel.
        for name in ["linux-image-rpi-2712", "linux-headers-rpi-v8", "linux-base-rpi-2712", "linux-libc-dev", "libcamera0.7", "firmware-brcm80211"] {
            assert!(!is_versioned_kernel_package(name), "{name}");
        }
    }

    #[test]
    fn removals_are_read_from_a_simulated_run() {
        let out = "Reading package lists...\nRemv linux-image-6.18.50+rpt-rpi-2712 [1:6.18.50-1+rpt1]\nPurg libcamera0.7 [0.7.2]\nInst openssl [1] (2 x [arm64])\n";
        assert_eq!(parse_removals(out), ["linux-image-6.18.50+rpt-rpi-2712", "libcamera0.7"]);
    }

    #[test]
    fn nothing_to_upgrade_is_an_empty_list() {
        assert!(parse_simulation("Reading package lists...\n0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.\n").is_empty());
    }

    #[test]
    fn apt_and_a_self_update_never_run_together() {
        let (apt, update) = (AtomicBool::new(false), AtomicBool::new(false));
        assert!(take_unless(&apt, &update));
        // A self-update (which reboots) waits while apt runs, and backs out
        // its own flag.
        assert!(!take_unless(&update, &apt));
        assert!(!update.load(Ordering::SeqCst));
        assert!(!take_unless(&apt, &update), "one apt run at a time");
        apt.store(false, Ordering::SeqCst);
        assert!(take_unless(&update, &apt));
        assert!(!take_unless(&apt, &update), "no install while the update runs");
        assert!(!apt.load(Ordering::SeqCst));
    }

    #[test]
    fn holds_an_interrupted_install_made_stay_recorded() {
        let dir = std::env::temp_dir().join(format!("sp-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state/held-by-install");
        let path = path.to_str().unwrap();
        assert!(recorded_holds(path).is_empty());
        record_holds(path, &["linux-image-rpi-2712".into(), "firmware-brcm80211".into()]).unwrap();
        // A second install cut off before the first was released adds to it.
        record_holds(path, &["raspi-firmware".into(), "firmware-brcm80211".into()]).unwrap();
        assert_eq!(recorded_holds(path), ["firmware-brcm80211", "linux-image-rpi-2712", "raspi-firmware"]);
        assert!(!std::path::Path::new(&format!("{path}.tmp")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn boot(name: &str) -> Pending {
        Pending { name: name.into(), from: "1".into(), to: "2".into(), boot: is_boot_package(name) }
    }

    #[test]
    fn holds_left_by_an_interrupted_install_are_made_again() {
        // The kernel was still held when the owner pressed Install again, so
        // the simulation listed no kernel: it is held again all the same.
        let pending = [boot("openssl")];
        let leftover = ["linux-image-rpi-2712".to_string(), "firmware-brcm80211".to_string()];
        assert_eq!(boot_names_to_hold(&pending, &leftover, &[]), ["firmware-brcm80211", "linux-image-rpi-2712"]);
        // Listed both ways: once. The owner's own holds are not ours.
        let pending = [boot("linux-image-rpi-2712"), boot("raspi-firmware"), boot("rsync")];
        assert_eq!(boot_names_to_hold(&pending, &leftover, &["raspi-firmware"]), ["firmware-brcm80211", "linux-image-rpi-2712"]);
        // Only kernel and firmware names are taken from the file.
        assert!(boot_names_to_hold(&[], &["openssl".into()], &[]).is_empty());
    }

    /// The source of `fn name` in this file, to its closing brace.
    fn source_of(name: &str) -> &'static str {
        let src = include_str!("system_packages.rs");
        let start = src.find(&format!("\nasync fn {name}(")).or_else(|| src.find(&format!("\npub async fn {name}("))).expect(name);
        let end = src[start..].find("\n}\n").expect("end") + start;
        &src[start..end]
    }

    #[test]
    fn an_install_releases_leftover_holds_before_it_simulates() {
        let body = source_of("run_install");
        let release = body.find("release_leftover_holds(HELD_FILE)").expect("releases");
        let simulate = body.find("simulate().await").expect("simulates");
        let hold = body.find("hold_boot_packages(&pending, &leftover").expect("holds again");
        assert!(release < simulate && simulate < hold, "release, then simulate, then hold");
    }

    #[test]
    fn only_apt_update_has_a_timeout() {
        // dpkg must never be stopped part way: every other step goes through
        // run_dpkg_logged (Duration::MAX).
        let src = include_str!("system_packages.rs");
        let src = &src[..src.find("#[cfg(test)]").expect("tests")];
        let mut timed = 0;
        for line in src.lines().filter(|l| l.contains("run_logged(") && !l.contains("fn run_logged")) {
            let l = line.trim();
            if l.starts_with("let r = run_logged(cmd, Duration::MAX") {
                continue;
            }
            assert!(l.contains("apt_command(&[\"update\".into()]), CHECK_TIMEOUT"), "a timed step: {l}");
            timed += 1;
        }
        assert_eq!(timed, 1);
        for f in ["configure", "fix_broken", "upgrade", "remove_old_kernels"] {
            let body = source_of(f);
            assert!(body.contains("run_dpkg_logged(") && !body.contains("run_logged("), "{f}");
        }
    }

    #[tokio::test]
    async fn an_install_lengthens_a_session_nearly_over_and_leaves_it_on() {
        // The owner's session has 3 minutes left as a 2-hour install starts.
        let ka = crate::keep_awake::KeepAwakeManager::new(std::sync::Arc::new(|| false));
        ka.set_for_test(crate::keep_awake::KaState::Active, "manual", Duration::from_secs(3 * 60)).await;
        let ours = ka.start_or_extend_to_at_least(KEEP_AWAKE_MODE.into(), KEEP_AWAKE).await;
        assert!(!ours);
        let st = ka.status().await;
        assert_eq!(st["mode"], "manual");
        assert!(st["remaining_sec"].as_u64().unwrap() >= KEEP_AWAKE.as_secs() - 5, "{st}");
        assert!(!keep_awake_is_ours_to_stop(ours, &st), "the owner's session stays on after");
    }

    #[test]
    fn an_install_keeps_its_hands_off_the_owners_keep_awake() {
        let idle = serde_json::json!({"state": "idle", "mode": ""});
        let owners = serde_json::json!({"state": "active", "mode": "manual"});
        let pending = serde_json::json!({"state": "pending", "mode": "manual"});
        let mine = serde_json::json!({"state": "active", "mode": KEEP_AWAKE_MODE});
        assert!(!keep_awake_is_ours_to_stop(false, &pending));
        assert!(keep_awake_is_ours_to_stop(true, &mine));
        // Not started by the install, or replaced by the owner's since.
        assert!(!keep_awake_is_ours_to_stop(false, &owners));
        assert!(!keep_awake_is_ours_to_stop(false, &mine));
        assert!(!keep_awake_is_ours_to_stop(true, &owners));
        assert!(!keep_awake_is_ours_to_stop(true, &idle));
    }

    #[tokio::test]
    async fn a_dpkg_step_is_never_stopped_part_way() {
        // Runs well past its slow-warning time and still finishes.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 0.3; echo done"]);
        let mut seen = Vec::new();
        run_dpkg_logged(cmd, "test step", Duration::from_millis(20), |l| seen.push(l.to_string())).await.unwrap();
        assert_eq!(seen, ["done"]);
    }
}
