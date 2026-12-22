//! `Core`: the only owner of the car-control state (design P2.4, P2.7). All
//! blocking; the service calls it under `spawn_blocking` with its mutex held.
//!
//! Piece 3: an accepted car verb becomes [`Out::Run`]; the service runs it
//! on the serial executor and hands the result back to [`Core::finish_car`].
//! The S verbs and the rows of `verbs::UNSUPPORTED_THIS_BUILD` stay refused
//! `unknown_verb`.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use sentryusb_carlink::caps::Bucket;
use sentryusb_carlink::carcode::{CarCodeError, LABEL_MAX, MAX_SLOTS, SECRET_LEN};
use sentryusb_carlink::check::{self, Clock, Head, Local, Outcome, RESTART_MSG};
use sentryusb_carlink::encoding::{self, b64url_encode, hex_lower};
use sentryusb_carlink::envelope::{self, Topic};
use sentryusb_carlink::fsutil;
use sentryusb_carlink::json::Value;
use sentryusb_carlink::keys::{self, KeyError, KeyRole, PiKey, PublicKey};
use sentryusb_carlink::log::{CmdLog, LogError};
use sentryusb_carlink::payload::{
    BleState, CarCodeWhat, FinalInfo, KillWhat, LogBatch, LogEntry, LogKind, Origin, PairWhat, RelockDropped, RelockWhy, Res,
    ResStatus, SchedOff, Status, Will,
};
use sentryusb_carlink::registry::{self, Group, Row};
use sentryusb_carlink::state::{Pairing, PendingCmd, Settings, StateDir, StateError, Store};
use sentryusb_tesla_ble::carlink::readings::Readings;

use super::env::Env;
use super::exec::{CarResult, Job};
use super::link::SentMark;
use super::port::Cancel;
use super::sidefx::{CarCache, WatchProgress};
use super::ui::*;
use super::verbs::CarFacts;
use crate::mqtt_wire::{BrokerUrl, parse_broker_url};

pub(crate) const PI_KEY: &str = "pi.key";
const PI_KEY_NEW: &str = "pi.key.new";
pub(crate) const LINK_FILE: &str = "link.json";
pub(crate) const CONN_FILE: &str = "conn.json";
pub(crate) const LOG_DIR: &str = "log";
/// One empty file per cached final the broker has not acknowledged yet
/// (re-published at the next start, SPEC-Q59).
pub(crate) const UNACKED_DIR: &str = "unacked";
/// Files the local reset (SPEC-Q64) removes; the log and a usable Pi key stay.
const RESET_FILES: &[&str] = &[
    sentryusb_carlink::state::STATE,
    sentryusb_carlink::state::PAIRING,
    sentryusb_carlink::state::SETTINGS,
    sentryusb_carlink::state::LIMITS,
    sentryusb_carlink::state::CARCODES,
    sentryusb_carlink::state::UNPAIR_MARK,
    LINK_FILE,
    LINK_FILE_NEW,
    CONN_FILE,
    PI_KEY_NEW,
];
const LINK_FILE_NEW: &str = "link.json.new";

pub(crate) use super::verbs::supported_this_build;

/// The status `verbs` list: what this build supports, in registry order.
pub(crate) fn supported_verbs(car: &CarFacts) -> Vec<String> {
    registry::wire_verbs().filter(|r| supported_this_build(r, car)).map(|r| r.verb.to_string()).collect()
}

/// The `refused`/`control_off` message while the BLE key's VIN is not the
/// paired car's (I.1, I.3 step 16, answer Q43).
pub(crate) const VIN_MISMATCH_MSG: &str = "The Pi's car key is for a different car; pair again";
/// The same gate with no BLE car key at all (no VIN): a distinct text, so
/// nobody is told the key is for another car (Q103).
pub(crate) const NO_BLE_KEY_MSG: &str = "The Pi has no BLE car key; set one up for this car";
/// The `ack` suffix of a re-publishable `accepted` (I.2, answer Q59).
pub(crate) const ACK_ACCEPTED: &str = ".a";

/// What the service stops (`cancel`, master off, unpair): the running
/// command. Relock watches are never stopped by a cancel (I.6); master off
/// and unpair drop them with [`Out::DropWatches`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StopScope {
    Ids(Vec<encoding::Ulid>),
    All,
}

/// The car verb running now, with its cancel flag. The flag is made here,
/// under the core's lock, when the command is accepted, so a master off,
/// unpair or `cancel` that the core sees after that always reaches the
/// executor (G.5), however late the service starts it.
#[derive(Debug, Clone)]
struct Running {
    id: encoding::Ulid,
    verb: String,
    cancel: Arc<Cancel>,
    /// Its `accepted`'s publish mark: a re-publish after the first was lost
    /// (link off, outbox cleared) marks it, so the executor waiting for it
    /// can go on (E.2, answer Q37).
    sent: Arc<SentMark>,
}

/// A failure inside the core. `fatal` stops the service (the log and the
/// cached finals disagree); anything else fails only the current call.
#[derive(Debug)]
pub(crate) struct CoreError {
    pub fatal: bool,
    pub msg: String,
}

impl CoreError {
    fn fatal(msg: impl Into<String>) -> Self {
        CoreError { fatal: true, msg: msg.into() }
    }
    fn other(msg: impl Into<String>) -> Self {
        CoreError { fatal: false, msg: msg.into() }
    }
}

impl<E: std::error::Error> From<E> for CoreError {
    fn from(e: E) -> Self {
        CoreError { fatal: false, msg: e.to_string() }
    }
}

impl From<CoreError> for UiError {
    fn from(e: CoreError) -> Self {
        UiError::internal(format!("Could not save the change: {}", e.msg))
    }
}

/// What the core asks the link to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Out {
    /// Sealed `t:"res"`: a cached result sent again for a duplicate id.
    Res(Vec<u8>),
    /// A sealed `accepted`, marked unacknowledged until its PUBACK (re-published
    /// at every new connection until then, I.2); `sent` is set when its PUBLISH
    /// was written (E.2: the gate's GVD.Drive read must start after it).
    Accepted { id: encoding::Ulid, bytes: Vec<u8>, dup: bool, sent: Arc<SentMark> },
    /// A sealed final, cached for `id` and not yet acknowledged by the broker
    /// (`dup`: published before, re-sent after a restart).
    Final { id: encoding::Ulid, bytes: Vec<u8>, dup: bool },
    /// Sealed `t:"log"` (one entry, or a `log-sync` batch).
    Log(Vec<u8>),
    /// Sealed `t:"status"`, valid only on connection `epoch`.
    Status { epoch: u64, bytes: Vec<u8> },
    /// A `log-sync` job for the service (paced, one batch per second).
    LogSync { from_n: u64, upto_n: u64 },
    /// An accepted car verb for the executor (its `accepted` is already out).
    Run(Box<Job>),
    /// Stop the running command in scope (before its next BLE send).
    Stop(StopScope),
    /// Master off or unpair: every relock watch ends with no send (its
    /// `relock` `dropped` entry is already written).
    DropWatches,
    /// Sealed `t:"sched"` (S.2): published retained; a newer one replaces an
    /// unsent one in the outbox.
    Sched(Vec<u8>),
    /// A Pi-only S edit joined the schedule-store queue (S.3 step 1, E.2):
    /// wake the queue's applier.
    SchedQueued,
    /// `log-push-now` was taken (its final is out): the log uploader sends
    /// everything now, with a new diagnostics report.
    LogPushNow,
}

/// What one connection to the broker needs.
#[derive(Clone)]
pub(crate) struct LinkConfig {
    pub broker: BrokerUrl,
    pub user: String,
    pub pass: Zeroizing<String>,
    /// SHA-256 of the broker certificate's SubjectPublicKeyInfo (SPEC-Q45).
    pub pin: Option<[u8; 32]>,
    pub car: String,
}

impl std::fmt::Debug for LinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LinkConfig({}, {}, car {})", self.broker.display(), self.user, self.car)
    }
}

impl LinkConfig {
    pub(crate) fn topic(&self, t: Topic) -> String {
        format!("sentrymate-cmd/{}/{}", self.car, t.as_str())
    }
}

/// `link.json`: the broker login (the password stays out of `sentryusb.conf`,
/// which is in every backup).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkFileJson {
    v: u8,
    url: String,
    user: String,
    pass: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<String>,
}

struct LinkFile {
    broker: BrokerUrl,
    user: String,
    pass: Zeroizing<String>,
    pin: Option<[u8; 32]>,
}

impl LinkFile {
    fn load(root: &Path) -> Result<Option<LinkFile>, CoreError> {
        let Some(bytes) = read_regular(&root.join(LINK_FILE))? else { return Ok(None) };
        let bytes = Zeroizing::new(bytes);
        let j: LinkFileJson = serde_json::from_slice(&bytes).map_err(|_| CoreError::other("link.json is damaged"))?;
        let pass = Zeroizing::new(j.pass);
        if j.v != 1 {
            return Err(CoreError::other("link.json is damaged"));
        }
        let broker = parse_broker_url(&j.url, false).map_err(|_| CoreError::other("link.json is damaged"))?;
        let pin = match j.pin.as_deref() {
            None => None,
            Some(p) => Some(parse_pin(p).map_err(|_| CoreError::other("link.json is damaged"))?),
        };
        Ok(Some(LinkFile { broker, user: j.user, pass, pin }))
    }

    fn save(&self, root: &Path) -> Result<(), CoreError> {
        self.save_as(root, LINK_FILE)
    }

    fn save_as(&self, root: &Path, name: &str) -> Result<(), CoreError> {
        let j = LinkFileJson {
            v: 1,
            url: self.broker.to_url(),
            user: self.user.clone(),
            pass: self.pass.to_string(),
            pin: self.pin.map(|p| hex_lower(&p)),
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&j).map_err(|e| CoreError::other(e.to_string()))?);
        let _pass = Zeroizing::new(j.pass);
        fsutil::write_atomic(root, name, &bytes, 0o600)?;
        Ok(())
    }

    fn config(&self, car: &str) -> LinkConfig {
        LinkConfig { broker: self.broker.clone(), user: self.user.clone(), pass: self.pass.clone(), pin: self.pin, car: car.to_string() }
    }
}

/// `conn.json`: the `conn` of the latest connection that reached the broker
/// (read as the next connection's `prev_conn`, D.7).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnFile {
    v: u8,
    last_conn: String,
}

fn read_regular(p: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if !m.is_file() => Err(io::Error::new(io::ErrorKind::InvalidData, "not a regular file")),
        Ok(_) => std::fs::read(p).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Remove every file in `dir` (missing is fine).
fn clear_dir(dir: &Path) -> Result<(), CoreError> {
    match std::fs::read_dir(dir) {
        Ok(rd) => {
            for ent in rd {
                remove_if_present(&ent?.path())?;
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn remove_if_present(p: &Path) -> io::Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// A pasted SPKI pin (answer Q45, v1.2 B.2).
pub(crate) fn parse_pin(text: &str) -> Result<[u8; 32], String> {
    // B.2, I.2 (`encoding.json` `spki_pin`): 64 hex digits after removing
    // `:` and spaces, either case. Base64 and other lengths are refused.
    sentryusb_carlink::encoding::parse_spki_pin(text.trim())
        .ok_or_else(|| "The certificate pin must be the SHA-256 of the broker's public key: 64 hex digits (colons and spaces are fine)".into())
}

/// The broker login fields of B.2 step 2 (mqtts only).
fn check_link_fields(url: &str, user: &str, pass: &str, pin: Option<&str>) -> Result<LinkFile, UiError> {
    let broker = parse_broker_url(url, false).map_err(UiError::bad)?;
    if user.is_empty() || user.len() > 128 || !user.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(UiError::bad("The user name must be 1 to 128 printable characters without spaces"));
    }
    if pass.is_empty() || pass.len() > 256 {
        return Err(UiError::bad("The password must be 1 to 256 characters"));
    }
    let pin = match pin.map(str::trim).filter(|p| !p.is_empty()) {
        None => None,
        Some(p) => Some(parse_pin(p).map_err(UiError::bad)?),
    };
    Ok(LinkFile { broker, user: user.to_string(), pass: Zeroizing::new(pass.to_string()), pin })
}

fn key_text_error(e: KeyError) -> UiError {
    match e {
        KeyError::IsPiKey => UiError::bad("This is the Pi's key; paste the Sentry Mate key here"),
        _ => UiError::bad("This is not a Sentry Mate key (it starts with smk1:)"),
    }
}

/// The current connection.
struct ConnInfo {
    epoch: u64,
    conn: String,
    prev_conn: Option<String>,
    /// The last status `n` on this connection.
    n: u64,
    /// Subscribed (statuses go out).
    up: bool,
    /// The broker acknowledged this connection's first status, so its `conn`
    /// is saved as the next `prev_conn` (SPEC-Q57).
    acked: bool,
    last_fp: Option<Vec<u8>>,
    last_status_ms: Option<u64>,
}

/// Silent drops since the last `dropped` entry (SPEC-Q50).
#[derive(Default)]
struct DropCounter {
    from_ms: u64,
    count: u64,
    reasons: BTreeMap<&'static str, u64>,
    /// Since this process started (the page).
    total: u64,
    total_reasons: BTreeMap<&'static str, u64>,
}

impl DropCounter {
    fn count(&mut self, reason: &'static str, now_ms: u64) {
        if self.count == 0 {
            self.from_ms = now_ms;
        }
        self.count += 1;
        *self.reasons.entry(reason).or_default() += 1;
        self.total += 1;
        *self.total_reasons.entry(reason).or_default() += 1;
    }
}

/// A connection's start: its epoch and its signed will.
pub(crate) struct ConnectPlan {
    pub epoch: u64,
    pub will: Vec<u8>,
}

/// A pairing that passed B.2's checks, waiting to be written.
pub(crate) struct PairPlan {
    link: LinkFile,
    car: String,
    sm: PublicKey,
    vin_h: String,
}

/// A car-code enrolment in progress (B.5): kept by the service for 10 min.
pub(crate) struct EnrolDraft {
    pub label: String,
    pub rand_id: [u8; 4],
    pub secret: Zeroizing<[u8; SECRET_LEN]>,
}

/// The status timing (C.1): on connect, on change at most one per 2 s, and
/// every 30 s.
pub(crate) const STATUS_MIN_GAP_MS: u64 = 2_000;
/// D.8: the entries one `log-sync` sends at most.
const LOG_SYNC_MAX: u64 = 200;
pub(crate) const STATUS_EVERY_MS: u64 = 30_000;

pub(crate) struct Core {
    root: PathBuf,
    store: Store,
    log: CmdLog,
    key: Option<PiKey>,
    link: Option<LinkFile>,
    conn: Option<ConnInfo>,
    epoch: u64,
    drops: DropCounter,
    last_ping_ms: Option<u64>,
    last_req_ms: Option<u64>,
    facts: CarFacts,
    running: Option<Running>,
    /// Relock and remote-start watches running now (their command ids, stop
    /// flags set under the core's lock like `running`'s, and what they did so
    /// far for a `dropped` entry).
    watches: Vec<WatchSlot>,
    /// The newest readings (status, P3.6) of this pairing's car. Unpair and a
    /// VIN change put a new one here, so a lease still reading the old car
    /// fills only the old one.
    cache: Arc<Mutex<CarCache>>,
    /// Logged once: a status went out without `vehicle.state`.
    state_left_out: bool,
    /// The schedule store's part of the status (`sched_ver`, `warmup`, the
    /// zone), a leaf lock shared with the store (piece 4).
    sched_info: Arc<Mutex<super::sched::SchedInfo>>,
    /// The schedule-store queue (E.2 "Pi-only edits while driving": FIFO,
    /// depth 8, in memory, lost at a restart, D.3), and the entry being
    /// applied now.
    sched_queue: std::collections::VecDeque<Job>,
    sched_applying: Option<encoding::Ulid>,
    /// The warm-up, for `cancel`, master off and unpair (an SM test run ends).
    warm: Option<Arc<dyn super::warmup::WarmupCtl>>,
    /// The settings revision: a random start drawn at every open, and how
    /// often the switches and limits moved since ([`Core::settings_rev`]).
    rev_start: String,
    rev_n: u64,
}

/// The schedule-store queue's depth (E.2).
pub(crate) const SCHED_QUEUE_MAX: usize = 8;

/// One running relock watch, as the core knows it.
pub(crate) struct WatchSlot {
    pub id: encoding::Ulid,
    pub stop: Arc<Cancel>,
    pub why: RelockWhy,
    pub progress: Arc<WatchProgress>,
}

fn lock_cache(m: &Mutex<CarCache>) -> std::sync::MutexGuard<'_, CarCache> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Seal `s`. Over the D.1 cap with `vehicle.state`: seal it again without (true),
/// so a status always goes out; no other field is ever cut for it.
pub(crate) fn seal_status(key: &PiKey, s: &mut Status) -> Result<(Vec<u8>, bool), CoreError> {
    match envelope::seal(key, Topic::Status, &s.to_bytes()?) {
        Err(envelope::EnvelopeError::TooLarge(_)) if !s.vehicle.state.is_empty() => {
            s.vehicle.state.clear();
            Ok((envelope::seal(key, Topic::Status, &s.to_bytes()?)?, true))
        }
        r => Ok((r?, false)),
    }
}

impl Core {
    /// Open the state, repair the log from cached finals, load the Pi key when
    /// paired, and log a `boot` entry (paired only: an unpaired Pi has no one
    /// to publish it to). Any failure leaves the service off (fail closed).
    pub(crate) fn open(root: &Path, env: &dyn Env) -> Result<(Core, Vec<Out>), CoreError> {
        Self::open_with(root, env, None)
    }

    /// [`Core::open`] with a hook run before every state write (tests use it
    /// to fail a chosen write).
    pub(crate) fn open_with(
        root: &Path,
        env: &dyn Env,
        pre_write: Option<sentryusb_carlink::state::PreWrite>,
    ) -> Result<(Core, Vec<Out>), CoreError> {
        let now = env.now_ms();
        let mut start = [0u8; 16];
        getrandom::fill(&mut start).map_err(|_| CoreError::other("random source failed"))?;
        let store = Store::open(StateDir::new(root, pre_write)?, now)?;
        let mut log = CmdLog::open(&root.join(LOG_DIR))?;
        store.repair_log(&mut log)?;
        let key = match store.pairing() {
            Some(_) => Some(PiKey::load(&root.join(PI_KEY)).map_err(|e| CoreError::other(format!("Pi key: {e}")))?),
            None => None,
        };
        let link = LinkFile::load(root)?;
        let mut core = Core {
            root: root.to_path_buf(),
            store,
            log,
            key,
            link,
            conn: None,
            epoch: 0,
            drops: DropCounter::default(),
            last_ping_ms: None,
            last_req_ms: None,
            facts: CarFacts::from_vin(env.vin().as_deref()),
            running: None,
            watches: Vec::new(),
            cache: Arc::default(),
            state_left_out: false,
            sched_info: Arc::new(Mutex::new(super::sched::SchedInfo::default())),
            sched_queue: std::collections::VecDeque::new(),
            sched_applying: None,
            warm: None,
            rev_start: hex_lower(&start),
            rev_n: 0,
        };
        let mut out = Vec::new();
        if core.store.pairing().is_some() {
            out.extend(core.append(now, LogKind::Boot { version: env.version() })?);
            // SPEC-Q59: finals the broker never acknowledged go out again
            // (SM never re-publishes a req, so no duplicate would fetch them).
            out.extend(core.unacked_results()?);
            // SPEC-Q58: every id received before the restart with no final gets
            // its D.3 restart answer now, with its `cmd` entry.
            for id in core.store.orphaned_ids() {
                let e = core.store.id_entry(&id).cloned();
                let head = Head {
                    id,
                    seq: e.as_ref().map_or(0, |e| e.seq),
                    verb: e.as_ref().and_then(|e| e.verb.clone()),
                    actor: e.as_ref().and_then(|e| e.actor.clone()),
                    cc_slot: None,
                };
                let receipt = e.as_ref().map_or(now, |e| e.recv_ms);
                core.finish(&head, ResStatus::Failed, "internal", Some(RESTART_MSG), receipt, env, &mut out)?;
            }
        } else {
            clear_dir(&root.join(UNACKED_DIR))?;
        }
        Ok((core, out))
    }

    /// The cached results still marked unacknowledged, oldest first, as
    /// re-sends (DUP): the final, else the `accepted` (I.2, answer Q59). Marks
    /// without a cached result are removed.
    fn unacked_results(&mut self) -> Result<Vec<Out>, CoreError> {
        let dir = self.root.join(UNACKED_DIR);
        let mut ids = Vec::new();
        match std::fs::read_dir(&dir) {
            Ok(rd) => {
                for ent in rd {
                    let ent = ent?;
                    let name = ent.file_name().to_string_lossy().into_owned();
                    use sentryusb_carlink::state::IdState;
                    match encoding::Ulid::parse(&name) {
                        Ok(id) if matches!(self.store.id_state(&id), Some(IdState::Final | IdState::Accepted)) => ids.push(id),
                        _ => remove_if_present(&ent.path())?,
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        let mut out = Vec::new();
        for id in ids {
            let fin = self.store.id_state(&id) == Some(sentryusb_carlink::state::IdState::Final);
            if let Some(bytes) = self.store.cached_latest(&id)? {
                out.push(if fin {
                    Out::Final { id, bytes, dup: true }
                } else {
                    // The running command's own mark, so its executor sees
                    // the re-publish (E.2: it waits for one).
                    let sent = self.running.as_ref().filter(|r| r.id == id).map_or_else(SentMark::new, |r| Arc::clone(&r.sent));
                    Out::Accepted { id, bytes, dup: true, sent }
                });
            }
        }
        Ok(out)
    }

    /// I.2, answer Q46/Q59: every new connection re-publishes the unacked
    /// results (the service skips any that still wait in the outbox).
    pub(crate) fn republish(&mut self) -> Result<Vec<Out>, CoreError> {
        if self.pairing().is_none() || self.key.is_none() {
            return Ok(Vec::new());
        }
        self.unacked_results()
    }

    /// Mark a cached final as not yet acknowledged. A failure only costs the
    /// re-send after a restart, so it does not fail the command.
    fn mark_unacked(&self, id: &encoding::Ulid) {
        let dir = self.root.join(UNACKED_DIR);
        let r = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .and_then(|_| fsutil::write_atomic(&dir, id.as_str(), b"", 0o600));
        if let Err(e) = r {
            tracing::warn!("Sentry Mate control: could not mark a result as unacknowledged: {e}");
        }
    }

    /// The broker acknowledged the result `ack` (a final's id, or an
    /// `accepted`'s id with [`ACK_ACCEPTED`]: that one clears the mark only
    /// while no final is cached, so a late PUBACK cannot drop the final's).
    pub(crate) fn res_acked(&mut self, ack: &str) {
        let (id, accepted) = match ack.strip_suffix(ACK_ACCEPTED) {
            Some(id) => (id, true),
            None => (ack, false),
        };
        let Ok(ulid) = encoding::Ulid::parse(id) else { return };
        if accepted && self.store.id_state(&ulid) != Some(sentryusb_carlink::state::IdState::Accepted) {
            return;
        }
        if let Err(e) = remove_if_present(&self.root.join(UNACKED_DIR).join(id)) {
            tracing::warn!("Sentry Mate control: could not clear an acknowledged result: {e}");
        }
    }

    /// Forget every unacknowledged mark (the key or the pairing changed: the
    /// cached finals must not be sent again).
    fn forget_unacked(&self) -> Result<(), CoreError> {
        clear_dir(&self.root.join(UNACKED_DIR))
    }

    fn pairing(&self) -> Option<&Pairing> {
        self.store.pairing()
    }

    /// The link's configuration: only while paired with a broker login saved.
    pub(crate) fn link_config(&self) -> Option<LinkConfig> {
        let p = self.pairing()?;
        self.key.as_ref()?;
        Some(self.link.as_ref()?.config(&p.car))
    }

    /// The log uploader's target (`docs/sentry-usb-logs.md`): whose marks
    /// (the Pi key, Sentry Mate's key, the car) and the broker's host, port and
    /// pin. Only while paired with a broker address.
    pub(crate) fn pilogs_target(&self) -> Option<super::pilogs::Target> {
        let p = self.pairing()?;
        let key = self.key.as_ref()?;
        let cfg = self.link.as_ref()?.config(&p.car);
        Some(super::pilogs::Target {
            owner: super::pilogs::book::Owner { pi_kid: key.public().kid(), sm_kid: p.sm_kid(), car: p.car.clone() },
            server: super::pilogs::http::Server { broker: cfg.broker, pin: cfg.pin },
        })
    }

    /// An upload's envelope line, signed with the pairing's Pi key, while
    /// `owner` is still the pairing.
    pub(crate) fn pilogs_seal(&self, owner: &super::pilogs::book::Owner, payload: &[u8]) -> Option<Vec<u8>> {
        let p = self.pairing()?;
        let key = self.key.as_ref()?;
        (key.public().kid() == owner.pi_kid && p.sm_kid() == owner.sm_kid && p.car == owner.car)
            .then(|| sentryusb_carlink::files::seal(key, payload))
    }

    // ------------------------------------------------------------ log

    /// Append one entry and return its `t:"log"` message (while paired).
    fn append(&mut self, at_ms: u64, kind: LogKind) -> Result<Option<Out>, CoreError> {
        let (entry, line) = self.log.append(at_ms, kind)?;
        self.log_out(entry.n, line)
    }

    fn log_out(&self, n: u64, line: Vec<u8>) -> Result<Option<Out>, CoreError> {
        let (Some(p), Some(key)) = (self.pairing(), self.key.as_ref()) else { return Ok(None) };
        let b = LogBatch { car: p.car.clone(), first_n: n, entries: vec![line] };
        Ok(Some(Out::Log(envelope::seal(key, Topic::Log, &b.to_bytes()?)?)))
    }

    /// D.8 `log-sync` (answer Q29): at most 200 entries per request, from
    /// `from_n` (or the oldest kept entry) up to the `log_n` at the request.
    pub(crate) fn log_sync_range(&self, from_n: u64) -> (u64, u64) {
        // One line, not the whole log: no limit holds back how often this is asked.
        let oldest = self.log.oldest_n().ok().flatten().unwrap_or(1);
        let start = from_n.max(oldest);
        (start, start.saturating_add(LOG_SYNC_MAX - 1).min(self.log.head().n))
    }

    /// One `log-sync` batch from `from_n` up to `upto_n`, and the `n` to
    /// continue from. None when nothing is left.
    pub(crate) fn log_batch(&self, from_n: u64, upto_n: u64) -> Result<Option<(Out, u64)>, CoreError> {
        let (Some(p), Some(key)) = (self.pairing(), self.key.as_ref()) else { return Ok(None) };
        let Some(b) = self.log.batch_from(&p.car, from_n, upto_n)? else { return Ok(None) };
        let next = b.first_n + b.entries.len() as u64;
        Ok(Some((Out::Log(envelope::seal(key, Topic::Log, &b.to_bytes()?)?), next)))
    }

    /// The `dropped` summary (SPEC-Q50): at most one per call (every 60 s),
    /// only when something was dropped. Envelope bytes are never logged.
    pub(crate) fn flush_drops(&mut self, now_ms: u64) -> Result<Option<Out>, CoreError> {
        if self.drops.count == 0 {
            return Ok(None);
        }
        let reasons: Vec<(String, u64)> = self.drops.reasons.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        let summary = reasons.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ");
        tracing::warn!("Sentry Mate control: dropped {} envelope(s) since {} ({summary})", self.drops.count, self.drops.from_ms);
        let kind = LogKind::Dropped { count: self.drops.count, from_ms: self.drops.from_ms, to_ms: now_ms, reasons };
        let out = self.append(now_ms, kind)?;
        self.drops.count = 0;
        self.drops.reasons.clear();
        Ok(out)
    }

    // ------------------------------------------------------------ requests

    /// One PUBLISH on `sentrymate-cmd/<car>/req`. `Err` means nothing may be
    /// published or acknowledged for it: either the receipt could not be saved
    /// (SPEC-Q47), or a later write failed and the error is fatal, so the next
    /// start gives the id its restart answer (SPEC-Q62).
    pub(crate) fn handle_req(&mut self, bytes: &[u8], env: &dyn Env) -> Result<Vec<Out>, CoreError> {
        let receipt = env.now_ms();
        self.last_req_ms = Some(receipt);
        // SPEC-Q53: the kernel's NTP state, read for this envelope.
        let clock = Clock { now_ms: receipt, synced: env.clock_synced() };
        let facts = self.facts;
        let supported = move |r: &Row| supported_this_build(r, &facts);
        // I.1, answer Q43: every verb but the switch-exempt system verbs is
        // `control_off` while the BLE key's VIN is not the paired car's.
        let vin_mismatch = self.vin_mismatch(env);
        // P4.6: without a zone the Pi can name, the `schedules` group is off.
        let tz_unknown = self.sched_info.lock().unwrap_or_else(|e| e.into_inner()).tz_unknown;
        let groups_off: &[Group] = if tz_unknown { &[Group::Schedules] } else { &[] };
        let local = Local {
            busy: self.running.is_some(),
            sched_queue_full: self.sched_queue.len() >= SCHED_QUEUE_MAX,
            control_on: !vin_mismatch,
            supported: &supported,
            groups_off,
        };
        let mut out = Vec::new();
        // SPEC-Q62: once the receipt is saved, a final is owed. Any failure from
        // there on stops the service, so the next start owes the D.3 restart
        // answer (an id left `received` in this process would get nothing).
        let seq_before = self.pairing().map(|p| self.store.last_seq(&p.sm_kid()));
        let received = |core: &Core| core.pairing().map(|p| core.store.last_seq(&p.sm_kid())) != seq_before;
        let outcome = match check::check(bytes, &mut self.store, clock, &local) {
            Ok(o) => o,
            Err(e) if received(self) => return Err(CoreError::fatal(format!("could not save a command record: {e}"))),
            Err(e) => return Err(e.into()),
        };
        // docs/sentry-usb-logs.md section 3: a correctly signed `req` lets a
        // log upload refused `401` try again at once (a flag, nothing published).
        if !matches!(outcome, Outcome::Drop(check::DropReason::NotPaired | check::DropReason::Envelope(_))) {
            super::pilogs::signed_req();
        }
        let answered = match outcome {
            Outcome::Drop(r) => {
                self.drops.count(r.as_str(), receipt);
                Ok(())
            }
            Outcome::Cached { envelope, .. } => {
                out.push(Out::Res(envelope));
                Ok(())
            }
            o => self.answer(o, receipt, vin_mismatch, env, &mut out),
        };
        answered.map_err(|e| CoreError::fatal(format!("could not finish a command: {}", e.msg)))?;
        Ok(out)
    }

    /// The signed answer to an envelope whose receipt is saved.
    fn answer(
        &mut self,
        outcome: Outcome,
        receipt: u64,
        vin_mismatch: bool,
        env: &dyn Env,
        out: &mut Vec<Out>,
    ) -> Result<(), CoreError> {
        match outcome {
            Outcome::Drop(_) | Outcome::Cached { .. } => {}
            Outcome::RestartAnswer { head } => {
                self.finish(&head, ResStatus::Failed, "internal", Some(RESTART_MSG), receipt, env, out)?;
            }
            Outcome::Refuse { head, status, code, locked_slot } => {
                if let Some(slot) = locked_slot {
                    let kind = LogKind::CarCode { what: CarCodeWhat::Locked, slot: Some(slot) };
                    out.extend(self.append(env.now_ms(), kind)?);
                }
                let msg = (code == "control_off" && vin_mismatch && self.store.settings().master_on)
                    .then(|| if env.vin().is_none() { NO_BLE_KEY_MSG } else { VIN_MISMATCH_MSG });
                self.finish(&head, status, &code, msg, receipt, env, out)?;
            }
            Outcome::Accept(a) => {
                let req = a.req;
                let (Some(p), Some(key)) = (self.pairing(), self.key.as_ref()) else {
                    return Err(CoreError::fatal("accepted a command while unpaired"));
                };
                let accepted = Res {
                    car: p.car.clone(),
                    id: req.id,
                    seq: req.seq,
                    status: ResStatus::Accepted,
                    code: "ok".into(),
                    msg: None,
                    at_ms: env.now_ms(),
                    fin: None,
                    sched: None,
                };
                let sealed = envelope::seal(key, Topic::Res, &accepted.to_bytes()?)?;
                self.store.put_accepted(&req.id, &sealed)?;
                let sent = SentMark::new();
                // I.2: re-published at every new connection until its PUBACK.
                self.mark_unacked(&req.id);
                out.push(Out::Accepted { id: req.id, bytes: sealed, dup: false, sent: Arc::clone(&sent) });
                let head = Head {
                    id: req.id,
                    seq: req.seq,
                    verb: Some(req.verb.clone()),
                    actor: encoding::is_actor(&req.actor).then(|| req.actor.clone()),
                    cc_slot: req.cc.as_ref().map(|c| c.slot.clone()),
                };
                if a.resolved.row.s_verb() && a.resolved.pi_only {
                    // E.2, S.3 step 1: Pi-only edits go to the schedule-store
                    // queue (any gear, no BLE); its applier gives the final.
                    self.sched_queue.push_back(Job {
                        head,
                        resolved: a.resolved,
                        args: req.args.clone(),
                        receipt_ms: receipt,
                        deadline_ms: req.exec_deadline_ms,
                        accepted_mono: env.mono_ms(),
                        accepted_sent: sent,
                        cancel: Cancel::new(),
                    });
                    out.push(Out::SchedQueued);
                    return Ok(());
                }
                if a.resolved.touches_car() {
                    // I.5: one car verb at a time; its final comes from the executor.
                    let cancel = Cancel::new();
                    self.running =
                        Some(Running { id: req.id, verb: req.verb.clone(), cancel: Arc::clone(&cancel), sent: Arc::clone(&sent) });
                    out.push(Out::Run(Box::new(Job {
                        head,
                        resolved: a.resolved,
                        args: req.args.clone(),
                        receipt_ms: receipt,
                        deadline_ms: req.exec_deadline_ms,
                        accepted_mono: env.mono_ms(),
                        accepted_sent: sent,
                        cancel,
                    })));
                    return Ok(());
                }
                let mut after = Vec::new();
                let mut push_now = false;
                let (status, code) = match a.resolved.row.verb {
                    "ping" => {
                        self.last_ping_ms = Some(receipt);
                        (ResStatus::Done, "ok")
                    }
                    "cancel" => {
                        self.cancel(&req.args, env, out)?;
                        (ResStatus::Done, "ok")
                    }
                    "log-sync" => {
                        let from_n = req.args.get_opt("from_n").and_then(Value::as_u64).unwrap_or(1);
                        after.push(from_n);
                        (ResStatus::Done, "ok")
                    }
                    // v1.3.6 (docs/sentry-usb-logs.md section 6): the final at once,
                    // when it is taken; the logs then go over HTTPS.
                    "log-push-now" => {
                        push_now = true;
                        (ResStatus::Done, "ok")
                    }
                    "rotate-key" => self.rotate_key(&req.args, req.id, env, out)?,
                    _ => (ResStatus::Failed, "internal"),
                };
                self.finish(&head, status, code, None, receipt, env, out)?;
                if push_now {
                    out.push(Out::LogPushNow);
                }
                for from_n in after {
                    let (from_n, upto_n) = self.log_sync_range(from_n);
                    out.push(Out::LogSync { from_n, upto_n });
                }
            }
        }
        Ok(())
    }

    /// B.3 `rotate-key` (SPEC-Q52): the same key → `already`; otherwise pin
    /// the new key and log `rotate`.
    fn rotate_key(
        &mut self,
        args: &sentryusb_carlink::json::Obj,
        id: encoding::Ulid,
        env: &dyn Env,
        out: &mut Vec<Out>,
    ) -> Result<(ResStatus, &'static str), CoreError> {
        let text = args.get_opt("new_pub").and_then(Value::as_str).unwrap_or_default();
        let Ok(new) = PublicKey::parse_text(text, KeyRole::SentryMate) else { return Ok((ResStatus::Failed, "internal")) };
        let Some(old) = self.pairing().map(|p| p.sm_pub) else { return Ok((ResStatus::Failed, "internal")) };
        if old == new {
            return Ok((ResStatus::Done, "already"));
        }
        self.store.rotate_sm_key(new)?;
        let kind = LogKind::Rotate { old_kid: old.kid(), new_kid: new.kid(), id };
        out.extend(self.append(env.now_ms(), kind)?);
        Ok((ResStatus::Done, "ok"))
    }

    /// `cancel {ids}|{all}`: stop what it names (the running car verb; never a
    /// relock watch, I.6) and log `kill {cancel}` when something was stopped.
    fn cancel(&mut self, args: &sentryusb_carlink::json::Obj, env: &dyn Env, out: &mut Vec<Out>) -> Result<(), CoreError> {
        let all = args.get_opt("all").and_then(Value::as_bool) == Some(true);
        let named: Vec<encoding::Ulid> = args
            .get_opt("ids")
            .and_then(Value::as_arr)
            .unwrap_or_default()
            .iter()
            .filter_map(|v| v.as_str().and_then(|s| encoding::Ulid::parse(s).ok()))
            .collect();
        let stopped: Vec<encoding::Ulid> = self.stoppable().into_iter().filter(|id| all || named.contains(id)).collect();
        let scope = if all { StopScope::All } else { StopScope::Ids(stopped.clone()) };
        self.stop_flags(&scope);
        // S.3: a cancel naming an SM test run (or `all`) ends it, also when
        // nothing else is there to stop (a test saved by an older version has
        // no id to name), and before the log entry, whose write may fail.
        if let Some(w) = self.warm.as_ref() {
            w.end_sm_tests(if all { None } else { Some(&named) });
        }
        if stopped.is_empty() {
            return Ok(());
        }
        out.extend(self.append(env.now_ms(), kill(KillWhat::Cancel, stopped))?);
        out.push(Out::Stop(scope.clone()));
        self.drop_queued(&scope, env, out)?;
        Ok(())
    }

    /// Queued Pi-only edits in `scope` end `cancelled`/`cancelled` with
    /// nothing written (`cancel`, master off). One being applied finishes
    /// with its own final.
    fn drop_queued(&mut self, scope: &StopScope, env: &dyn Env, out: &mut Vec<Out>) -> Result<(), CoreError> {
        let (drop, keep): (Vec<Job>, Vec<Job>) = std::mem::take(&mut self.sched_queue).into_iter().partition(|j| match scope {
            StopScope::All => true,
            StopScope::Ids(ids) => ids.contains(&j.head.id),
        });
        self.sched_queue = keep.into();
        for j in drop {
            self.finish(&j.head, ResStatus::Cancelled, "cancelled", None, j.receipt_ms, env, out)?;
        }
        Ok(())
    }

    /// The warm-up the core ends SM test runs on (set by the service).
    pub(crate) fn set_warm(&mut self, w: Arc<dyn super::warmup::WarmupCtl>) {
        self.warm = Some(w);
    }

    /// The next queued Pi-only edit, now being applied.
    pub(crate) fn sched_next(&mut self) -> Option<Job> {
        if self.sched_applying.is_some() {
            return None;
        }
        let j = self.sched_queue.pop_front()?;
        self.sched_applying = Some(j.head.id);
        Some(j)
    }

    /// The schedule-store queue now (queued, and the one being applied).
    #[cfg(test)]
    pub(crate) fn sched_queue_len(&self) -> usize {
        self.sched_queue.len() + usize::from(self.sched_applying.is_some())
    }

    /// The final of a Pi-only edit (S.3 step 1, after its `sched` entry and
    /// publish), or of a car-item S verb from the executor: D.6 `sched`
    /// included. Nothing is published once the Pi is unpaired.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_sched(
        &mut self,
        job: &Job,
        status: ResStatus,
        code: &str,
        msg: Option<&str>,
        sched: Option<sentryusb_carlink::payload::ResSched>,
        env: &dyn Env,
    ) -> Result<Vec<Out>, CoreError> {
        if self.sched_applying == Some(job.head.id) {
            self.sched_applying = None;
        }
        if self.pairing().is_none() || self.key.is_none() {
            return Ok(Vec::new());
        }
        let extra = FinExtra { sched, ..FinExtra::default() };
        let mut out = Vec::new();
        self.finish_with(&job.head, status, code, msg, job.receipt_ms, extra, env, &mut out)?;
        Ok(out)
    }

    /// Master off and unpair (I.6, G.5): every relock watch ends with no
    /// send; each gets a `relock` `failed` entry with `dropped` (the last
    /// lock try's code, or `internal` when no lock was written).
    fn drop_watches(&mut self, why: RelockDropped, env: &dyn Env) -> Result<Vec<Out>, CoreError> {
        let watches = std::mem::take(&mut self.watches);
        let mut out = Vec::new();
        for w in &watches {
            w.stop.set();
        }
        for w in watches {
            let (attempts, code) = w.progress.get();
            let kind = LogKind::Relock {
                id: w.id,
                why: w.why,
                status: ResStatus::Failed,
                code: code.unwrap_or("internal").to_string(),
                attempts,
                dropped: Some(why),
            };
            out.extend(self.append(env.now_ms(), kind)?);
        }
        Ok(out)
    }

    /// A relock record found at start that will not resume (I.6, answer Q98):
    /// `relock` `failed`/`internal` with `dropped:"restart"`.
    pub(crate) fn relock_dropped_at_restart(
        &mut self,
        id: encoding::Ulid,
        why: RelockWhy,
        env: &dyn Env,
    ) -> Result<Vec<Out>, CoreError> {
        let kind = LogKind::Relock {
            id,
            why,
            status: ResStatus::Failed,
            code: "internal".into(),
            attempts: 0,
            dropped: Some(RelockDropped::Restart),
        };
        Ok(self.append(env.now_ms(), kind)?.into_iter().collect())
    }

    /// The BLE key's VIN is not the paired car's (answer Q43). No VIN counts
    /// as a mismatch (fail closed).
    pub(crate) fn vin_mismatch(&self, env: &dyn Env) -> bool {
        let Some(p) = self.pairing() else { return false };
        env.vin().and_then(|v| keys::vin_h(&v).ok()).as_deref() != Some(p.vin_h.as_str())
    }

    /// Set the cancel flag of the running command in `scope`, under the
    /// core's lock (G.5). Watches are not touched (I.6).
    pub(crate) fn stop_flags(&self, scope: &StopScope) {
        let named = |id: &encoding::Ulid| match scope {
            StopScope::All => true,
            StopScope::Ids(ids) => ids.contains(id),
        };
        if let Some(r) = self.running.as_ref().filter(|r| named(&r.id)) {
            r.cancel.set();
        }
    }

    /// What a kill ends: the running command, the queued Pi-only edits and
    /// an SM test run (piece 4). Never a watch (D.8).
    fn stoppable(&self) -> Vec<encoding::Ulid> {
        let mut v: Vec<encoding::Ulid> = self.running.iter().map(|r| r.id).collect();
        v.extend(self.sched_queue.iter().map(|j| j.head.id));
        if let Some(id) = self.warm.as_ref().and_then(|w| w.sm_test_id())
            && !v.contains(&id)
        {
            v.push(id);
        }
        v
    }

    /// The executor's result for `job` (P3.6): piece 2's final sequence with
    /// the D.6 fields. Nothing is published once the Pi is unpaired.
    pub(crate) fn finish_car(&mut self, job: &Job, r: &CarResult, env: &dyn Env) -> Result<Vec<Out>, CoreError> {
        if self.running.as_ref().is_some_and(|x| x.id == job.head.id) {
            self.running = None;
        }
        if self.pairing().is_none() || self.key.is_none() {
            return Ok(Vec::new());
        }
        let keys = job.resolved.row.state_keys;
        let extra = FinExtra {
            woke: r.woke,
            attempts: r.attempts,
            before: super::exec::only_keys(&r.before, keys),
            after: super::exec::only_keys(&r.after, keys),
            sched: r.sched.clone(),
        };
        let mut out = Vec::new();
        self.finish_with(&job.head, r.status, &r.code, r.msg.as_deref(), job.receipt_ms, extra, env, &mut out)?;
        Ok(out)
    }

    /// A relock or remote-start watch is about to start (for `cancel` and the
    /// `kill` entries). False, and nothing registered, while the master switch
    /// is off or the Pi is unpaired: a watch's lock is a BLE send, and G.5
    /// stops every action then.
    pub(crate) fn watch_started(&mut self, w: WatchSlot) -> bool {
        if !self.store.settings().master_on || self.pairing().is_none() || self.key.is_none() {
            return false;
        }
        self.watches.retain(|x| x.id != w.id);
        self.watches.push(w);
        true
    }
    /// The watch ended by itself; false when the core no longer had it (a
    /// master off or unpair dropped it and wrote its entry already).
    pub(crate) fn watch_ended(&mut self, id: encoding::Ulid, stop: &Arc<Cancel>) -> bool {
        let before = self.watches.len();
        self.watches.retain(|w| !(w.id == id && Arc::ptr_eq(&w.stop, stop)));
        self.watches.len() != before
    }

    /// I.6: one `relock` entry for a lock a watch sent.
    pub(crate) fn relock_log(
        &mut self,
        id: encoding::Ulid,
        why: RelockWhy,
        status: ResStatus,
        code: &str,
        attempts: u64,
        env: &dyn Env,
    ) -> Result<Vec<Out>, CoreError> {
        let kind = LogKind::Relock { id, why, status, code: code.to_string(), attempts, dropped: None };
        Ok(self.append(env.now_ms(), kind)?.into_iter().collect())
    }

    /// The status cache the executor and the watches fill.
    pub(crate) fn cache(&self) -> Arc<Mutex<CarCache>> {
        Arc::clone(&self.cache)
    }

    /// The telemetry daemon's readings into the status cache, when they are of
    /// the paired car and the BLE key is too (`vin`: that key's VIN). Another
    /// car's VIN empties the cache; no VIN at all keeps it, and the status
    /// carries no `state` meanwhile.
    pub(crate) fn take_readings(&mut self, r: Option<&Readings>, vin: Option<&str>, mono: u64) {
        let Some(paired) = self.pairing().map(|p| p.vin_h.as_str()) else { return };
        let Some(ble) = vin.and_then(|v| keys::vin_h(v).ok()) else { return };
        if ble != paired {
            self.cache = Arc::default();
        } else if let Some(r) = r.filter(|r| r.vin_h == paired) {
            lock_cache(&self.cache).merge(r, mono);
        }
    }

    pub(crate) fn master_on(&self) -> bool {
        self.store.settings().master_on
    }

    pub(crate) fn relock_s(&self) -> u32 {
        self.store.settings().relock_s
    }

    /// The final sequence (piece 1): reserve `n` → sign the final with
    /// `log_n` → cache it with its `cmd` entry → append → publish both.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &mut self,
        head: &Head,
        status: ResStatus,
        code: &str,
        msg: Option<&str>,
        receipt_ms: u64,
        env: &dyn Env,
        out: &mut Vec<Out>,
    ) -> Result<(), CoreError> {
        self.finish_with(head, status, code, msg, receipt_ms, FinExtra::default(), env, out)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_with(
        &mut self,
        head: &Head,
        status: ResStatus,
        code: &str,
        msg: Option<&str>,
        receipt_ms: u64,
        extra: FinExtra,
        env: &dyn Env,
        out: &mut Vec<Out>,
    ) -> Result<(), CoreError> {
        let (Some(p), Some(key)) = (self.pairing(), self.key.as_ref()) else {
            return Err(CoreError::fatal("a command final while unpaired"));
        };
        let now = env.now_ms();
        let n = self.log.next_n();
        let res = Res {
            car: p.car.clone(),
            id: head.id,
            seq: head.seq,
            status,
            code: code.to_string(),
            msg: msg.map(str::to_string),
            at_ms: now,
            fin: Some(FinalInfo {
                took_ms: now.saturating_sub(receipt_ms),
                woke: extra.woke,
                attempts: extra.attempts,
                before: extra.before,
                after: extra.after,
                log_n: n,
            }),
            sched: extra.sched,
        };
        let sealed = envelope::seal(key, Topic::Res, &res.to_bytes()?)?;
        let kind = LogKind::Cmd {
            id: head.id,
            verb: head.verb.clone(),
            actor: head.actor.clone(),
            seq: head.seq,
            status,
            code: code.to_string(),
            cc_slot: head.cc_slot.clone(),
        };
        self.store.put_final(&head.id, &sealed, &PendingCmd { log_n: n, at_ms: now, kind: kind.clone() })?;
        let (entry, line) = self.log.append(now, kind).map_err(|e| match e {
            // The final is cached; the next start appends its entry (repair).
            LogError::Io(e) => CoreError::fatal(format!("could not write the log: {e}")),
            e => CoreError::fatal(e.to_string()),
        })?;
        if entry.n != n {
            return Err(CoreError::fatal(format!("log entry {} written for final {n}", entry.n)));
        }
        self.mark_unacked(&head.id);
        out.push(Out::Final { id: head.id, bytes: sealed, dup: false });
        out.extend(self.log_out(entry.n, line)?);
        Ok(())
    }

    // ------------------------------------------------------------ connection

    /// A new connection: a fresh `conn`, `prev_conn` from `conn.json`, and a
    /// will signed for this `conn`.
    pub(crate) fn begin_connection(&mut self) -> Result<ConnectPlan, CoreError> {
        let (Some(p), Some(key)) = (self.pairing(), self.key.as_ref()) else { return Err(CoreError::other("not paired")) };
        let mut raw = [0u8; 12];
        getrandom::fill(&mut raw).map_err(|_| CoreError::other("random source failed"))?;
        let conn = b64url_encode(&raw);
        let will = envelope::seal(key, Topic::Will, &Will { car: p.car.clone(), conn: conn.clone() }.to_bytes()?)?;
        let prev_conn = match read_regular(&self.root.join(CONN_FILE))? {
            None => None,
            Some(b) => serde_json::from_slice::<ConnFile>(&b)
                .ok()
                .filter(|c| c.v == 1 && sentryusb_carlink::payload::is_conn(&c.last_conn))
                .map(|c| c.last_conn),
        };
        self.epoch += 1;
        self.conn =
            Some(ConnInfo { epoch: self.epoch, conn, prev_conn, n: 0, up: false, acked: false, last_fp: None, last_status_ms: None });
        Ok(ConnectPlan { epoch: self.epoch, will })
    }

    /// The broker granted the subscription on connection `epoch`: sign its
    /// first status.
    pub(crate) fn subscribed(&mut self, epoch: u64, env: &dyn Env) -> Result<Option<Vec<u8>>, CoreError> {
        let Some(c) = self.conn.as_mut().filter(|c| c.epoch == epoch) else { return Ok(None) };
        c.up = true;
        Ok(self.status(env)?.map(|o| match o {
            Out::Status { bytes, .. } => bytes,
            _ => Vec::new(),
        }))
    }

    /// The broker acknowledged the first status of connection `epoch`: its
    /// `conn` becomes the next connection's `prev_conn`.
    // SPEC-Q57: only a `conn` whose signed status reached the broker, so a
    // connection that died before SM could learn its `conn` never becomes a
    // `prev_conn` SM has not seen (C.2).
    pub(crate) fn first_status_acked(&mut self, epoch: u64) -> Result<(), CoreError> {
        let Some(c) = self.conn.as_mut().filter(|c| c.epoch == epoch && !c.acked) else { return Ok(()) };
        let j = serde_json::to_vec(&ConnFile { v: 1, last_conn: c.conn.clone() }).map_err(|e| CoreError::other(e.to_string()))?;
        fsutil::write_atomic(&self.root, CONN_FILE, &j, 0o600)?;
        c.acked = true;
        Ok(())
    }

    /// A status of connection `epoch` waited too long in the outbox: the next
    /// status check signs a fresh one at once.
    pub(crate) fn status_stale(&mut self, epoch: u64) {
        if let Some(c) = self.conn.as_mut().filter(|c| c.epoch == epoch) {
            c.last_status_ms = None;
        }
    }

    /// The connection `epoch` ended.
    pub(crate) fn link_down(&mut self, epoch: u64) {
        if self.conn.as_ref().is_some_and(|c| c.epoch == epoch) {
            self.conn = None;
        }
    }

    pub(crate) fn current_epoch(&self) -> Option<u64> {
        self.conn.as_ref().filter(|c| c.up).map(|c| c.epoch)
    }

    // ------------------------------------------------------------ status

    fn status_payload(&self, env: &dyn Env, now: u64, n: u64) -> Option<Status> {
        let p = self.pairing()?;
        let key = self.key.as_ref()?;
        let c = self.conn.as_ref()?;
        let car = env.car(now);
        let mono = env.mono_ms();
        let cache = lock_cache(&self.cache).clone();
        let (session_vcsec, session_infotainment) = cache.session(mono);
        let settings = self.store.settings();
        let sm_kid = p.sm_kid();
        let info = self.sched_info.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // P4.6: sharing needs the `schedules` group and a zone the Pi can name;
        // without a zone the group counts as off (`allow` omits it).
        let sharing = self.sharing_on() && !info.tz_unknown;
        let vin = env.vin();
        let vin_ok = vin.as_deref().and_then(|v| keys::vin_h(v).ok()).as_deref() == Some(p.vin_h.as_str());
        let mut vehicle = cache.vehicle(car.vehicle, mono);
        if vin_ok {
            vehicle.state = cache.state(&CarFacts::from_vin(vin.as_deref()), mono);
        }
        Some(Status {
            car: p.car.clone(),
            vin_h: p.vin_h.clone(),
            pi_kid: key.public().kid(),
            sm_kid: sm_kid.clone(),
            conn: c.conn.clone(),
            prev_conn: c.prev_conn.clone(),
            n,
            pi_ms: now,
            clock_synced: env.clock_synced(),
            // I.1, answer Q43: off while the BLE key's VIN is not the paired car's.
            control_on: settings.master_on && vin_ok,
            // SPEC-Q48: only the switched-on groups, in I.7 order.
            allow: Group::SWITCHABLE
                .iter()
                .filter(|g| settings.groups.contains(g) && !(**g == Group::Schedules && info.tz_unknown))
                .map(|g| g.as_str().to_string())
                .collect(),
            ble: car.ble,
            rssi: car.rssi,
            // SPEC-Q49: from the last lease's hello and the newest readings.
            session_vcsec,
            session_infotainment,
            vehicle,
            busy: self.running.as_ref().map(|r| sentryusb_carlink::payload::Busy { id: r.id, verb: r.verb.clone() }),
            last_seq: self.store.last_seq(&sm_kid),
            access_used_hour: self.store.caps().used(Bucket::Opening, now) as u64,
            car_code_slots: self.store.carcodes().slots().len() as u64,
            car_code_required: self.store.carcodes().required,
            verbs: supported_verbs(&self.facts),
            // D.7: both only while sharing.
            warmup: info.warmup.filter(|_| sharing),
            sched_ver: info.sched_ver.filter(|_| sharing),
            version: env.version(),
            log_n: self.log.head().n,
            relock_s: Some(u64::from(settings.relock_s)),
            ble_why: car.ble_why.filter(|_| car.ble == BleState::Error),
            // The switch is on; only the zone keeps `schedules` out of `allow`.
            sched_off: (info.tz_unknown && settings.groups.contains(&Group::Schedules)).then_some(SchedOff::TzUnknown),
            limits: Some((&settings.limits).into()),
        })
    }

    /// What a status would say, without `n`, `pi_ms` and the readings' ages
    /// (change detection).
    pub(crate) fn status_fingerprint(&self, env: &dyn Env) -> Option<Vec<u8>> {
        let mut s = self.status_payload(env, env.now_ms(), 1)?;
        s.pi_ms = 0;
        s.vehicle.gear_age_ms = None;
        // S.5: the warm-up's temperatures and ages alone never make a status.
        if let Some(w) = s.warmup.as_mut() {
            w.pack_min_dc = None;
            w.pack_max_dc = None;
            w.age_ms = None;
            w.since_ms = 0;
        }
        if let Some(b) = s.vehicle.bcs.as_mut() {
            b.age_ms = 0;
        }
        for i in s.vehicle.state.iter_mut() {
            i.age_ms = 0;
        }
        s.to_bytes().ok()
    }

    /// Sign the next status of the current connection (None while not
    /// subscribed or not paired).
    pub(crate) fn status(&mut self, env: &dyn Env) -> Result<Option<Out>, CoreError> {
        let now = env.now_ms();
        let fp = self.status_fingerprint(env);
        let Some(c) = self.conn.as_ref().filter(|c| c.up) else { return Ok(None) };
        let (epoch, n) = (c.epoch, c.n + 1);
        let Some(mut s) = self.status_payload(env, now, n) else { return Ok(None) };
        let Some(key) = self.key.as_ref() else { return Ok(None) };
        let (bytes, cut) = seal_status(key, &mut s)?;
        if cut && !std::mem::replace(&mut self.state_left_out, true) {
            tracing::warn!("Sentry Mate control: a status was too large with the car's state; it goes out without it");
        }
        if let Some(c) = self.conn.as_mut() {
            c.n = n;
            c.last_fp = fp;
            c.last_status_ms = Some(now);
        }
        Ok(Some(Out::Status { epoch, bytes }))
    }

    /// A status when one is due (C.1): the content changed and the last one is
    /// at least 2 s old, or the last one is 30 s old.
    pub(crate) fn status_if_due(&mut self, env: &dyn Env) -> Result<Option<Out>, CoreError> {
        let now = env.now_ms();
        let Some(c) = self.conn.as_ref().filter(|c| c.up) else { return Ok(None) };
        let age = c.last_status_ms.map(|t| now.checked_sub(t).unwrap_or(u64::MAX));
        let due = match age {
            None => true,
            Some(a) if a >= STATUS_EVERY_MS => true,
            Some(a) if a >= STATUS_MIN_GAP_MS => self.status_fingerprint(env) != c.last_fp,
            Some(_) => false,
        };
        if due { self.status(env) } else { Ok(None) }
    }

    // ------------------------------------------------------------ the page

    pub(crate) fn view(&self, env: &dyn Env) -> View {
        let now = env.now_ms();
        let settings = self.store.settings();
        let vin_h_now = env.vin().and_then(|v| keys::vin_h(&v).ok());
        let paired = self.pairing().map(|p| {
            let pk = self.key.as_ref().map(|k| k.public());
            PairedView {
                car: p.car.clone(),
                vin_h: p.vin_h.clone(),
                sm_kid: p.sm_kid(),
                sm_fingerprint: p.sm_pub.fingerprint(),
                pi_key: pk.map(|k| k.to_text(KeyRole::Pi)).unwrap_or_default(),
                pi_kid: pk.map(|k| k.kid()).unwrap_or_default(),
                pi_fingerprint: pk.map(|k| k.fingerprint()).unwrap_or_default(),
                // The same rule as the gate (`vin_mismatch`): no VIN is no match.
                vin_matches: vin_h_now.as_ref().is_some_and(|v| *v == p.vin_h),
                ble_key: vin_h_now.is_some(),
            }
        });
        let link = self.pairing().and(self.link.as_ref()).map(|l| LinkView {
            broker_url: l.broker.to_url(),
            user: l.user.clone(),
            spki_pin: l.pin.map(|p| hex_lower(&p)),
        });
        let cc = self.store.carcodes();
        View {
            state: "ok",
            error: None,
            paired,
            link,
            connection: ConnectionView {
                last_status_ms: self.conn.as_ref().and_then(|c| c.last_status_ms),
                last_req_ms: self.last_req_ms,
                last_ping_ms: self.last_ping_ms,
                ..ConnectionView::default()
            },
            clock_synced: env.clock_synced(),
            control_on: settings.master_on,
            groups: Group::SWITCHABLE.iter().map(|g| GroupView { name: g.as_str(), on: settings.groups.contains(g) }).collect(),
            limits: LimitsView::of(&settings.limits),
            car_codes: CarCodesView {
                required: cc.required,
                slots: cc
                    .slots()
                    .iter()
                    .map(|s| SlotView {
                        id: s.id.clone(),
                        label: s.label.clone(),
                        locked_until_ms: self.store.slot_use(&s.id).locked_until.filter(|t| *t > now),
                    })
                    .collect(),
                max: MAX_SLOTS,
            },
            verbs: supported_verbs(&self.facts),
            drops: DropsView {
                count: self.drops.total,
                reasons: self.drops.total_reasons.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            },
            log: LogHeadView { head_n: self.log.head().n },
            vin_configured: vin_h_now.is_some(),
            relock_s: settings.relock_s,
            sentry_hold: super::sidefx::hold_state(&self.root).map(|since_ms| SentryHoldView { since_ms }),
            busy: self.running.as_ref().map(|r| BusyView { id: r.id.as_str().to_string(), verb: r.verb.clone() }),
            relock_watches: self.watches.len() as u32,
            settings_rev: Some(self.settings_rev()),
            settings_rev_was: None,
        }
    }

    pub(crate) fn preview_sm_key(&self, sm_key: &str, env: &dyn Env) -> Result<KeyPreview, UiError> {
        let k = PublicKey::parse_pasted(sm_key, KeyRole::SentryMate).map_err(key_text_error)?;
        Ok(KeyPreview {
            fingerprint: k.fingerprint(),
            kid: k.kid(),
            vin_h: env.vin().and_then(|v| keys::vin_h(&v).ok()),
        })
    }

    /// B.2 step 2 in one call (tests; the service checks, turns the link
    /// off, then commits). Returns the `pair` entry and the link configuration.
    #[cfg(test)]
    pub(crate) fn pair(&mut self, req: &PairRequest, env: &dyn Env) -> Result<(Vec<Out>, LinkConfig), UiError> {
        let plan = self.pair_check(req, env)?;
        self.pair_commit(plan, env)
    }

    /// B.2 step 2's checks, with nothing changed.
    pub(crate) fn pair_check(&self, req: &PairRequest, env: &dyn Env) -> Result<PairPlan, UiError> {
        let link = check_link_fields(&req.broker_url, &req.user, &req.pass, req.spki_pin.as_deref())?;
        // SPEC-Q44: the slug is typed (the page pre-fills it from the login name).
        let car = req.car.trim();
        if !encoding::is_car_slug(car) {
            return Err(UiError::bad("The car must be the slug Sentry Mate shows, such as c1"));
        }
        // B.1a, answer Q44: a login name in the normative format names the car.
        if encoding::login_car(req.user.trim()).is_some_and(|c| c != car) {
            return Err(UiError::bad("The car does not match the user name"));
        }
        let sm = PublicKey::parse_pasted(&req.sm_key, KeyRole::SentryMate).map_err(key_text_error)?;
        if !req.confirm {
            return Err(UiError::bad("Tick the box once the fingerprint matches the one Sentry Mate shows"));
        }
        if req.fingerprint.trim() != sm.fingerprint() {
            return Err(UiError::bad("The key changed after its fingerprint was shown. Compare the fingerprint again"));
        }
        if let Some(cur) = self.pairing() {
            let ok = req.replace_confirm && req.replace_fingerprint.as_deref().map(str::trim) == Some(cur.sm_pub.fingerprint().as_str());
            if !ok {
                return Err(UiError::conflict("This Pi is already paired. Tick Replace the Sentry Mate this Pi trusts"));
            }
        }
        // SPEC-Q43: the VIN the Pi's car key is paired with.
        let vin = env
            .vin()
            .ok_or_else(|| UiError::conflict("Set up Bluetooth with the car first (the Pi needs the car's VIN)"))?;
        let vin_h = keys::vin_h(&vin).map_err(|_| UiError::conflict("The car's VIN in the Bluetooth setup is not valid"))?;
        Ok(PairPlan { link, car: car.to_string(), sm, vin_h })
    }

    /// B.2 step 2's writes, for a plan [`Core::pair_check`] passed. A repeat
    /// pairing is unpair then pair (I.1, answer Q42): the whole unpair wipe
    /// first, car-code slots included.
    pub(crate) fn pair_commit(&mut self, plan: PairPlan, env: &dyn Env) -> Result<(Vec<Out>, LinkConfig), UiError> {
        self.settings_moved();
        let mut pre = Vec::new();
        if self.pairing().is_some() {
            pre = self.unpair_wipe(env)?;
            self.key = None;
        }
        let PairPlan { link, car, sm, vin_h } = plan;
        // SPEC-Q55: an existing Pi key is kept; New Pi key replaces it.
        let key = PiKey::load_or_create(&self.root.join(PI_KEY)).map_err(|e| UiError::internal(format!("Pi key: {e}")))?;
        // The new login is written aside and takes the place of link.json only
        // once the pairing is committed, so a failure never pairs one SM's key
        // with another broker login. Any failure after the store changed
        // leaves no link at all (fail closed).
        self.conn = None;
        let new_link = self.root.join(LINK_FILE_NEW);
        link.save_as(&self.root, LINK_FILE_NEW)?;
        let before = self.pairing().cloned();
        let committed = self
            .forget_unacked()
            .and_then(|_| remove_if_present(&self.root.join(CONN_FILE)).map_err(CoreError::from))
            .and_then(|_| {
                self.store.set_pairing(Some(Pairing { car, vin_h, sm_pub: sm })).map_err(CoreError::from)
            })
            .and_then(|_| std::fs::rename(&new_link, self.root.join(LINK_FILE)).map_err(CoreError::from))
            .and_then(|_| fsutil::fsync_dir(&self.root).map_err(CoreError::from));
        if let Err(e) = committed {
            let _ = remove_if_present(&new_link);
            if self.pairing() != before.as_ref() {
                self.link = None;
                let _ = remove_if_present(&self.root.join(LINK_FILE));
            }
            return Err(e.into());
        }
        let pi_kid = key.public().kid();
        self.key = Some(key);
        self.link = Some(link);
        self.facts = CarFacts::from_vin(env.vin().as_deref());
        let now = env.now_ms();
        let kind = LogKind::Pair { what: PairWhat::Paired, sm_kid: Some(sm.kid()), pi_kid: Some(pi_kid) };
        let mut out = pre;
        out.extend(self.append(now, kind)?);
        let cfg = self.link_config().ok_or_else(|| UiError::internal("pairing saved without a link"))?;
        Ok((out, cfg))
    }

    /// I.1 unpair. Nothing is published afterwards; the Pi key and the log stay.
    pub(crate) fn unpair(&mut self, env: &dyn Env) -> Result<(), UiError> {
        if self.pairing().is_none() {
            return Err(UiError::not_paired());
        }
        self.unpair_wipe(env)?;
        self.key = None;
        Ok(())
    }

    /// The I.1 unpair wipe (unpair, and the first half of a repeat pairing):
    /// the running command stops; `kill` `unpaired` lists it; every relock
    /// watch is dropped with its `relock` entry; then `pair`/`unpaired`. The
    /// entries are not published (the pairing is gone first).
    fn unpair_wipe(&mut self, env: &dyn Env) -> Result<Vec<Out>, CoreError> {
        let Some(sm_kid) = self.pairing().map(|p| p.sm_kid()) else { return Ok(Vec::new()) };
        self.settings_moved();
        // G.5: whatever runs stops before its next BLE send, whatever fails below.
        self.stop_flags(&StopScope::All);
        for w in &self.watches {
            w.stop.set();
        }
        // An SM test run ends (S.3), whatever fails below.
        let ids = self.stoppable();
        if let Some(w) = self.warm.as_ref() {
            w.end_sm_tests(None);
        }
        self.cache = Arc::default();
        // Nothing may be published for the old pairing, whatever fails below.
        self.link = None;
        self.conn = None;
        self.store.unpair()?;
        self.forget_unacked()?;
        remove_if_present(&self.root.join(LINK_FILE))?;
        remove_if_present(&self.root.join(CONN_FILE))?;
        fsutil::fsync_dir(&self.root)?;
        self.link = None;
        self.conn = None;
        // The queue is dropped with nothing published (the id cache is wiped).
        self.sched_queue.clear();
        if !ids.is_empty() {
            self.append(env.now_ms(), kill(KillWhat::Unpaired, ids))?;
        }
        self.drop_watches(RelockDropped::Unpaired, env)?;
        let kind = LogKind::Pair { what: PairWhat::Unpaired, sm_kid: Some(sm_kid), pi_kid: None };
        self.append(env.now_ms(), kind)?;
        Ok(Vec::new())
    }

    /// After the local reset (I.1, answer Q64): `pair` `reset` (the Pi is
    /// unpaired, so the entry is not published). A log renamed aside by the
    /// reset was replaced by a new one, so this is its entry 1.
    pub(crate) fn note_reset(&mut self, env: &dyn Env) -> Result<(), CoreError> {
        let pi_kid = PiKey::load(&self.root.join(PI_KEY)).ok().map(|k| k.public().kid());
        self.append(env.now_ms(), LogKind::Pair { what: PairWhat::Reset, sm_kid: None, pi_kid })?;
        Ok(())
    }

    pub(crate) fn is_paired(&self) -> bool {
        self.pairing().is_some()
    }

    // ------------------------------------------------------------ schedules (piece 4)

    pub(crate) fn set_sched_info(&mut self, info: Arc<Mutex<super::sched::SchedInfo>>) {
        self.sched_info = info;
    }

    /// Paired, the master switch on and the `schedules` group on (the zone is
    /// the service's part of the sharing rule, P4.6).
    pub(crate) fn sharing_on(&self) -> bool {
        let s = self.store.settings();
        self.pairing().is_some() && s.master_on && s.groups.contains(&Group::Schedules)
    }

    /// Why the schedule list is not shared (the zone aside), or None when the
    /// core's part of the sharing rule holds (P4.12 page chip).
    pub(crate) fn sharing_blocker(&self) -> Option<&'static str> {
        let s = self.store.settings();
        if self.pairing().is_none() {
            Some("unpaired")
        } else if !s.master_on {
            Some("control_off")
        } else if !s.groups.contains(&Group::Schedules) {
            Some("group_off")
        } else {
            None
        }
    }

    /// What a `sched` names (None while unpaired).
    pub(crate) fn sched_ident(&self) -> Option<super::sched::Ident> {
        let (p, key) = (self.pairing()?, self.key.as_ref()?);
        Some(super::sched::Ident { car: p.car.clone(), vin_h: p.vin_h.clone(), pi_kid: key.public().kid() })
    }

    /// D.8: one `sched` entry for each new list version while paired.
    pub(crate) fn log_sched(&mut self, ver: u64, origin: Origin, items: &[encoding::ItemId], at_ms: u64) -> Result<Vec<Out>, CoreError> {
        if self.pairing().is_none() {
            return Ok(Vec::new());
        }
        let kind = LogKind::Sched { ver, origin, items_changed: items.iter().map(ToString::to_string).collect() };
        Ok(self.append(at_ms, kind)?.into_iter().collect())
    }

    /// Seal a `sched` (64 KiB cap after sealing, S.2). None while unpaired.
    pub(crate) fn seal_sched(&self, s: &sentryusb_carlink::payload::Sched) -> Result<Option<Out>, CoreError> {
        let Some(key) = self.key.as_ref().filter(|_| self.pairing().is_some()) else { return Ok(None) };
        let bytes = envelope::seal(key, Topic::Sched, &s.to_bytes()?)?;
        if bytes.len() > 64 * 1024 {
            return Err(CoreError::other("the schedule list is over 64 KiB"));
        }
        Ok(Some(Out::Sched(bytes)))
    }

    /// B.3 broker login change. Returns the new link configuration.
    pub(crate) fn set_link(&mut self, req: &LinkUpdate) -> Result<LinkConfig, UiError> {
        if self.pairing().is_none() {
            return Err(UiError::not_paired());
        }
        let cur = self.link.as_ref().ok_or_else(UiError::not_paired)?;
        let url = req.broker_url.clone().unwrap_or_else(|| cur.broker.to_url());
        let user = req.user.clone().unwrap_or_else(|| cur.user.clone());
        let pass = req.pass.clone().unwrap_or_else(|| cur.pass.clone());
        let pin = match req.spki_pin.as_deref() {
            None => cur.pin.map(|p| hex_lower(&p)),
            Some(p) => Some(p.to_string()),
        };
        let link = check_link_fields(&url, &user, &pass, pin.as_deref())?;
        link.save(&self.root)?;
        self.link = Some(link);
        self.link_config().ok_or_else(|| UiError::internal("link saved while unpaired"))
    }

    /// B.3 New Pi key: a new key replaces `pi.key`. Messages signed with the
    /// old key must not be sent any more (the caller clears the outbox).
    pub(crate) fn new_pi_key(&mut self, env: &dyn Env) -> Result<(Vec<Out>, Option<LinkConfig>), UiError> {
        let new_path = self.root.join(PI_KEY_NEW);
        remove_if_present(&new_path).map_err(CoreError::from)?;
        let key = PiKey::load_or_create(&new_path).map_err(|e| UiError::internal(format!("Pi key: {e}")))?;
        // Finals signed by the old key are not sent again.
        self.forget_unacked()?;
        std::fs::rename(&new_path, self.root.join(PI_KEY)).map_err(CoreError::from)?;
        fsutil::fsync_dir(&self.root).map_err(CoreError::from)?;
        let pi_kid = key.public().kid();
        let paired = self.pairing().is_some();
        if paired {
            self.key = Some(key);
        }
        self.conn = None;
        let kind = LogKind::Pair { what: PairWhat::PiKeyNew, sm_kid: None, pi_kid: Some(pi_kid) };
        let out = self.append(env.now_ms(), kind)?.into_iter().collect();
        Ok((out, self.link_config()))
    }

    /// The revision of the I.7 settings the page shows (master switch, groups,
    /// limits, relock seconds). A change that could loosen something names the
    /// revision its page last saw, and is refused once that is not the current
    /// one: so an "on" that comes late never undoes a newer "off".
    ///
    /// It is only in memory and never repeats: 128 random bits drawn at every
    /// open of the state (start, reset, reopen after a failure, so also after a
    /// downgrade and back), then a counter that only goes up.
    pub(crate) fn settings_rev(&self) -> String {
        format!("{}-{}", self.rev_start, self.rev_n)
    }

    /// Called before the first write of every change, so that one that fails
    /// half way has moved the revision too.
    fn settings_moved(&mut self) {
        self.rev_n += 1;
    }

    /// Refuses a page's change made on settings that are not the current ones.
    /// A request that only turns the master switch or groups off always passes.
    pub(crate) fn check_settings_rev(&self, req: &SettingsUpdate) -> Result<(), UiError> {
        let only_off = req.master_on != Some(true)
            && req.groups.iter().flatten().all(|(_, on)| !on)
            && req.limits.is_none()
            && req.relock_s.is_none();
        match &req.settings_rev {
            _ if only_off => Ok(()),
            Some(rev) if *rev == self.settings_rev() => Ok(()),
            Some(_) => Err(UiError::stale("The settings changed in the meantime. Check what this page shows now, then try again")),
            None => Err(UiError::stale("This page is from an older version. Reload it, then try again")),
        }
    }

    /// I.7 switches. Every accepted request moves the revision, an "off" that
    /// changes nothing too: an "on" sent before it is then stale.
    /// Master on → off logs `kill {master_off}` (G.5; nothing
    /// runs in this build, so no id is ended).
    pub(crate) fn set_settings(&mut self, req: &SettingsUpdate, env: &dyn Env) -> Result<Vec<Out>, UiError> {
        let mut s: Settings = self.store.settings().clone();
        if let Some(on) = req.master_on {
            s.master_on = on;
        }
        if let Some(groups) = &req.groups {
            for (name, on) in groups {
                let g = Group::parse(name)
                    .filter(|g| Group::SWITCHABLE.contains(g))
                    .ok_or_else(|| UiError::bad(format!("Unknown group {name}")))?;
                if *on {
                    s.groups.insert(g);
                } else {
                    s.groups.remove(&g);
                }
            }
        }
        // Up to test.61 the page sent 0 to 3 here, with 3 as its default. What
        // the owner means by it now is not clear, so nothing is saved.
        if req.opening_per_h.is_some() {
            return Err(UiError::bad("This page is from an older version. Reload it, then set the limit again"));
        }
        if let Some(l) = &req.limits {
            l.apply(&mut s.limits)?;
        }
        if let Some(n) = req.relock_s {
            if !(sentryusb_carlink::state::RELOCK_MIN_S..=sentryusb_carlink::state::RELOCK_MAX_S).contains(&n) {
                return Err(UiError::bad("Lock again after 30 to 300 seconds"));
            }
            s.relock_s = n;
        }
        let was_on = self.store.settings().master_on;
        if s.master_on && self.pairing().is_none() {
            return Err(UiError::not_paired());
        }
        self.settings_moved();
        self.store.set_settings(s).map_err(CoreError::from)?;
        let mut out = Vec::new();
        if was_on && !self.store.settings().master_on {
            // G.5: the current action stops before its next BLE send; every
            // relock watch ends with no send, its entry right after the kill.
            self.stop_flags(&StopScope::All);
            let ids = self.stoppable();
            // An SM test run ends (S.3), whatever fails below.
            if let Some(w) = self.warm.as_ref() {
                w.end_sm_tests(None);
            }
            out.extend(self.append(env.now_ms(), kill(KillWhat::MasterOff, ids))?);
            out.extend(self.drop_watches(RelockDropped::MasterOff, env)?);
            self.drop_queued(&StopScope::All, env, &mut out).map_err(UiError::from)?;
            out.push(Out::Stop(StopScope::All));
            out.push(Out::DropWatches);
        }
        Ok(out)
    }

    /// B.5 enrolment start: checks the label and the slot limit, draws the
    /// slot id and secret. Nothing is saved until [`Core::cc_finish`].
    pub(crate) fn cc_begin(&self, label: &str) -> Result<(EnrolDraft, String, Zeroizing<String>, Zeroizing<String>), UiError> {
        if label.trim().is_empty() || label.chars().count() > LABEL_MAX {
            return Err(UiError::bad("The name must be 1 to 32 characters"));
        }
        for _ in 0..4 {
            let mut rand_id = [0u8; 4];
            let mut secret = Zeroizing::new([0u8; SECRET_LEN]);
            getrandom::fill(&mut rand_id).map_err(|_| UiError::internal("random source failed"))?;
            getrandom::fill(&mut secret[..]).map_err(|_| UiError::internal("random source failed"))?;
            match self.store.carcodes().begin_enrol(label, rand_id, *secret) {
                Ok(p) => {
                    let slot = p.slot().id.clone();
                    let uri = p.slot().otpauth_uri();
                    let b32 = p.slot().secret_base32();
                    return Ok((EnrolDraft { label: label.to_string(), rand_id, secret }, slot, uri, b32));
                }
                Err(CarCodeError::TooManySlots) if self.store.carcodes().slots().len() < MAX_SLOTS => continue,
                Err(e) => return Err(cc_error(e)),
            }
        }
        Err(UiError::internal("could not draw a free slot id"))
    }

    /// B.5 enrolment finish (needs a synced clock).
    pub(crate) fn cc_finish(&mut self, draft: &EnrolDraft, code: &str, env: &dyn Env) -> Result<Vec<Out>, UiError> {
        if !env.clock_synced() {
            return Err(UiError::clock_unsynced());
        }
        let p = self.store.carcodes().begin_enrol(&draft.label, draft.rand_id, *draft.secret).map_err(cc_error)?;
        let slot = match self.store.enrol_finish(p, code.trim(), env.now_ms()) {
            Ok(s) => s,
            Err(StateError::CarCode(e)) => return Err(cc_error(e)),
            Err(e) => return Err(CoreError::from(e).into()),
        };
        Ok(self.append(env.now_ms(), LogKind::CarCode { what: CarCodeWhat::SlotAdded, slot: Some(slot) })?.into_iter().collect())
    }

    pub(crate) fn cc_remove(&mut self, slot: &str, env: &dyn Env) -> Result<Vec<Out>, UiError> {
        match self.store.remove_slot(slot) {
            Ok(()) => {}
            Err(StateError::CarCode(e)) => return Err(cc_error(e)),
            Err(e) => return Err(CoreError::from(e).into()),
        }
        let kind = LogKind::CarCode { what: CarCodeWhat::SlotRemoved, slot: Some(slot.to_string()) };
        Ok(self.append(env.now_ms(), kind)?.into_iter().collect())
    }

    pub(crate) fn cc_required(&mut self, on: bool, env: &dyn Env) -> Result<Vec<Out>, UiError> {
        if self.store.carcodes().required == on {
            return Ok(Vec::new());
        }
        match self.store.set_car_code_required(on) {
            Ok(()) => {}
            Err(StateError::CarCode(e)) => return Err(cc_error(e)),
            Err(e) => return Err(CoreError::from(e).into()),
        }
        let what = if on { CarCodeWhat::SwitchOn } else { CarCodeWhat::SwitchOff };
        Ok(self.append(env.now_ms(), LogKind::CarCode { what, slot: None })?.into_iter().collect())
    }

    /// The Pi's log, newest first: entries below `before_n` (exclusive), at most `limit`.
    pub(crate) fn log_page(&self, before_n: Option<u64>, limit: usize) -> Result<LogPage, UiError> {
        let limit = limit.clamp(1, 200);
        let lines = self.log.lines().map_err(CoreError::from)?;
        let mut entries = Vec::new();
        let mut more = false;
        for l in lines.iter().rev() {
            let Ok(e) = LogEntry::from_line(l) else { continue };
            if before_n.is_some_and(|b| e.n >= b) {
                continue;
            }
            if entries.len() == limit {
                more = true;
                break;
            }
            entries.push(LogLine { n: e.n, at_ms: e.at_ms, kind: e.kind.name(), line: String::from_utf8_lossy(l).into_owned() });
        }
        Ok(LogPage { head_n: self.log.head().n, entries, more })
    }

    pub(crate) fn log_verify(&self) -> LogVerify {
        let count = self.log.lines().map(|l| l.len() as u64).unwrap_or(0);
        match self.log.verify() {
            Ok(_) => LogVerify { ok: true, entries: count, error: None },
            Err(LogError::ChainBreak(n)) => {
                LogVerify { ok: false, entries: count, error: Some(format!("The chain breaks at entry {n}")) }
            }
            Err(e) => LogVerify { ok: false, entries: count, error: Some(e.to_string()) },
        }
    }

    #[cfg(test)]
    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    #[cfg(test)]
    pub(crate) fn cmd_log(&self) -> &CmdLog {
        &self.log
    }

    #[cfg(test)]
    pub(crate) fn pi_public(&self) -> Option<PublicKey> {
        self.key.as_ref().map(|k| k.public())
    }
}

/// A `kill` entry: at most 32 ids, the rest counted in `more` (D.8).
fn kill(what: KillWhat, mut ids: Vec<encoding::Ulid>) -> LogKind {
    let max = sentryusb_carlink::payload::KILL_IDS_MAX;
    let more = ids.len().saturating_sub(max) as u64;
    ids.truncate(max);
    LogKind::Kill { what, ids, more }
}

/// The D.6 fields a car verb's final adds.
#[derive(Default)]
struct FinExtra {
    woke: bool,
    attempts: u64,
    before: sentryusb_carlink::json::Obj,
    after: sentryusb_carlink::json::Obj,
    /// D.6 `sched` (S verbs only).
    sched: Option<sentryusb_carlink::payload::ResSched>,
}

/// SPEC-Q64: the owner's local reset when the state cannot be opened. Removes
/// the pairing, the broker login, the switches, the car codes, the command
/// records and their results, so the Pi is unpaired with everything off. The
/// log and the Pi key stay; either is moved aside (never deleted) when it
/// cannot be read, and so is a state folder that is not a folder.
pub(crate) fn reset_state(root: &Path, now_ms: u64) -> Result<(), CoreError> {
    let aside = |p: &Path| -> io::Result<()> {
        let name = format!("{}.broken-{now_ms}", p.file_name().and_then(|n| n.to_str()).unwrap_or("x"));
        std::fs::rename(p, p.with_file_name(name))
    };
    match std::fs::symlink_metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(m) if !m.is_dir() => {
            aside(root)?;
            return Ok(());
        }
        Ok(_) => {}
    }
    for name in RESET_FILES {
        let p = root.join(name);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => aside(&p)?,
            Ok(_) => remove_if_present(&p)?,
            Err(_) => {}
        }
    }
    for name in [sentryusb_carlink::state::RESULTS, UNACKED_DIR] {
        let p = root.join(name);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => clear_dir(&p)?,
            Ok(_) => remove_if_present(&p)?,
            Err(_) => {}
        }
    }
    let key = root.join(PI_KEY);
    if key.exists() && PiKey::load(&key).is_err() {
        aside(&key)?;
    }
    let log = root.join(LOG_DIR);
    if std::fs::symlink_metadata(&log).is_ok() && CmdLog::open(&log).is_err() {
        aside(&log)?;
    }
    fsutil::fsync_dir(root)?;
    Ok(())
}

fn cc_error(e: CarCodeError) -> UiError {
    match e {
        CarCodeError::LastSlotWhileRequired | CarCodeError::SwitchNeedsSlot | CarCodeError::TooManySlots => {
            UiError::conflict(e.to_string())
        }
        CarCodeError::NoSuchSlot => UiError { status: 404, code: "not_found", message: "No such person".into() },
        CarCodeError::EnrolCodeWrong => UiError::bad("The code does not match. Type the code the app shows now"),
        CarCodeError::Label(_) => UiError::bad("The name must be 1 to 32 characters, without control characters"),
        CarCodeError::Corrupt => UiError::internal(e.to_string()),
    }
}

/// The B.5 code check, kept here so the tests can make codes.
#[cfg(test)]
pub(crate) fn totp_now(secret: &[u8], now_ms: u64) -> String {
    sentryusb_carlink::carcode::totp(secret, sentryusb_carlink::carcode::step_of(now_ms))
}
