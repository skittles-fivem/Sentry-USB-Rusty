//! Reboot and power-off with a bounded path, and the shutdown trace.
//!
//! A plain `reboot` queues systemd's reboot.target and nothing else: if a
//! unit's stop or the kernel's device shutdown hangs (a USB Wi-Fi driver stuck
//! in its disconnect path, a gadget unbind in D state, a share whose server is
//! gone), the Pi sits half shut down until someone pulls the power. Every
//! reboot Sentry USB asks for goes through [`request_reboot`] instead:
//!
//! 1. a line in /mutable/shutdown.log, so the next boot shows what asked;
//! 2. a guard (`sentryusb reboot-guard`) in its own transient unit with no
//!    default dependencies, so it keeps running while the services stop. If
//!    the Pi is still up after [`GUARD_SOFT_WAIT`] it forces the reboot
//!    (`systemctl reboot --force`: no more unit stops), and if PID 1 cannot do
//!    even that, it syncs and restarts through the kernel's sysrq trigger, the
//!    one path that skips device shutdown;
//! 3. `systemctl reboot`, falling back to `systemctl reboot --force` and then
//!    `reboot -f` when the first is refused.
//!
//! The guard does not survive into the last phase (systemd-shutdown kills
//! every process before the final unmount), so two more bounds cover that:
//! - `RebootWatchdogSec=2min` (the runtime patch) bounds systemd-shutdown's
//!   own loop of killing and unmounting, and `JobTimeoutSec` bounds
//!   reboot.target;
//! - the hardware watchdog does NOT cover the kernel's device shutdown after
//!   that: the Pi's watchdog driver stops the watchdog in its reboot notifier,
//!   before the devices are shut down. The systemd-shutdown hook
//!   /usr/lib/systemd/system-shutdown/sentryusb-final-guard (crates/setup
//!   `FINAL_GUARD_HOOK`) runs right before the reboot() call and leaves a
//!   detached timer that restarts through sysrq 90 s later, skipping the
//!   device shutdown a stuck USB Wi-Fi driver would hang.
//!
//! The trace: `sentryusb-shutdown-log.service` is wanted by reboot.target and
//! poweroff.target, so systemd starts it as a shutdown begins. It appends the
//! pending systemd jobs (whenever they change) and new kernel messages to
//! /mutable/shutdown.log, every 2 s in one append that is synced and closed
//! again, so it never keeps /mutable busy, and it stops writing once /mutable
//! is no longer mounted read-write. Kernel lines are capped per shutdown
//! ([`TRACE_KERNEL_LINES`], repeats collapsed), so a driver flooding the log
//! cannot push the start of the same shutdown out of the file. The next boot shows where a shutdown got
//! to even though journald is volatile and archiveloop's kernel log mirror
//! stopped with the archive service.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The persistent shutdown log.
pub const SHUTDOWN_LOG: &str = "/mutable/shutdown.log";
/// The file system that must be mounted read-write for the log to be written.
pub const SHUTDOWN_LOG_MOUNT: &str = "/mutable";
/// The log is trimmed to its newest half once it grows past this. Half of it
/// holds a whole traced shutdown (kernel lines are capped, see below).
pub const SHUTDOWN_LOG_CAP: u64 = 128 * 1024;
/// Kernel lines recorded per shutdown, and the length each is cut to.
pub const TRACE_KERNEL_LINES: usize = 150;
pub const TRACE_KERNEL_LINE_LEN: usize = 240;
/// How long the guard lets a normal reboot run before forcing it.
pub const GUARD_SOFT_WAIT: Duration = Duration::from_secs(150);
/// How long a forced reboot may take before the kernel restart.
pub const GUARD_FORCE_WAIT: Duration = Duration::from_secs(60);
/// Pause between the emergency sync and the kernel restart.
pub const GUARD_SYNC_WAIT: Duration = Duration::from_secs(5);
/// The guard's transient unit.
pub const GUARD_UNIT: &str = "sentryusb-reboot-guard";
/// Written ("reboot <boot id>") right before a forced reboot, which has no
/// reboot.target job: the automatic update's shutdown receipt
/// (auto_update_install.rs) accepts it, so a forced update reboot is not
/// counted as a failed update.
pub const FORCED_REBOOT_MARKER: &str = "/run/sentryusb-reboot-forced";
/// The automatic update's receipt unit; its ExecStop writes the receipt.
const UPDATE_HANDOFF_UNIT: &str = "sentryusb-auto-update-handoff.service";

/// Reboot or power off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Reboot,
    PowerOff,
}

impl PowerAction {
    fn word(self) -> &'static str {
        match self {
            PowerAction::Reboot => "reboot",
            PowerAction::PowerOff => "poweroff",
        }
    }
}

// ── The shutdown log ────────────────────────────────────────────────────

/// True when `mount_point` is mounted read-write according to the
/// `/proc/self/mountinfo` text.
pub fn mounted_rw(mountinfo: &str, mount_point: &str) -> bool {
    // The last entry for a mount point is the one visible there.
    let mut rw = false;
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        if fields.len() > 5 && fields[4] == mount_point {
            rw = fields[5].split(',').any(|o| o == "rw");
        }
    }
    rw
}

/// One log line: wall clock, time since boot, text (one line, at most 600 bytes).
pub fn format_line(wall: &str, uptime_secs: f64, text: &str) -> String {
    let mut text: String = text.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
    if text.len() > 600 {
        let mut cut = 600;
        while !text.is_char_boundary(cut) { cut -= 1; }
        text.truncate(cut);
        text.push('…');
    }
    format!("{wall} up={uptime_secs:.1}s {text}\n")
}

/// Where and how the log is written; the defaults are the real ones.
#[derive(Clone, Debug)]
pub struct TraceLog {
    pub path: PathBuf,
    pub mount_point: String,
    pub mountinfo: PathBuf,
    pub cap: u64,
}

impl Default for TraceLog {
    fn default() -> Self {
        TraceLog {
            path: PathBuf::from(SHUTDOWN_LOG),
            mount_point: SHUTDOWN_LOG_MOUNT.into(),
            mountinfo: PathBuf::from("/proc/self/mountinfo"),
            cap: SHUTDOWN_LOG_CAP,
        }
    }
}

impl TraceLog {
    /// True while the log's file system is mounted read-write.
    pub fn writable(&self) -> bool {
        std::fs::read_to_string(&self.mountinfo).map(|m| mounted_rw(&m, &self.mount_point)).unwrap_or(false)
    }

    /// Appends one line, synced, and closes the file again. Nothing is
    /// written (Ok(false)) when the file system is not mounted read-write.
    pub fn append(&self, text: &str) -> std::io::Result<bool> {
        self.append_many(&[text.to_string()])
    }

    /// Appends several lines in one write with one sync (nothing for none).
    pub fn append_many(&self, texts: &[String]) -> std::io::Result<bool> {
        if texts.is_empty() || !self.writable() {
            return Ok(false);
        }
        let (wall, up) = (wall_clock(), uptime_secs());
        let block: String = texts.iter().map(|t| format_line(&wall, up, t)).collect();
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&self.path)?;
        file.write_all(block.as_bytes())?;
        file.sync_data()?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        drop(file);
        if len > self.cap {
            self.trim()?;
        }
        Ok(true)
    }

    /// Keeps the newest half of the log (whole lines), synced.
    pub fn trim(&self) -> std::io::Result<()> {
        let mut file = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let len = file.metadata()?.len();
        if len <= self.cap {
            return Ok(());
        }
        let keep = self.cap / 2;
        file.seek(SeekFrom::Start(len - keep))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        drop(file);
        let start = tail.iter().position(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
        let tmp = self.path.with_extension("log.new");
        {
            let mut out = std::fs::File::create(&tmp)?;
            out.write_all(&tail[start..])?;
            out.sync_data()?;
        }
        std::fs::rename(&tmp, &self.path)
    }
}

fn wall_clock() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn uptime_secs() -> f64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0)
}

/// Best-effort line in the kernel log too (in memory; survives a warm reset
/// only with pstore, but shows in a serial console and in kmsg mirrors).
fn kmsg(text: &str) {
    if cfg!(test) {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = writeln!(f, "sentryusb: {text}");
    }
}

/// Writes one line to the shutdown log, bounded: a hung /mutable never holds
/// the caller up for more than two seconds.
pub async fn note(text: &str) {
    let text = text.to_string();
    let write = tokio::task::spawn_blocking(move || {
        kmsg(&text);
        TraceLog::default().append(&text)
    });
    match tokio::time::timeout(Duration::from_secs(2), write).await {
        Ok(Ok(Ok(_))) => {}
        Ok(Ok(Err(e))) => tracing::warn!("shutdown log: {e}"),
        _ => tracing::warn!("shutdown log: write did not finish within 2 s"),
    }
}

// ── The reboot request ──────────────────────────────────────────────────

/// Runs a program; true when it exited 0. A trait so tests can record calls.
pub(crate) trait Runner {
    fn run(&self, program: &str, args: &[&str]) -> impl std::future::Future<Output = bool> + Send;
}

struct Shell;

impl Runner for Shell {
    async fn run(&self, program: &str, args: &[&str]) -> bool {
        sentryusb_shell::run_with_timeout(Duration::from_secs(30), program, args).await.is_ok()
    }
}

/// The installed server binary, for the guard's command line.
fn own_binary() -> String {
    for p in ["/opt/sentryusb/sentryusb", "/opt/sentryusb/sentryusb-current"] {
        if Path::new(p).is_file() {
            return p.to_string();
        }
    }
    std::env::current_exe()
        .map(|p| p.to_string_lossy().trim_end_matches(" (deleted)").to_string())
        .unwrap_or_else(|_| "/opt/sentryusb/sentryusb".into())
}

/// Writes the forced-reboot marker for this boot (reboots only).
pub fn mark_forced(marker: &Path, action: PowerAction) {
    if action != PowerAction::Reboot {
        return;
    }
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    let _ = std::fs::write(marker, format!("reboot {}\n", boot.trim()));
}

/// Before a forced reboot: the marker, then stop the update receipt unit so
/// its receipt is written (a forced reboot stops no units).
async fn prepare_forced<R: Runner>(runner: &R, action: PowerAction, marker: &Path) {
    if action != PowerAction::Reboot {
        return;
    }
    mark_forced(marker, action);
    let _ = runner.run("systemctl", &["stop", UPDATE_HANDOFF_UNIT]).await;
}

pub(crate) async fn request_with<R: Runner>(runner: &R, action: PowerAction, binary: &str, marker: &Path) -> anyhow::Result<()> {
    let word = action.word();
    // The guard first: once systemd starts stopping units, starting one is
    // refused. A guard left from an earlier request keeps its own deadline.
    let unit = format!("--unit={GUARD_UNIT}");
    let mut guard_args = vec![unit.as_str(), "--collect", "--quiet", "-p", "DefaultDependencies=no", binary, "reboot-guard"];
    if action == PowerAction::PowerOff {
        guard_args.push("--poweroff");
    }
    if !runner.run("systemd-run", &guard_args).await {
        tracing::warn!("{word}: the reboot guard could not be started (already running?)");
    }
    // A guard that exits at once (an older binary without `reboot-guard`
    // after a downgrade) would otherwise fail silently.
    tokio::time::sleep(if cfg!(test) { Duration::ZERO } else { Duration::from_secs(1) }).await;
    let guard_armed = runner.run("systemctl", &["is-active", "--quiet", GUARD_UNIT]).await;
    if !guard_armed {
        tracing::warn!("{word}: the reboot guard is not running");
        note(&format!("{word}: the reboot guard is not running (an older binary without `reboot-guard`?); a hung {word} will not be forced")).await;
    }
    if runner.run("systemctl", &[word]).await {
        return Ok(());
    }
    tracing::warn!("{word}: `systemctl {word}` was refused; forcing it");
    note(&format!("`systemctl {word}` was refused; trying `systemctl {word} --force`")).await;
    prepare_forced(runner, action, marker).await;
    if runner.run("systemctl", &[word, "--force"]).await {
        return Ok(());
    }
    note(&format!("`systemctl {word} --force` failed; trying `{word} -f`")).await;
    if runner.run(word, &["-f"]).await {
        return Ok(());
    }
    if guard_armed {
        // The guard forces it (through the kernel if need be): callers treat
        // this as a reboot on its way, not as a failure they report.
        note(&format!("{word} could not be requested; the guard forces it within {} min", (GUARD_SOFT_WAIT + GUARD_FORCE_WAIT).as_secs().div_ceil(60))).await;
        tracing::error!("{word}: every request was refused; the reboot guard forces it");
        return Ok(());
    }
    note(&format!("{word} could not be requested and no guard is running")).await;
    anyhow::bail!("The Pi could not start a {word}")
}

/// Reboots the Pi through the bounded path. Returns once the reboot has been
/// queued (the caller keeps running until systemd stops it).
pub async fn request_reboot(reason: &str) -> anyhow::Result<()> {
    request(PowerAction::Reboot, reason).await
}

/// Powers the Pi off through the bounded path.
pub async fn request_poweroff(reason: &str) -> anyhow::Result<()> {
    request(PowerAction::PowerOff, reason).await
}

async fn request(action: PowerAction, reason: &str) -> anyhow::Result<()> {
    // docs/sentry-usb-logs.md section 4: one upload of the logs first, for at most 5 s.
    crate::carlink::pilogs::before_restart().await;
    tracing::info!("{} requested: {reason}", action.word());
    note(&format!("{} requested: {reason}", action.word())).await;
    request_with(&Shell, action, &own_binary(), Path::new(FORCED_REBOOT_MARKER)).await
}

// ── The guard ───────────────────────────────────────────────────────────

/// One step of the guard, after its wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardAction {
    /// `systemctl reboot --force` (no more unit stops).
    Force,
    /// sysrq `s`: emergency sync of all file systems.
    SysrqSync,
    /// sysrq `b` (reboot) or `o` (power off) at once, skipping device shutdown.
    SysrqFinal,
}

/// The guard's steps with the wait before each.
pub fn guard_plan() -> [(Duration, GuardAction); 3] {
    [
        (GUARD_SOFT_WAIT, GuardAction::Force),
        (GUARD_FORCE_WAIT, GuardAction::SysrqSync),
        (GUARD_SYNC_WAIT, GuardAction::SysrqFinal),
    ]
}

/// Runs the plan: waits, then acts, step by step. The guard only gets past a
/// step when the Pi is still up, so each step runs only after its full wait.
pub fn run_guard(mut sleep: impl FnMut(Duration), mut act: impl FnMut(GuardAction)) {
    for (wait, action) in guard_plan() {
        sleep(wait);
        act(action);
    }
}

/// `sentryusb reboot-guard`: the guard's process (in its transient unit).
pub fn guard_main(action: PowerAction) -> i32 {
    let word = action.word();
    let log = TraceLog::default();
    let say = |text: String| {
        kmsg(&text);
        let _ = log.append(&text);
    };
    run_guard(std::thread::sleep, |step| match step {
        GuardAction::Force => {
            say(format!("guard: still up {} s after the {word} request; forcing it (systemctl {word} --force)", GUARD_SOFT_WAIT.as_secs()));
            if action == PowerAction::Reboot {
                mark_forced(Path::new(FORCED_REBOOT_MARKER), action);
                let _ = std::process::Command::new("timeout").args(["20", "systemctl", "stop", UPDATE_HANDOFF_UNIT]).status();
            }
            let ok = std::process::Command::new("systemctl").args([word, "--force"]).status().map(|s| s.success()).unwrap_or(false);
            if !ok {
                say(format!("guard: systemctl {word} --force failed"));
            }
        }
        GuardAction::SysrqSync => {
            say(format!("guard: still up after the forced {word}; emergency sync, then a kernel {word} through sysrq"));
            sysrq('s');
        }
        GuardAction::SysrqFinal => {
            sysrq(if action == PowerAction::PowerOff { 'o' } else { 'b' });
        }
    });
    1
}

fn sysrq(key: char) {
    // Root can always write the trigger, whatever the kernel.sysrq mask says.
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/proc/sysrq-trigger") {
        let _ = f.write_all(&[key as u8]);
    }
}

// ── The trace service ───────────────────────────────────────────────────

/// One kernel log record from /dev/kmsg ("prio,seq,usec,flags;text\n…") as text.
pub fn kmsg_record_text(record: &str) -> Option<&str> {
    let (_, rest) = record.split_once(';')?;
    let text = rest.lines().next().unwrap_or("").trim_end();
    (!text.is_empty()).then_some(text)
}

/// Pending systemd jobs (`systemctl list-jobs --no-legend --plain` output) as one line.
pub fn summarize_jobs(list: &str) -> String {
    let mut jobs: Vec<String> = Vec::new();
    for line in list.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 4 {
            jobs.push(format!("{} {} {}", f[1], f[2], f[3]));
        }
    }
    if jobs.is_empty() {
        "jobs: none pending".into()
    } else {
        format!("jobs ({}): {}", jobs.len(), jobs.join("; "))
    }
}

/// `sentryusb shutdown-trace watch`: runs from the start of a shutdown until
/// systemd stops it or /mutable goes read-only or away.
pub fn trace_main() -> i32 {
    let log = TraceLog::default();
    let _ = log.trim();
    let mut kernel = open_kmsg();
    let _ = log.append("shutdown trace: shutdown started");
    let mut last_jobs = String::new();
    let mut kernel_lines = KernelLines::default();
    loop {
        if !log.writable() {
            kmsg("shutdown trace: /mutable is no longer writable; stopping");
            return 0;
        }
        let mut batch = Vec::new();
        let jobs = std::process::Command::new("timeout")
            .args(["5", "systemctl", "list-jobs", "--no-legend", "--plain", "--no-pager"])
            .output()
            .map(|o| summarize_jobs(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_else(|_| "jobs: systemctl did not answer".into());
        if jobs != last_jobs {
            batch.push(jobs.clone());
            last_jobs = jobs;
        }
        if let Some(k) = kernel.as_mut() {
            let mut buf = vec![0u8; 8192];
            for _ in 0..400 {
                match k.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let rec = String::from_utf8_lossy(&buf[..n]);
                        if let Some(text) = kmsg_record_text(&rec) {
                            kernel_lines.push(text, &mut batch);
                        }
                    }
                    // EPIPE: records were overwritten; reading goes on after them.
                    Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
                    Err(_) => break,
                }
            }
            kernel_lines.flush(&mut batch);
        }
        let _ = log.append_many(&batch);
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// The kernel lines of one traced shutdown: our own lines skipped, repeats
/// collapsed into a count, each cut to [`TRACE_KERNEL_LINE_LEN`], and at most
/// [`TRACE_KERNEL_LINES`] in all (then one line saying the rest was dropped).
#[derive(Default)]
pub struct KernelLines {
    written: usize,
    last: String,
    repeats: usize,
    capped: bool,
}

impl KernelLines {
    /// Adds one kernel message; lines ready for the log go to `out`.
    pub fn push(&mut self, text: &str, out: &mut Vec<String>) {
        if text.starts_with("sentryusb:") || self.capped {
            return;
        }
        if text == self.last {
            self.repeats += 1;
            return;
        }
        self.flush(out);
        if self.written >= TRACE_KERNEL_LINES {
            self.capped = true;
            out.push(format!("kernel: more than {TRACE_KERNEL_LINES} kernel lines; the rest of this shutdown's are not recorded"));
            return;
        }
        let mut cut = text.len().min(TRACE_KERNEL_LINE_LEN);
        while !text.is_char_boundary(cut) { cut -= 1; }
        out.push(format!("kernel: {}", &text[..cut]));
        self.written += 1;
        self.last = text.to_string();
    }

    /// Writes out a pending repeat count.
    pub fn flush(&mut self, out: &mut Vec<String>) {
        if self.repeats > 0 {
            out.push(format!("kernel: (the line above repeated {} more times)", self.repeats));
            self.repeats = 0;
        }
    }
}

fn open_kmsg() -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open("/dev/kmsg").ok()?;
    f.seek(SeekFrom::End(0)).ok()?;
    Some(f)
}

/// `sentryusb shutdown-trace note <text>`.
pub fn note_main(text: &str) -> i32 {
    kmsg(text);
    match TraceLog::default().append(text) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("shutdown-trace: {e}");
            1
        }
    }
}

/// The last line of the shutdown log, if any (for status and diagnostics).
pub fn last_line(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const MOUNTINFO_RW: &str = "22 1 179:2 / / ro,noatime shared:1 - ext4 /dev/root ro\n\
        30 22 179:3 / /mutable rw,noatime shared:5 - ext4 /dev/mmcblk0p3 rw\n";
    const MOUNTINFO_RO: &str = "22 1 179:2 / / ro,noatime shared:1 - ext4 /dev/root ro\n\
        30 22 179:3 / /mutable ro,noatime shared:5 - ext4 /dev/mmcblk0p3 ro\n";

    fn log_in(dir: &Path, mountinfo: &str, cap: u64) -> TraceLog {
        let mi = dir.join("mountinfo");
        std::fs::write(&mi, mountinfo).unwrap();
        TraceLog { path: dir.join("shutdown.log"), mount_point: "/mutable".into(), mountinfo: mi, cap }
    }

    #[test]
    fn mount_state_is_read_from_mountinfo() {
        assert!(mounted_rw(MOUNTINFO_RW, "/mutable"));
        assert!(!mounted_rw(MOUNTINFO_RO, "/mutable"));
        assert!(!mounted_rw(MOUNTINFO_RW, "/backingfiles"));
        // A later read-only remount over it wins.
        let remounted = format!("{MOUNTINFO_RW}31 22 179:3 / /mutable ro,noatime - ext4 /dev/mmcblk0p3 ro\n");
        assert!(!mounted_rw(&remounted, "/mutable"));
    }

    #[test]
    fn lines_are_appended_only_while_mutable_is_writable() {
        let dir = tempfile::tempdir().unwrap();
        let log = log_in(dir.path(), MOUNTINFO_RW, 64 * 1024);
        assert!(log.append("archiveloop: stopping").unwrap());
        assert!(log.append("two\nlines").unwrap());
        let text = std::fs::read_to_string(&log.path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.lines().next().unwrap().ends_with("archiveloop: stopping"));
        assert!(text.contains("two lines"));
        std::fs::write(&log.mountinfo, MOUNTINFO_RO).unwrap();
        assert!(!log.append("not written").unwrap());
        assert!(!std::fs::read_to_string(&log.path).unwrap().contains("not written"));
        assert!(last_line(&log.path).unwrap().ends_with("two lines"));
    }

    #[test]
    fn the_log_is_capped_to_its_newest_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = log_in(dir.path(), MOUNTINFO_RW, 4096);
        for i in 0..400 {
            log.append(&format!("line {i}")).unwrap();
        }
        let text = std::fs::read_to_string(&log.path).unwrap();
        assert!(text.len() as u64 <= 4096);
        assert!(text.contains("line 399"));
        assert!(!text.contains("line 0\n"));
        // Whole lines only.
        assert!(text.lines().all(|l| l.contains(" up=")));
    }

    #[test]
    fn long_lines_are_cut() {
        let line = format_line("2026-12-16 10:00:00", 12.34, &"é".repeat(500));
        assert!(line.len() < 700);
        assert!(line.starts_with("2026-12-16 10:00:00 up=12.3s "));
        assert!(line.ends_with("…\n"));
    }

    #[test]
    fn kernel_records_and_jobs_are_summarized() {
        assert_eq!(kmsg_record_text("6,1234,5678,-;usb 2-2: USB disconnect, device number 2\n SUBSYSTEM=usb\n"),
            Some("usb 2-2: USB disconnect, device number 2"));
        assert_eq!(kmsg_record_text("garbage"), None);
        let jobs = "123 mnt-archive.mount stop running\n124 reboot.target start waiting\n";
        assert_eq!(summarize_jobs(jobs), "jobs (2): mnt-archive.mount stop running; reboot.target start waiting");
        assert_eq!(summarize_jobs(""), "jobs: none pending");
    }

    #[test]
    fn the_guard_forces_then_restarts_through_the_kernel_only_after_each_wait() {
        let clock = std::cell::Cell::new(Duration::ZERO);
        let events = std::cell::RefCell::new(Vec::new());
        run_guard(
            |d| clock.set(clock.get() + d),
            |a| events.borrow_mut().push(format!("{a:?} at {}", clock.get().as_secs())),
        );
        assert_eq!(events.into_inner(), vec!["Force at 150", "SysrqSync at 210", "SysrqFinal at 215"]);
        // Long enough for every bounded stop (30 s each, the archive loop's
        // 25 s) to finish a normal reboot first.
        assert!(GUARD_SOFT_WAIT >= Duration::from_secs(120));
    }

    #[test]
    fn the_guard_does_nothing_before_its_first_wait_ends() {
        // A guard stopped during its first wait (the Pi rebooted) never acts.
        let acted = std::cell::Cell::new(false);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_guard(|_| panic!("process ended"), |_| acted.set(true));
        }));
        assert!(r.is_err());
        assert!(!acted.get());
    }

    struct Recorder {
        calls: Mutex<Vec<String>>,
        fail: Vec<&'static str>,
    }

    impl Runner for Recorder {
        async fn run(&self, program: &str, args: &[&str]) -> bool {
            let call = format!("{program} {}", args.join(" "));
            self.calls.lock().unwrap().push(call.clone());
            !self.fail.iter().any(|f| call.starts_with(f))
        }
    }

    fn marker() -> PathBuf {
        std::env::temp_dir().join(format!("sentryusb-reboot-forced-{}-{:?}", std::process::id(), std::thread::current().id()))
    }

    #[tokio::test]
    async fn a_reboot_starts_the_guard_first_then_asks_systemd() {
        let r = Recorder { calls: Mutex::new(Vec::new()), fail: vec![] };
        request_with(&r, PowerAction::Reboot, "/opt/sentryusb/sentryusb", &marker()).await.unwrap();
        let calls = r.calls.into_inner().unwrap();
        assert_eq!(calls, vec![
            "systemd-run --unit=sentryusb-reboot-guard --collect --quiet -p DefaultDependencies=no /opt/sentryusb/sentryusb reboot-guard",
            "systemctl is-active --quiet sentryusb-reboot-guard",
            "systemctl reboot",
        ]);
    }

    #[tokio::test]
    async fn a_refused_reboot_falls_back_to_forced_ones() {
        let r = Recorder { calls: Mutex::new(Vec::new()), fail: vec!["systemd-run", "systemctl reboot"] };
        request_with(&r, PowerAction::Reboot, "/bin/x", &marker()).await.unwrap();
        let calls = r.calls.into_inner().unwrap();
        assert_eq!(&calls[2..], ["systemctl reboot", "systemctl stop sentryusb-auto-update-handoff.service", "systemctl reboot --force", "reboot -f"]);
        // The forced reboot is marked for this boot, so an update's receipt is written.
        let m = std::fs::read_to_string(marker()).unwrap();
        assert!(m.starts_with("reboot "));
        let _ = std::fs::remove_file(marker());
    }

    #[tokio::test]
    async fn every_request_refused_is_ok_only_while_the_guard_runs() {
        // The guard is up: it forces the reboot, so callers must not report
        // a failure (and an update must stay "awaiting reboot").
        let r = Recorder { calls: Mutex::new(Vec::new()), fail: vec!["systemctl reboot", "reboot"] };
        request_with(&r, PowerAction::Reboot, "/bin/x", &marker()).await.unwrap();
        let _ = std::fs::remove_file(marker());
        // No guard (an older binary, or systemd-run refused): a real failure.
        let r = Recorder { calls: Mutex::new(Vec::new()), fail: vec!["systemctl", "reboot", "systemd-run"] };
        assert!(request_with(&r, PowerAction::Reboot, "/bin/x", &marker()).await.is_err());
    }

    #[tokio::test]
    async fn a_guard_that_did_not_stay_up_is_noticed() {
        // systemd-run succeeds but the unit is gone a moment later (a binary
        // without `reboot-guard`): the reboot still goes ahead.
        let r = Recorder { calls: Mutex::new(Vec::new()), fail: vec!["systemctl is-active"] };
        request_with(&r, PowerAction::Reboot, "/bin/x", &marker()).await.unwrap();
        let calls = r.calls.into_inner().unwrap();
        assert_eq!(calls[1], "systemctl is-active --quiet sentryusb-reboot-guard");
        assert_eq!(calls[2], "systemctl reboot");
    }

    #[tokio::test]
    async fn a_power_off_uses_the_same_path() {
        let r = Recorder { calls: Mutex::new(Vec::new()), fail: vec![] };
        request_with(&r, PowerAction::PowerOff, "/bin/x", &marker()).await.unwrap();
        let calls = r.calls.into_inner().unwrap();
        assert!(calls[0].ends_with("/bin/x reboot-guard --poweroff"));
        assert_eq!(calls[2], "systemctl poweroff");
    }

    #[test]
    fn every_reboot_and_power_off_in_the_server_goes_through_the_bounded_path() {
        // The Reboot and Shut down buttons and the storage repair: a plain
        // `reboot` would skip the guard and the shutdown log. Both update
        // paths restart through crate::update_restart (its own retries,
        // forced restart and update-log trace); checked below.
        let sources = [
            ("system.rs", include_str!("system.rs")),
            ("storage_repair.rs", include_str!("storage_repair.rs")),
        ];
        for (name, src) in sources {
            for raw in ["run(\"reboot\"", "run(\"poweroff\"", "run(\"shutdown\"", "\"systemctl\", &[\"reboot", "\"systemctl\", &[\"poweroff",
                        "run_capture(t, \"reboot\""] {
                assert!(!src.contains(raw), "{name} still calls {raw} directly");
            }
            assert!(src.contains("crate::power::request_"), "{name} does not use crate::power");
        }
        for (name, src) in [("update.rs", include_str!("update.rs")), ("auto_update.rs", include_str!("auto_update.rs")),
            ("auto_update_packages.rs", include_str!("auto_update_packages.rs"))] {
            assert!(src.contains("crate::update_restart::restart("), "{name} does not restart through crate::update_restart");
        }
        let system = include_str!("system.rs");
        assert!(system.contains("crate::power::request_reboot(\"Reboot button in the web UI\")"));
        assert!(system.contains("crate::power::request_poweroff(\"Shut down button in the web UI\")"));
    }

    #[test]
    fn kernel_lines_are_capped_and_repeats_collapsed() {
        let mut k = KernelLines::default();
        let mut out = Vec::new();
        k.push("sentryusb: our own line", &mut out);
        for _ in 0..50 {
            k.push("rtw89_8922au_git 1-1.2:1.0: timed out", &mut out);
        }
        k.push("usb 1-1.2: USB disconnect", &mut out);
        assert_eq!(out, vec![
            "kernel: rtw89_8922au_git 1-1.2:1.0: timed out",
            "kernel: (the line above repeated 49 more times)",
            "kernel: usb 1-1.2: USB disconnect",
        ]);
        let mut out = Vec::new();
        for i in 0..1000 {
            k.push(&format!("line {i} {}", "x".repeat(400)), &mut out);
        }
        assert!(out.len() <= TRACE_KERNEL_LINES + 1);
        assert!(out.last().unwrap().contains("not recorded"));
        assert!(out.iter().all(|l| l.len() <= TRACE_KERNEL_LINE_LEN + 9));
        // A whole flooded shutdown fits in the half of the log a trim keeps.
        let bytes: usize = out.iter().map(|l| format_line("2026-12-16 10:00:00", 100.0, l).len()).sum();
        assert!((bytes as u64) < SHUTDOWN_LOG_CAP / 2);
    }

    #[test]
    fn several_lines_go_out_in_one_append() {
        let dir = tempfile::tempdir().unwrap();
        let log = log_in(dir.path(), MOUNTINFO_RW, 64 * 1024);
        assert!(!log.append_many(&[]).unwrap());
        assert!(log.append_many(&["a".into(), "b".into()]).unwrap());
        let text = std::fs::read_to_string(&log.path).unwrap();
        assert_eq!(text.lines().count(), 2);
    }
}
