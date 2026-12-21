//! The log uploader against a fake Sentry Mate that answers by the contract's
//! own rules (`sentryusb_carlink::files::sm::Marks`, the model the vectors'
//! `files_answers` cases run on) and keeps the bytes it took, so every test can
//! compare what arrived with the files on the "Pi".

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sentryusb_carlink::files::{self, sm};
use sentryusb_carlink::keys::PiKey;

use super::book::{Owner, Paths, STATE_FILE};
use super::http::{Reply, Server};
use super::redact::Redactor;
use super::*;
use crate::mqtt_wire::BrokerUrl;

const BOOT_A: &str = "0123456789abcdef0123456789abcdef";
const BOOT_B: &str = "fedcba9876543210fedcba9876543210";

fn pi_key() -> PiKey {
    PiKey::from_seed(&[0x20; 32])
}

fn owner() -> Owner {
    Owner { pi_kid: pi_key().public().kid(), sm_kid: "56475aa75463474c".into(), car: "c1".into() }
}

fn server() -> Server {
    Server { broker: BrokerUrl { tls: true, host: "sm.example".into(), port: 8443 }, pin: Some([7; 32]) }
}

// ---------------------------------------------------------------- the fake Pi

#[derive(Default)]
struct HostState {
    paired: bool,
    owner: Option<Owner>,
    boot: String,
    journal: Vec<u8>,
    journal_cursor: u64,
    /// The next journal reads are cut off (no cursor comes back).
    journal_cut: u32,
    /// The entries each journal read asked for.
    journal_asked: Vec<u32>,
    archiving: bool,
    network: String,
    secrets: Vec<String>,
    reports: u32,
}

#[derive(Clone)]
struct FakeHost {
    s: Arc<Mutex<HostState>>,
    mono: Arc<AtomicU64>,
}

impl FakeHost {
    fn new() -> Self {
        let s = HostState { paired: true, boot: BOOT_A.into(), network: "wlan0 0101A8C0".into(), ..Default::default() };
        FakeHost { s: Arc::new(Mutex::new(s)), mono: Arc::new(AtomicU64::new(1_000_000)) }
    }
    fn st(&self) -> std::sync::MutexGuard<'_, HostState> {
        self.s.lock().unwrap()
    }
    fn advance(&self, ms: u64) {
        self.mono.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Host for FakeHost {
    fn target(&self) -> Option<Target> {
        let s = self.st();
        s.paired.then(|| Target { owner: s.owner.clone().unwrap_or_else(owner), server: server() })
    }
    fn seal(&self, owner: &Owner, payload: &[u8]) -> Option<Vec<u8>> {
        (owner.pi_kid == pi_key().public().kid()).then(|| files::seal(&pi_key(), payload))
    }
    fn now_ms(&self) -> u64 {
        1_797_700_000_000 + self.mono.load(Ordering::SeqCst)
    }
    fn mono_ms(&self) -> u64 {
        self.mono.load(Ordering::SeqCst)
    }
    fn synced(&self) -> bool {
        true
    }
    fn boot(&self) -> String {
        self.st().boot.clone()
    }
    fn tz_min(&self) -> i64 {
        -360
    }
    fn journal(&self, after: Option<&str>, entries: u32) -> Option<(Vec<u8>, Option<String>)> {
        let mut s = self.st();
        s.journal_asked.push(entries);
        let from = after.and_then(|c| c.parse::<u64>().ok()).unwrap_or(0) as usize;
        // At most `entries` lines (one entry a line here), the cursor after the last.
        let rest = s.journal.get(from..).unwrap_or_default();
        let len: usize = rest.split_inclusive(|b| *b == b'\n').take(entries as usize).map(<[u8]>::len).sum();
        let text = rest[..len].to_vec();
        if s.journal_cut > 0 {
            s.journal_cut -= 1;
            // Cut off: some text, no cursor.
            return Some((text[..text.len() / 2].to_vec(), None));
        }
        s.journal_cursor = (from + len) as u64;
        if text.is_empty() {
            return Some((text, None));
        }
        Some((text, Some((from + len).to_string())))
    }
    fn archiving(&self) -> bool {
        self.st().archiving
    }
    fn network(&self) -> String {
        self.st().network.clone()
    }
    fn redactor(&self) -> Redactor {
        Redactor::new(self.st().secrets.clone())
    }
    fn diagnostics(&self) -> BoxFut<Option<String>> {
        let n = {
            let mut s = self.st();
            s.reports += 1;
            s.reports
        };
        Box::pin(async move { Some(format!("====== SentryUSB Diagnostics {n} ======\nwifi password=made-up\n")) })
    }
}

// ---------------------------------------------------------------- the fake Sentry Mate

enum Script {
    /// The connection breaks before an answer.
    Break,
    /// This answer instead of the model's (nothing stored).
    Answer(u16, Option<&'static str>, &'static str),
    /// The model's answer, but part `i`'s bytes arrive broken.
    Corrupt(usize),
    /// The upload arrives and is taken, but the answer is lost.
    Lost,
}

#[derive(Default)]
struct SmState {
    marks: sm::Marks,
    /// What was taken: (name, gen) → its bytes from 0.
    stored: BTreeMap<(String, u64), Vec<u8>>,
    /// Every list that came, in order.
    lists: Vec<files::Upload>,
    script: VecDeque<Script>,
    bodies: Vec<usize>,
}

#[derive(Clone, Default)]
struct FakeSm {
    s: Arc<Mutex<SmState>>,
    offline: Arc<AtomicBool>,
}

impl FakeSm {
    fn st(&self) -> std::sync::MutexGuard<'_, SmState> {
        self.s.lock().unwrap()
    }

    /// The text Sentry Mate holds of the newest generation that has `needle`, or all of a name.
    fn text(&self, name: &str) -> String {
        let s = self.st();
        let mut out = String::new();
        for ((n, _), b) in s.stored.iter() {
            if n == name {
                out.push_str(&String::from_utf8_lossy(b));
            }
        }
        out
    }

    fn gens(&self, name: &str) -> Vec<u64> {
        self.st().stored.keys().filter(|(n, _)| n == name).map(|(_, g)| *g).collect()
    }

    fn answer(&self, body: &[u8]) -> Result<Reply, String> {
        if self.offline.load(Ordering::SeqCst) {
            return Err("no route to host".into());
        }
        let mut s = self.st();
        s.bodies.push(body.len());
        let lf = body.iter().position(|b| *b == b'\n').expect("a line");
        let line = &body[..lf];
        let pairings = [(owner().car, owner().sm_kid)];
        let up = match files::open(line, &pi_key().public(), &pairings) {
            Ok(u) => u,
            Err(e) => {
                let status = match e {
                    files::Refused::BadUpload(_) => 400,
                    files::Refused::NotPaired => 401,
                    files::Refused::TooLarge => 413,
                };
                return Ok(reply(status, None, &format!(r#"{{"error":{{"code":"{}","message":"x"}}}}"#, e.code())));
            }
        };
        assert_eq!(body.len() as u64, line.len() as u64 + 1 + up.packed(), "Content-Length is the line, its line feed and the parts");
        s.lists.push(up.clone());
        let mut packed: Vec<Vec<u8>> = Vec::new();
        let mut at = lf + 1;
        for p in &up.files {
            packed.push(body[at..at + p.packed as usize].to_vec());
            at += p.packed as usize;
        }
        let mut lost = false;
        match s.script.pop_front() {
            Some(Script::Lost) => lost = true,
            Some(Script::Break) => return Err("connection reset".into()),
            Some(Script::Answer(status, retry, b)) => return Ok(reply(status, retry, b)),
            Some(Script::Corrupt(i)) => {
                let last = packed[i].len() - 1;
                packed[i][last] ^= 0xff;
            }
            None => {}
        }
        let refs: Vec<&[u8]> = packed.iter().map(Vec::as_slice).collect();
        match s.marks.upload_body(&up, &refs) {
            Ok(answers) => {
                for (p, (a, z)) in up.files.iter().zip(answers.iter().zip(&packed)) {
                    if a.code == files::Code::Ok {
                        let bytes = files::gunzip_exact(z, p.to - p.from).unwrap();
                        let held = s.stored.entry((p.name.clone(), p.gen_no)).or_default();
                        if p.kind == files::Kind::State {
                            *held = bytes;
                        } else if (held.len() as u64) < p.to {
                            // Bytes SM holds are never thrown away; a `lost` part closes the hole.
                            let start = (held.len() as u64).max(p.from);
                            if (held.len() as u64) < p.from {
                                held.extend_from_slice(b"<lost>");
                            }
                            held.extend_from_slice(&bytes[(start - p.from) as usize..]);
                        }
                    }
                }
                if lost {
                    return Err("connection reset after the upload".into());
                }
                Ok(reply(200, None, &String::from_utf8(sm::taken_body(up.n, &answers)).unwrap()))
            }
            Err(old) => Ok(reply(409, None, &String::from_utf8(sm::old_upload_body(&old)).unwrap())),
        }
    }
}

fn reply(status: u16, retry: Option<&str>, body: &str) -> Reply {
    Reply { status, retry_after: retry.map(str::to_string), body: body.as_bytes().to_vec() }
}

impl Net for FakeSm {
    fn post(&self, s: &Server, body: Vec<u8>, _within: Duration) -> BoxFut<Result<Reply, String>> {
        assert_eq!(s, &server(), "uploads go to the broker's host and port, with its pin");
        let r = self.answer(&body);
        Box::pin(async move { r })
    }
}

// ---------------------------------------------------------------- the rig

struct Rig {
    dir: tempfile::TempDir,
    host: FakeHost,
    sm: FakeSm,
    sig: &'static Signals,
    up: Uploader<FakeHost, FakeSm>,
}

fn paths(dir: &Path) -> Paths {
    Paths { mutable: dir.join("mutable"), state: dir.join("state") }
}

impl Rig {
    fn new() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("mutable")).unwrap();
        let host = FakeHost::new();
        let sm = FakeSm::default();
        let sig: &'static Signals = Box::leak(Box::default());
        let up = Uploader::with_signals(sig, host.clone(), sm.clone(), paths(dir.path()));
        Rig { dir, host, sm, sig, up }
    }

    /// The uploader as after a restart (its memory gone, its file kept).
    fn restart(&mut self) {
        self.up = Uploader::with_signals(self.sig, self.host.clone(), self.sm.clone(), paths(self.dir.path()));
    }

    fn file(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join("mutable").join(name)
    }

    fn append(&self, name: &str, text: &str) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.file(name)).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    /// Ticks until the uploader waits for new lines (or `max` ticks), letting
    /// time pass as it asks. Returns the waits it asked for.
    async fn settle(&mut self, max: usize) -> Vec<Duration> {
        let mut waits = Vec::new();
        for _ in 0..max {
            match self.up.tick().await {
                Next::Idle => break,
                Next::In(d) if d >= Duration::from_millis(IDLE_MS) => {
                    waits.push(d);
                    break;
                }
                Next::In(d) => {
                    waits.push(d);
                    self.host.advance(d.as_millis() as u64);
                }
            }
        }
        waits
    }

    fn uploads(&self) -> usize {
        self.sm.st().lists.len()
    }
}

fn line(i: usize) -> String {
    format!("2026-12-19T18:29:{:02}.000000-0600 archive step {i}\n", i % 60)
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn everything_unconfirmed_goes_until_caught_up() {
    let mut r = Rig::new();
    let text: String = (0..2000).map(line).collect();
    r.append("archiveloop.log", &text);
    r.append("shutdown.log", "2026-12-19T18:00:00-0600 reboot requested\n");
    std::fs::write(r.file("storage_health.json"), br#"{"ok":true}"#).unwrap();
    r.host.st().journal = b"2026-12-19T18:29:04.123456-0600 sentryusb[1]: started\n".to_vec();
    r.settle(50).await;
    assert_eq!(r.sm.text("archiveloop.log"), text);
    assert_eq!(r.sm.text("shutdown.log"), "2026-12-19T18:00:00-0600 reboot requested\n");
    assert_eq!(r.sm.text("storage_health.json"), r#"{"ok":true}"#);
    assert_eq!(r.sm.text("journal.log"), "2026-12-19T18:29:04.123456-0600 sentryusb[1]: started\n");
    assert!(r.sm.text("diagnostics.txt").contains("SentryUSB Diagnostics 1"), "a report once a day");
    assert!(!r.sm.text("diagnostics.txt").contains("made-up"), "the report is redacted");
    // The order of section 4: journal.log first, then state files, then logs.
    let first = r.sm.st().lists[0].files.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    assert_eq!(first[0], "journal.log");
    let first_log = first.iter().position(|n| n.ends_with(".log") && n != "journal.log").unwrap();
    assert!(first[1..first_log].iter().all(|n| !n.ends_with(".log")), "{first:?}");
    // Numbers go up; every list says the Pi's boot and zone.
    let lists = r.sm.st().lists.clone();
    assert!(lists.windows(2).all(|w| w[1].n > w[0].n));
    assert!(lists.iter().all(|u| u.boot == BOOT_A && u.tz_min == -360 && u.car == "c1"));
    // Nothing new: nothing sent.
    let n = r.uploads();
    r.host.advance(60_000);
    r.settle(5).await;
    assert_eq!(r.uploads(), n);
    // A new line goes, from where Sentry Mate is.
    r.append("archiveloop.log", &line(2000));
    r.host.advance(60_000);
    r.settle(5).await;
    assert_eq!(r.sm.text("archiveloop.log"), format!("{text}{}", line(2000)));
    let last = r.sm.st().lists.last().unwrap().clone();
    assert_eq!((last.files[0].from, last.files[0].to), (text.len() as u64, (text.len() + line(2000).len()) as u64));
}

#[tokio::test]
async fn a_last_line_without_its_line_feed_waits() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "2026-12-19T18:29:04-0600 one\n2026-12-19T18:29:05-0600 half");
    r.settle(10).await;
    assert_eq!(r.sm.text("archiveloop.log"), "2026-12-19T18:29:04-0600 one\n");
    r.append("archiveloop.log", " a line\n");
    r.host.advance(60_000);
    r.settle(10).await;
    assert_eq!(r.sm.text("archiveloop.log"), "2026-12-19T18:29:04-0600 one\n2026-12-19T18:29:05-0600 half a line\n");
}

#[tokio::test]
async fn redacted_before_the_first_byte_is_counted() {
    let mut r = Rig::new();
    r.host.st().secrets = vec!["share-made-up-pw".into()];
    let raw = "2026-12-19T18:29:04-0600 mount //nas/cam password=share-made-up-pw vin=5YJ3E1EA0KF000001\n\
               2026-12-19T18:29:05-0600 Wi-Fi \"Example Net\" aa:bb:cc:dd:ee:ff lost 192.0.2.17\n\
               2026-12-19T18:29:06-0600 at 30.123456, -97.654321 token: abc.def\n";
    r.append("archiveloop.log", raw);
    r.settle(10).await;
    let got = r.sm.text("archiveloop.log");
    for secret in ["share-made-up-pw", "5YJ3E1EA0KF000001", "30.123456", "abc.def"] {
        assert!(!got.contains(secret), "{secret} went out: {got}");
    }
    assert!(got.contains("\"Example Net\" aa:bb:cc:dd:ee:ff lost 192.0.2.17"), "SSIDs, BSSIDs and LAN addresses are kept");
    // Offsets are those of the redacted text.
    let p = r.sm.st().lists[0].files.iter().find(|p| p.name == "archiveloop.log").unwrap().clone();
    assert_eq!(p.to, got.len() as u64);
}

#[tokio::test]
async fn a_rotated_log_is_finished_first_then_the_next_generation() {
    let mut r = Rig::new();
    r.append(super::book::LINK_LOG, "old 1\nold 2\n");
    r.settle(10).await;
    // Rotated: more lines went into the old file just before; then the new one.
    r.append(super::book::LINK_LOG, "old 3\n");
    std::fs::rename(r.file(super::book::LINK_LOG), r.file(&format!("{}.1", super::book::LINK_LOG))).unwrap();
    r.append(super::book::LINK_LOG, "new 1\n");
    r.host.advance(60_000);
    r.settle(10).await;
    let s = r.sm.st();
    let g = |gen_no: u64| String::from_utf8(s.stored[&(super::book::LINK_LOG.to_string(), gen_no)].clone()).unwrap();
    assert_eq!(g(1), "old 1\nold 2\nold 3\n", "the rotated file is the generation before");
    assert_eq!(g(2), "new 1\n");
    let lost = s.lists.iter().flat_map(|u| u.files.iter()).any(|p| p.lost);
    assert!(!lost, "nothing went missing");
}

#[tokio::test]
async fn a_truncated_log_starts_a_new_generation_that_says_lost() {
    let mut r = Rig::new();
    r.append("kernel.log", "===== boot one =====\na\n");
    r.settle(10).await;
    // Lines the Pi saw but could not send (Sentry Mate out of reach)...
    r.append("kernel.log", "b\nc\n");
    r.sm.offline.store(true, Ordering::SeqCst);
    r.host.advance(60_000);
    r.up.tick().await;
    // ...then the file cut to nothing and written anew.
    std::fs::write(r.file("kernel.log"), "x\n").unwrap();
    r.sm.offline.store(false, Ordering::SeqCst);
    r.host.st().network = "eth0 01".into();
    r.host.advance(60_000);
    r.settle(10).await;
    let s = r.sm.st();
    let p = s.lists.iter().flat_map(|u| u.files.iter()).find(|p| p.name == "kernel.log" && p.gen_no == 2).unwrap();
    assert!(p.lost && p.from == 0, "{p:?}");
    assert_eq!(s.stored[&("kernel.log".to_string(), 2)], b"x\n");
}

#[tokio::test]
async fn kernel_log_has_a_generation_for_each_boot() {
    let mut r = Rig::new();
    r.append("kernel.log", "===== boot Sat Dec 19 =====\nk1\n");
    r.settle(10).await;
    // Restarted: the late lines of the old boot, then the mirror's boot line.
    r.append("kernel.log", "k2\n===== boot Sun Dec 20 =====\nk3\n");
    r.host.st().boot = BOOT_B.into();
    r.restart();
    r.host.advance(60_000);
    r.settle(10).await;
    let s = r.sm.st();
    assert_eq!(s.stored[&("kernel.log".to_string(), 1)], b"===== boot Sat Dec 19 =====\nk1\nk2\n");
    assert_eq!(s.stored[&("kernel.log".to_string(), 2)], b"===== boot Sun Dec 20 =====\nk3\n");
    let p = s.lists.iter().flat_map(|u| u.files.iter()).find(|p| p.name == "kernel.log" && p.gen_no == 2).unwrap();
    assert_eq!(p.boot.as_deref(), Some(BOOT_B));
}

#[tokio::test]
async fn a_new_boot_begins_a_new_part() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a1\n");
    r.settle(10).await;
    r.host.st().boot = BOOT_B.into();
    r.restart();
    r.host.advance(1_000);
    r.settle(2).await;
    r.append("archiveloop.log", "b1\nb2\n");
    r.host.advance(60_000);
    r.settle(10).await;
    let s = r.sm.st();
    let parts: Vec<_> = s.lists.iter().flat_map(|u| u.files.iter()).filter(|p| p.name == "archiveloop.log").collect();
    assert_eq!(parts.last().unwrap().boot.as_deref(), Some(BOOT_B));
    assert_eq!(s.stored[&("archiveloop.log".to_string(), 1)], b"a1\nb1\nb2\n", "one generation over the restart");
}

#[tokio::test]
async fn marks_and_n_outlive_a_restart() {
    let mut r = Rig::new();
    r.append("archiveloop.log", &(0..100).map(line).collect::<String>());
    r.settle(10).await;
    let n = r.sm.st().lists.last().unwrap().n;
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(r.dir.path().join("state").join(STATE_FILE)).unwrap()).unwrap();
    assert_eq!(saved["n"], n);
    r.restart();
    r.append("archiveloop.log", &line(100));
    r.host.advance(60_000);
    r.settle(10).await;
    let s = r.sm.st();
    let last = s.lists.last().unwrap();
    assert_eq!(last.n, n + 1, "no 409: the number went on");
    let parts: Vec<_> = last.files.iter().filter(|p| p.name == "archiveloop.log").collect();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].to - parts[0].from, line(100).len() as u64, "only the new line");
}

#[tokio::test]
async fn a_pi_that_lost_its_marks_begins_at_1_then_above_the_old_generations() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\nb\n");
    r.settle(10).await;
    let last_n = r.sm.st().lists.last().unwrap().n;
    std::fs::remove_file(r.dir.path().join("state").join(STATE_FILE)).unwrap();
    r.restart();
    r.append("archiveloop.log", "c\n");
    r.host.advance(60_000);
    r.settle(10).await;
    let s = r.sm.st();
    let lists = &s.lists;
    let i = lists.iter().rposition(|u| u.n == 1).expect("n 1 first");
    assert!(lists[i + 1].n > last_n, "then above `last_n`");
    // The whole file again, as a generation above the one Sentry Mate had: some lines twice, none missing.
    assert_eq!(s.stored[&("archiveloop.log".to_string(), 2)], b"a\nb\nc\n");
}

#[tokio::test]
async fn n_never_goes_above_1_before_an_answer_without_marks() {
    // A Pi without marks: every try is n 1 until Sentry Mate answers.
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.sm.offline.store(true, Ordering::SeqCst);
    r.settle(6).await;
    r.sm.offline.store(false, Ordering::SeqCst);
    r.host.st().network = "wlan0 0202A8C0".into();
    r.settle(10).await;
    assert_eq!(r.sm.st().lists[0].n, 1);
}

#[tokio::test]
async fn retries_wait_5_s_doubling_and_a_new_network_starts_again() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.sm.offline.store(true, Ordering::SeqCst);
    let mut waits = Vec::new();
    for _ in 0..12 {
        if let Next::In(d) = r.up.tick().await {
            waits.push(d.as_millis() as u64);
            r.host.advance(d.as_millis() as u64);
        }
    }
    let tries: Vec<u64> = waits.iter().copied().filter(|w| *w >= 5_000).collect();
    for (i, w) in tries.iter().take(5).enumerate() {
        let base = 5_000u64 << i;
        assert!(*w >= base && *w <= base + base / 5, "try {i}: {w} ms ({tries:?})");
    }
    assert!(tries.iter().all(|w| *w <= 600_000 + 120_000), "at most 10 minutes (and a fifth)");
    // A failure is one line, at most one a minute.
    let lines = std::fs::read_to_string(r.file(super::book::LINK_LOG)).unwrap();
    assert!(lines.lines().count() >= 2 && lines.lines().all(|l| l.contains("upload failed")), "{lines}");
    // A new network: at once.
    r.sm.offline.store(false, Ordering::SeqCst);
    r.host.st().network = "wlan0 0202A8C0".into();
    assert_eq!(r.up.tick().await, Next::In(Duration::from_millis(SPACING_MS)));
    assert_eq!(r.sm.text("archiveloop.log"), "a\n");
    // The failure lines alone start no upload, but go with the next one.
    let n = r.uploads();
    r.host.advance(60_000);
    r.settle(5).await;
    assert_eq!(r.uploads(), n, "lines about uploading never start an upload by themselves");
    r.append("archiveloop.log", "b\n");
    r.host.advance(60_000);
    r.settle(5).await;
    assert!(r.sm.text(super::book::LINK_LOG).contains("upload failed"));
}

#[tokio::test]
async fn a_broken_connection_sends_the_same_bytes_as_a_new_upload_and_batches_halve() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.settle(10).await;
    let k = r.uploads();
    r.append("archiveloop.log", "b\n");
    r.sm.st().script.push_back(Script::Break);
    let before = r.up.batch();
    r.host.advance(60_000);
    r.settle(10).await;
    assert_eq!(r.up.batch(), before / 2, "a failure halves the batch (three successes double it again)");
    let lists = r.sm.st().lists[k..].to_vec();
    assert!(lists.len() >= 2);
    assert!(lists[1].n > lists[0].n, "a new number");
    let part = |u: &files::Upload| u.files.iter().find(|p| p.name == "archiveloop.log").cloned();
    assert_eq!(part(&lists[0]), part(&lists[1]), "the same bytes");
    assert_eq!(r.sm.text("archiveloop.log"), "a\nb\n");
}

#[tokio::test]
async fn retry_after_is_kept_to_and_401_waits_for_the_link() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.sm.st().script.push_back(Script::Answer(503, Some("7"), r#"{"error":{"code":"busy","message":"x"}}"#));
    assert_eq!(r.up.tick().await, Next::In(Duration::from_secs(7)));
    // log-push-now does not cut a Retry-After short.
    r.sig.push.store(true, Ordering::SeqCst);
    let Next::In(d) = r.up.tick().await else { panic!() };
    assert!(d <= Duration::from_secs(7) && d > Duration::ZERO);
    r.host.advance(7_000);
    r.sm.st().script.push_back(Script::Answer(401, None, r#"{"error":{"code":"not_paired","message":"x"}}"#));
    assert_eq!(r.up.tick().await, Next::In(Duration::from_millis(HOUR_MS)));
    let Next::In(d) = r.up.tick().await else { panic!() };
    assert!(d > Duration::from_secs(3000), "an hour");
    r.sig.link_up.store(true, Ordering::SeqCst);
    r.host.advance(1_000);
    r.up.tick().await;
    assert_eq!(r.sm.text("archiveloop.log"), "a\n", "at once when the link connects");
}

#[tokio::test]
async fn older_sentry_mate_waits_6_hours_and_bad_upload_goes_file_by_file() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.append("shutdown.log", "s\n");
    r.sm.st().script.push_back(Script::Answer(404, None, "<html>not found</html>"));
    assert_eq!(r.up.tick().await, Next::In(Duration::from_millis(6 * HOUR_MS)));
    r.sig.link_up.store(true, Ordering::SeqCst);
    r.sm.st().script.push_back(Script::Answer(400, None, r#"{"error":{"code":"bad_upload","message":"x"}}"#));
    r.up.tick().await;
    r.settle(40).await;
    let lists = r.sm.st().lists.clone();
    assert!(lists[2..].iter().all(|u| u.files.iter().map(|p| &p.name).collect::<std::collections::BTreeSet<_>>().len() == 1), "one file an upload");
    assert_eq!(r.sm.text("archiveloop.log"), "a\n");
    assert_eq!(r.sm.text("shutdown.log"), "s\n");
}

#[tokio::test]
async fn a_bad_part_is_sent_again_and_after_three_its_bytes_are_left_out() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.settle(10).await;
    r.append("archiveloop.log", "bad\n");
    for _ in 0..3 {
        r.sm.st().script.push_back(Script::Corrupt(0));
    }
    r.host.advance(60_000);
    r.settle(10).await;
    r.append("archiveloop.log", "c\n");
    r.host.advance(60_000);
    r.settle(10).await;
    let s = r.sm.st();
    let parts: Vec<_> = s.lists.iter().flat_map(|u| u.files.iter()).filter(|p| p.name == "archiveloop.log").cloned().collect();
    assert_eq!(parts.iter().filter(|p| p.from == 2).count(), 3, "three tries");
    let next = parts.iter().find(|p| p.from > 2).unwrap();
    assert!(next.lost && next.from == 6, "{next:?}");
    assert_eq!(s.stored[&("archiveloop.log".to_string(), 1)], b"a\n<lost>c\n");
}

#[tokio::test]
async fn old_gen_numbers_every_unfinished_generation_above_the_newest() {
    let mut r = Rig::new();
    // Sentry Mate already has generation 5 of this name (from before the marks here).
    {
        let mut s = r.sm.st();
        s.marks.begin(1).unwrap();
        let p = files::Part {
            name: "archiveloop.log".into(),
            kind: files::Kind::Log,
            gen_no: 5,
            boot: None,
            from: 0,
            to: 3,
            lost: false,
            sha256: String::new(),
            packed: 1,
        };
        s.marks.take(&p, false);
    }
    // The Pi's own number counter: the first upload goes as n 2 and after.
    r.up.book.saved.fresh = false;
    r.up.book.saved.n = 1;
    r.append("archiveloop.log", "x\ny\n");
    r.settle(10).await;
    let s = r.sm.st();
    assert_eq!(s.stored[&("archiveloop.log".to_string(), 6)], b"x\ny\n");
    let codes: Vec<u64> = s.lists.iter().flat_map(|u| u.files.iter()).filter(|p| p.name == "archiveloop.log").map(|p| p.gen_no).collect();
    assert_eq!(codes, vec![1, 6]);
}

#[tokio::test]
async fn a_state_file_goes_whole_once_per_version_at_most_every_5_minutes() {
    let mut r = Rig::new();
    let p = r.file("storage_health.json");
    std::fs::write(&p, br#"{"used_pct":41}"#).unwrap();
    r.settle(10).await;
    std::fs::write(&p, br#"{"used_pct":42}"#).unwrap();
    r.host.advance(60_000);
    r.settle(10).await;
    assert_eq!(r.sm.text("storage_health.json"), r#"{"used_pct":41}"#, "not before 5 minutes");
    std::fs::write(&p, br#"{"used_pct":43}"#).unwrap();
    r.host.advance(5 * 60_000);
    r.settle(10).await;
    let gens = r.sm.gens("storage_health.json");
    assert_eq!(gens, vec![1, 2], "the newest content then, one generation higher");
    assert_eq!(r.sm.st().stored[&("storage_health.json".to_string(), 2)], br#"{"used_pct":43}"#);
    // The same content again: nothing; an empty file: nothing.
    let n = r.uploads();
    std::fs::write(&p, b"").unwrap();
    r.host.advance(10 * 60_000);
    r.settle(10).await;
    assert_eq!(r.uploads(), n);
    // log-push-now sends a change at once.
    std::fs::write(&p, br#"{"used_pct":44}"#).unwrap();
    r.sig.push.store(true, Ordering::SeqCst);
    r.host.advance(1_000);
    r.settle(10).await;
    assert_eq!(r.sm.gens("storage_health.json"), vec![1, 2, 3]);
}

#[tokio::test]
async fn log_push_now_makes_a_new_report_and_ends_the_archive_pause() {
    let mut r = Rig::new();
    r.settle(10).await;
    assert_eq!(r.host.st().reports, 1);
    r.host.st().archiving = true;
    r.append("archiveloop.log", "during the archive\n");
    r.host.advance(60_000);
    r.settle(3).await;
    assert_eq!(r.sm.text("archiveloop.log"), "", "paused while archiving");
    r.sig.push.store(true, Ordering::SeqCst);
    r.settle(10).await;
    assert_eq!(r.sm.text("archiveloop.log"), "during the archive\n");
    assert_eq!(r.host.st().reports, 2, "a new diagnostics report");
    assert_eq!(r.sm.gens("diagnostics.txt").len(), 2);
}

#[tokio::test]
async fn the_archive_pause_is_never_longer_than_5_minutes() {
    let mut r = Rig::new();
    r.settle(10).await;
    r.host.st().archiving = true;
    let big: String = (0..40_000).map(|i| format!("{i:08} {}\n", "z".repeat(40))).collect();
    r.append("sentryusb-ble.log", &big);
    r.append("archiveloop.log", "archive line\n");
    r.host.st().journal.extend_from_slice(b"2026-12-19T18:29:04.1-0600 journal line\n");
    let n = r.uploads();
    let waits = r.settle(3).await;
    assert_eq!(r.uploads(), n);
    assert!(waits.iter().any(|w| *w <= Duration::from_millis(ARCHIVE_PAUSE_MS)));
    r.host.advance(ARCHIVE_PAUSE_MS);
    r.up.tick().await;
    let s = r.sm.st();
    assert_eq!(s.lists.len(), n + 1, "one batch");
    let u = s.lists.last().unwrap();
    assert!(u.packed() <= ARCHIVE_BATCH, "at most 256 KiB");
    let names: Vec<_> = u.files.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(&names[..2], ["journal.log", "archiveloop.log"], "{names:?}");
}

#[tokio::test]
async fn a_new_sentry_mate_or_car_sends_every_generation_from_its_start() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\nb\n");
    r.settle(10).await;
    // Paired again with another Sentry Mate key; this fake Sentry Mate starts empty too.
    r.sm.st().marks = sm::Marks::default();
    r.sm.st().stored.clear();
    r.host.st().owner = Some(Owner { sm_kid: "03396219237f75a6".into(), ..owner() });
    r.host.advance(60_000);
    // (the fake checks car and sm_kid of its own pairing: this one answers 401)
    r.settle(2).await;
    let s = r.sm.st();
    let p = s.lists.last().unwrap().files.iter().find(|p| p.name == "archiveloop.log").cloned();
    drop(s);
    let saved = &r.up.book().saved;
    assert_eq!(saved.owner.as_ref().unwrap().sm_kid, "03396219237f75a6");
    assert!(p.is_none_or(|p| p.from == 0 && p.gen_no == 1), "same generation number, from 0");
    assert_eq!(r.up.book().gens("archiveloop.log")[0].confirmed, 0);
}

#[tokio::test]
async fn the_journal_is_spooled_and_sent_as_its_boot_after_a_restart() {
    let mut r = Rig::new();
    r.sm.offline.store(true, Ordering::SeqCst);
    r.host.st().journal = b"2026-12-19T18:29:04.1-0600 sentryusb[1]: boot A line\n".to_vec();
    r.settle(3).await;
    let spool = r.dir.path().join("state").join(super::book::SPOOL_DIR).join(format!("{BOOT_A}.0.log"));
    assert_eq!(std::fs::read(&spool).unwrap(), b"2026-12-19T18:29:04.1-0600 sentryusb[1]: boot A line\n");
    // Restart into boot B; the journal of A is gone from memory.
    r.host.st().boot = BOOT_B.into();
    r.host.st().journal = b"2026-12-19T19:00:00.1-0600 sentryusb[1]: boot B line\n".to_vec();
    r.restart();
    r.sm.offline.store(false, Ordering::SeqCst);
    r.host.st().network = "eth0 01".into();
    r.settle(10).await;
    let s = r.sm.st();
    assert_eq!(s.stored[&("journal.log".to_string(), 1)], b"2026-12-19T18:29:04.1-0600 sentryusb[1]: boot A line\n");
    assert_eq!(s.stored[&("journal.log".to_string(), 2)], b"2026-12-19T19:00:00.1-0600 sentryusb[1]: boot B line\n");
    let a = s.lists.iter().flat_map(|u| u.files.iter()).find(|p| p.name == "journal.log" && p.gen_no == 1).unwrap();
    assert_eq!(a.boot.as_deref(), Some(BOOT_A));
    drop(s);
    assert!(!spool.exists(), "a spool confirmed to its end is removed");
}

#[test]
fn the_spool_keeps_at_most_8_mib_and_says_lost() {
    let dir = tempfile::tempdir().unwrap();
    let mut b = super::book::Book::load(paths(dir.path()));
    let chunk = "x".repeat(1023) + "\n";
    for _ in 0..(9 * 1024) {
        b.spool(BOOT_A, chunk.as_bytes(), "fp").unwrap();
    }
    let (spool, base) = b.paths.spool_of(BOOT_A).unwrap();
    assert!(std::fs::metadata(&spool).unwrap().len() <= super::book::SPOOL_MAX);
    let g = &b.gens("journal.log")[0];
    assert!(g.base > 0 && g.base.is_multiple_of(1024), "whole lines dropped, oldest first");
    assert_eq!(base, g.base, "the base is in the file's name");
}

#[test]
fn journal_output_and_routes_are_read() {
    let (text, cursor) = split_cursor(b"2026-12-19T18:29:04.1-0600 a\n-- cursor: s=abc;i=1\n");
    assert_eq!((text.as_slice(), cursor.as_deref()), (&b"2026-12-19T18:29:04.1-0600 a\n"[..], Some("s=abc;i=1")));
    let routes = "Iface\tDestination\tGateway\nwlan0\t00000000\t0101A8C0\nwlan0\t0001A8C0\t00000000\n";
    assert_eq!(default_routes(routes), "wlan0 0101A8C0");
}

#[tokio::test]
async fn nothing_is_done_while_not_paired() {
    let mut r = Rig::new();
    r.host.st().paired = false;
    r.append("archiveloop.log", "a\n");
    assert_eq!(r.up.tick().await, Next::Idle);
    assert_eq!(r.uploads(), 0);
    assert!(!r.dir.path().join("state").join(STATE_FILE).exists());
}

// ---------------------------------------------------------------- log-push-now on the link

mod verb {
    use sentryusb_carlink::json::Obj;
    use sentryusb_carlink::payload::ResStatus;

    use crate::carlink::core::Out;
    use crate::carlink::tests::{Pi, T0, obj, req, results, seal_req, sm_key};

    #[test]
    fn log_push_now_is_done_at_once_and_exempt_like_log_sync() {
        let mut pi = Pi::paired();
        let pk = pi.pi_pub();
        // The master switch is off (the default) and nothing else is set up.
        let outs = pi.handle(&seal_req(&req(1, 1, "log-push-now", Obj::new(), 0), &sm_key(), T0));
        let res = results(&outs, &pk);
        assert_eq!(res.iter().map(|r| (r.status, r.code.as_str())).collect::<Vec<_>>(), vec![(ResStatus::Accepted, "ok"), (ResStatus::Done, "ok")]);
        assert!(matches!(outs.last(), Some(Out::LogPushNow)), "{outs:?}");
        // Any arg key is bad_args.
        let outs = pi.handle(&seal_req(&req(2, 2, "log-push-now", obj(r#"{"all":true}"#), 0), &sm_key(), T0));
        assert_eq!(results(&outs, &pk)[0].code, "bad_args");
        assert!(!outs.iter().any(|o| matches!(o, Out::LogPushNow)));
        // Listed in the status verbs.
        assert!(pi.up().verbs.iter().any(|v| v == "log-push-now"));
    }

    #[test]
    fn log_push_now_is_refused_while_the_clock_is_not_set() {
        let mut pi = Pi::paired();
        pi.env.set_synced(false);
        let pk = pi.pi_pub();
        let outs = pi.handle(&seal_req(&req(1, 1, "log-push-now", Obj::new(), 0), &sm_key(), T0));
        let res = results(&outs, &pk);
        assert_eq!((res[0].status, res[0].code.as_str()), (ResStatus::Refused, "clock_unsynced"));
        assert!(!outs.iter().any(|o| matches!(o, Out::LogPushNow)));
    }

    #[test]
    fn log_push_now_needs_the_sys_actor() {
        let mut pi = Pi::paired();
        let pk = pi.pi_pub();
        let r = req(1, 1, "log-push-now", Obj::new(), 0);
        // Sealed by hand with a person's actor and an idem.
        let body = sentryusb_carlink::payload::Req {
            car: r.car.clone(),
            vin_h: crate::carlink::tests::vin_h(),
            id: r.id,
            seq: r.seq,
            verb: r.verb.into(),
            args: r.args.clone(),
            tier: 0,
            issued_ms: T0,
            exec_deadline_ms: T0 + 20_000,
            actor: "u-0123456789ab".into(),
            idem: Some("0".repeat(32)),
            cc: None,
            late_error: None,
        };
        let env = sentryusb_carlink::envelope::seal(&sm_key(), sentryusb_carlink::envelope::Topic::Req, &body.to_bytes()).unwrap();
        let outs = pi.handle(&env);
        assert_eq!(results(&outs, &pk)[0].code, "bad_args");
    }
}

// ---------------------------------------------------------------- review fixes

/// Text that packs badly (hex of a hash chain), so parts are large packed.
fn noisy(lines: usize, tag: &str) -> String {
    let mut h = files::sha256_hex(tag.as_bytes());
    let mut out = String::new();
    for i in 0..lines {
        h = files::sha256_hex(h.as_bytes());
        out.push_str(&format!("2026-12-19T18:29:04.000000-0600 {tag} {i:06} {h}{h}\n"));
    }
    out
}

#[tokio::test]
async fn a_lost_answer_then_a_shorter_resend_stays_in_its_generation() {
    let mut r = Rig::new();
    let text = noisy(40_000, "step");
    r.append("archiveloop.log", &text);
    r.settle(1).await;
    let lost_at = r.uploads();
    // The next upload arrives, but its answer is lost: the batch halves, and the
    // resend is shorter than what Sentry Mate took.
    r.sm.st().script.push_back(Script::Lost);
    r.host.advance(60_000);
    r.settle(60).await;
    let s = r.sm.st();
    let first = s.lists[lost_at].files.iter().filter(|p| p.name == "archiveloop.log").map(|p| p.to).max().unwrap();
    let again = s.lists[lost_at + 1].files.iter().filter(|p| p.name == "archiveloop.log").map(|p| p.to).max().unwrap();
    assert!(again < first, "the resend is shorter ({again} < {first})");
    drop(s);
    assert_eq!(r.sm.gens("archiveloop.log"), vec![1], "no new generation: the confirmed end was a checkpoint");
    assert_eq!(r.sm.text("archiveloop.log"), text, "every line once");
}

#[tokio::test]
async fn the_journal_is_spooled_while_uploads_are_held() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.sm.st().script.push_back(Script::Answer(401, None, r#"{"error":{"code":"not_paired","message":"x"}}"#));
    assert_eq!(r.up.tick().await, Next::In(Duration::from_millis(HOUR_MS)));
    // The loop never sleeps longer than the journal's 30 s, whatever the hold.
    assert_eq!(sleep_for(Next::In(Duration::from_millis(HOUR_MS))), Duration::from_millis(JOURNAL_MS));
    r.host.st().journal = b"2026-12-19T18:29:04.1-0600 sentryusb[1]: held\n".to_vec();
    r.host.advance(JOURNAL_MS);
    let n = r.uploads();
    let Next::In(d) = r.up.tick().await else { panic!() };
    assert!(d > Duration::from_secs(3000), "still held");
    assert_eq!(r.uploads(), n, "no upload");
    let (spool, _) = r.up.book().paths.spool_of(BOOT_A).unwrap();
    assert_eq!(std::fs::read(spool).unwrap(), b"2026-12-19T18:29:04.1-0600 sentryusb[1]: held\n");
}

#[tokio::test]
async fn a_journal_read_cut_off_is_not_spooled_and_the_next_asks_fewer() {
    let mut r = Rig::new();
    r.sm.offline.store(true, Ordering::SeqCst);
    let lines: String = (0..10).map(|i| format!("2026-12-19T18:29:04.1-0600 sentryusb[1]: j{i}\n")).collect();
    r.host.st().journal = lines.clone().into_bytes();
    r.host.st().journal_cut = 2;
    for _ in 0..3 {
        r.host.advance(JOURNAL_MS);
        r.up.tick().await;
    }
    let asked = r.host.st().journal_asked.clone();
    assert_eq!(asked[..3], [5_000, 1_250, 312], "{asked:?}");
    let (spool, _) = r.up.book().paths.spool_of(BOOT_A).unwrap();
    assert_eq!(String::from_utf8(std::fs::read(spool).unwrap()).unwrap(), lines, "each line once");
}

#[test]
fn all_spools_together_keep_at_most_8_mib_and_the_next_says_lost() {
    let dir = tempfile::tempdir().unwrap();
    let mut b = super::book::Book::load(paths(dir.path()));
    let chunk = "y".repeat(1023) + "\n";
    let boots = ["11111111111111111111111111111111", "22222222222222222222222222222222", "33333333333333333333333333333333"];
    for boot in boots {
        for _ in 0..(3 * 1024) {
            b.spool(boot, chunk.as_bytes(), &Redactor::default().fingerprint()).unwrap();
        }
    }
    let total: u64 = boots.iter().filter_map(|x| b.paths.spool_of(x)).map(|(p, _)| std::fs::metadata(p).unwrap().len()).sum();
    assert!(total <= super::book::SPOOL_MAX, "{total}");
    let (_, base_a) = b.paths.spool_of(boots[0]).unwrap();
    assert!(base_a > 0, "the oldest text went first");
    assert_eq!(b.paths.spool_of(boots[2]).unwrap().1, 0, "the newest boot is whole");
    let red = Redactor::default();
    let look = super::book::Look { boot: boots[2], now_ms: 1, redactor: &red, own: &[] };
    b.look(&look);
    let lim = super::book::Limits { packed: 1024 * 1024, per_file: 1024 * 1024, now: false };
    let (parts, _) = b.build(&look, lim, Some("journal.log"), &[]);
    let first = &parts[0].part;
    assert_eq!((first.gen_no, first.from, first.lost), (1, base_a, true), "{first:?}");
    // A fourth boot: the first one's spool goes whole.
    let d = "44444444444444444444444444444444";
    for _ in 0..(3 * 1024) {
        b.spool(d, chunk.as_bytes(), &red.fingerprint()).unwrap();
    }
    assert!(b.paths.spool_of(boots[0]).is_none());
    let look = super::book::Look { boot: d, now_ms: 1, redactor: &red, own: &[] };
    b.look(&look);
    let (parts, _) = b.build(&look, lim, Some("journal.log"), &[]);
    let first = &parts[0].part;
    assert!(first.gen_no == 2 && first.lost, "the next generation says lost: {first:?}");
}

#[test]
fn a_spool_cut_whose_marks_were_not_saved_keeps_its_base() {
    let dir = tempfile::tempdir().unwrap();
    let fp = Redactor::default().fingerprint();
    let mut b = super::book::Book::load(paths(dir.path()));
    b.spool(BOOT_A, b"first\n", &fp).unwrap();
    b.save().unwrap();
    let chunk = "z".repeat(1023) + "\n";
    for _ in 0..(9 * 1024) {
        b.spool(BOOT_A, chunk.as_bytes(), &fp).unwrap();
    }
    let moved = b.gens("journal.log")[0].base;
    assert!(moved > 0);
    // Power cut: the marks on the disk still say base 0.
    drop(b);
    let b = super::book::Book::load(paths(dir.path()));
    assert_eq!(b.gens("journal.log")[0].base, moved, "the base comes from the spool's name");
    assert_eq!(std::fs::read_dir(dir.path().join("state").join(super::book::SPOOL_DIR)).unwrap().count(), 1, "one spool file");
}

#[tokio::test]
async fn a_long_line_is_never_cut_inside_a_secret() {
    let mut r = Rig::new();
    let secret = "made-up-share-secret-0123456789";
    r.host.st().secrets = vec![secret.into()];
    // (no blank to cut at near the secret)
    let mut line = "ab.".repeat(super::book::LONG_LINE / 3);
    line.truncate(super::book::LONG_LINE - 10);
    line.push_str(secret);
    line.push_str(&"cd.".repeat(50_000));
    line.push('\n');
    r.append("archiveloop.log", &line);
    r.settle(10).await;
    let got = r.sm.text("archiveloop.log");
    assert!(!got.contains("made-up"), "half a secret went out");
    assert!(got.contains("[redacted]"));
    assert!(got.ends_with("cd.\n"));
    assert_eq!(got.len(), line.len() - secret.len() + "[redacted]".len());
}

#[tokio::test]
async fn one_file_gets_at_most_256_kib_while_others_wait() {
    let mut r = Rig::new();
    r.settle(3).await;
    r.append("sentryusb-ble.log", &noisy(12_000, "ble"));
    r.append("archiveloop.log", &noisy(12_000, "arc"));
    r.host.advance(60_000);
    r.up.tick().await;
    let u = r.sm.st().lists.last().unwrap().clone();
    for name in ["sentryusb-ble.log", "archiveloop.log"] {
        let packed: u64 = u.files.iter().filter(|p| p.name == name).map(|p| p.packed).sum();
        assert!(packed > 0 && packed <= PER_FILE, "{name}: {packed}");
    }
    assert!(u.more);
    // Alone, a file fills the batch.
    let mut r = Rig::new();
    r.settle(3).await;
    r.append("archiveloop.log", &noisy(12_000, "arc"));
    r.host.advance(60_000);
    r.up.tick().await;
    let u = r.sm.st().lists.last().unwrap().clone();
    assert!(u.packed() > PER_FILE, "{}", u.packed());
}

#[tokio::test]
async fn a_state_file_waiting_for_its_5_minutes_does_not_spin() {
    let mut r = Rig::new();
    let p = r.file("storage_health.json");
    std::fs::write(&p, br#"{"used_pct":41}"#).unwrap();
    r.settle(10).await;
    std::fs::write(&p, br#"{"used_pct":42}"#).unwrap();
    r.host.advance(60_000);
    assert_eq!(r.up.tick().await, Next::In(Duration::from_millis(IDLE_MS)), "it waits for a later look");
    // A clock put back counts as the time being up.
    r.up.book.saved.files.get_mut("storage_health.json").unwrap().version_ms = u64::MAX / 2;
    r.host.advance(60_000);
    r.settle(5).await;
    assert_eq!(r.sm.gens("storage_health.json"), vec![1, 2]);
}

#[tokio::test]
async fn an_unpaired_pi_does_not_hold_up_a_restart() {
    let mut r = Rig::new();
    r.host.st().paired = false;
    let done = r.sig.last_try_done.notified();
    r.sig.last_try.store(true, Ordering::SeqCst);
    assert_eq!(r.up.tick().await, Next::Idle);
    tokio::time::timeout(Duration::from_millis(50), done).await.expect("answered at once");
}

#[tokio::test]
async fn the_last_try_keeps_to_retry_after() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.sm.st().script.push_back(Script::Answer(503, Some("100"), r#"{"error":{"code":"busy","message":"x"}}"#));
    r.up.tick().await;
    let n = r.uploads();
    r.sig.last_try.store(true, Ordering::SeqCst);
    r.host.advance(1_000);
    r.up.tick().await;
    assert_eq!(r.uploads(), n, "no upload before Retry-After");
    // A Retry-After far too large does not overflow.
    r.host.advance(100_000);
    r.sm.st().script.push_back(Script::Answer(503, Some("18446744073709551615"), "busy"));
    r.up.tick().await;
}

#[tokio::test]
async fn log_push_now_restarts_the_waiting_and_ends_an_hour_hold_for_one_try() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.sm.offline.store(true, Ordering::SeqCst);
    for _ in 0..8 {
        if let Next::In(d) = r.up.tick().await {
            r.host.advance(d.as_millis() as u64);
        }
    }
    r.sig.push.store(true, Ordering::SeqCst);
    let Next::In(d) = r.up.tick().await else { panic!() };
    assert!(d <= Duration::from_millis(RETRY_FIRST_MS + RETRY_FIRST_MS / 5), "5 s again: {d:?}");
    // 403 csrf: an hour, also for log-push-now.
    r.sm.offline.store(false, Ordering::SeqCst);
    r.host.advance(d.as_millis() as u64);
    r.sm.st().script.push_back(Script::Answer(403, None, r#"{"error":{"code":"csrf","message":"x"}}"#));
    assert_eq!(r.up.tick().await, Next::In(Duration::from_millis(HOUR_MS)));
    // log-push-now ends the hour for one try (v1.0.1, Q127)...
    r.sig.push.store(true, Ordering::SeqCst);
    r.host.advance(1_000);
    let n = r.uploads();
    r.sm.st().script.push_back(Script::Answer(403, None, r#"{"error":{"code":"csrf","message":"x"}}"#));
    assert_eq!(r.up.tick().await, Next::In(Duration::from_millis(HOUR_MS)), "the same answer starts the hour anew");
    assert_eq!(r.uploads(), n + 1, "one try at once");
    // ...and the hour is kept again without another push.
    r.host.advance(1_000);
    let Next::In(d) = r.up.tick().await else { panic!() };
    assert!(d > Duration::from_secs(3000) && r.uploads() == n + 1, "the new hour is kept");
}

#[tokio::test]
async fn log_push_now_ends_the_6_hour_wait_too() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.sm.st().script.push_back(Script::Answer(404, None, "<html>not found</html>"));
    assert_eq!(r.up.tick().await, Next::In(Duration::from_millis(6 * HOUR_MS)));
    r.sig.push.store(true, Ordering::SeqCst);
    r.host.advance(1_000);
    r.up.tick().await;
    assert_eq!(r.sm.text("archiveloop.log"), "a\n", "sent at once");
}

#[tokio::test]
async fn retry_after_is_capped_at_an_hour_and_a_new_network_ends_it() {
    let mut r = Rig::new();
    r.append("archiveloop.log", "a\n");
    r.sm.st().script.push_back(Script::Answer(503, Some("86400"), r#"{"error":{"code":"busy","message":"x"}}"#));
    assert_eq!(r.up.tick().await, Next::In(Duration::from_secs(3600)), "a day counts as an hour");
    // log-push-now does not end it.
    r.sig.push.store(true, Ordering::SeqCst);
    r.host.advance(1_000);
    let n = r.uploads();
    let Next::In(d) = r.up.tick().await else { panic!() };
    assert!(d > Duration::from_secs(3000) && r.uploads() == n, "kept after log-push-now");
    // A new network ends it.
    r.host.st().network = "wlan0 0303A8C0".into();
    r.host.advance(1_000);
    r.up.tick().await;
    assert_eq!(r.sm.text("archiveloop.log"), "a\n", "sent on the new network");
}

#[tokio::test]
async fn a_413_counts_against_a_state_version_only_when_it_was_sent_alone() {
    let mut r = Rig::new();
    std::fs::write(r.file("sentry-mate-control-notes.txt"), b"notes\n").unwrap();
    r.append("archiveloop.log", "a\n");
    for _ in 0..4 {
        r.sm.st().script.push_back(Script::Answer(413, None, r#"{"error":{"code":"too_large","message":"x"}}"#));
        let lists_before = r.sm.st().lists.len();
        r.up.tick().await;
        let lists = r.sm.st().lists.clone();
        if lists.len() > lists_before {
            let names: std::collections::BTreeSet<_> = lists.last().unwrap().files.iter().map(|p| p.name.clone()).collect();
            assert!(names.len() > 1, "sent together with the log");
        }
        r.host.advance(HOUR_MS);
    }
    r.settle(20).await;
    assert_eq!(r.sm.text("sentry-mate-control-notes.txt"), "notes\n", "not skipped: never refused alone");
}

#[tokio::test]
async fn refusals_about_headers_do_not_skip_a_state_version() {
    let mut r = Rig::new();
    std::fs::write(r.file("sentry-mate-control-notes.txt"), b"notes\n").unwrap();
    for _ in 0..3 {
        r.sm.st().script.push_back(Script::Answer(415, None, r#"{"error":{"code":"bad_type","message":"x"}}"#));
        r.up.tick().await;
        r.host.advance(HOUR_MS);
    }
    r.settle(10).await;
    assert_eq!(r.sm.text("sentry-mate-control-notes.txt"), "notes\n");
}

#[tokio::test]
async fn own_lines_one_after_the_other_start_no_upload() {
    let mut r = Rig::new();
    r.append(super::book::LINK_LOG, "manager link up\n");
    r.settle(10).await;
    let n = r.uploads();
    let now = r.host.mono_ms();
    r.up.note_failure(now, "one");
    r.host.advance(FAIL_LINE_MS);
    r.up.note_failure(now + FAIL_LINE_MS, "two");
    r.host.advance(60_000);
    r.settle(5).await;
    assert_eq!(r.uploads(), n);
}

#[tokio::test]
async fn kernel_log_finds_its_boot_line_past_a_piece() {
    let mut r = Rig::new();
    r.append("kernel.log", "===== boot one =====\nk0\n");
    r.settle(10).await;
    let late: String = (0..3000).map(|i| format!("2026-12-19T18:29:04,000000-06:00 late kernel line {i:05}\n")).collect();
    r.append("kernel.log", &late);
    r.append("kernel.log", "===== boot two =====\nk3\n");
    r.host.st().boot = BOOT_B.into();
    r.restart();
    r.host.advance(60_000);
    r.settle(20).await;
    let s = r.sm.st();
    assert_eq!(s.stored[&("kernel.log".to_string(), 1)], format!("===== boot one =====\nk0\n{late}").into_bytes());
    assert_eq!(s.stored[&("kernel.log".to_string(), 2)], b"===== boot two =====\nk3\n");
}

#[test]
fn the_first_journal_read_takes_the_oldest_entries() {
    // `-n N` with `--since` would give the newest N, and their cursor would
    // skip every line before them.
    use super::JournalFrom;
    let first = super::journal_args(JournalFrom::Oldest, 5000);
    assert!(first.contains(&"--lines=+5000".to_string()), "{first:?}");
    assert!(!first.iter().any(|a| a == "--lines=5000" || a.starts_with("--since")), "{first:?}");
    // From a cursor `-n` counts on from it.
    let next = super::journal_args(JournalFrom::After("s=1;i=2"), 312);
    assert!(next.contains(&"--lines=312".to_string()) && next.contains(&"--after-cursor=s=1;i=2".to_string()), "{next:?}");
    // An old journalctl (no `+N`): from the boot's first entry, still at
    // most `entries`, so a cut-off read is followed by a smaller one.
    let old = super::journal_args(JournalFrom::At("s=1;i=1"), 1250);
    assert!(old.contains(&"--lines=1250".to_string()) && old.contains(&"--cursor=s=1;i=1".to_string()), "{old:?}");
    assert!(!old.iter().any(|a| a.starts_with("--since") || a.starts_with("--after-cursor")), "{old:?}");
    assert!(old.contains(&"--unit=sentryusb*".to_string()));
    // Every read is bounded by `entries`.
    for from in [JournalFrom::Oldest, JournalFrom::After("c"), JournalFrom::At("c")] {
        assert!(super::journal_args(from, 7).iter().any(|a| a.starts_with("--lines=")), "{from:?}");
    }
    let probe = super::first_cursor_args();
    assert!(probe.contains(&"json".to_string()) && probe.contains(&"-b".to_string()) && !probe.iter().any(|a| a.starts_with("--lines")));
    let json = b"{\"__CURSOR\":\"s=ab;i=1;b=cd\",\"__REALTIME_TIMESTAMP\":\"1\"}\n{\"__CURSOR\":\"s=ab;i=2\"}\n";
    assert_eq!(super::first_cursor(json).as_deref(), Some("s=ab;i=1;b=cd"));
    // No entry yet, or only part of the first line.
    assert_eq!(super::first_cursor(b""), None);
    assert_eq!(super::first_cursor(b"{\"__CURSOR\":\"s=a"), None);
    assert!(super::plus_lines_supported("systemd 257 (257.9-1~deb13u1)\n+PAM +AUDIT"));
    assert!(super::plus_lines_supported("systemd 254 (254.5)"));
    assert!(!super::plus_lines_supported("systemd 252 (252.39-1~deb12u1)"));
    assert!(!super::plus_lines_supported(""));
}
