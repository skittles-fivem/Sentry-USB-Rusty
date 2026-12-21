//! The Sentry USB's logs to Sentry Mate (`docs/sentry-usb-logs.md` v1.0).
//!
//! While the Pi is paired, every log it writes goes to the Sentry Mate it is
//! paired with, by itself, whenever Sentry Mate can be reached: one HTTPS
//! upload after the other until it has caught up, from the moment it has a
//! route (the problem being looked into is often the connection itself).
//! Always on while paired; there is no switch (the owner's wish).
//!
//! - What goes and in which order, the marks and their file: [`book`].
//! - Redaction before the first byte is counted: [`redact`].
//! - The request: [`http`]; its list, signature and answers:
//!   `sentryusb_carlink::files` (the vectors of `pi-logs.json`).
//! - Never in the way (section 7): one upload at a time, in a thread of its
//!   own at the lowest CPU and disk priority; paused while footage is being
//!   archived, but never longer than 5 minutes; batches of about 1 MiB that
//!   halve after a failure; a failure is one line in
//!   `sentryusb-manager-link.log`, at most one a minute, and nothing else is
//!   logged anywhere (a successful upload writes nothing that is sent).
//! - `log-push-now` ([`push_now`]): everything now, with a new diagnostics
//!   report; the verb's final is answered by the car-control core at once.

pub(crate) mod book;
pub(crate) mod http;
pub(crate) mod redact;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use sentryusb_carlink::files::{self, Answer, Refusal, Upload};
use tokio::sync::Notify;

use self::book::{Book, LINK_LOG, Limits, Look, Owner, PER_FILE, Paths, Ready};
use self::http::{Reply, Server};
use self::redact::Redactor;

/// What the uploader needs of the pairing: whose marks, and where to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub owner: Owner,
    pub server: Server,
}

/// A boxed future (the host's diagnostics report).
pub(crate) type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// What the uploader reads from the Pi and the car-control service.
pub(crate) trait Host: Send + Sync + 'static {
    /// The pairing, while paired with a broker address; None: nothing is done.
    fn target(&self) -> Option<Target>;
    /// The envelope line of `payload`, signed by the pairing's Pi key, while
    /// `owner` is still the pairing.
    fn seal(&self, owner: &Owner, payload: &[u8]) -> Option<Vec<u8>>;
    fn now_ms(&self) -> u64;
    fn mono_ms(&self) -> u64;
    /// The clock is set from the network.
    fn synced(&self) -> bool;
    /// This boot's id, 32 lowercase hex.
    fn boot(&self) -> String;
    /// Minutes local time is ahead of UTC.
    fn tz_min(&self) -> i64;
    /// The Sentry USB services' journal of this boot after `after` (a cursor;
    /// none: from the boot's start), at most `entries` of them, as
    /// `journalctl -o short-iso-precise` text, and the cursor of its last entry
    /// (none when the read was cut off).
    fn journal(&self, after: Option<&str>, entries: u32) -> Option<(Vec<u8>, Option<String>)>;
    /// Footage is being archived.
    fn archiving(&self) -> bool;
    /// Changes when the Pi is on another network (its default routes).
    fn network(&self) -> String;
    fn redactor(&self) -> Redactor;
    /// The web UI's diagnostics report.
    fn diagnostics(&self) -> BoxFut<Option<String>>;
}

/// Journal entries read at most at once, and at least (after a read was cut off).
const JOURNAL_ENTRIES: u32 = 5_000;
const JOURNAL_ENTRIES_MIN: u32 = 1;

/// How an upload reaches Sentry Mate.
pub(crate) trait Net: Send + Sync + 'static {
    fn post(&self, server: &Server, body: Vec<u8>, within: Duration) -> BoxFut<Result<Reply, String>>;
}

// ---------------------------------------------------------------- limits and waits

/// An upload that takes longer is given up (section 7).
const UPLOAD_TIME: Duration = Duration::from_secs(60);
/// Batches: about 1 MiB packed, halved after a failure down to 32 KiB.
const BATCH_MAX: u64 = 1024 * 1024;
const BATCH_MIN: u64 = 32 * 1024;
/// Room kept in the body for the envelope line.
const LINE_ROOM: u64 = 64 * 1024;
/// Waiting between tries: 5 s doubled up to 10 min, plus up to a fifth.
const RETRY_FIRST_MS: u64 = 5_000;
const RETRY_MAX_MS: u64 = 10 * 60_000;
/// The longest `Retry-After` kept to (section 3, v1.0.1).
const RETRY_AFTER_MAX_S: u64 = 3600;
/// Uploads at most one a second (Sentry Mate takes 600 in 10 minutes).
const SPACING_MS: u64 = 1_000;
/// Looks for new lines this often when caught up.
const IDLE_MS: u64 = 30_000;
/// The journal goes to the spool at least this often.
const JOURNAL_MS: u64 = 30_000;
/// The archive pauses uploads at most this long; then one small batch.
const ARCHIVE_PAUSE_MS: u64 = 5 * 60_000;
const ARCHIVE_BATCH: u64 = 256 * 1024;
const HOUR_MS: u64 = 3_600_000;
/// `diagnostics.txt` at most once a day besides `log-push-now`.
const DIAG_EVERY_MS: u64 = 24 * HOUR_MS;
/// A failure line at most once a minute; the link log rotates past this size.
const FAIL_LINE_MS: u64 = 60_000;
const LINK_LOG_MAX: u64 = 1024 * 1024;

/// Why uploads wait longer than a retry (section 3's table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldWhy {
    /// `401`: until an hour, the link connecting, or a signed `req`.
    NotPaired,
    /// `404`/`405`: a Sentry Mate from before the contract; 6 hours or the link connecting.
    Older,
    /// A bug of one side, or data moved: an hour.
    Hour,
}

// ---------------------------------------------------------------- signals

/// What other parts of the server tell the uploader.
#[derive(Default)]
pub(crate) struct Signals {
    push: AtomicBool,
    link_up: AtomicBool,
    signed_req: AtomicBool,
    last_try: AtomicBool,
    wake: Notify,
    last_try_done: Notify,
}

fn signals() -> &'static Signals {
    static S: OnceLock<Signals> = OnceLock::new();
    S.get_or_init(Signals::default)
}

/// `log-push-now` was taken: everything now, with a new diagnostics report.
pub(crate) fn push_now() {
    signals().push.store(true, Ordering::SeqCst);
    signals().wake.notify_one();
}

/// The car-control link connected (section 3: `401` and `404` try again).
pub(crate) fn link_up() {
    signals().link_up.store(true, Ordering::SeqCst);
    signals().wake.notify_one();
}

/// A correctly signed `req` arrived (`401` tries again).
pub(crate) fn signed_req() {
    signals().signed_req.store(true, Ordering::SeqCst);
    signals().wake.notify_one();
}

/// Before a planned restart: one upload, for at most 5 s (section 4).
pub(crate) async fn before_restart() {
    if !STARTED.get().copied().unwrap_or(false) {
        return;
    }
    let s = signals();
    let done = s.last_try_done.notified();
    s.last_try.store(true, Ordering::SeqCst);
    s.wake.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), done).await;
}

static STARTED: OnceLock<bool> = OnceLock::new();

// ---------------------------------------------------------------- the uploader

pub(crate) struct Uploader<H: Host, N: Net> {
    sig: &'static Signals,
    host: H,
    net: N,
    book: Book,
    /// The batch size now (packed) and successes in a row.
    batch: u64,
    wins: u32,
    max_body: u64,
    /// The retry wait: its length now, and until when (mono ms).
    retry_ms: u64,
    retry_until: u64,
    /// `Retry-After`: always kept to.
    not_before: u64,
    hold: Option<(HoldWhy, u64)>,
    /// `400 bad_upload`: each file in an upload of its own until then, and
    /// the files refused alone (until when).
    solo_until: u64,
    solo_refused: BTreeMap<String, u64>,
    solo_turn: usize,
    last_upload: Option<u64>,
    last_look: Option<u64>,
    last_journal: Option<u64>,
    last_net: Option<String>,
    /// `log-push-now` asked: send everything now.
    forced: bool,
    diag_due: bool,
    /// The diagnostics report being made, and whether `log-push-now` waits for it.
    diag_job: Option<tokio::task::JoinHandle<Option<String>>>,
    diag_forced: bool,
    /// Journal entries the next read asks for (fewer after a read was cut off).
    journal_entries: u32,
    /// The uploader's own lines in the link log, and when the last was written.
    own: Vec<(u64, u64, u64, u64)>,
    last_fail_line: Option<u64>,
    /// While footage is archived: when the archive was first seen, or the last
    /// batch that went during it.
    archive_mark: Option<u64>,
}

/// What a tick asks of the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Not paired: nothing to do.
    Idle,
    /// Look again after this long (or when woken).
    In(Duration),
}

impl<H: Host, N: Net> Uploader<H, N> {
    pub(crate) fn new(host: H, net: N, paths: Paths) -> Self {
        Self::with_signals(signals(), host, net, paths)
    }

    pub(crate) fn with_signals(sig: &'static Signals, host: H, net: N, paths: Paths) -> Self {
        Uploader {
            sig,
            archive_mark: None,
            host,
            net,
            book: Book::load(paths),
            batch: BATCH_MAX,
            wins: 0,
            max_body: files::MAX_BODY,
            retry_ms: 0,
            retry_until: 0,
            not_before: 0,
            hold: None,
            solo_until: 0,
            solo_refused: BTreeMap::new(),
            solo_turn: 0,
            last_upload: None,
            last_look: None,
            last_journal: None,
            last_net: None,
            forced: false,
            diag_due: false,
            diag_job: None,
            diag_forced: false,
            journal_entries: JOURNAL_ENTRIES,
            own: Vec::new(),
            last_fail_line: None,
        }
    }

    /// One round: signals, the files, then at most one upload.
    pub(crate) async fn tick(&mut self) -> Next {
        let s = self.sig;
        let Some(t) = self.host.target() else {
            // Not paired: nothing to send, and a restart waits for nothing.
            if s.last_try.swap(false, Ordering::SeqCst) {
                s.last_try_done.notify_waiters();
            }
            return Next::Idle;
        };
        let now = self.host.mono_ms();
        self.book.set_owner(&t.owner);
        if s.push.swap(false, Ordering::SeqCst) {
            // Everything now, with a new report (section 6). The waiting between
            // tries starts again, and the 1-hour and 6-hour waits end for one try:
            // the same answer again starts them anew. `Retry-After` stays
            // (section 3, v1.0.1, Q127).
            self.forced = true;
            self.diag_due = true;
            self.retry_until = 0;
            self.retry_ms = 0;
            self.hold = None;
        }
        if s.link_up.swap(false, Ordering::SeqCst) && matches!(self.hold, Some((HoldWhy::NotPaired | HoldWhy::Older, _))) {
            self.hold = None;
        }
        if s.signed_req.swap(false, Ordering::SeqCst) && matches!(self.hold, Some((HoldWhy::NotPaired, _))) {
            self.hold = None;
        }
        let net = self.host.network();
        if self.last_net.as_ref().is_some_and(|n| *n != net) {
            // A new network starts the waiting again at once, and ends a
            // `Retry-After` (section 3, v1.0.1, Q128).
            self.retry_until = 0;
            self.retry_ms = 0;
            self.not_before = 0;
        }
        self.last_net = Some(net);
        let last_try = s.last_try.swap(false, Ordering::SeqCst);
        if last_try {
            self.journal(now);
            // `Retry-After` and a hold are kept to here too.
            let held = self.not_before > now || self.hold.is_some_and(|h| h.1 > now);
            let r = if held {
                Ok(Next::Idle)
            } else {
                tokio::time::timeout(Duration::from_secs(5), self.upload_once(&t, now, true)).await
            };
            s.last_try_done.notify_waiters();
            if r.is_err() {
                return Next::In(Duration::from_secs(1));
            }
        }
        self.diagnostics().await;
        if self.forced || self.last_journal.is_none_or(|j| now.saturating_sub(j) >= JOURNAL_MS) {
            self.journal(now);
        }
        if self.book.allocated {
            let _ = self.book.save();
        }
        let wait = [self.retry_until, self.not_before, self.hold.map_or(0, |h| h.1)].into_iter().max().unwrap_or(0);
        if wait > now {
            return Next::In(Duration::from_millis(wait - now));
        }
        self.hold = None;
        if let Some(l) = self.last_upload
            && now.saturating_sub(l) < SPACING_MS
        {
            return Next::In(Duration::from_millis(SPACING_MS - now.saturating_sub(l)));
        }
        self.upload_once(&t, now, false).await
    }

    /// The journal's new lines (redacted) into the spool. Text goes only with
    /// the cursor of its last entry: a read cut off (time or size) is dropped
    /// and the next one asks for fewer entries, so nothing is spooled twice.
    fn journal(&mut self, now: u64) {
        self.last_journal = Some(now);
        let boot = self.host.boot();
        let after = self.book.saved.journal.as_ref().filter(|(b, _)| *b == boot).map(|(_, c)| c.clone());
        let Some((text, cursor)) = self.host.journal(after.as_deref(), self.journal_entries) else { return };
        let Some(c) = cursor else {
            if !text.is_empty() {
                self.journal_entries = (self.journal_entries / 4).max(JOURNAL_ENTRIES_MIN);
            }
            return;
        };
        self.journal_entries = (self.journal_entries.saturating_mul(2)).min(JOURNAL_ENTRIES);
        let r = self.host.redactor();
        let text = r.text(&text);
        if self.book.spool(&boot, &text, &r.fingerprint()).is_ok() {
            self.book.saved.journal = Some((boot, c));
            self.book.allocated = true;
        }
    }

    /// `diagnostics.txt`: on `log-push-now`, else at most once a day (not while
    /// footage is archived). Made beside the uploads, which go on meanwhile;
    /// one report at a time (a push while one is made takes that one).
    async fn diagnostics(&mut self) {
        if self.diag_job.is_some() {
            tokio::task::yield_now().await;
        }
        if self.diag_job.as_ref().is_some_and(|j| j.is_finished()) {
            let job = self.diag_job.take();
            if let Some(Ok(Some(report))) = match job {
                Some(j) => Some(j.await),
                None => None,
            } {
                let _ = std::fs::create_dir_all(&self.book.paths.state);
                let _ = sentryusb_carlink::fsutil::write_atomic(&self.book.paths.state, book::DIAG_FILE, report.as_bytes(), 0o600);
            }
            // The report a push asked for goes at once.
            if std::mem::take(&mut self.diag_forced) {
                self.forced = true;
            }
        }
        let now_ms = self.host.now_ms();
        let last = self.book.saved.diag_ms;
        // A clock put back counts as a day gone.
        let daily = (now_ms < last || now_ms - last >= DIAG_EVERY_MS) && !self.host.archiving();
        if !(self.diag_due || daily) {
            return;
        }
        if self.diag_due {
            self.diag_forced = true;
        }
        self.diag_due = false;
        if self.diag_job.is_some() {
            return;
        }
        self.book.saved.diag_ms = now_ms;
        self.book.allocated = true;
        self.diag_job = Some(tokio::spawn(self.host.diagnostics()));
        tokio::task::yield_now().await;
    }

    /// Builds the next upload and sends it.
    async fn upload_once(&mut self, t: &Target, now: u64, last_try: bool) -> Next {
        let forced = self.forced || last_try;
        // Paused while footage is archived, never longer than 5 minutes: then
        // one small batch, and again every 5 minutes while the archive runs.
        let archive = !forced && self.host.archiving();
        if !archive {
            self.archive_mark = None;
        } else {
            let since = now.saturating_sub(*self.archive_mark.get_or_insert(now));
            if since < ARCHIVE_PAUSE_MS {
                return Next::In(Duration::from_millis(ARCHIVE_PAUSE_MS - since));
            }
        }
        let room = self.max_body.saturating_sub(LINE_ROOM).max(BATCH_MIN);
        let mut lim = Limits { packed: self.batch.min(room), per_file: PER_FILE, now: forced };
        let mut prefer: &[&str] = &[];
        if archive {
            lim.packed = lim.packed.min(ARCHIVE_BATCH);
            prefer = &["journal.log", "archiveloop.log"];
        }
        let only = self.solo_name(now);
        if self.solo_until > now && only.is_none() {
            // Every file was refused alone: again in an hour.
            self.solo_refused.clear();
            self.hold = Some((HoldWhy::Hour, now + HOUR_MS));
            return Next::In(Duration::from_millis(HOUR_MS));
        }
        let redactor = self.host.redactor();
        let boot = self.host.boot();
        let now_ms = self.host.now_ms();
        let own = self.own.clone();
        let look = Look { boot: &boot, now_ms, redactor: &redactor, own: &own };
        if forced || self.last_look.is_none_or(|l| now.saturating_sub(l) >= 10_000) {
            self.book.look(&look);
            self.last_look = Some(now);
        }
        let (mut parts, mut more) = self.book.build(&look, lim, only.as_deref(), prefer);
        if only.is_some() {
            // One file an upload: the next file that has something, in turn.
            for _ in 1..book::SOURCES.len() {
                if !parts.is_empty() {
                    break;
                }
                let Some(name) = self.solo_name(now) else { break };
                (parts, more) = self.book.build(&look, lim, Some(&name), prefer);
            }
        }
        // Lines about uploading never start an upload by themselves.
        if parts.is_empty() || (!forced && parts.iter().all(|r| r.own)) {
            self.forced = false;
            if self.book.allocated {
                let _ = self.book.save();
            }
            return Next::In(Duration::from_millis(if more { SPACING_MS } else { IDLE_MS }));
        }
        if self.book.allocated {
            let _ = self.book.save();
        }
        if archive {
            self.archive_mark = Some(now);
        }
        let next = self.send(t, parts, more, now).await;
        if !more {
            self.forced = false;
        }
        next
    }

    fn solo_name(&mut self, now: u64) -> Option<String> {
        if self.solo_until <= now {
            self.solo_refused.clear();
            return None;
        }
        self.solo_refused.retain(|_, until| *until > now);
        let names: Vec<&str> = book::SOURCES.iter().map(|s| s.name).filter(|n| !self.solo_refused.contains_key(*n)).collect();
        if names.is_empty() {
            return None;
        }
        self.solo_turn = self.solo_turn.wrapping_add(1);
        Some(names[self.solo_turn % names.len()].to_string())
    }

    async fn send(&mut self, t: &Target, parts: Vec<Ready>, more: bool, now: u64) -> Next {
        let n = self.book.next_n();
        let up = Upload {
            car: t.owner.car.clone(),
            sm_kid: t.owner.sm_kid.clone(),
            n,
            at_ms: self.host.now_ms(),
            synced: self.host.synced(),
            boot: self.host.boot(),
            tz_min: self.host.tz_min().clamp(-1440, 1440),
            more,
            files: parts.iter().map(|r| r.part.clone()).collect(),
        };
        let payload = up.to_payload();
        let Some(line) = self.host.seal(&t.owner, &payload) else { return Next::In(Duration::from_secs(5)) };
        // Never what Sentry Mate would refuse from the list alone.
        if line.len() > files::MAX_LINE || files::read_payload(&payload, line.len()).is_err() {
            self.batch = (self.batch / 2).max(BATCH_MIN);
            return self.failed(now, "an upload could not be made (too large)");
        }
        let packed: Vec<&[u8]> = parts.iter().map(|r| r.packed.as_slice()).collect();
        let body = files::body(&line, &packed);
        // `n` goes up with each upload, also after one that failed.
        if !self.book.saved.fresh {
            self.book.saved.n = n;
        }
        self.last_upload = Some(now);
        self.book.sent(&parts);
        let reply = self.net.post(&t.server, body, UPLOAD_TIME).await;
        let now = self.host.mono_ms();
        let answer = match reply {
            Ok(r) => files::read_answer(r.status, r.retry_after.as_deref(), &r.body, &up),
            Err(e) => {
                self.smaller();
                let _ = self.book.save();
                return self.failed(now, &format!("the upload did not arrive: {e}"));
            }
        };
        match answer {
            Answer::Taken { max_body, files } => {
                self.book.taken(n, &parts, &files);
                let _ = self.book.save();
                if let Some(m) = max_body {
                    self.max_body = m.min(files::MAX_BODY);
                }
                self.retry_ms = 0;
                self.retry_until = 0;
                self.wins += 1;
                if self.wins >= 3 {
                    self.wins = 0;
                    self.batch = (self.batch * 2).min(BATCH_MAX).min(self.max_body.saturating_sub(LINE_ROOM).max(BATCH_MIN));
                }
                Next::In(Duration::from_millis(SPACING_MS))
            }
            Answer::Broken => {
                self.smaller();
                let _ = self.book.save();
                self.failed(now, "Sentry Mate did not answer as expected (a proxy or a portal?)")
            }
            Answer::Refused(r) => {
                let next = self.refused(&r, &parts, now);
                let _ = self.book.save();
                next
            }
        }
    }

    /// Section 3's table.
    fn refused(&mut self, r: &Refusal, parts: &[Ready], now: u64) -> Next {
        let code = r.code.as_deref().unwrap_or("");
        let what = if code.is_empty() { format!("HTTP {}", r.status) } else { format!("HTTP {} {code}", r.status) };
        match (r.status, code) {
            (409, "old_upload") | (409, "") if r.last_n.is_some() => {
                self.book.old_upload(r.last_n.unwrap_or(0), &r.gens);
                Next::In(Duration::ZERO)
            }
            (400, "bad_upload") => {
                let names: std::collections::BTreeSet<&str> = parts.iter().map(|p| p.part.name.as_str()).collect();
                if names.len() == 1 {
                    // Refused alone: a state version in it counts a try
                    // (section 7, v1.0.1, Q131).
                    self.book.refused(parts);
                    if self.solo_until > now {
                        let name = names.into_iter().next().unwrap_or_default().to_string();
                        self.solo_refused.insert(name, now + 24 * HOUR_MS);
                    } else {
                        self.solo_until = now + 24 * HOUR_MS;
                    }
                } else {
                    self.solo_until = now + 24 * HOUR_MS;
                }
                self.note_failure(now, &format!("Sentry Mate refused an upload ({what}); files now go one at a time"));
                Next::In(Duration::from_millis(SPACING_MS))
            }
            (401, _) => self.hold_for(HoldWhy::NotPaired, HOUR_MS, now, &format!("{what}: Sentry Mate does not know this pairing")),
            (404 | 405, _) => self.hold_for(HoldWhy::Older, 6 * HOUR_MS, now, &format!("{what}: this Sentry Mate takes no logs yet")),
            (408, _) | (413, _) => {
                if let Some(m) = r.max_body {
                    self.max_body = m.min(files::MAX_BODY);
                }
                // Counts a try only when the part was sent alone (section 7, v1.0.1, Q131).
                let names: std::collections::BTreeSet<&str> = parts.iter().map(|p| p.part.name.as_str()).collect();
                if names.len() == 1 {
                    self.book.refused(parts);
                }
                self.smaller();
                self.failed(now, &what)
            }
            (429, _) | (503, _) => {
                // Kept to, up to 1 hour: a longer one counts as 1 hour; a new
                // network ends it (section 3, v1.0.1, Q128).
                let s = r.retry_after_s.unwrap_or(if r.status == 503 { 60 } else { 0 }).min(RETRY_AFTER_MAX_S);
                self.not_before = now.saturating_add(s.saturating_mul(1000));
                if s == 0 {
                    return self.failed(now, &what);
                }
                self.note_failure(now, &format!("{what}: again in {s} s"));
                Next::In(Duration::from_secs(s))
            }
            _ => {
                // 400 bad_input, 403 csrf, 415 bad_type, 409 moved, and the rest of
                // the table: a bug of one side, nothing about the versions sent
                // (section 7, v1.0.1, Q131).
                self.hold_for(HoldWhy::Hour, HOUR_MS, now, &what)
            }
        }
    }

    fn hold_for(&mut self, why: HoldWhy, ms: u64, now: u64, what: &str) -> Next {
        self.hold = Some((why, now + ms));
        self.note_failure(now, what);
        Next::In(Duration::from_millis(ms))
    }

    /// A batch that failed: the next is half as large (down to 32 KiB).
    fn smaller(&mut self) {
        self.wins = 0;
        self.batch = (self.batch / 2).max(BATCH_MIN);
    }

    /// Waits before the next try: 5 s, doubled up to 10 min, plus up to a fifth.
    fn failed(&mut self, now: u64, what: &str) -> Next {
        self.retry_ms = if self.retry_ms == 0 { RETRY_FIRST_MS } else { (self.retry_ms * 2).min(RETRY_MAX_MS) };
        let jitter = rand::random::<u64>() % (self.retry_ms / 5 + 1);
        let wait = self.retry_ms + jitter;
        self.retry_until = now + wait;
        self.note_failure(now, what);
        Next::In(Duration::from_millis(wait))
    }

    /// One line in `sentryusb-manager-link.log`, at most one a minute, and
    /// nothing anywhere else.
    fn note_failure(&mut self, now: u64, what: &str) {
        if self.last_fail_line.is_some_and(|l| now.saturating_sub(l) < FAIL_LINE_MS) {
            return;
        }
        self.last_fail_line = Some(now);
        let path = self.book.paths.mutable.join(LINK_LOG);
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > LINK_LOG_MAX) {
            let _ = std::fs::rename(&path, self.book.paths.mutable.join(format!("{LINK_LOG}.1")));
        }
        let at = chrono::DateTime::from_timestamp_millis(self.host.now_ms() as i64)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%dT%H:%M:%S%.3f%z").to_string())
            .unwrap_or_default();
        let line = format!("{at} [sentry-mate-logs] upload failed: {what}\n");
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt as _;
        let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else { return };
        let Ok(m) = f.metadata() else { return };
        let start = m.len();
        if f.write_all(line.as_bytes()).is_ok() {
            self.own.retain(|o| o.0 == m.dev() && o.1 == m.ino());
            let end = start + line.len() as u64;
            // Lines of its own one after the other are one range.
            match self.own.last_mut() {
                Some(o) if o.3 == start => o.3 = end,
                _ => self.own.push((m.dev(), m.ino(), start, end)),
            }
            if self.own.len() > 64 {
                self.own.remove(0);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn book(&self) -> &Book {
        &self.book
    }

    #[cfg(test)]
    pub(crate) fn batch(&self) -> u64 {
        self.batch
    }
}

// ---------------------------------------------------------------- the real Pi

/// Starts the uploader in a thread of its own at the lowest CPU and disk
/// priority. It does nothing while the Pi is not paired.
pub(crate) fn start(state_root: PathBuf) {
    let Ok(main) = tokio::runtime::Handle::try_current() else { return };
    if STARTED.set(true).is_err() {
        return;
    }
    let paths = Paths { mutable: PathBuf::from(sentryusb_config::mutable_dir()), state: state_root };
    let _ = std::thread::Builder::new().name("sm-logs".into()).spawn(move || {
        lowest_priority();
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
        rt.block_on(run(Uploader::new(RealHost::new(main), Https, paths)));
    });
}

async fn run<H: Host, N: Net>(mut u: Uploader<H, N>) {
    let wake = &u.sig.wake;
    loop {
        let wait = sleep_for(u.tick().await);
        if wait.is_zero() {
            continue;
        }
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

/// How long the loop sleeps: what the tick asked, but never longer than
/// [`JOURNAL_MS`], so the journal goes to its spool at least every 60 s
/// whatever holds the uploads (section 4).
pub(crate) fn sleep_for(next: Next) -> Duration {
    match next {
        Next::Idle => Duration::from_secs(30),
        Next::In(d) => d.min(Duration::from_millis(JOURNAL_MS)),
    }
}

/// Nice 19 and the idle I/O class, for this thread (and what it starts).
fn lowest_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        let tid = libc::gettid();
        // SAFETY: plain syscalls on this thread's own id.
        libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 19);
        const IOPRIO_WHO_PROCESS: libc::c_long = 1;
        const IOPRIO_CLASS_IDLE: libc::c_long = 3;
        libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid as libc::c_long, IOPRIO_CLASS_IDLE << 13);
    }
}

struct Https;

impl Net for Https {
    fn post(&self, server: &Server, body: Vec<u8>, within: Duration) -> BoxFut<Result<Reply, String>> {
        let server = server.clone();
        Box::pin(async move { http::post(&server, &body, within).await })
    }
}

struct RealHost {
    main: tokio::runtime::Handle,
    started: std::time::Instant,
}

impl RealHost {
    fn new(main: tokio::runtime::Handle) -> Self {
        RealHost { main, started: std::time::Instant::now() }
    }
}

impl Host for RealHost {
    fn target(&self) -> Option<Target> {
        super::service()?.pilogs_target()
    }

    fn seal(&self, owner: &Owner, payload: &[u8]) -> Option<Vec<u8>> {
        super::service()?.pilogs_seal(owner, payload)
    }

    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
    }

    fn mono_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn synced(&self) -> bool {
        super::env::kernel_clock_synced()
    }

    fn boot(&self) -> String {
        let id = crate::update::read_boot_id().unwrap_or_default().replace('-', "").to_ascii_lowercase();
        if sentryusb_carlink::encoding::is_hex_lower(&id, 32) { id } else { "0".repeat(32) }
    }

    fn tz_min(&self) -> i64 {
        i64::from(chrono::Local::now().offset().local_minus_utc() / 60)
    }

    fn journal(&self, after: Option<&str>, entries: u32) -> Option<(Vec<u8>, Option<String>)> {
        read_journal(after, entries)
    }

    fn archiving(&self) -> bool {
        std::path::Path::new(sentryusb_config::mutable_dir()).join("archive_in_progress.json").exists()
    }

    fn network(&self) -> String {
        default_routes(&std::fs::read_to_string("/proc/net/route").unwrap_or_default())
    }

    fn redactor(&self) -> Redactor {
        Redactor::from_config()
    }

    fn diagnostics(&self) -> BoxFut<Option<String>> {
        // At the lowest priority, as everything of the uploads (section 7).
        let job = self.main.spawn(crate::healthcheck::LOW_PRIORITY.scope(true, crate::device_status::diagnostics_report()));
        Box::pin(async move { job.await.ok().flatten() })
    }
}

/// The default routes (interface and gateway) of `/proc/net/route`.
pub(crate) fn default_routes(table: &str) -> String {
    let mut out: Vec<String> = table
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() > 2 && f[1] == "00000000").then(|| format!("{} {}", f[0], f[2]))
        })
        .collect();
    out.sort();
    out.join(",")
}

/// The journal's units: the Sentry USB's services.
const JOURNAL_UNITS: &[&str] = &["sentryusb*", "avahi-sentryusb.service"];
/// The most journal text read at once.
const JOURNAL_READ_MAX: u64 = 4 * 1024 * 1024;

/// `journalctl -b -o short-iso-precise` of the Sentry USB services, the
/// oldest first, at most 30 s and 4 MiB: see [`journal_args`].
fn read_journal(after: Option<&str>, entries: u32) -> Option<(Vec<u8>, Option<String>)> {
    static PLUS_LINES: OnceLock<bool> = OnceLock::new();
    let plus = *PLUS_LINES.get_or_init(|| {
        std::process::Command::new("journalctl")
            .arg("--version")
            .output()
            .map(|o| plus_lines_supported(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or(false)
    });
    let first;
    let from = match after {
        Some(c) => JournalFrom::After(c),
        None if plus => JournalFrom::Oldest,
        // An older journalctl: the cursor of the boot's first entry, and on
        // from it (so the read is bounded by `entries` here too).
        None => {
            let out = journalctl_capped(&first_cursor_args(), 64 * 1024)?;
            let Some(c) = first_cursor(&out) else {
                // (no entry yet, or the probe was cut off: try again next time)
                return Some((Vec::new(), None));
            };
            first = c;
            JournalFrom::At(&first)
        }
    };
    let out = journalctl_capped(&journal_args(from, entries), JOURNAL_READ_MAX)?;
    Some(split_cursor(&out))
}

/// Runs `journalctl` with `args`: its output, at most `max` bytes and 30 s.
fn journalctl_capped(args: &[String], max: u64) -> Option<Vec<u8>> {
    let mut cmd = std::process::Command::new("journalctl");
    cmd.args(args);
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).stdin(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut out = Vec::new();
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let _ = (&mut stdout).take(max).read_to_end(&mut out);
        out
    });
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            // (the reader stops at the size cap: journalctl then waits for nothing)
            Ok(None) if started.elapsed() < Duration::from_secs(30) && !reader.is_finished() => {
                std::thread::sleep(Duration::from_millis(100))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    reader.join().ok()
}

/// Where a journal read starts.
#[derive(Clone, Copy, Debug)]
pub(crate) enum JournalFrom<'a> {
    /// After the cursor printed last.
    After(&'a str),
    /// A first read: the boot's oldest entries (`--lines=+N`, journalctl 254+).
    Oldest,
    /// A first read on an older journalctl: at the boot's first entry, whose
    /// cursor [`first_cursor`] found.
    At(&'a str),
}

/// The arguments of [`read_journal`]: at most `entries` entries, the oldest
/// first, from `from`. With a cursor `-n` counts on from it. A first read
/// takes the oldest `entries` (`--lines=+N`): `-n N` with `--since` gives the
/// NEWEST N, and the cursor of the last would skip every line before them for
/// good. journalctl before 254 has no `+N`: there a first read starts at the
/// boot's first entry (`--cursor`, which `-n` counts on from as well).
pub(crate) fn journal_args(from: JournalFrom<'_>, entries: u32) -> Vec<String> {
    let mut a: Vec<String> =
        ["-b", "-o", "short-iso-precise", "--no-pager", "--show-cursor", "-q"].iter().map(|s| s.to_string()).collect();
    match from {
        JournalFrom::After(c) => {
            a.push(format!("--lines={}", entries.max(1)));
            a.push(format!("--after-cursor={c}"));
        }
        JournalFrom::Oldest => a.push(format!("--lines=+{}", entries.max(1))),
        JournalFrom::At(c) => {
            a.push(format!("--lines={}", entries.max(1)));
            a.push(format!("--cursor={c}"));
        }
    }
    for u in JOURNAL_UNITS {
        a.push(format!("--unit={u}"));
    }
    a
}

/// The arguments that print the boot's entries of the units as JSON, the
/// oldest first: [`first_cursor`] takes the first one's cursor.
pub(crate) fn first_cursor_args() -> Vec<String> {
    let mut a: Vec<String> =
        ["-b", "-o", "json", "--output-fields=__CURSOR", "--no-pager", "-q"].iter().map(|s| s.to_string()).collect();
    for u in JOURNAL_UNITS {
        a.push(format!("--unit={u}"));
    }
    a
}

/// The `__CURSOR` of the first whole line of `journalctl -o json` output.
pub(crate) fn first_cursor(out: &[u8]) -> Option<String> {
    let end = out.iter().position(|b| *b == b'\n')?;
    let v: serde_json::Value = serde_json::from_slice(&out[..end]).ok()?;
    v["__CURSOR"].as_str().filter(|c| !c.is_empty()).map(str::to_string)
}

/// Whether `journalctl --version` (`systemd 257 (257.9-1~deb13u1)`) takes
/// `--lines=+N` (systemd 254 and later).
pub(crate) fn plus_lines_supported(version: &str) -> bool {
    version
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|v| v >= 254)
}

/// The text and the cursor of `journalctl --show-cursor` output.
pub(crate) fn split_cursor(out: &[u8]) -> (Vec<u8>, Option<String>) {
    let mut text = Vec::with_capacity(out.len());
    let mut cursor = None;
    for line in out.split_inclusive(|b| *b == b'\n') {
        if let Some(c) = line.strip_prefix(b"-- cursor: ") {
            cursor = Some(String::from_utf8_lossy(c).trim().to_string());
        } else if !line.starts_with(b"-- ") {
            text.extend_from_slice(line);
        }
    }
    // A last line without its line feed is not taken: it comes whole next time.
    if cursor.is_none() && !text.ends_with(b"\n") {
        if let Some(p) = text.iter().rposition(|b| *b == b'\n') {
            text.truncate(p + 1);
        } else {
            text.clear();
        }
    }
    (text, cursor)
}
