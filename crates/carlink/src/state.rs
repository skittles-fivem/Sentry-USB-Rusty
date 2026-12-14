//! The Pi's persisted control state, in its own folder (0700, files 0600, every
//! write atomic: temp file, fsync, rename, fsync the folder).
//!
//! - `pairing.json`: the paired car and SM key.
//! - `settings.json`: the master switch, the group allow list and the owner's
//!   limit on openings, in the form of test.61. Everything defaults off.
//! - `limits.json`: only while the owner has set a limit test.61 does not know
//!   (SPEC-Q126): the I.4 limits and the real master switch. `settings.json`
//!   says "off" then, so an older version reads it and has control off.
//! - `carcodes.json`: the car-code switch and slots (B.5; secrets, so 0600).
//! - `state.json`: `last_seq` per `sm_kid` (D.3), the id cache index (D.5),
//!   the `idem` map (10 min), the I.4 counters and the per-slot car-code use.
//! - `results/<ULID>.a` / `.f`: the cached signed `accepted` / final bytes;
//!   `.c`: the final's `cmd` log entry (D.8), written before `.f`, so a crash
//!   between caching a final and appending its entry can be repaired.
//! - `unpair.pending`: present only while an unpair is wiping the folder; a
//!   start that finds it finishes the wipe.
//!
//! A hook runs before every write (the Pi remounts its storage read-write).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::caps::{Bucket, Caps, LIMIT_MAX, Limits};
use crate::carcode::{CarCodeError, CarCodes, Pending, SlotUse};
use crate::encoding::{self, Ulid};
use crate::fsutil::write_atomic;
use crate::json::{self, Obj, ParseOptions, Value};
use crate::keys::{KeyRole, PublicKey};
use crate::log::{CmdLog, LogError, ZERO_HASH};
use crate::payload::{LogEntry, LogKind};
use crate::registry::Group;

pub const STATE: &str = "state.json";
pub const PAIRING: &str = "pairing.json";
pub const SETTINGS: &str = "settings.json";
pub const LIMITS: &str = "limits.json";
pub const CARCODES: &str = "carcodes.json";
pub const RESULTS: &str = "results";
pub const UNPAIR_MARK: &str = "unpair.pending";

/// D.5: the id cache keeps the newest 512 ids or 24 h.
pub const ID_CACHE_MIN: usize = 512;
pub const ID_CACHE_MS: u64 = 24 * 3_600_000;
/// SPEC-Q35: a hard cap so a flood cannot grow the cache without bound.
pub const ID_CACHE_HARD: usize = 4096;
/// D.5: the `idem` map lives 10 min (by the Pi's receive time).
pub const IDEM_MS: u64 = 10 * 60_000;
/// As for the id cache: a flood cannot grow the `idem` map without bound. Above
/// it the oldest record goes (7 accepted commands a second for 10 minutes).
pub const IDEM_HARD: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("state I/O: {0}")]
    Io(#[from] io::Error),
    #[error("state file {0} is damaged")]
    Corrupt(&'static str),
    #[error("state folder must be a real folder, not a symlink")]
    Folder,
    #[error("id {0} is not in the cache")]
    UnknownId(Ulid),
    #[error(transparent)]
    CarCode(#[from] CarCodeError),
    #[error(transparent)]
    Log(#[from] LogError),
    #[error("cached final for log entry {want} cannot be logged: the log's next entry is {next}")]
    LogGap { want: u64, next: u64 },
    #[error("not paired")]
    NotPaired,
    #[error("a limit is at most {LIMIT_MAX}")]
    Limits,
}

/// Runs before every write (for `remountfs_rw`).
pub type PreWrite = Arc<dyn Fn() -> io::Result<()> + Send + Sync>;

/// The state folder.
#[derive(Clone)]
pub struct StateDir {
    root: PathBuf,
    pre_write: Option<PreWrite>,
}

impl std::fmt::Debug for StateDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StateDir({})", self.root.display())
    }
}

fn ensure_dir(p: &Path) -> Result<(), StateError> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => return Err(StateError::Folder),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(p)?;
            crate::fsutil::fsync_parent(p)?;
        }
        Err(e) => return Err(e.into()),
    }
    let m = fs::symlink_metadata(p)?;
    if m.mode() & 0o777 != 0o700 {
        fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

impl StateDir {
    /// Open (creating it 0700 if needed) the state folder. `pre_write` runs
    /// before every write.
    pub fn new(root: impl Into<PathBuf>, pre_write: Option<PreWrite>) -> Result<Self, StateError> {
        let root = root.into();
        ensure_dir(&root)?;
        ensure_dir(&root.join(RESULTS))?;
        Ok(StateDir { root, pre_write })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Run the pre-write hook (also for writers outside this module, such as the log).
    pub fn before_write(&self) -> io::Result<()> {
        match &self.pre_write {
            Some(h) => h(),
            None => Ok(()),
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.before_write()?;
        write_atomic(&self.root, name, bytes, 0o600)
    }

    fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        read_regular(&self.root.join(name))
    }

    fn results(&self) -> PathBuf {
        self.root.join(RESULTS)
    }
}

fn read_regular(p: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(p) {
        Ok(m) if !m.is_file() => Err(io::Error::new(io::ErrorKind::InvalidData, "not a regular file")),
        Ok(_) => fs::read(p).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn parse(bytes: &[u8], what: &'static str) -> Result<Obj, StateError> {
    json::parse_object(bytes, &ParseOptions::PAYLOAD).map_err(|_| StateError::Corrupt(what))
}

// ---------------------------------------------------------------- pairing

/// The paired car and SM key (B.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pairing {
    pub car: String,
    pub vin_h: String,
    pub sm_pub: PublicKey,
}

impl Pairing {
    pub fn sm_kid(&self) -> String {
        self.sm_pub.kid()
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_str("car", &self.car);
        o.push_str("vin_h", &self.vin_h);
        o.push_str("sm_pub", &self.sm_pub.to_text(KeyRole::SentryMate));
        o.to_bytes()
    }

    fn from_obj(o: &Obj) -> Option<Pairing> {
        o.only_keys(&["v", "car", "vin_h", "sm_pub"]).ok()?;
        (o.get("v")? == &Value::Int(1)).then_some(())?;
        let car = o.get("car")?.as_str().filter(|c| encoding::is_car_slug(c))?;
        let vin_h = o.get("vin_h")?.as_str().filter(|v| encoding::is_hex_lower(v, 16))?;
        let sm_pub = PublicKey::parse_text(o.get("sm_pub")?.as_str()?, KeyRole::SentryMate).ok()?;
        Some(Pairing { car: car.into(), vin_h: vin_h.into(), sm_pub })
    }
}

// ---------------------------------------------------------------- settings

/// The Pi's local switches (I.7). All default off, and no limit is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// "Accept commands from Sentry Mate".
    pub master_on: bool,
    /// The allowed groups (only [`Group::SWITCHABLE`] members are kept).
    pub groups: BTreeSet<Group>,
    /// I.4: the owner's limits, none by default.
    pub limits: Limits,
    /// I.6 auto-relock: seconds after an `unlock` with no door opened before
    /// the Pi locks again ([`RELOCK_MIN_S`]..=[`RELOCK_MAX_S`], default
    /// [`RELOCK_DEFAULT_S`]). The Pi's own setting, not in SM's status.
    pub relock_s: u32,
}

/// SPEC-Q81: the owner-adjustable auto-relock window.
pub const RELOCK_DEFAULT_S: u32 = 60;
pub const RELOCK_MIN_S: u32 = 30;
pub const RELOCK_MAX_S: u32 = 300;

/// `opening_per_h` in `settings.json` up to test.61: 0..=3, where 3 was the
/// built-in default. It now means "No limit" unless `limits` is there too.
const OLD_OPENING_DEFAULT: u32 = 3;

impl Default for Settings {
    fn default() -> Self {
        Settings { master_on: false, groups: BTreeSet::new(), limits: Limits::default(), relock_s: RELOCK_DEFAULT_S }
    }
}

impl Settings {
    /// I.3: `basic` counts as allowed when any group other than `schedules` is
    /// allowed; `system` is always allowed.
    pub fn allows(&self, g: Group) -> bool {
        match g {
            Group::System => true,
            Group::Basic => self.groups.iter().any(|x| *x != Group::Schedules),
            Group::Internal => false,
            g => self.groups.contains(&g),
        }
    }

    /// `settings.json`, in the form a version up to test.61 reads: a file it
    /// refused would also stop its own battery heating. With a limit it does
    /// not know, the file says control is off; [`LimitsFile`] has the rest.
    fn to_bytes(&self) -> Vec<u8> {
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_bool("master_on", self.master_on && !needs_file(&self.limits));
        o.push("groups", Value::Arr(self.groups.iter().map(|g| Value::Str(g.as_str().into())).collect()));
        let opening = ("opening_per_h", old_opening(&self.limits));
        let relock = ("relock_s", self.relock_s);
        // With a `limits.json`, in an order no older version writes: whatever it
        // saves (control on and off again, too) is then told apart.
        for (k, n) in if needs_file(&self.limits) { [relock, opening] } else { [opening, relock] } {
            o.push_u64(k, u64::from(n));
        }
        o.to_bytes()
    }

    fn from_obj(o: &Obj) -> Option<Settings> {
        o.only_keys(&["v", "master_on", "groups", "opening_per_h", "relock_s"]).ok()?;
        (o.get("v")? == &Value::Int(1)).then_some(())?;
        let mut groups = BTreeSet::new();
        for g in o.get("groups")?.as_arr()? {
            let g = Group::parse(g.as_str()?).filter(|g| Group::SWITCHABLE.contains(g))?;
            groups.insert(g);
        }
        // 0, 1 and 2 were set by hand and stay, 3 was the default up to test.61
        // and is no limit.
        let old = o.get("opening_per_h")?.as_u64().filter(|n| *n <= u64::from(OLD_OPENING_DEFAULT))? as u32;
        let limits = Limits { opening_per_h: (old < OLD_OPENING_DEFAULT).then_some(old), ..Limits::default() };
        // SPEC-Q81: a file from piece 2 has no `relock_s` (the default); a value
        // out of range makes the file damaged, like any other bad field.
        let relock_s = match o.get("relock_s") {
            None => RELOCK_DEFAULT_S,
            Some(v) => v.as_u64().filter(|n| (u64::from(RELOCK_MIN_S)..=u64::from(RELOCK_MAX_S)).contains(n))? as u32,
        };
        Some(Settings { master_on: o.get("master_on")?.as_bool()?, groups, limits, relock_s })
    }
}

/// Whether `settings.json` alone cannot say these limits.
fn needs_file(l: &Limits) -> bool {
    l.risky_per_h.is_some() || l.all_per_min.is_some() || l.opening_per_h.is_some_and(|n| n >= OLD_OPENING_DEFAULT)
}

/// `opening_per_h` of `settings.json`: never more openings than allowed here,
/// also if the owner turns control on in an older version.
fn old_opening(l: &Limits) -> u32 {
    [l.opening_per_h, l.risky_per_h].into_iter().flatten().fold(OLD_OPENING_DEFAULT, u32::min)
}

/// `limits.json` (SPEC-Q126).
#[derive(Debug, Clone, PartialEq, Eq)]
struct LimitsFile {
    /// The real master switch. It counts only for this very `settings.json`
    /// (byte for byte, see [`Settings::to_bytes`]) and this SM key: an older
    /// version can have changed either, and then its switch holds.
    master_on: bool,
    settings: String,
    sm_kid: String,
    limits: Limits,
}

impl LimitsFile {
    fn new(s: &Settings, sm_kid: String) -> LimitsFile {
        let settings = String::from_utf8_lossy(&s.to_bytes()).into_owned();
        LimitsFile { master_on: s.master_on, settings, sm_kid, limits: s.limits }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut o = Obj::new();
        o.push_int("v", 1);
        o.push_bool("master_on", self.master_on);
        o.push_str("settings", &self.settings);
        o.push_str("sm_kid", &self.sm_kid);
        let l = &self.limits;
        for (k, v) in [("opening_per_h", l.opening_per_h), ("risky_per_h", l.risky_per_h), ("all_per_min", l.all_per_min)] {
            if let Some(n) = v {
                o.push_u64(k, u64::from(n));
            }
        }
        o.to_bytes()
    }

    fn from_obj(o: &Obj) -> Option<LimitsFile> {
        o.only_keys(&["v", "master_on", "settings", "sm_kid", "opening_per_h", "risky_per_h", "all_per_min"]).ok()?;
        (o.get("v")? == &Value::Int(1)).then_some(())?;
        let n = |k| match o.get(k) {
            None => Some(None),
            Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()).map(Some),
        };
        let limits = Limits { opening_per_h: n("opening_per_h")?, risky_per_h: n("risky_per_h")?, all_per_min: n("all_per_min")? };
        limits.valid().then_some(LimitsFile {
            master_on: o.get("master_on")?.as_bool()?,
            settings: o.get("settings")?.as_str()?.into(),
            sm_kid: o.get("sm_kid")?.as_str()?.into(),
            limits,
        })
    }

    /// The settings this file and `settings.json` (`bytes`, read as `s`) give.
    /// When they do not belong together (a crash between the two writes, or an
    /// older version wrote `settings.json`), its switch holds and the tighter
    /// of the two opening limits.
    fn apply(self, bytes: &[u8], sm_kid: &str, mut s: Settings) -> Settings {
        if self.settings.as_bytes() == bytes && self.sm_kid == sm_kid {
            s.master_on = self.master_on;
        }
        let mut limits = self.limits;
        if s.limits.opening_per_h.unwrap_or(OLD_OPENING_DEFAULT) != old_opening(&limits) {
            limits.opening_per_h = [limits.opening_per_h, s.limits.opening_per_h].into_iter().flatten().min();
        }
        s.limits = limits;
        s
    }
}

// ---------------------------------------------------------------- the id cache

/// One cached id (D.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdEntry {
    pub id: Ulid,
    pub seq: u64,
    pub recv_ms: u64,
    /// Received in an earlier run of the Pi with no final (SPEC-Q30).
    pub orphaned: bool,
    /// `results/<id>.a` exists.
    pub has_accepted: bool,
    /// `results/<id>.f` exists.
    pub has_final: bool,
    /// `results/<id>.c` exists (the final's `cmd` log entry).
    pub has_cmd: bool,
    /// The signed `verb` and `actor`, when well-formed (for the `cmd` entry of
    /// a D.3 restart answer, SPEC-Q28).
    pub verb: Option<String>,
    pub actor: Option<String>,
}

/// What the cache knows about an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdState {
    /// A final is cached.
    Final,
    /// `accepted` is cached, the command is running or queued in this process.
    Accepted,
    /// Received before the Pi restarted, no final: the D.3 restart answer.
    Orphaned,
    /// Received in this process, no result stored yet.
    Received,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct State {
    last_seq: BTreeMap<String, u64>,
    ids: Vec<IdEntry>,
    /// idem → (id, receive time), receive order.
    idem: Vec<(String, Ulid, u64)>,
    caps: Caps,
    cc_use: BTreeMap<String, SlotUse>,
}

impl State {
    fn to_bytes(&self) -> Vec<u8> {
        let mut o = Obj::new();
        o.push_int("v", 1);
        let mut ls = Obj::new();
        for (k, v) in &self.last_seq {
            ls.push_u64(k, *v);
        }
        o.push("last_seq", Value::Obj(ls));
        let ids = self
            .ids
            .iter()
            .map(|e| {
                let mut x = Obj::new();
                x.push_str("id", e.id.as_str());
                x.push_u64("seq", e.seq);
                x.push_u64("recv_ms", e.recv_ms);
                if e.orphaned {
                    x.push_bool("orphaned", true);
                }
                if let Some(v) = &e.verb {
                    x.push_str("verb", v);
                }
                if let Some(a) = &e.actor {
                    x.push_str("actor", a);
                }
                Value::Obj(x)
            })
            .collect();
        o.push("ids", Value::Arr(ids));
        let idem = self
            .idem
            .iter()
            .map(|(k, id, t)| {
                Value::Obj(Obj::new().with("idem", Value::Str(k.clone())).with("id", Value::Str(id.as_str().into())).with("recv_ms", Value::Int(*t as i64)))
            })
            .collect();
        o.push("idem", Value::Arr(idem));
        o.push("caps", Value::Obj(self.caps.to_obj()));
        let mut cc = Obj::new();
        for (k, u) in &self.cc_use {
            cc.push(k, Value::Obj(u.to_obj()));
        }
        o.push("cc_use", Value::Obj(cc));
        o.to_bytes()
    }

    fn from_obj(o: &Obj) -> Option<State> {
        o.only_keys(&["v", "last_seq", "ids", "idem", "caps", "cc_use"]).ok()?;
        (o.get("v")? == &Value::Int(1)).then_some(())?;
        let mut st = State::default();
        for (k, v) in o.get("last_seq")?.as_obj()?.iter() {
            st.last_seq.insert(k.to_string(), v.as_u64()?);
        }
        let mut seen = BTreeSet::new();
        for e in o.get("ids")?.as_arr()? {
            let e = e.as_obj()?;
            e.only_keys(&["id", "seq", "recv_ms", "orphaned", "verb", "actor"]).ok()?;
            let opt_str = |k| match e.get_opt(k) {
                None => Some(None),
                Some(v) => v.as_str().map(|s| Some(s.to_string())),
            };
            let id = Ulid::parse(e.get("id")?.as_str()?).ok()?;
            if !seen.insert(id) {
                return None;
            }
            st.ids.push(IdEntry {
                id,
                seq: e.get("seq")?.as_u64()?,
                recv_ms: e.get("recv_ms")?.as_u64()?,
                orphaned: match e.get_opt("orphaned") {
                    None => false,
                    Some(v) => v.as_bool()?,
                },
                has_accepted: false,
                has_final: false,
                has_cmd: false,
                verb: opt_str("verb")?,
                actor: opt_str("actor")?,
            });
        }
        for e in o.get("idem")?.as_arr()? {
            let e = e.as_obj()?;
            e.only_keys(&["idem", "id", "recv_ms"]).ok()?;
            let k = e.get("idem")?.as_str().filter(|s| encoding::is_idem(s))?;
            st.idem.push((k.into(), Ulid::parse(e.get("id")?.as_str()?).ok()?, e.get("recv_ms")?.as_u64()?));
        }
        st.caps = Caps::from_obj(o.get("caps")?.as_obj()?)?;
        for (k, v) in o.get("cc_use")?.as_obj()?.iter() {
            st.cc_use.insert(k.to_string(), SlotUse::from_obj(v.as_obj()?)?);
        }
        Some(st)
    }

    /// SPEC-Q35: keep an entry while it is among the newest 512 or younger than
    /// 24 h; never evict one still in process (no final, not orphaned); above the
    /// hard cap, drop the oldest evictable ones. Returns the evicted ids.
    fn evict(&mut self, now_ms: u64) -> Vec<Ulid> {
        // SPEC-Q41: a time more than one window ahead (the clock stepped back)
        // counts as now, so it ages out one window later instead of never.
        for e in &mut self.ids {
            if e.recv_ms > now_ms.saturating_add(ID_CACHE_MS) {
                e.recv_ms = now_ms;
            }
        }
        for (_, _, t) in &mut self.idem {
            if *t > now_ms.saturating_add(IDEM_MS) {
                *t = now_ms;
            }
        }
        let n = self.ids.len();
        let young = |e: &IdEntry| e.recv_ms > now_ms || now_ms - e.recv_ms < ID_CACHE_MS;
        let in_process = |e: &IdEntry| !e.has_final && !e.orphaned;
        let mut keep: Vec<bool> =
            self.ids.iter().enumerate().map(|(i, e)| i + ID_CACHE_MIN >= n || young(e) || in_process(e)).collect();
        let mut kept = keep.iter().filter(|k| **k).count();
        for (i, e) in self.ids.iter().enumerate() {
            if kept <= ID_CACHE_HARD {
                break;
            }
            if keep[i] && !in_process(e) {
                keep[i] = false;
                kept -= 1;
            }
        }
        let mut out = Vec::new();
        let mut i = 0;
        self.ids.retain(|e| {
            let k = keep[i];
            i += 1;
            if !k {
                out.push(e.id);
            }
            k
        });
        self.idem.retain(|(_, _, t)| *t > now_ms || now_ms - *t < IDEM_MS);
        self.bound_idem();
        self.caps.prune(now_ms);
        out
    }

    fn bound_idem(&mut self) {
        let over = self.idem.len().saturating_sub(IDEM_HARD);
        self.idem.drain(..over);
    }
}

// ---------------------------------------------------------------- the store

/// The persisted control state.
#[derive(Debug)]
pub struct Store {
    dir: StateDir,
    st: State,
    index: HashMap<Ulid, usize>,
    pairing: Option<Pairing>,
    settings: Settings,
    carcodes: CarCodes,
}

/// A final's `cmd` log entry (D.8), kept with the cached final (`.c`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCmd {
    /// The entry's `n` (the final's signed `log_n`).
    pub log_n: u64,
    pub at_ms: u64,
    pub kind: LogKind,
}

impl PendingCmd {
    fn to_bytes(&self) -> Result<Vec<u8>, StateError> {
        let e = LogEntry { n: self.log_n, prev: ZERO_HASH.to_string(), at_ms: self.at_ms, kind: self.kind.clone() };
        e.to_line().map_err(|e| StateError::Log(LogError::Entry(e)))
    }

    fn from_bytes(b: &[u8]) -> Option<PendingCmd> {
        let e = LogEntry::from_line(b).ok()?;
        matches!(e.kind, LogKind::Cmd { .. }).then_some(PendingCmd { log_n: e.n, at_ms: e.at_ms, kind: e.kind })
    }
}

fn remove_if_present(p: &Path) -> io::Result<bool> {
    match fs::remove_file(p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn kid_of(p: &Option<Pairing>) -> String {
    p.as_ref().map(Pairing::sm_kid).unwrap_or_default()
}

impl Store {
    /// Load the state. Finishes an interrupted unpair; every id that was
    /// received without a final in an earlier run is marked orphaned
    /// (SPEC-Q30); stray result files are removed.
    pub fn open(dir: StateDir, now_ms: u64) -> Result<Store, StateError> {
        let st = match dir.read(STATE)? {
            None => State::default(),
            Some(b) => State::from_obj(&parse(&b, STATE)?).ok_or(StateError::Corrupt(STATE))?,
        };
        let pairing = match dir.read(PAIRING)? {
            None => None,
            Some(b) => Some(Pairing::from_obj(&parse(&b, PAIRING)?).ok_or(StateError::Corrupt(PAIRING))?),
        };
        let settings = match dir.read(SETTINGS)? {
            None => Settings::default(),
            Some(b) => {
                let s = Settings::from_obj(&parse(&b, SETTINGS)?).ok_or(StateError::Corrupt(SETTINGS))?;
                match dir.read(LIMITS)? {
                    None => s,
                    Some(l) => LimitsFile::from_obj(&parse(&l, LIMITS)?)
                        .ok_or(StateError::Corrupt(LIMITS))?
                        .apply(&b, &kid_of(&pairing), s),
                }
            }
        };
        let carcodes = match dir.read(CARCODES)? {
            None => CarCodes::default(),
            Some(b) => CarCodes::from_obj(&parse(&zeroize::Zeroizing::new(b), CARCODES)?)
                .map_err(|_| StateError::Corrupt(CARCODES))?,
        };
        let mut s = Store { dir, st, index: HashMap::new(), pairing, settings, carcodes };
        if fs::symlink_metadata(s.dir.root.join(UNPAIR_MARK)).is_ok() {
            s.wipe()?;
        }
        s.reindex();
        // Result files: adopt the ones for known ids, remove the rest.
        let mut stray = Vec::new();
        for ent in fs::read_dir(s.dir.results())? {
            let ent = ent?;
            let name = ent.file_name().to_string_lossy().into_owned();
            let parsed = name.split_once('.').and_then(|(id, ext)| Some((Ulid::parse(id).ok()?, ext.to_string())));
            match parsed.and_then(|(id, ext)| Some((*s.index.get(&id)?, ext))) {
                Some((i, ext)) if ext == "a" => s.st.ids[i].has_accepted = true,
                Some((i, ext)) if ext == "f" => s.st.ids[i].has_final = true,
                Some((i, ext)) if ext == "c" => s.st.ids[i].has_cmd = true,
                _ => stray.push(ent.path()),
            }
        }
        if !stray.is_empty() {
            s.dir.before_write()?;
            for p in stray {
                fs::remove_file(p)?;
            }
        }
        let mut changed = false;
        for e in &mut s.st.ids {
            if !e.has_final && !e.orphaned {
                e.orphaned = true;
                changed = true;
            }
        }
        let mut next = s.st.clone();
        let evicted = next.evict(now_ms);
        if changed || !evicted.is_empty() || next != s.st {
            s.commit_state(next, evicted)?;
        }
        Ok(s)
    }

    fn reindex(&mut self) {
        self.index = self.st.ids.iter().enumerate().map(|(i, e)| (e.id, i)).collect();
    }

    pub fn dir(&self) -> &StateDir {
        &self.dir
    }

    // ------------------------------------------------ pairing / settings

    pub fn pairing(&self) -> Option<&Pairing> {
        self.pairing.as_ref()
    }

    /// Pair (B.2), or unpair with `None` (the same as [`Store::unpair`]).
    /// A new pairing restarts `seq` for that SM key (D.2 "Starts at 1 after
    /// pairing") and leaves the master switch and every group **off** (B.2
    /// step 2, I.7), whatever they were before.
    // SPEC-Q42, SPEC-Q63: a pairing turns the master switch and every group off
    // but keeps the I.4 limits, the car-code slots and the id cache of an
    // earlier pairing.
    pub fn set_pairing(&mut self, p: Option<Pairing>) -> Result<(), StateError> {
        let Some(p) = p else { return self.unpair() };
        self.switches_off()?;
        self.dir.write(PAIRING, &p.to_bytes())?;
        let mut next = self.st.clone();
        next.last_seq.insert(p.sm_kid(), 0);
        next.idem.clear();
        self.pairing = Some(p);
        self.commit_state(next, Vec::new())
    }

    /// I.1 unpair: wipe `sm_pub`, `sm_kid`, `car`, `vin_h`, `last_seq`, the id
    /// cache (and every cached result), the `idem` map, the car-code slots
    /// (and so the car-code switch, which needs a slot) and their use, and
    /// turn the master switch and every group off. The log is not touched (it
    /// lives elsewhere).
    // SPEC-Q42, SPEC-Q63: the I.4 counters, the I.4 limits and the Pi key
    // are kept.
    pub fn unpair(&mut self) -> Result<(), StateError> {
        self.dir.write(UNPAIR_MARK, b"{}")?;
        self.wipe()
    }

    /// The unpair wipe; idempotent, finished by [`Store::open`] after a crash.
    fn wipe(&mut self) -> Result<(), StateError> {
        let root = self.dir.root.clone();
        self.dir.before_write()?;
        // Pairing first: from here nothing is accepted, whatever else remains.
        remove_if_present(&root.join(PAIRING))?;
        crate::fsutil::fsync_dir(&root)?;
        self.pairing = None;
        self.switches_off()?;
        self.dir.before_write()?;
        remove_if_present(&root.join(CARCODES))?;
        crate::fsutil::fsync_dir(&root)?;
        self.carcodes = CarCodes::default();
        let next = State { caps: self.st.caps.clone(), ..State::default() };
        self.dir.write(STATE, &next.to_bytes())?;
        self.st = next;
        self.reindex();
        self.dir.before_write()?;
        let results = self.dir.results();
        for ent in fs::read_dir(&results)? {
            fs::remove_file(ent?.path())?;
        }
        crate::fsutil::fsync_dir(&results)?;
        remove_if_present(&root.join(UNPAIR_MARK))?;
        crate::fsutil::fsync_dir(&root)?;
        Ok(())
    }

    /// The master switch and every group off (the I.4 limits are kept).
    fn switches_off(&mut self) -> Result<(), StateError> {
        // With a `limits.json`, always: it may still say "on" for an earlier
        // pairing with the same SM key.
        if self.settings.master_on || !self.settings.groups.is_empty() || needs_file(&self.settings.limits) {
            self.set_settings(Settings { master_on: false, groups: BTreeSet::new(), ..self.settings.clone() })?;
        }
        Ok(())
    }

    /// B.3 `rotate-key`: pin `new` as the SM key. Three writes, in an order
    /// that leaves a usable state after a crash at any point: `state.json` with
    /// `last_seq` 0 for the new kid (the old kid's kept), then `pairing.json`
    /// with the new key, then `state.json` without the old kid. Only the pinned
    /// key is ever accepted, so a leftover `last_seq` entry is harmless.
    /// The master switch, groups, I.4 limits, car codes, `idem` and the id
    /// cache are kept. The same key is a no-op.
    // SPEC-Q52
    pub fn rotate_sm_key(&mut self, new: PublicKey) -> Result<(), StateError> {
        let Some(old) = self.pairing.clone() else { return Err(StateError::NotPaired) };
        if old.sm_pub == new {
            return Ok(());
        }
        let (old_kid, new_kid) = (old.sm_kid(), new.kid());
        let mut next = self.st.clone();
        next.last_seq.insert(new_kid, 0);
        self.commit_state(next, Vec::new())?;
        let p = Pairing { sm_pub: new, ..old };
        self.dir.write(PAIRING, &p.to_bytes())?;
        self.pairing = Some(p);
        // `limits.json` names the SM key. A crash before this leaves control
        // off until the owner turns it on again.
        if needs_file(&self.settings.limits) {
            self.set_settings(self.settings.clone())?;
        }
        let mut next = self.st.clone();
        next.last_seq.remove(&old_kid);
        self.commit_state(next, Vec::new())
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn set_settings(&mut self, mut s: Settings) -> Result<(), StateError> {
        s.groups.retain(|g| Group::SWITCHABLE.contains(g));
        if !s.limits.valid() {
            return Err(StateError::Limits);
        }
        if needs_file(&s.limits) {
            let file = LimitsFile::new(&s, kid_of(&self.pairing)).to_bytes();
            // A crash between the two must leave neither control on that was
            // turned off, nor control on without a limit that was set.
            if s.master_on {
                self.dir.write(LIMITS, &file)?;
                self.dir.write(SETTINGS, &s.to_bytes())?;
            } else {
                self.dir.write(SETTINGS, &s.to_bytes())?;
                self.dir.write(LIMITS, &file)?;
            }
        } else {
            self.dir.write(SETTINGS, &s.to_bytes())?;
            if remove_if_present(&self.dir.root.join(LIMITS))? {
                crate::fsutil::fsync_dir(&self.dir.root)?;
            }
        }
        self.settings = s;
        Ok(())
    }

    // ------------------------------------------------ car codes

    pub fn carcodes(&self) -> &CarCodes {
        &self.carcodes
    }

    fn save_carcodes(&self, cc: &CarCodes) -> Result<(), StateError> {
        Ok(self.dir.write(CARCODES, &cc.to_bytes())?)
    }

    /// Finish enrolling a slot (B.5): the slot is saved and its step marked used.
    pub fn enrol_finish(&mut self, p: Pending, code: &str, now_ms: u64) -> Result<String, StateError> {
        let mut cc = self.carcodes.clone();
        let id = p.slot().id.clone();
        let usage = cc.finish_enrol(p, code, now_ms)?;
        let mut next = self.st.clone();
        next.cc_use.insert(id.clone(), usage);
        self.commit_state(next, Vec::new())?;
        self.save_carcodes(&cc)?;
        self.carcodes = cc;
        Ok(id)
    }

    pub fn remove_slot(&mut self, id: &str) -> Result<(), StateError> {
        let mut cc = self.carcodes.clone();
        cc.remove(id)?;
        self.save_carcodes(&cc)?;
        self.carcodes = cc;
        if self.st.cc_use.contains_key(id) {
            let mut next = self.st.clone();
            next.cc_use.remove(id);
            self.commit_state(next, Vec::new())?;
        }
        Ok(())
    }

    pub fn set_car_code_required(&mut self, on: bool) -> Result<(), StateError> {
        let mut cc = self.carcodes.clone();
        cc.set_required(on)?;
        self.save_carcodes(&cc)?;
        self.carcodes = cc;
        Ok(())
    }

    pub fn slot_use(&self, slot: &str) -> SlotUse {
        self.st.cc_use.get(slot).cloned().unwrap_or_default()
    }

    /// Persist one slot's use (fsynced); memory changes only once it is written.
    pub(crate) fn save_slot_use(&mut self, slot: &str, u: SlotUse) -> Result<(), StateError> {
        let mut next = self.st.clone();
        next.cc_use.insert(slot.to_string(), u);
        self.commit_state(next, Vec::new())
    }

    // ------------------------------------------------ seq, ids, idem, caps

    pub fn last_seq(&self, sm_kid: &str) -> u64 {
        self.st.last_seq.get(sm_kid).copied().unwrap_or(0)
    }

    pub fn id_entry(&self, id: &Ulid) -> Option<&IdEntry> {
        self.index.get(id).and_then(|&i| self.st.ids.get(i))
    }

    pub fn id_state(&self, id: &Ulid) -> Option<IdState> {
        self.id_entry(id).map(|e| {
            if e.has_final {
                IdState::Final
            } else if e.orphaned {
                IdState::Orphaned
            } else if e.has_accepted {
                IdState::Accepted
            } else {
                IdState::Received
            }
        })
    }

    /// The ids received in an earlier run with no final (the D.3 restart
    /// answer is owed), in receive order.
    pub fn orphaned_ids(&self) -> Vec<Ulid> {
        self.st.ids.iter().filter(|e| e.orphaned && !e.has_final).map(|e| e.id).collect()
    }

    pub fn id_count(&self) -> usize {
        self.st.ids.len()
    }

    /// The latest cached signed result for `id` (the final, else `accepted`).
    pub fn cached_latest(&self, id: &Ulid) -> Result<Option<Vec<u8>>, StateError> {
        let Some(e) = self.id_entry(id) else { return Ok(None) };
        let ext = if e.has_final {
            "f"
        } else if e.has_accepted {
            "a"
        } else {
            return Ok(None);
        };
        Ok(read_regular(&self.dir.results().join(format!("{id}.{ext}")))?)
    }

    /// D.3: in **one** fsynced write, set `last_seq = seq` and add `id` as
    /// received. Nothing changes in memory unless the write succeeded.
    pub(crate) fn record_received(
        &mut self,
        sm_kid: &str,
        id: Ulid,
        seq: u64,
        now_ms: u64,
        verb: Option<String>,
        actor: Option<String>,
    ) -> Result<(), StateError> {
        let mut next = self.st.clone();
        next.last_seq.insert(sm_kid.to_string(), seq);
        next.ids.push(IdEntry {
            id,
            seq,
            recv_ms: now_ms,
            orphaned: false,
            has_accepted: false,
            has_final: false,
            has_cmd: false,
            verb,
            actor,
        });
        let evicted = next.evict(now_ms);
        self.commit_state(next, evicted)
    }

    /// Count an accepted envelope (I.4) and record its `idem` (fsynced); memory
    /// changes only once it is written. One that counts only against "all
    /// verbs" and has no `idem` (`ping`, `cancel`, `log-sync`) is not worth a
    /// write of its own while no per-minute limit is set: its count goes to the
    /// SD card with the next write.
    pub(crate) fn record_accept(
        &mut self,
        bs: &[Bucket],
        idem: Option<&str>,
        id: Ulid,
        now_ms: u64,
    ) -> Result<(), StateError> {
        if idem.is_none() && bs == [Bucket::All] && self.settings.limits.all_per_min.is_none() {
            self.st.caps.record(bs, now_ms);
            return Ok(());
        }
        let mut next = self.st.clone();
        next.caps.record(bs, now_ms);
        if let Some(i) = idem {
            next.idem.push((i.to_string(), id, now_ms));
            next.bound_idem();
        }
        self.commit_state(next, Vec::new())
    }

    /// Cache the signed `accepted` bytes for `id`.
    pub fn put_accepted(&mut self, id: &Ulid, envelope: &[u8]) -> Result<(), StateError> {
        let i = *self.index.get(id).ok_or(StateError::UnknownId(*id))?;
        self.dir.before_write()?;
        write_atomic(&self.dir.results(), &format!("{id}.a"), envelope, 0o600)?;
        self.st.ids[i].has_accepted = true;
        Ok(())
    }

    /// Cache the signed final bytes for `id` (before its log entry is appended
    /// and before it is published), together with that `cmd` entry, whose
    /// `log_n` is the one signed in the final.
    pub fn put_final(&mut self, id: &Ulid, envelope: &[u8], cmd: &PendingCmd) -> Result<(), StateError> {
        let i = *self.index.get(id).ok_or(StateError::UnknownId(*id))?;
        let c = cmd.to_bytes()?;
        self.dir.before_write()?;
        write_atomic(&self.dir.results(), &format!("{id}.c"), &c, 0o600)?;
        self.st.ids[i].has_cmd = true;
        write_atomic(&self.dir.results(), &format!("{id}.f"), envelope, 0o600)?;
        self.st.ids[i].has_final = true;
        Ok(())
    }

    /// The `cmd` entries of cached finals that the log does not hold yet (the
    /// Pi stopped between [`Store::put_final`] and the append), oldest first.
    pub fn finals_missing_log(&self, head_n: u64) -> Result<Vec<PendingCmd>, StateError> {
        let mut out = Vec::new();
        for e in self.st.ids.iter().filter(|e| e.has_final && e.has_cmd) {
            let b = read_regular(&self.dir.results().join(format!("{}.c", e.id)))?;
            let c = b.as_deref().and_then(PendingCmd::from_bytes).ok_or(StateError::Corrupt("results/*.c"))?;
            if c.log_n > head_n {
                out.push(c);
            }
        }
        out.sort_by_key(|c| c.log_n);
        Ok(out)
    }

    /// Run at start, before anything else is appended to the log: append the
    /// `cmd` entry of every cached final the log is missing, under the very
    /// `n` its final carries. Returns the entries' numbers.
    pub fn repair_log(&self, log: &mut CmdLog) -> Result<Vec<u64>, StateError> {
        let mut done = Vec::new();
        for c in self.finals_missing_log(log.head().n)? {
            if c.log_n != log.next_n() {
                return Err(StateError::LogGap { want: c.log_n, next: log.next_n() });
            }
            log.append(c.at_ms, c.kind)?;
            done.push(c.log_n);
        }
        Ok(done)
    }

    /// D.5: the earlier id that used `idem` within 10 min of `now_ms`.
    pub fn idem_dup(&self, idem: &str, id: &Ulid, now_ms: u64) -> Option<Ulid> {
        self.st
            .idem
            .iter()
            .rev()
            .find(|(k, other, t)| k == idem && other != id && (*t > now_ms || now_ms - *t < IDEM_MS))
            .map(|(_, other, _)| *other)
    }

    pub fn caps(&self) -> &Caps {
        &self.st.caps
    }

    /// Write `state.json` (atomic, fsynced).
    pub fn commit(&mut self) -> Result<(), StateError> {
        self.dir.write(STATE, &self.st.to_bytes())?;
        Ok(())
    }

    /// Write `next` as `state.json` and only then make it the state in memory
    /// (so a failed write leaves memory and disk as they were); then remove the
    /// result files of the evicted ids.
    fn commit_state(&mut self, next: State, evicted: Vec<Ulid>) -> Result<(), StateError> {
        self.dir.write(STATE, &next.to_bytes())?;
        self.st = next;
        self.reindex();
        for id in evicted {
            for ext in ["a", "f", "c"] {
                remove_if_present(&self.dir.results().join(format!("{id}.{ext}")))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ulid(n: u64) -> Ulid {
        Ulid::new(n, [0; 10])
    }

    fn pc(n: u64) -> PendingCmd {
        PendingCmd {
            log_n: n,
            at_ms: 1,
            kind: LogKind::Cmd {
                id: ulid(n),
                verb: None,
                actor: None,
                seq: n,
                status: crate::payload::ResStatus::Done,
                code: "ok".into(),
                cc_slot: None,
            },
        }
    }

    #[test]
    fn received_survives_restart_as_orphaned() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("ctl");
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let hook: PreWrite = Arc::new(move || {
            h.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let mut s = Store::open(StateDir::new(&root, Some(hook.clone())).unwrap(), 1000).unwrap();
        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
        s.record_received("kid", ulid(1), 5, 1000, None, None).unwrap();
        s.record_received("kid", ulid(2), 6, 1000, None, None).unwrap();
        s.record_received("kid", ulid(3), 7, 1000, None, None).unwrap();
        s.put_accepted(&ulid(1), b"A1").unwrap();
        s.put_final(&ulid(1), b"F1", &pc(1)).unwrap();
        s.put_accepted(&ulid(2), b"A2").unwrap();
        assert!(hits.load(Ordering::SeqCst) >= 6);
        assert_eq!(fs::metadata(root.join(STATE)).unwrap().mode() & 0o777, 0o600);
        assert_eq!(s.id_state(&ulid(2)), Some(IdState::Accepted));
        assert_eq!(s.id_state(&ulid(3)), Some(IdState::Received));
        fs::write(root.join(RESULTS).join("junk"), b"x").unwrap();
        drop(s);
        let s = Store::open(StateDir::new(&root, None).unwrap(), 2000).unwrap();
        assert_eq!(s.last_seq("kid"), 7);
        assert_eq!(s.id_state(&ulid(1)), Some(IdState::Final));
        assert_eq!(s.cached_latest(&ulid(1)).unwrap().unwrap(), b"F1");
        assert_eq!(s.id_state(&ulid(2)), Some(IdState::Orphaned));
        assert_eq!(s.id_state(&ulid(3)), Some(IdState::Orphaned));
        assert!(!root.join(RESULTS).join("junk").exists());
    }

    #[test]
    fn eviction_union_and_hard_cap() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(StateDir::new(d.path().join("c"), None).unwrap(), 0).unwrap();
        // 600 old ids with finals; at 25 h only the newest 512 stay.
        for i in 0..600u64 {
            s.st.ids.push(IdEntry { id: ulid(i), seq: i + 1, recv_ms: i, orphaned: false, has_accepted: true, has_final: true, has_cmd: false, verb: None, actor: None });
        }
        s.reindex();
        let ev = s.st.evict(ID_CACHE_MS + 1000);
        assert_eq!(ev.len(), 88);
        assert_eq!(s.st.ids.len(), 512);
        // Young ids beyond 512 stay, up to the hard cap.
        let mut st = State::default();
        for i in 0..5000u64 {
            st.ids.push(IdEntry { id: ulid(i), seq: i + 1, recv_ms: 1, orphaned: false, has_accepted: true, has_final: i != 0, has_cmd: false, verb: None, actor: None });
        }
        st.evict(2);
        assert_eq!(st.ids.len(), ID_CACHE_HARD);
        // The in-process one (no final, not orphaned) is never evicted.
        assert_eq!(st.ids[0].id, ulid(0));
    }

    #[test]
    fn rotate_sm_key_survives_a_crash_at_every_write() {
        let old = crate::keys::PiKey::from_seed(&[1; 32]).public();
        let new = crate::keys::PiKey::from_seed(&[2; 32]).public();
        let pairing = Pairing { car: "c1".into(), vin_h: "0123456789abcdef".into(), sm_pub: old };
        // Fail the 1st, 2nd and 3rd write of the rotation, then reopen.
        for fail_at in 1..=4usize {
            let d = tempfile::tempdir().unwrap();
            let root = d.path().join("c");
            let mut s = Store::open(StateDir::new(&root, None).unwrap(), 0).unwrap();
            s.set_pairing(Some(pairing.clone())).unwrap();
            s.set_settings(Settings { master_on: true, ..Settings::default() }).unwrap();
            s.record_received(&old.kid(), ulid(1), 7, 10, None, None).unwrap();
            drop(s);
            // A plain reopen first, so the hooked one below writes nothing itself.
            drop(Store::open(StateDir::new(&root, None).unwrap(), 20).unwrap());
            let writes = Arc::new(AtomicUsize::new(0));
            let w = writes.clone();
            let hook: PreWrite = Arc::new(move || {
                if w.fetch_add(1, Ordering::SeqCst) + 1 == fail_at { Err(io::Error::other("crash")) } else { Ok(()) }
            });
            let mut s = Store::open(StateDir::new(&root, Some(hook)).unwrap(), 20).unwrap();
            let r = s.rotate_sm_key(new);
            assert_eq!(r.is_ok(), fail_at == 4, "fail_at {fail_at}");
            drop(s);
            let s = Store::open(StateDir::new(&root, None).unwrap(), 30).unwrap();
            let p = s.pairing().unwrap();
            // Whatever is pinned has a last_seq; the rest of the state is kept.
            let pinned = p.sm_kid();
            assert!(s.st.last_seq.contains_key(&pinned), "fail_at {fail_at}");
            assert_eq!(p.sm_pub == new, fail_at >= 3, "fail_at {fail_at}");
            if p.sm_pub == new {
                assert_eq!(s.last_seq(&pinned), 0);
            } else {
                assert_eq!(s.last_seq(&pinned), 7);
            }
            assert_eq!(s.st.last_seq.contains_key(&old.kid()), fail_at < 4);
            assert!(s.settings().master_on);
            assert_eq!(s.id_state(&ulid(1)), Some(IdState::Orphaned));
        }
        // The same key changes nothing; unpaired is refused.
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(StateDir::new(d.path().join("c"), None).unwrap(), 0).unwrap();
        assert!(matches!(s.rotate_sm_key(new), Err(StateError::NotPaired)));
        s.set_pairing(Some(pairing.clone())).unwrap();
        s.rotate_sm_key(old).unwrap();
        assert_eq!(s.pairing().unwrap().sm_pub, old);
    }

    #[test]
    fn relock_seconds_default_and_range() {
        let parse = |j: &str| Settings::from_obj(&json::parse_object(j.as_bytes(), &ParseOptions::PAYLOAD).unwrap());
        let base = r#"{"v":1,"master_on":false,"groups":[],"opening_per_h":3"#;
        assert_eq!(parse(&format!("{base}}}")).unwrap().relock_s, RELOCK_DEFAULT_S, "piece 2 file");
        assert_eq!(parse(&format!(r#"{base},"relock_s":30}}"#)).unwrap().relock_s, 30);
        assert_eq!(parse(&format!(r#"{base},"relock_s":300}}"#)).unwrap().relock_s, 300);
        for bad in ["29", "301", "null", "\"60\""] {
            assert!(parse(&format!(r#"{base},"relock_s":{bad}}}"#)).is_none(), "{bad}");
        }
        let s = Settings { relock_s: 45, ..Settings::default() };
        let back = Settings::from_obj(&json::parse_object(&s.to_bytes(), &ParseOptions::PAYLOAD).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    fn parse_settings(j: &str) -> Option<Settings> {
        Settings::from_obj(&json::parse_object(j.as_bytes(), &ParseOptions::PAYLOAD).unwrap())
    }

    /// Settings of test.59 to test.61: 3 was the default and becomes "No
    /// limit"; 0, 1 and 2 were set by hand and stay; the rest survives.
    #[test]
    fn settings_of_older_versions_are_read() {
        for (old, want) in [(3, None), (0, Some(0)), (1, Some(1)), (2, Some(2))] {
            let j = format!(r#"{{"v":1,"master_on":true,"groups":["access","media"],"opening_per_h":{old},"relock_s":45}}"#);
            let s = parse_settings(&j).unwrap();
            assert_eq!(s.limits, Limits { opening_per_h: want, ..Limits::default() }, "{old}");
            assert!(s.master_on);
            assert_eq!(s.groups.iter().copied().collect::<Vec<_>>().len(), 2);
            assert_eq!(s.relock_s, 45);
            // Written back the very same: the older version still reads it.
            assert_eq!(String::from_utf8(s.to_bytes()).unwrap(), j);
        }
        assert!(parse_settings(r#"{"v":1,"master_on":true,"groups":[],"opening_per_h":4}"#).is_none());
    }

    /// What the reader of test.61 makes of `settings.json`: (master, openings
    /// per hour). `None`: it refuses the file, which also stops its heating.
    fn old_reader(b: &[u8]) -> Option<(bool, u64)> {
        let o = json::parse_object(b, &ParseOptions::PAYLOAD).unwrap();
        o.only_keys(&["v", "master_on", "groups", "opening_per_h", "relock_s"]).ok()?;
        (o.get("v")? == &Value::Int(1)).then_some(())?;
        for g in o.get("groups")?.as_arr()? {
            Group::parse(g.as_str()?).filter(|g| Group::SWITCHABLE.contains(g))?;
        }
        o.get("relock_s")?.as_u64().filter(|n| (30..=300).contains(n))?;
        Some((o.get("master_on")?.as_bool()?, o.get("opening_per_h")?.as_u64().filter(|n| *n <= 3)?))
    }

    fn pair_as(seed: u8) -> Pairing {
        let sm_pub = crate::keys::PiKey::from_seed(&[seed; 32]).public();
        Pairing { car: "c1".into(), vin_h: "0123456789abcdef".into(), sm_pub }
    }

    fn on(limits: Limits) -> Settings {
        Settings { master_on: true, groups: [Group::Access].into(), limits, relock_s: 45 }
    }

    fn reopen(root: &Path) -> Store {
        Store::open(StateDir::new(root, None).unwrap(), 0).unwrap()
    }

    /// An older version must read the file (else it also stops its own battery
    /// heating), never allow more openings, and have control off when it does
    /// not know a set limit.
    #[test]
    fn limits_round_trip_and_an_older_version_fails_safe() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("c");
        let mut s = reopen(&root);
        s.set_pairing(Some(pair_as(1))).unwrap();
        let vals = [None, Some(0), Some(2), Some(3), Some(100)];
        for opening_per_h in vals {
            for risky_per_h in vals {
                for all_per_min in [None, Some(1), Some(100)] {
                    let limits = Limits { opening_per_h, risky_per_h, all_per_min };
                    for master_on in [true, false] {
                        let want = Settings { master_on, ..on(limits) };
                        s.set_settings(want.clone()).unwrap();
                        assert_eq!(reopen(&root).settings(), &want);
                        let (old_on, n) = old_reader(&fs::read(root.join(SETTINGS)).unwrap()).expect("readable");
                        let plain = risky_per_h.is_none() && all_per_min.is_none() && opening_per_h.is_none_or(|n| n < 3);
                        assert_eq!(old_on, master_on && plain, "{limits:?}");
                        assert_eq!(root.join(LIMITS).exists(), !plain);
                        assert!([opening_per_h, risky_per_h].iter().flatten().all(|x| n <= u64::from(*x)), "{limits:?}");
                    }
                }
            }
        }
    }

    /// Back from an older version that wrote `settings.json`: its switch holds,
    /// the limits stay, and the tighter opening limit.
    #[test]
    fn what_an_older_version_changed_is_not_undone() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("c");
        let limits = Limits { opening_per_h: Some(20), risky_per_h: Some(30), all_per_min: None };
        let mut s = reopen(&root);
        s.set_pairing(Some(pair_as(1))).unwrap();
        let old_wrote = |s: &mut Store, master: bool, groups: &str, n: u32| {
            s.set_settings(on(limits)).unwrap();
            let j = format!(r#"{{"v":1,"master_on":{master},"groups":[{groups}],"opening_per_h":{n},"relock_s":45}}"#);
            fs::write(root.join(SETTINGS), j).unwrap();
            reopen(&root).settings().clone()
        };
        s.set_settings(on(limits)).unwrap();
        assert_eq!(reopen(&root).settings(), &on(limits), "nothing changed");
        // On and off again: the very same values, but the owner's "off" holds.
        let r = old_wrote(&mut s, false, r#""access""#, 3);
        assert_eq!(r, Settings { master_on: false, ..on(limits) });
        let r = old_wrote(&mut s, false, r#""access","media""#, 3);
        assert_eq!((r.master_on, r.limits, r.groups.len()), (false, limits, 2));
        assert!(old_wrote(&mut s, true, r#""access""#, 3).master_on);
        let r = old_wrote(&mut s, true, r#""access""#, 1);
        assert_eq!(r.limits, Limits { opening_per_h: Some(1), ..limits });
        // Another SM key was paired there.
        s.set_settings(on(limits)).unwrap();
        fs::write(root.join(PAIRING), pair_as(2).to_bytes()).unwrap();
        let r = reopen(&root).settings().clone();
        assert_eq!((r.master_on, r.limits), (false, limits));
        // Its reset leaves only `limits.json`, which alone means nothing.
        fs::remove_file(root.join(SETTINGS)).unwrap();
        assert_eq!(reopen(&root).settings(), &Settings::default());
    }

    /// A crash at any write of a save: control is never on when it was off
    /// before and after, nor on without the limits of either side.
    #[test]
    fn a_crash_between_the_two_files_is_safe() {
        let a = Limits { risky_per_h: Some(5), ..Limits::default() };
        let b = Limits { opening_per_h: Some(1), all_per_min: Some(9), ..Limits::default() };
        let all: Vec<Settings> = [Limits::default(), a, b, Limits { opening_per_h: Some(1), ..Limits::default() }]
            .into_iter()
            .flat_map(|l| [on(l), Settings { master_on: false, ..on(l) }])
            .collect();
        for from in &all {
            for to in &all {
                let d = tempfile::tempdir().unwrap();
                let root = d.path().join("c");
                let mut s = reopen(&root);
                s.set_pairing(Some(pair_as(1))).unwrap();
                s.set_settings(from.clone()).unwrap();
                let n = Arc::new(AtomicUsize::new(0));
                let hook: PreWrite =
                    Arc::new(move || if n.fetch_add(1, Ordering::SeqCst) == 1 { Err(io::Error::other("crash")) } else { Ok(()) });
                s.dir = StateDir::new(&root, Some(hook)).unwrap();
                let done = s.set_settings(to.clone()).is_ok();
                let got = reopen(&root).settings().clone();
                if done {
                    assert_eq!(&got, to);
                    continue;
                }
                assert!(!got.master_on || from.master_on || to.master_on, "{from:?} {to:?} {got:?}");
                let holds = |l: &Limits| {
                    let le = |g: Option<u32>, w: Option<u32>| w.is_none_or(|w| g.is_some_and(|g| g <= w));
                    le(got.limits.opening_per_h, l.opening_per_h)
                        && le(got.limits.risky_per_h, l.risky_per_h)
                        && le(got.limits.all_per_min, l.all_per_min)
                };
                assert!(!got.master_on || holds(&from.limits) || holds(&to.limits), "{from:?} {to:?} {got:?}");
            }
        }
    }

    /// A pairing, unpair or rotation with a `limits.json`.
    #[test]
    fn limits_file_over_pairing_and_rotation() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("c");
        let limits = Limits { all_per_min: Some(9), ..Limits::default() };
        let mut s = reopen(&root);
        s.set_pairing(Some(pair_as(1))).unwrap();
        s.set_settings(on(limits)).unwrap();
        s.rotate_sm_key(pair_as(2).sm_pub).unwrap();
        assert_eq!(reopen(&root).settings(), &on(limits), "a rotation keeps the switch");
        // Unpaired by an older version with no group on: the file still says on.
        s.set_settings(Settings { groups: BTreeSet::new(), ..on(limits) }).unwrap();
        fs::remove_file(root.join(PAIRING)).unwrap();
        let mut s = reopen(&root);
        assert!(!s.settings().master_on);
        s.set_pairing(Some(pair_as(2))).unwrap();
        assert!(!reopen(&root).settings().master_on, "a pairing starts with control off");
        s.set_settings(on(limits)).unwrap();
        s.unpair().unwrap();
        s.set_pairing(Some(pair_as(2))).unwrap();
        let r = reopen(&root).settings().clone();
        assert_eq!((r.master_on, r.groups.len(), r.limits), (false, 0, limits));
    }

    #[test]
    fn damaged_limits_are_refused() {
        let f = |x: &str| {
            let j = format!(r#"{{"v":1,"master_on":true,"settings":"","sm_kid":""{x}}}"#);
            LimitsFile::from_obj(&json::parse_object(j.as_bytes(), &ParseOptions::PAYLOAD).unwrap())
        };
        assert_eq!(f(r#","opening_per_h":20"#).unwrap().limits.opening_per_h, Some(20));
        for x in [
            r#","opening_per_h":101"#,
            r#","risky_per_h":101"#,
            r#","all_per_min":0"#,
            r#","all_per_min":101"#,
            r#","risky_per_h":"5""#,
            r#","risky_per_h":null"#,
            r#","other":5"#,
        ] {
            assert!(f(x).is_none(), "{x}");
        }
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("c");
        let mut s = reopen(&root);
        let bad = Settings { limits: Limits { all_per_min: Some(0), ..Limits::default() }, ..Settings::default() };
        assert!(matches!(s.set_settings(bad), Err(StateError::Limits)));
        assert_eq!(s.settings(), &Settings::default());
        s.set_settings(on(Limits { all_per_min: Some(1), ..Limits::default() })).unwrap();
        fs::write(root.join(LIMITS), b"{}").unwrap();
        let r = Store::open(StateDir::new(&root, None).unwrap(), 0);
        assert!(matches!(r, Err(StateError::Corrupt(LIMITS))));
    }

    /// The most `state.json` can hold: what one flood can make each write.
    #[test]
    fn a_flood_cannot_grow_the_state_without_bound() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(StateDir::new(d.path().join("c"), None).unwrap(), 0).unwrap();
        let t = 1_765_390_000_000;
        for i in 0..6000u64 {
            let id = ulid(t + i);
            s.st.ids.push(IdEntry {
                id,
                seq: json::MAX_SAFE as u64,
                recv_ms: t,
                orphaned: true,
                has_accepted: true,
                has_final: true,
                has_cmd: true,
                verb: Some("v".repeat(32)),
                actor: Some("u-0123456789ab".into()),
            });
            s.st.idem.push((format!("{i:032x}"), id, t));
            s.st.caps.record(&Bucket::ALL, t);
        }
        // One more through the real path.
        let id = ulid(t + 6000);
        s.record_received("kid", id, 7, t, None, None).unwrap();
        s.record_accept(&Bucket::ALL, Some(&"f".repeat(32)), id, t).unwrap();
        assert_eq!(s.st.ids.len(), ID_CACHE_HARD);
        assert_eq!(s.st.idem.len(), IDEM_HARD);
        assert_eq!(s.idem_dup(&"f".repeat(32), &ulid(1), t), Some(id), "the newest record is kept");
        assert_eq!(s.idem_dup(&format!("{:032x}", 5999), &ulid(1), t), Some(ulid(t + 5999)));
        let len = s.st.to_bytes().len();
        assert!(len < 1_200_000, "{len}");
    }

    /// A system verb's count costs no write of its own while no per-minute
    /// limit is set; with one set it is saved at once.
    #[test]
    fn a_system_verb_is_counted_without_a_write_until_a_limit_is_set() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("c");
        let saved = |t| Store::open(StateDir::new(&root, None).unwrap(), t).unwrap().caps().used(Bucket::All, t);
        let mut s = Store::open(StateDir::new(&root, None).unwrap(), 0).unwrap();
        s.record_accept(&[Bucket::All], None, ulid(1), 1000).unwrap();
        assert_eq!((s.caps().used(Bucket::All, 1000), saved(1000)), (1, 0));
        // The next write of any kind saves it too.
        s.record_received("kid", ulid(2), 1, 1000, None, None).unwrap();
        assert_eq!(saved(1000), 1);
        s.set_settings(Settings { limits: Limits { all_per_min: Some(5), ..Limits::default() }, ..Settings::default() }).unwrap();
        s.record_accept(&[Bucket::All], None, ulid(2), 1000).unwrap();
        assert_eq!(saved(1000), 2);
    }

    #[test]
    fn settings_pairing_carcodes_persist() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("c");
        let mut s = Store::open(StateDir::new(&root, None).unwrap(), 0).unwrap();
        assert_eq!(s.settings(), &Settings::default());
        assert!(!s.settings().master_on);
        assert!(!s.settings().allows(Group::Basic));
        assert!(s.settings().allows(Group::System));
        let pk = crate::keys::PiKey::from_seed(&[1; 32]).public();
        s.set_pairing(Some(Pairing { car: "c1".into(), vin_h: "0123456789abcdef".into(), sm_pub: pk })).unwrap();
        let mut st = Settings { master_on: true, ..Settings::default() };
        st.groups.insert(Group::Schedules);
        s.set_settings(st.clone()).unwrap();
        assert!(!s.settings().allows(Group::Basic));
        st.groups.insert(Group::Media);
        s.set_settings(st.clone()).unwrap();
        assert!(s.settings().allows(Group::Basic));
        let p = s.carcodes().begin_enrol("A", [1, 2, 3, 4], *b"12345678901234567890").unwrap();
        assert_eq!(s.enrol_finish(p, "287082", 59_000).unwrap(), "cc-01020304");
        s.set_car_code_required(true).unwrap();
        drop(s);
        let s = Store::open(StateDir::new(&root, None).unwrap(), 0).unwrap();
        assert_eq!(s.settings(), &st);
        assert_eq!(s.pairing().unwrap().car, "c1");
        assert!(s.carcodes().required);
        assert_eq!(s.slot_use("cc-01020304").last_step, Some(1));
        assert_eq!(fs::metadata(root.join(CARCODES)).unwrap().mode() & 0o777, 0o600);
    }
}
