//! The update log: every step of an update, kept across restarts in
//! `/mutable/sentryusb-update.log`.
//!
//! journald is volatile on the Pi and the archive loop's kernel log stops as
//! soon as a shutdown starts, so an update whose restart hung left nothing to
//! look at. Lines come from three places: the update modules' own `tracing`
//! events (a layer in `main.rs` hands them to [`event`]), the progress shown
//! in the web UI (`status`), and explicit lines such as the patch script's
//! output ([`line`]).
//!
//! One thread writes, fed by a bounded channel: a stalled card costs lines,
//! never a caller. Each batch is flushed to the card, so the last line before
//! a hang is on it. The file is open only while a batch is written, which
//! lets `/mutable` unmount.

use std::borrow::Cow;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;

/// The file moves to `.1` before it grows past this.
const MAX_BYTES: u64 = 1_000_000;
/// Lines waiting for the writer; more are dropped and counted.
const QUEUE: usize = 1024;
/// Longest message kept on one line.
const MAX_MESSAGE: usize = 4000;

/// The modules whose `tracing` events belong in the update log.
const TARGETS: [&str; 9] = [
    "sentryusb_api::update",
    "sentryusb_api::auto_update",
    "sentryusb_api::update_attempt",
    "sentryusb_api::update_file",
    "sentryusb_api::update_restart",
    "sentryusb_api::release_download",
    "sentryusb_api::release_signature",
    "sentryusb_api::runtime_patches",
    "sentryusb::migrate",
];

static LOG: OnceLock<UpdateLog> = OnceLock::new();
/// The last progress message, for a page opened during an update. Memory only.
static LATEST: Mutex<Option<serde_json::Value>> = Mutex::new(None);

/// Where the update log is.
pub fn path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| format!("{}/sentryusb-update.log", sentryusb_config::mutable_dir()))
}

/// Starts the writer. Only the web server calls this; before it, and in the
/// short-lived subcommands, every line is ignored.
pub fn start() {
    match UpdateLog::start(PathBuf::from(path()), MAX_BYTES, QUEUE) {
        Ok(log) => {
            let _ = LOG.set(log);
        }
        Err(e) => tracing::warn!("The update log could not be started: {e}"),
    }
}

/// Adds a line; `tag` says which part of the update it is from.
pub fn line(tag: &str, message: &str) {
    if let Some(log) = LOG.get() {
        log.line(tag, message);
    }
}

/// Whether events of this `tracing` target belong in the update log.
pub fn is_update_target(target: &str) -> bool {
    TARGETS.iter().any(|t| target.strip_prefix(t).is_some_and(|rest| rest.is_empty() || rest.starts_with("::")))
}

/// Adds a `tracing` event of an update module.
pub fn event(level: &tracing::Level, target: &str, message: &str) {
    let Some(log) = LOG.get() else { return };
    let (tag, message) = event_line(level, target, message);
    log.line(tag, &message);
}

fn event_line<'a>(level: &tracing::Level, target: &'a str, message: &str) -> (&'a str, String) {
    let tag = target.strip_prefix("sentryusb_api::").or_else(|| target.strip_prefix("sentryusb::")).unwrap_or(target);
    // The tag already says what these prefixes of the journal lines say.
    let message = ["[migrate] ", "[auto-update] ", "update.rs: ", "update: "]
        .iter()
        .find_map(|prefix| message.strip_prefix(prefix))
        .unwrap_or(message);
    let level = match *level {
        tracing::Level::ERROR => "ERROR: ",
        tracing::Level::WARN => "WARNING: ",
        _ => "",
    };
    (tag, format!("{level}{message}"))
}

/// Sends update progress to the web UI and keeps it in the update log.
pub(crate) fn status(hub: &sentryusb_ws::Hub, data: serde_json::Value) {
    if let Some(log) = LOG.get() {
        log.status(&data);
    }
    *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(data.clone());
    hub.broadcast("update_status", data);
}

/// What [`status`] last said, or none since [`forget_status`].
pub(crate) fn latest_status() -> Option<serde_json::Value> {
    LATEST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// A new update starts: what the one before it said is over.
pub(crate) fn forget_status() {
    *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Waits, briefly, until everything logged so far is on the card. For just
/// before a restart.
pub(crate) async fn flush() {
    if let Some(log) = LOG.get() {
        log.flush(Duration::from_secs(3)).await;
    }
}

/// A progress message as one line. A download is logged once per quarter, not
/// once per percent.
fn status_line(data: &serde_json::Value) -> String {
    let text = |key: &str| data[key].as_str().filter(|s| !s.is_empty());
    let mut line = text("status").unwrap_or("unknown").to_string();
    if let Some(message) = text("message").or_else(|| text("error")).or_else(|| text("output")) {
        line.push_str(": ");
        line.push_str(message);
    }
    if let Some(percent) = data["percent"].as_i64() {
        line.push_str(&format!(" {}%", percent / 25 * 25));
    }
    line
}

/// Colour codes and other terminal sequences.
pub(crate) static COLOURS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("a constant pattern"));

/// What the logs on the card and the diagnostics people share must not hold: a
/// failed command brings all its output with it (the Bluetooth action names
/// the car and its address there). A value may run to the end of `message`, so
/// a whole report goes through this line by line.
pub(crate) fn without_private_data(message: &str) -> String {
    static PRIVATE: LazyLock<[(Regex, &str); 5]> = LazyLock::new(|| {
        let re = |pattern: &str| Regex::new(pattern).expect("a constant pattern");
        [
            // A download link's query can hold a signature.
            (re(r#"(https?://[^\s?"]+)\?[^\s)"]+"#), "$1?[hidden]"),
            // Also the shortened form, `vin=abc…1234`.
            (re(r#"(?i)\b(vin["']?\s*[=:]\s*["']?)[^\s,;)}"']+"#), "$1[hidden]"),
            // The digits at the end tell a VIN from a 17-letter word.
            (re(r"(?i)\b[A-HJ-NPR-Z0-9]{13}[0-9]{4}\b"), "[VIN]"),
            // The name the car sends over Bluetooth is made from its VIN.
            (re(r"\bS[0-9a-fA-F]{16}[A-Z]\b"), "[car]"),
            // Also within `dev_AA_BB_…`. One kind of separator and whole
            // groups: the time in a clip's name is no address.
            (re(r"(?i)(\b|_)(?:(?:[0-9a-f]{2}:){5,}|(?:[0-9a-f]{2}_){5,}|(?:[0-9a-f]{2}-){5,})[0-9a-f]{2}(\b|_)"), "$1[address]$2"),
        ]
    });
    let mut text = sentryusb_notify::redact_credential_values(message.to_string());
    for (pattern, with) in PRIVATE.iter() {
        if let Cow::Owned(cleaned) = pattern.replace_all(&text, *with) {
            text = cleaned;
        }
    }
    text
}

/// One log line: local time, seconds since boot, the boot, then the message.
/// The clock can be wrong until the network is up; the uptime never is.
fn format_line(now: chrono::DateTime<chrono::Local>, uptime: f64, boot: &str, tag: &str, message: &str) -> String {
    let message = without_private_data(&COLOURS.replace_all(message, ""));
    // The patch script starts its lines with the tag they already have.
    let message = message.trim();
    let message = message.strip_prefix(&format!("[{tag}] ")).unwrap_or(message);
    let mut text = message.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | ");
    if text.len() > MAX_MESSAGE {
        text.truncate(text.floor_char_boundary(MAX_MESSAGE));
        text.push('…');
    }
    let text = text.replace(|c: char| c.is_control(), " ");
    format!("{} up={uptime:.1}s boot={boot} [{tag}] {text}\n", now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false))
}

fn uptime() -> f64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0)
}

fn boot() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| crate::update::read_boot_id().map_or_else(|| "unknown".into(), |id| id.chars().take(8).collect()))
}

enum Entry {
    Line(String),
    Flush(tokio::sync::oneshot::Sender<()>),
}

struct UpdateLog {
    tx: SyncSender<Entry>,
    dropped: Arc<AtomicU64>,
    /// The last progress line, so a repeated one is logged once.
    last_status: Mutex<String>,
}

impl UpdateLog {
    fn start(path: PathBuf, max_bytes: u64, queue: usize) -> std::io::Result<UpdateLog> {
        let (tx, rx) = sync_channel(queue);
        let dropped = Arc::new(AtomicU64::new(0));
        let lost = dropped.clone();
        std::thread::Builder::new().name("update-log".into()).spawn(move || write_loop(&rx, &path, max_bytes, &lost))?;
        Ok(UpdateLog { tx, dropped, last_status: Mutex::default() })
    }

    /// Never waits: with the queue full the line is dropped and counted.
    fn line(&self, tag: &str, message: &str) {
        let line = format_line(chrono::Local::now(), uptime(), boot(), tag, message);
        if self.tx.try_send(Entry::Line(line)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn status(&self, data: &serde_json::Value) {
        let line = status_line(data);
        {
            let mut last = self.last_status.lock().unwrap_or_else(|e| e.into_inner());
            if *last == line {
                return;
            }
            last.clone_from(&line);
        }
        self.line("progress", &line);
    }

    async fn flush(&self, wait: Duration) {
        let (done, written) = tokio::sync::oneshot::channel();
        if self.tx.try_send(Entry::Flush(done)).is_ok() {
            let _ = tokio::time::timeout(wait, written).await;
        }
    }
}

fn write_loop(rx: &Receiver<Entry>, path: &Path, max_bytes: u64, dropped: &AtomicU64) {
    while let Ok(first) = rx.recv() {
        let mut waiting = Vec::new();
        let mut lines = Vec::new();
        for entry in std::iter::once(first).chain(std::iter::from_fn(|| rx.try_recv().ok()).take(QUEUE)) {
            match entry {
                Entry::Line(line) => lines.push(line),
                Entry::Flush(done) => waiting.push(done),
            }
        }
        let lost = dropped.swap(0, Ordering::Relaxed);
        if lost > 0 {
            lines.push(format_line(chrono::Local::now(), uptime(), boot(), "log", &format!("{lost} lines were lost: the card was too slow")));
        }
        if let Err(e) = append(path, max_bytes, &lines) {
            tracing::debug!("update log: {e}");
        }
        for done in waiting {
            let _ = done.send(());
        }
    }
}

/// Appends `lines`, one write each, and flushes them to the card. The full
/// file becomes `.1`, replacing the one before it.
fn append(path: &Path, max_bytes: u64, lines: &[String]) -> std::io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let open = || std::fs::OpenOptions::new().append(true).create(true).open(path);
    let mut file = open()?;
    let mut size = file.metadata()?.len();
    for line in lines {
        if size > 0 && size + line.len() as u64 > max_bytes {
            file.sync_data()?;
            let mut old = path.as_os_str().to_owned();
            old.push(".1");
            std::fs::rename(path, old)?;
            file = open()?;
            size = 0;
        }
        file.write_all(line.as_bytes())?;
        size += line.len() as u64;
    }
    file.sync_data()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    /// A log nobody writes out: what a stalled card looks like to a caller.
    fn stalled(queue: usize) -> (UpdateLog, Receiver<Entry>) {
        let (tx, rx) = sync_channel(queue);
        (UpdateLog { tx, dropped: Arc::default(), last_status: Mutex::default() }, rx)
    }

    #[tokio::test]
    async fn a_line_is_in_the_file_right_after_logging_with_time_uptime_and_boot() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("update.log");
        let log = UpdateLog::start(path.clone(), MAX_BYTES, QUEUE).unwrap();
        log.line("restart", "Restarting the Pi");
        log.flush(Duration::from_secs(5)).await;
        let text = read(&path);
        let form = regex::Regex::new(
            r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d[+-]\d\d:\d\d up=\d+\.\ds boot=[0-9a-z]{1,8} \[restart\] Restarting the Pi\n$",
        ).unwrap();
        assert!(form.is_match(&text), "{text}");
        log.line("restart", "second");
        log.flush(Duration::from_secs(5)).await;
        assert_eq!(read(&path).lines().count(), 2);
    }

    #[test]
    fn a_message_stays_on_one_line() {
        let line = format_line(chrono::Local::now(), 1.0, "abcd1234", "t", "one\n\n  • two\u{1b}[31m\n");
        assert!(line.ends_with("[t] one | • two\n"), "{line}");
        let long = format_line(chrono::Local::now(), 1.0, "abcd1234", "t", &"é".repeat(MAX_MESSAGE));
        assert!(long.len() < MAX_MESSAGE + 100 && long.ends_with("…\n"));
    }

    /// The message of a line, as it is in the file.
    fn logged(tag: &str, message: &str) -> String {
        let line = format_line(chrono::Local::now(), 1.0, "abcd1234", tag, message);
        line.trim_end().split_once(&format!("[{tag}] ")).unwrap().1.to_string()
    }

    #[test]
    fn colours_and_a_repeated_tag_are_left_out() {
        assert_eq!(logged("patches", "\u{1b}[0;32m[patches]\u{1b}[0m bfq: already active on sda"), "bfq: already active on sda");
        assert_eq!(logged("t", "\u{1b}[1;38;5;9mred\u{1b}[m \u{1b}[2Kline"), "red line");
    }

    #[test]
    fn the_car_and_credentials_are_not_kept() {
        // What a failed Bluetooth action prints, with made-up values.
        let text = logged("auto_update", "v2.0.0 waits for a later archive: command failed (exit 1): \
            \u{1b}[32m INFO\u{1b}[0m sentryusb-ble-action: verb=sentry-state domain=None vin=1FA…0001\n\
            scanning for Tesla (expecting beacon name S0123456789abcdefC)\n\
            connected (held until link drops) — peer=AA:BB:CC:DD:EE:FF scan_rssi=-60\n\
            /org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF for 1FAKEVNN000000001\nError: timed out after 60s");
        for private in ["1FA", "0001", "0123456789abcdef", "AA:BB", "AA_BB", "FF"] {
            assert!(!text.contains(private), "{private}: {text}");
        }
        for kept in ["v2.0.0 waits for a later archive", "verb=sentry-state", "scan_rssi=-60", "timed out after 60s"] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
        let text = logged("t", "password=made-up at https://example.com/file.zip?sig=made-up (HTTP 403)");
        assert!(!text.contains("made-up") && text.contains("https://example.com/file.zip") && text.contains("HTTP 403"), "{text}");
        // Nothing an update needs is taken for a private value.
        let plain = format!("v2026.49.4 at 2026-12-14T10:11:12+00:00, sha256 {}, unit sentryusb-auto-update-1765708272123-811", "0a".repeat(32));
        assert_eq!(logged("t", &plain), plain);
    }

    #[test]
    fn only_whole_private_values_are_hidden() {
        for (message, kept) in [
            ("5YJFAKE1EF0000001 of XX", "[VIN] of XX"),
            (r#"{"vin":"5YJ...0001","state":"asleep"}"#, r#"{"vin":"[hidden]","state":"asleep"}"#),
            (r#"{"url":"https://example.com/a?sig=made-up","size":7}"#, r#"{"url":"https://example.com/a?[hidden]","size":7}"#),
            ("dev_aa_bb_cc_dd_ee_ff/service0010", "dev_[address]/service0010"),
            ("dev_AA_BB_CC_DD_EE_FF_x", "dev_[address]_x"),
            ("peer AA-BB-CC-DD-EE-FF.", "peer [address]."),
            ("DUID 00:01:00:01:2a:2b:aa:bb:cc:dd:ee:ff", "DUID [address]"),
        ] {
            assert_eq!(without_private_data(message), kept);
        }
        for plain in [
            "2026-12-14_10-11-12-front.mp4", "SentryClips/2026-12-14_10-11-12/2026-12-14_10-11-12-back.mp4",
            "2026-12-14 10:11:12.123456789", "2026_12_14_10_11_12", "backgroundstepped", "AA:BB:CC:DD:EE",
            r#""vin": """#,
        ] {
            assert_eq!(without_private_data(plain), plain);
        }
    }

    #[test]
    fn a_full_file_is_rotated_into_exactly_one_older_one() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("update.log");
        // 2.5 MB of 100-byte lines: two rotations.
        for batch in 0..25 {
            let lines: Vec<String> = (0..1000).map(|n| format!("{:<99}\n", format!("line {}", batch * 1000 + n))).collect();
            append(&path, MAX_BYTES, &lines).unwrap();
        }
        let mut names: Vec<_> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["update.log", "update.log.1"]);
        let (old, new) = (read(&d.path().join("update.log.1")), read(&path));
        assert!(old.len() as u64 <= MAX_BYTES && new.len() as u64 <= MAX_BYTES);
        assert!(old.starts_with("line 10000 ") && new.starts_with("line 20000 "), "nothing is lost between them");
        assert!(new.trim_end().ends_with("line 24999"));
    }

    #[test]
    fn only_update_modules_are_logged() {
        for target in TARGETS {
            assert!(is_update_target(target), "{target}");
        }
        assert!(is_update_target("sentryusb_api::auto_update::install"));
        for target in ["sentryusb_api", "sentryusb_api::ble", "sentryusb_api::update_log", "sentryusb", "sentryusb::https",
            "tower_http::trace", "sentryusb_api::updates"] {
            assert!(!is_update_target(target), "{target}");
        }
        assert_eq!(event_line(&tracing::Level::WARN, "sentryusb::migrate", "[migrate] slow"), ("migrate", "WARNING: slow".into()));
        assert_eq!(event_line(&tracing::Level::INFO, "sentryusb_api::auto_update::install", "staged"), ("auto_update::install", "staged".into()));
    }

    #[test]
    fn a_full_queue_neither_waits_nor_hides_the_loss() {
        let (log, rx) = stalled(4);
        let started = std::time::Instant::now();
        for n in 0..100 {
            log.line("t", &format!("line {n}"));
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(log.dropped.load(Ordering::Relaxed), 96);
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("update.log");
        let dropped = log.dropped.clone();
        drop(log);
        write_loop(&rx, &path, MAX_BYTES, &dropped);
        let text = read(&path);
        assert_eq!(text.lines().count(), 5, "{text}");
        assert!(text.contains("[log] 96 lines were lost"), "{text}");
    }

    #[test]
    fn a_missing_folder_stops_nothing() {
        let (log, rx) = stalled(4);
        log.line("t", "lost");
        drop(log);
        write_loop(&rx, Path::new("/nonexistent-folder/update.log"), MAX_BYTES, &AtomicU64::new(0));
    }

    #[test]
    fn progress_is_logged_once_per_step_and_quarter() {
        let (log, rx) = stalled(64);
        log.status(&serde_json::json!({"status": "checking", "message": "Checking release…"}));
        for percent in 0..=100 {
            log.status(&serde_json::json!({"status": "downloading", "message": "Downloading update…", "percent": percent}));
        }
        log.status(&serde_json::json!({"status": "error", "error": "No space"}));
        log.status(&serde_json::json!({"status": "restarting"}));
        let lines: Vec<String> = rx.try_iter().map(|e| match e {
            Entry::Line(l) => l.trim_end().split_once("[progress] ").unwrap().1.to_string(),
            Entry::Flush(_) => unreachable!(),
        }).collect();
        assert_eq!(lines, [
            "checking: Checking release…",
            "downloading: Downloading update… 0%", "downloading: Downloading update… 25%",
            "downloading: Downloading update… 50%", "downloading: Downloading update… 75%",
            "downloading: Downloading update… 100%",
            "error: No space", "restarting",
        ]);
    }
}
