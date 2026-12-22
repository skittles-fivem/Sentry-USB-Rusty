//! Piece 4: the Pi's one schedule store (S.2, I.9, design P4.2).
//!
//! The owner's data stays where it always was (warm-up settings in
//! `sentryusb.conf`, battery-heat schedules in their own file, the car's lists
//! in the car). This store keeps only the sync state in the control folder
//! (`sched/sync.json`, written atomically with fsync): the list version `ver`,
//! the publish counter `n`, each item's `ver`/`origin`/`at_ms`, the last
//! recorded wire fields of every item (the Pi items' snapshot and the car
//! copy), the B.1a `bh` high-water mark and the car read state.
//!
//! `ver` goes up by 1 on every change of the item set or of an item's wire
//! fields (any origin, shared or not), on a sharing change and on a zone
//! change. `n` goes up by 1 on every `sched` built. Both only go forward,
//! except at a pairing or an unpair (`reset_counters`, I.9/Q31).
//!
//! Every recorded change is reported to the service (`Hooks`): while paired
//! it appends the D.8 `sched` entry, then a publish is asked for. The hook
//! runs under the store lock, after `sync.json` is on disk, so the log entry
//! is always written before that `ver` can be published.

pub(crate) mod tz;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use sentryusb_carlink::encoding::ItemId;
use sentryusb_carlink::payload::{CarRead, CarReadState, ItemBody, Origin, Sched, SchedItem, WarmupLive};
use sentryusb_carlink::registry::SchedArgs;
use sentryusb_carlink::sched::{self as helpers, RawCarItem};
use serde::{Deserialize, Serialize};

/// The store's file, in `<state root>/sched/`.
pub(crate) const SYNC_FILE: &str = "sync.json";
pub(crate) const DIR: &str = "sched";

/// Where the Pi's own items come from (the two data files, read from the
/// runners' in-memory copies), and the Pi's zone. Tests use [`FakeSources`].
pub(crate) trait PiSources: Send + Sync {
    /// Every publishable Pi item: the valid `bh-` items and `wu`.
    fn pi_items(&self) -> Vec<(ItemId, ItemBody)>;
    /// Every `bh` id in the battery-heat file (for the B.1a mark).
    fn bh_ids(&self) -> Vec<u64>;
    /// The Pi's IANA zone name, when it can be named.
    fn tz(&self) -> Option<String>;
    /// Raise the runners' `bh` high-water mark to `mark`.
    fn set_bh_mark(&self, _mark: u64) {}
    /// A Sentry Mate MQTT broker URL is saved on the Pi (the S.3 precondition
    /// of `start_below_dc` and `warmup-set on:true`).
    fn broker_configured(&self) -> bool;
    /// Apply one Pi-only S command to the Pi's own data file (fsync'd), under
    /// the store's lock (S.3 step 1). Returns the item it changed (a new
    /// `bh-` id for an add). `Err` is an internal failure: nothing written.
    fn apply(&self, args: &SchedArgs) -> Result<ItemId, String>;
    /// S.2 v1.3 (Q108): how many stored battery-heat schedules are left out
    /// of `items` (they fail S.3, or come after the first 20 valid ones by
    /// id). Never run; shown on the Pi page as "Needs fixing".
    fn pi_invalid(&self) -> u64 {
        0
    }
}

/// Why the store refused a Sentry Mate edit (S.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SmRefusal {
    /// `refused`/`changed_on_pi` with `sched:{ver, item}`.
    Conflict { ver: u64, item: ItemId },
    /// `refused`/`bad_args` (`base_version` above the Pi's `ver`).
    BadArgs,
    /// `refused`/`precondition` with this text.
    Precondition(&'static str),
    /// `failed`/`internal` (nothing written).
    Failed(String),
}

/// Why a car edit from the Pi's own page ends before anything is read or
/// sent (S.3 step 2 with the page's list `ver`, E.2, Q106).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageRefusal {
    /// The item changed or is gone since the page loaded, or the list was
    /// reset (a re-pair): the page reloads. `ver`: the list `ver` now.
    Changed { ver: u64 },
    /// "Too many schedules" (64 items in all).
    TooMany,
}

/// S.3 precondition texts.
pub(crate) const TOO_MANY: &str = "Too many schedules";
pub(crate) const NEED_BROKER_BH: &str = "Start-below needs the Sentry Mate connection on the Pi";
pub(crate) const NEED_BROKER_WU: &str = "Set up the Sentry Mate connection on the Pi first";
/// At most this many `battery_heat` items (S.2).
pub(crate) const BH_MAX: usize = 20;
/// An unconfirmed car write is dropped after this long (S.3 step 2).
const UNCONFIRMED_MS: u64 = 30 * 60_000;

/// The target item of an S edit verb (None for an add).
pub(crate) fn target(args: &SchedArgs) -> Option<ItemId> {
    match args {
        SchedArgs::Add { .. } => None,
        SchedArgs::Edit { item, .. } | SchedArgs::Delete { item, .. } => Some(*item),
        SchedArgs::WarmupSet { .. } => Some(ItemId::Warmup),
    }
}

fn base_version(args: &SchedArgs) -> u64 {
    match args {
        SchedArgs::Add { base_version, .. }
        | SchedArgs::Edit { base_version, .. }
        | SchedArgs::Delete { base_version, .. }
        | SchedArgs::WarmupSet { base_version, .. } => *base_version,
    }
}

/// The S.3 conflict rule on a store state.
fn conflict_in(f: &SyncFile, args: &SchedArgs) -> Result<(), SmRefusal> {
    if base_version(args) > f.ver {
        return Err(SmRefusal::BadArgs);
    }
    let Some(item) = target(args) else { return Ok(()) };
    match f.items.get(&item.to_string()) {
        Some(i) if i.ver <= base_version(args) => Ok(()),
        _ => Err(SmRefusal::Conflict { ver: f.ver, item }),
    }
}

/// The S.3 add limits: at most 20 `battery_heat` items (the `hidden` ones
/// of `pi_invalid` included, Q108) and 64 items in all.
fn too_many(f: &SyncFile, args: &SchedArgs, hidden: u64) -> bool {
    let SchedArgs::Add { body, .. } = args else { return false };
    let bh = f.items.keys().filter(|k| k.starts_with("bh-")).count() + usize::try_from(hidden).unwrap_or(usize::MAX);
    f.items.len() >= sentryusb_carlink::payload::SCHED_ITEMS_MAX || (matches!(body, ItemBody::BatteryHeat { .. }) && bh >= BH_MAX)
}

/// The broker precondition (S.3): `start_below_dc` on a `battery_heat` add or
/// edit, or `warmup-set on:true`, while no broker URL is saved.
fn needs_broker(args: &SchedArgs) -> Option<&'static str> {
    match args {
        SchedArgs::Add { body: ItemBody::BatteryHeat { start_below_dc: Some(_), .. }, .. }
        | SchedArgs::Edit { body: ItemBody::BatteryHeat { start_below_dc: Some(_), .. }, .. } => Some(NEED_BROKER_BH),
        SchedArgs::WarmupSet { body: ItemBody::Warmup { on: true, .. }, .. } => Some(NEED_BROKER_WU),
        _ => None,
    }
}

/// An unconfirmed car write (S.3 step 2), persisted in `sync.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Unconfirmed {
    item: String,
    origin: String,
    /// The written item's S.2 normalised fields; None for a delete.
    fields: Option<serde_json::Value>,
    written_ms: u64,
}

/// What the store tells the service about a recorded change.
pub(crate) struct Change {
    pub ver: u64,
    pub origin: Origin,
    pub items_changed: Vec<ItemId>,
    pub at_ms: u64,
}

pub(crate) trait Hooks: Send + Sync {
    /// A new `ver` is on disk: log it (while paired) and ask for a publish.
    fn changed(&self, c: &Change);
}

/// What the status needs from the store, shared with the core (a leaf lock:
/// the core reads it under its own lock and never takes the store's).
#[derive(Debug, Clone, Default)]
pub(crate) struct SchedInfo {
    /// The Pi cannot name its zone: the `schedules` group counts as off.
    pub tz_unknown: bool,
    /// The `ver` of the last `sched` built while shared.
    pub sched_ver: Option<u64>,
    /// The warm-up's live state (S.5), refreshed every second.
    pub warmup: Option<WarmupLive>,
    /// The `pi_invalid` count of the last `sched` built (0 while not shared),
    /// so a change of the count alone is published (S.2, Q108).
    pub pi_invalid_built: Option<u64>,
}

/// The identity a `sched` carries (from the pairing).
pub(crate) struct Ident {
    pub car: String,
    pub vin_h: String,
    pub pi_kid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct StoredItem {
    #[serde(rename = "type")]
    ty: String,
    ver: u64,
    origin: String,
    at_ms: u64,
    /// The S.3 wire fields (canonical JSON of `ItemBody::to_fields`).
    fields: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
struct RawIds {
    #[serde(default)]
    charge: Vec<u64>,
    #[serde(default)]
    precond: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct CarCopy {
    state: String,
    #[serde(default)]
    ok_ms: Option<u64>,
    #[serde(default)]
    unaddressable: u64,
    #[serde(default)]
    raw_ids: RawIds,
}

impl Default for CarCopy {
    fn default() -> Self {
        CarCopy { state: "never".into(), ok_ms: None, unaddressable: 0, raw_ids: RawIds::default() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct SyncFile {
    v: u32,
    ver: u64,
    n: u64,
    origin: String,
    at_ms: u64,
    shared: bool,
    /// The last zone the Pi could name.
    tz: Option<String>,
    bh_mark: u64,
    /// Every item as last recorded, by wire id: the Pi items' snapshot and
    /// the car copy (S.2 normalised values).
    items: BTreeMap<String, StoredItem>,
    car: CarCopy,
    /// At most one car write whose read-back failed (S.3 step 2), kept for
    /// the S verbs (P4.7); dropped by the next complete read.
    #[serde(default)]
    unconfirmed: Option<serde_json::Value>,
    /// When the last `sched` was built (wall ms), for the page.
    #[serde(default)]
    sent_ms: Option<u64>,
}

impl SyncFile {
    fn first(now_ms: u64) -> SyncFile {
        SyncFile {
            v: 1,
            ver: 1,
            n: 0,
            origin: "pi".into(),
            at_ms: now_ms,
            shared: false,
            tz: None,
            bh_mark: 0,
            items: BTreeMap::new(),
            car: CarCopy::default(),
            unconfirmed: None,
            sent_ms: None,
        }
    }
}

fn is_pi(id: &ItemId) -> bool {
    matches!(id, ItemId::BatteryHeat(_) | ItemId::Warmup)
}

fn to_value(body: &ItemBody) -> serde_json::Value {
    serde_json::from_slice(&body.to_fields().to_bytes()).unwrap_or(serde_json::Value::Null)
}

fn from_value(ty: &str, v: &serde_json::Value) -> Option<ItemBody> {
    let bytes = serde_json::to_vec(v).ok()?;
    let o = sentryusb_carlink::json::parse_object(&bytes, &sentryusb_carlink::json::ParseOptions::PAYLOAD).ok()?;
    ItemBody::from_fields(ty, &o).ok()
}

/// A failure of the store (the change is not recorded; the next reconcile
/// records it).
#[derive(Debug)]
pub(crate) struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) struct State {
    file: SyncFile,
}

/// The schedule store. The state lock (`st`) is short and never held across
/// an await; [`SchedStore::edit`] is the S.3 step 1 lock that a car-item edit
/// (an S verb or the Pi page) holds across its fresh read, write and read-back.
pub(crate) struct SchedStore {
    dir: PathBuf,
    st: Mutex<State>,
    sources: Arc<dyn PiSources>,
    info: Arc<Mutex<SchedInfo>>,
    hooks: OnceLock<Box<dyn Hooks>>,
    pub(crate) edit: tokio::sync::Mutex<()>,
    /// Bumped (under [`SchedStore::edit`]) before every car write: a read
    /// taken without the edit lock is recorded only when no write started
    /// since it began ([`SchedStore::car_read_unless_written`]).
    write_gen: std::sync::atomic::AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The rows of the page's view (P4.12).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemMeta {
    pub ver: u64,
    pub origin: &'static str,
    pub at_ms: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncView {
    pub ver: u64,
    pub n: u64,
    pub shared: bool,
    pub tz: Option<String>,
    pub tz_unknown: bool,
    pub sent_ms: Option<u64>,
    pub car_read: CarReadView,
    pub items: BTreeMap<String, ItemMeta>,
    /// The id of an item whose car write is not read back yet.
    pub unconfirmed: Option<String>,
    /// Who made the latest version, and when (wall ms).
    pub origin: &'static str,
    pub at_ms: u64,
    /// Paired with Sentry Mate (set by the service; false from the bare store).
    pub paired: bool,
    /// Why the list is not shared, while it is not: `unpaired`,
    /// `control_off`, `group_off` or `tz_unknown` (set by the service).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_shared: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CarReadView {
    pub state: String,
    pub ok_ms: Option<u64>,
    pub unaddressable: u64,
}

fn origin_static(s: &str) -> &'static str {
    Origin::parse(s).map_or("pi", Origin::as_str)
}

impl SchedStore {
    /// Open (or start) the store in `<root>/sched`. A missing file is the first
    /// start of a build with this piece: `ver` 1, every item at `ver` 1,
    /// `origin:"pi"`, `n` 0. A file that cannot be read starts over the same
    /// way (it holds only counters; SM has `last_ver` above, so its mirror
    /// rule decides, S.4).
    pub(crate) fn open(root: &Path, now_ms: u64, sources: Arc<dyn PiSources>, info: Arc<Mutex<SchedInfo>>) -> SchedStore {
        let dir = root.join(DIR);
        let file = std::fs::read(dir.join(SYNC_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<SyncFile>(&b).ok())
            .filter(|f| f.v == 1 && f.items.values().all(|i| i.ver <= f.ver));
        let fresh = file.is_none();
        let mut file = file.unwrap_or_else(|| SyncFile::first(now_ms));
        // B.1a: the mark is at least the highest id in the battery-heat file.
        file.bh_mark = file.bh_mark.max(sources.bh_ids().into_iter().max().unwrap_or(0));
        sources.set_bh_mark(file.bh_mark);
        if fresh {
            for (id, body) in sources.pi_items() {
                file.items.insert(id.to_string(), StoredItem { ty: body.type_name().into(), ver: 1, origin: "pi".into(), at_ms: now_ms, fields: to_value(&body) });
            }
            file.tz = sources.tz();
        }
        lock(&info).tz_unknown = sources.tz().is_none();
        let store = SchedStore { dir, st: Mutex::new(State { file }), sources, info, hooks: OnceLock::new(), edit: tokio::sync::Mutex::new(()), write_gen: std::sync::atomic::AtomicU64::new(0) };
        {
            let mut st = lock(&store.st);
            if fresh {
                if let Err(e) = store.save(&st.file) {
                    tracing::warn!("schedule store: could not save {SYNC_FILE}: {e}");
                }
            }
            // I.9: a crash between a data write and the counters, a restored
            // backup or a hand edit is one `pi` change now.
            let _ = store.reconcile_locked(&mut st, Origin::Pi, now_ms);
        }
        store
    }

    /// The service's hooks (set once, when the service is built).
    pub(crate) fn set_hooks(&self, h: Box<dyn Hooks>) {
        let _ = self.hooks.set(h);
    }

    fn save(&self, f: &SyncFile) -> Result<(), StoreError> {
        std::fs::create_dir_all(&self.dir).map_err(|e| StoreError(e.to_string()))?;
        let bytes = serde_json::to_vec(f).map_err(|e| StoreError(e.to_string()))?;
        sentryusb_carlink::fsutil::write_atomic(&self.dir, SYNC_FILE, &bytes, 0o600).map_err(|e| StoreError(e.to_string()))
    }

    fn items_of(f: &SyncFile, pick: impl Fn(&ItemId) -> bool) -> Vec<(ItemId, ItemBody)> {
        f.items
            .iter()
            .filter_map(|(k, v)| {
                let id = ItemId::parse(k).ok()?;
                pick(&id).then_some(())?;
                Some((id, from_value(&v.ty, &v.fields)?))
            })
            .collect()
    }

    /// Record `new` as the whole set of the items `pick` selects, with
    /// `origin`: one new `ver` when anything differs (S.2 `body_equal`).
    /// Only the added and changed items take the new meta; removed ids go.
    /// An item equal within tolerance keeps its stored values.
    fn record(
        &self,
        st: &mut State,
        new: Vec<(ItemId, ItemBody)>,
        pick: impl Fn(&ItemId) -> bool,
        origin: Origin,
        now_ms: u64,
        extra: impl FnOnce(&mut SyncFile),
    ) -> Result<Option<u64>, StoreError> {
        let old = Self::items_of(&st.file, &pick);
        // A stored item that no longer parses counts as different.
        let stored_ids: Vec<String> = st.file.items.keys().filter(|k| ItemId::parse(k).is_ok_and(|i| pick(&i))).cloned().collect();
        let mut changed = helpers::items_changed(&old, &new);
        for k in &stored_ids {
            if let Ok(id) = ItemId::parse(k) {
                if !old.iter().any(|(i, _)| *i == id) && !changed.contains(&id) {
                    changed.push(id);
                }
            }
        }
        changed.sort_by_key(helpers::wire_rank);
        let mut next = st.file.clone();
        extra(&mut next);
        if changed.is_empty() {
            if next != st.file {
                self.save(&next)?;
                st.file = next;
            }
            return Ok(None);
        }
        next.ver += 1;
        next.origin = origin.as_str().into();
        next.at_ms = now_ms;
        for id in &changed {
            let key = id.to_string();
            match new.iter().find(|(i, _)| i == id) {
                Some((_, body)) => {
                    next.items.insert(
                        key,
                        StoredItem { ty: body.type_name().into(), ver: next.ver, origin: origin.as_str().into(), at_ms: now_ms, fields: to_value(body) },
                    );
                }
                None => {
                    next.items.remove(&key);
                }
            }
        }
        if let Some(m) = self.mark_now() {
            next.bh_mark = next.bh_mark.max(m);
        }
        self.save(&next)?;
        st.file = next;
        let c = Change { ver: st.file.ver, origin, items_changed: changed, at_ms: now_ms };
        if let Some(h) = self.hooks.get() {
            h.changed(&c);
        }
        Ok(Some(c.ver))
    }

    fn mark_now(&self) -> Option<u64> {
        self.sources.bh_ids().into_iter().max()
    }

    fn reconcile_locked(&self, st: &mut State, origin: Origin, now_ms: u64) -> Result<Option<u64>, StoreError> {
        let pi = self.sources.pi_items();
        self.record(st, pi, is_pi, origin, now_ms, |_| {})
    }

    /// Record any difference between the Pi's data files and the snapshot as
    /// one `ver` with `origin:"pi"` (I.9: run at start, before every publish,
    /// and every second by the service, so no Pi change is ever missed).
    pub(crate) fn reconcile_pi(&self, now_ms: u64) -> Option<u64> {
        let mut st = lock(&self.st);
        match self.reconcile_locked(&mut st, Origin::Pi, now_ms) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("schedule store: could not record a change: {e}");
                None
            }
        }
    }

    /// Run `f` (which changes a Pi data file and fsyncs it), then record the
    /// difference as one new `ver` with `origin` (S.3 step 1, I.9 order: data,
    /// counters, log, publish). Returns `f`'s result and the new `ver`.
    pub(crate) fn pi_change<T, E>(&self, origin: Origin, now_ms: u64, f: impl FnOnce() -> Result<T, E>) -> Result<(T, Option<u64>), E> {
        let mut st = lock(&self.st);
        let t = f()?;
        let v = match self.reconcile_locked(&mut st, origin, now_ms) {
            Ok(v) => v,
            Err(e) => {
                // The data is written; the next reconcile records it.
                tracing::warn!("schedule store: could not record a change: {e}");
                None
            }
        };
        Ok((t, v))
    }

    /// A complete read of the car's two schedule lists (P4.5): normalise
    /// (S.2), keep the raw ids (hidden items included, for B.1a), and record
    /// the differences with `origin:"car"`. Missing items are removed.
    pub(crate) fn car_read(&self, raw: &[RawCarItem], now_ms: u64) -> Option<u64> {
        // S.3 step 2: a complete read that shows exactly the unconfirmed write
        // records it with the writer's origin (the car's own changes first).
        let unc = {
            let mut st = lock(&self.st);
            let u = st.file.unconfirmed.take();
            if u.is_some() {
                let next = st.file.clone();
                if let Err(e) = self.save(&next) {
                    tracing::warn!("schedule store: could not save {SYNC_FILE}: {e}");
                }
            }
            u.and_then(|v| serde_json::from_value::<Unconfirmed>(v).ok()).filter(|u| now_ms.saturating_sub(u.written_ms) <= UNCONFIRMED_MS)
        };
        if let Some(u) = unc
            && let (Ok(item), Some(origin)) = (ItemId::parse(&u.item), Origin::parse(&u.origin))
        {
            let ty = item.item_type();
            let found = raw.iter().filter_map(|r| helpers::normalise_car_item(r).ok()).find(|(i, _)| *i == item).map(|(_, b)| b);
            let want = u.fields.as_ref().and_then(|f| from_value(ty, f));
            let shows = match (found, want, &u.fields) {
                (None, _, None) => true,
                (Some(got), Some(want), Some(_)) => helpers::body_equal(&got, &want),
                _ => false,
            };
            if shows {
                return self.car_write_read_back(raw, item, origin, now_ms);
            }
        }
        self.car_read_plain(raw, now_ms)
    }

    /// The car-write generation now: taken before a read that does not hold
    /// [`SchedStore::edit`].
    pub(crate) fn write_gen(&self) -> u64 {
        self.write_gen.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A car write is about to be sent (call with [`SchedStore::edit`] held):
    /// reads begun before it are stale once it lands.
    pub(crate) fn begin_write(&self) {
        self.write_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// [`SchedStore::car_read`] for a read taken without the edit lock (the
    /// Pi page's list): dropped when a car write started after `since` was
    /// taken, so an older snapshot never lands over that write's read-back
    /// (nor takes its unconfirmed write). `None`: dropped.
    pub(crate) fn car_read_unless_written(&self, since: u64, raw: &[RawCarItem], now_ms: u64) -> Option<Option<u64>> {
        let _edit = self.edit.try_lock().ok()?;
        (self.write_gen() == since).then(|| self.car_read(raw, now_ms))
    }

    /// Persist a car write whose read-back failed (S.3 step 2); `fields`: the
    /// written item's normalised fields, None for a delete.
    pub(crate) fn set_unconfirmed(&self, item: ItemId, origin: Origin, fields: Option<&ItemBody>, now_ms: u64) {
        let mut st = lock(&self.st);
        let mut next = st.file.clone();
        let u = Unconfirmed { item: item.to_string(), origin: origin.as_str().into(), fields: fields.map(to_value), written_ms: now_ms };
        next.unconfirmed = serde_json::to_value(u).ok();
        match self.save(&next) {
            Ok(()) => st.file = next,
            Err(e) => tracing::warn!("schedule store: could not save an unconfirmed write: {e}"),
        }
    }

    /// The S.3 conflict rule now (the car-item verbs run it again under
    /// [`SchedStore::edit`] after their fresh read).
    pub(crate) fn conflict(&self, args: &SchedArgs) -> Result<(), SmRefusal> {
        let st = lock(&self.st);
        conflict_in(&st.file, args)?;
        if too_many(&st.file, args, self.sources.pi_invalid()) {
            return Err(SmRefusal::Precondition(TOO_MANY));
        }
        Ok(())
    }

    /// The conflict rule and the add limit for a car edit from the Pi's own
    /// page (Q106): `page_ver` is the list `ver` the page was loaded with,
    /// `target` the item edited or deleted (None: an add). An item the car
    /// has but S.2 cannot address (only in the car copy's raw ids) has no
    /// version of its own and passes; one that is gone is changed.
    pub(crate) fn page_conflict(&self, page_ver: u64, target: Option<ItemId>) -> Result<(), PageRefusal> {
        let st = lock(&self.st);
        let f = &st.file;
        let changed = PageRefusal::Changed { ver: f.ver };
        if page_ver > f.ver {
            return Err(changed);
        }
        // The 64-item cap is the shared list's (S.2): an owner who never
        // pairs (nothing shared) adds car schedules up to the car's own limit,
        // as before v1.3.
        let Some(item) = target else {
            return if f.shared && f.items.len() >= sentryusb_carlink::payload::SCHED_ITEMS_MAX { Err(PageRefusal::TooMany) } else { Ok(()) };
        };
        match f.items.get(&item.to_string()) {
            Some(i) if i.ver <= page_ver => Ok(()),
            Some(_) => Err(changed),
            None => {
                let raw = match item {
                    ItemId::Charge(id) => f.car.raw_ids.charge.contains(&id),
                    ItemId::Precond(id) => f.car.raw_ids.precond.contains(&id),
                    _ => false,
                };
                if raw { Ok(()) } else { Err(changed) }
            }
        }
    }

    /// A Pi-only S command from the schedule-store queue (S.3 step 1), all
    /// under the store's lock: record any pending Pi change, the conflict
    /// rule, the add limits, the broker precondition, apply (data file,
    /// fsync), then one new `ver` with `origin:"sm"` (its `sched` log entry
    /// written by the hook). Returns the item and the `ver` that holds it.
    pub(crate) fn sm_apply(&self, args: &SchedArgs, now_ms: u64) -> Result<(ItemId, u64), SmRefusal> {
        let mut st = lock(&self.st);
        if let Err(e) = self.reconcile_locked(&mut st, Origin::Pi, now_ms) {
            return Err(SmRefusal::Failed(e.0));
        }
        conflict_in(&st.file, args)?;
        if too_many(&st.file, args, self.sources.pi_invalid()) {
            return Err(SmRefusal::Precondition(TOO_MANY));
        }
        if let Some(msg) = needs_broker(args)
            && !self.sources.broker_configured()
        {
            return Err(SmRefusal::Precondition(msg));
        }
        let item = self.sources.apply(args).map_err(SmRefusal::Failed)?;
        let ver = match self.reconcile_locked(&mut st, Origin::Sm, now_ms) {
            Ok(v) => v.unwrap_or(st.file.ver),
            // The data is written; the next reconcile records it (as `pi`).
            Err(e) => return Err(SmRefusal::Failed(format!("the change was saved but not recorded: {}", e.0))),
        };
        Ok((item, ver))
    }

    /// A complete read with no unconfirmed write to resolve.
    fn car_read_plain(&self, raw: &[RawCarItem], now_ms: u64) -> Option<u64> {
        let mut items = Vec::new();
        let mut unaddressable = 0u64;
        let mut ids = RawIds::default();
        for r in raw {
            match r {
                RawCarItem::Charge { id, .. } => ids.charge.push(*id),
                RawCarItem::Precond { id, .. } => ids.precond.push(*id),
            }
            match helpers::normalise_car_item(r) {
                Ok((id, body)) if !items.iter().any(|(i, _): &(ItemId, ItemBody)| *i == id) => items.push((id, body)),
                _ => unaddressable += 1,
            }
        }
        let car = |id: &ItemId| matches!(id, ItemId::Charge(_) | ItemId::Precond(_));
        // Equal within tolerance: the stored values stay (no drift).
        let mut st = lock(&self.st);
        let old = Self::items_of(&st.file, car);
        let items: Vec<(ItemId, ItemBody)> = items
            .into_iter()
            .map(|(id, b)| match old.iter().find(|(i, ob)| *i == id && helpers::body_equal(ob, &b)) {
                Some((_, ob)) => (id, ob.clone()),
                None => (id, b),
            })
            .collect();
        let r = self.record(&mut st, items, car, Origin::Car, now_ms, |f| {
            f.car = CarCopy { state: "ok".into(), ok_ms: Some(now_ms), unaddressable, raw_ids: ids };
        });
        drop(st);
        let r = r.unwrap_or_else(|e| {
            tracing::warn!("schedule store: could not record the car's schedules: {e}");
            None
        });
        // S.2: a new `n` after every re-read, even with no new `ver`.
        if let Some(h) = self.hooks.get() {
            if r.is_none() {
                h.changed(&Change { ver: 0, origin: Origin::Car, items_changed: Vec::new(), at_ms: now_ms });
            }
        }
        r
    }

    /// The read-back of a car write that the car kept (S.3 step 2, P4.8):
    /// anything else that changed in the car is recorded first as the car's
    /// own version, then the written item with the writer's `origin` (one
    /// version, taking the values read back).
    pub(crate) fn car_write_read_back(&self, raw: &[RawCarItem], target: ItemId, origin: Origin, now_ms: u64) -> Option<u64> {
        let others: Vec<RawCarItem> = {
            let st = lock(&self.st);
            let stored = Self::items_of(&st.file, |i| *i == target).into_iter().next();
            drop(st);
            let mut v: Vec<RawCarItem> = raw.iter().filter(|r| raw_item_id(r) != Some(target)).cloned().collect();
            // The target as it was before the write, so the first record sees
            // no change to it.
            if let Some((_, body)) = stored {
                if let Some(r) = raw_of(target, &body) {
                    v.push(r);
                }
            }
            v
        };
        self.car_read_plain(&others, now_ms);
        let mut st = lock(&self.st);
        let car = |id: &ItemId| matches!(id, ItemId::Charge(_) | ItemId::Precond(_));
        let items: Vec<(ItemId, ItemBody)> = raw.iter().filter_map(|r| helpers::normalise_car_item(r).ok()).collect();
        let r = self.record(&mut st, items, car, origin, now_ms, |_| {});
        r.unwrap_or_else(|e| {
            tracing::warn!("schedule store: could not record a car write: {e}");
            None
        })
    }

    /// A car read that did not complete: the car copy stays as last read.
    pub(crate) fn car_read_failed(&self, state: CarReadState) {
        let mut st = lock(&self.st);
        let mut next = st.file.clone();
        next.car.state = state.as_str().into();
        if next != st.file && self.save(&next).is_ok() {
            st.file = next;
        }
    }

    /// The raw ids of the car's two lists as last read (B.1a).
    #[cfg(test)]
    pub(crate) fn car_raw_ids(&self) -> Vec<u64> {
        let st = lock(&self.st);
        st.file.car.raw_ids.charge.iter().chain(&st.file.car.raw_ids.precond).copied().collect()
    }

    /// I.9 at a pairing and an unpair: `n` 0 (the next publish is 1), `ver`
    /// 1, every item `ver` 1 `origin:"pi"` `at_ms` now; the `bh` mark, the car
    /// copy and the data kept; an unconfirmed write dropped.
    pub(crate) fn reset_counters(&self, now_ms: u64) {
        let mut st = lock(&self.st);
        let mut next = st.file.clone();
        next.n = 0;
        next.ver = 1;
        next.origin = "pi".into();
        next.at_ms = now_ms;
        next.unconfirmed = None;
        next.sent_ms = None;
        // The new pairing's settings decide sharing again (the next tick).
        next.shared = false;
        for it in next.items.values_mut() {
            it.ver = 1;
            it.origin = "pi".into();
            it.at_ms = now_ms;
        }
        match self.save(&next) {
            Ok(()) => st.file = next,
            Err(e) => tracing::warn!("schedule store: could not reset the counters: {e}"),
        }
        lock(&self.info).sched_ver = None;
    }

    /// Sharing or the zone changed (S.2): `ver` + 1, `origin:"pi"`; on a zone
    /// change every Pi item takes that `ver`. Nothing when neither changed.
    pub(crate) fn set_sharing(&self, shared: bool, tz: Option<String>, now_ms: u64) -> Option<u64> {
        let mut st = lock(&self.st);
        lock(&self.info).tz_unknown = tz.is_none();
        let tz_changed = tz.is_some() && tz != st.file.tz;
        if shared == st.file.shared && !tz_changed {
            return None;
        }
        let mut next = st.file.clone();
        next.ver += 1;
        next.origin = "pi".into();
        next.at_ms = now_ms;
        next.shared = shared;
        let mut changed = Vec::new();
        if tz_changed {
            next.tz = tz;
            for (k, it) in next.items.iter_mut() {
                if ItemId::parse(k).is_ok_and(|i| is_pi(&i)) {
                    it.ver = next.ver;
                    it.origin = "pi".into();
                    it.at_ms = now_ms;
                    if let Ok(i) = ItemId::parse(k) {
                        changed.push(i);
                    }
                }
            }
        }
        if let Err(e) = self.save(&next) {
            tracing::warn!("schedule store: could not save a sharing change: {e}");
            return None;
        }
        st.file = next;
        changed.sort_by_key(helpers::wire_rank);
        let c = Change { ver: st.file.ver, origin: Origin::Pi, items_changed: changed, at_ms: now_ms };
        if let Some(h) = self.hooks.get() {
            h.changed(&c);
        }
        Some(c.ver)
    }

    /// The list version now (the S verbs' `base_version` check, P4.7).
    pub(crate) fn ver(&self) -> u64 {
        lock(&self.st).file.ver
    }

    /// The `ver` at which `id` last changed (the S.3 conflict rule), None when
    /// the item is not in the store.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn item_ver(&self, id: &ItemId) -> Option<u64> {
        lock(&self.st).file.items.get(&id.to_string()).map(|i| i.ver)
    }

    /// The next `sched` (S.2, P4.6), with `n` + 1 persisted before it is
    /// returned. Pi changes are reconciled first. Not shared: no items and no
    /// `car_read`. `tz` is the zone, or the last one known (always present).
    pub(crate) fn build(&self, ident: &Ident, now_ms: u64) -> Result<Sched, StoreError> {
        let mut st = lock(&self.st);
        self.reconcile_locked(&mut st, Origin::Pi, now_ms)?;
        let f = &st.file;
        // S.2 v1.3 (Q113): `tz` is required even unshared; while not shared
        // it is a placeholder SM ignores (the last known zone, or Etc/UTC
        // for a Pi that never knew its zone, which is never shared that way).
        let tz = f.tz.clone().or_else(|| self.sources.tz()).unwrap_or_else(|| "Etc/UTC".into());
        // S.2 v1.3 (Q108): absent rather than 0, and absent while not shared.
        let pi_invalid = if f.shared { self.sources.pi_invalid() } else { 0 };
        let (items, car_read) = if f.shared {
            let all: Vec<(ItemId, &StoredItem)> = f.items.iter().filter_map(|(k, v)| Some((ItemId::parse(k).ok()?, v))).collect();
            let ids: Vec<ItemId> = all.iter().map(|(i, _)| *i).collect();
            let (kept, truncated) = helpers::truncate(&ids);
            let items: Vec<SchedItem> = kept
                .iter()
                .filter_map(|id| {
                    let (_, v) = all.iter().find(|(i, _)| i == id)?;
                    Some(SchedItem {
                        id: *id,
                        ver: v.ver,
                        origin: Origin::parse(&v.origin).unwrap_or(Origin::Pi),
                        at_ms: v.at_ms,
                        body: from_value(&v.ty, &v.fields)?,
                    })
                })
                .collect();
            let state = CarReadState::parse(&f.car.state).unwrap_or(CarReadState::Never);
            let ok_ms = f.car.ok_ms.filter(|_| state != CarReadState::Never);
            let state = if ok_ms.is_none() { CarReadState::Never } else { state };
            (items, Some(CarRead { state, ok_ms, unaddressable: f.car.unaddressable, truncated }))
        } else {
            (Vec::new(), None)
        };
        let mut next = st.file.clone();
        next.n += 1;
        next.sent_ms = Some(now_ms);
        let s = Sched {
            car: ident.car.clone(),
            vin_h: ident.vin_h.clone(),
            pi_kid: ident.pi_kid.clone(),
            n: next.n,
            ver: next.ver,
            pi_ms: now_ms,
            origin: Origin::parse(&next.origin).unwrap_or(Origin::Pi),
            at_ms: next.at_ms,
            shared: next.shared,
            tz,
            car_read,
            items,
            pi_invalid,
        };
        s.validate().map_err(|e| StoreError(format!("the schedule list is not valid: {e:?}")))?;
        self.save(&next)?;
        st.file = next;
        {
            let mut info = lock(&self.info);
            info.sched_ver = s.shared.then_some(s.ver);
            info.pi_invalid_built = Some(pi_invalid);
        }
        Ok(s)
    }

    /// S.2 v1.3 (Q108): the `pi_invalid` count differs from the last `sched`
    /// built, so a fresh message is owed. It keeps `ver` (outside the `ver`
    /// comparison, like `car_read`).
    pub(crate) fn pi_invalid_changed(&self) -> bool {
        let shared = lock(&self.st).file.shared;
        let now = if shared { self.sources.pi_invalid() } else { 0 };
        lock(&self.info).pi_invalid_built.is_some_and(|b| b != now)
    }

    pub(crate) fn info(&self) -> Arc<Mutex<SchedInfo>> {
        Arc::clone(&self.info)
    }

    pub(crate) fn sources(&self) -> &Arc<dyn PiSources> {
        &self.sources
    }

    /// The car's lists as last read, for a page that can't read them now: when,
    /// the items, and how many are left out (one S.2 can't address, and one
    /// whose write was never read back). None: never read.
    pub(crate) fn last_read(&self) -> Option<(u64, Vec<RawCarItem>, u64)> {
        let st = lock(&self.st);
        let f = &st.file;
        let at = f.car.ok_ms?;
        let unconfirmed = f.unconfirmed.as_ref().and_then(|u| u.get("item")).and_then(|i| i.as_str());
        let mut left_out = f.car.unaddressable + u64::from(unconfirmed.is_some());
        let mut items = Vec::new();
        for (key, item) in &f.items {
            let Some(id @ (ItemId::Charge(_) | ItemId::Precond(_))) = ItemId::parse(key).ok() else { continue };
            if unconfirmed == Some(key.as_str()) {
                continue;
            }
            match from_value(&item.ty, &item.fields).and_then(|body| raw_of(id, &body)) {
                Some(raw) => items.push(raw),
                None => left_out += 1,
            }
        }
        Some((at, items, left_out))
    }

    /// The page's view (P4.12).
    pub(crate) fn view(&self) -> SyncView {
        let st = lock(&self.st);
        let f = &st.file;
        SyncView {
            ver: f.ver,
            n: f.n,
            shared: f.shared,
            tz: f.tz.clone(),
            tz_unknown: lock(&self.info).tz_unknown,
            sent_ms: f.sent_ms,
            car_read: CarReadView { state: f.car.state.clone(), ok_ms: f.car.ok_ms, unaddressable: f.car.unaddressable },
            items: f
                .items
                .iter()
                .map(|(k, v)| (k.clone(), ItemMeta { ver: v.ver, origin: origin_static(&v.origin), at_ms: v.at_ms }))
                .collect(),
            unconfirmed: f.unconfirmed.as_ref().and_then(|u| u.get("item")).and_then(|i| i.as_str()).map(str::to_string),
            origin: origin_static(&f.origin),
            at_ms: f.at_ms,
            paired: false,
            not_shared: None,
        }
    }
}

fn raw_item_id(r: &RawCarItem) -> Option<ItemId> {
    Some(match r {
        RawCarItem::Charge { id, .. } => ItemId::Charge(*id),
        RawCarItem::Precond { id, .. } => ItemId::Precond(*id),
    })
}

/// A stored car item back as a raw item (its normalised values, which
/// normalise to themselves).
fn raw_of(id: ItemId, body: &ItemBody) -> Option<RawCarItem> {
    let deg = |m: i64| (m as f64 / 1e6) as f32;
    match (id, body) {
        (ItemId::Charge(id), ItemBody::Charge { name, days, start, end, one_time, enabled, lat, lon }) => Some(RawCarItem::Charge {
            id,
            name: name.clone().unwrap_or_default(),
            days_of_week: i32::from(*days),
            start_enabled: start.is_some(),
            start_time: start.map_or(0, i32::from),
            end_enabled: end.is_some(),
            end_time: end.map_or(0, i32::from),
            one_time: *one_time,
            enabled: *enabled,
            lat: deg(*lat),
            lon: deg(*lon),
        }),
        (ItemId::Precond(id), ItemBody::Precond { name, days, precondition_time, one_time, enabled, lat, lon }) => Some(RawCarItem::Precond {
            id,
            name: name.clone().unwrap_or_default(),
            days_of_week: i32::from(*days),
            precondition_time: i32::from(*precondition_time),
            one_time: *one_time,
            enabled: *enabled,
            lat: deg(*lat),
            lon: deg(*lon),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------- the Pi's data

/// The production sources: the battery-heat runner's entries and the
/// warm-up's settings (both in memory, loaded from their files), the zone.
#[cfg_attr(test, allow(dead_code))] // the tests use FakeSources
pub(crate) struct ProdSources;

impl PiSources for ProdSources {
    fn pi_items(&self) -> Vec<(ItemId, ItemBody)> {
        let mut v = crate::battery_heat::wire_items();
        v.push((ItemId::Warmup, crate::winter_precondition::wire_item()));
        v
    }
    fn bh_ids(&self) -> Vec<u64> {
        crate::battery_heat::all_ids()
    }
    fn tz(&self) -> Option<String> {
        tz::name()
    }
    fn set_bh_mark(&self, mark: u64) {
        crate::battery_heat::BH_MARK.fetch_max(mark, std::sync::atomic::Ordering::SeqCst);
    }
    fn broker_configured(&self) -> bool {
        crate::winter_precondition::broker_url_saved()
    }
    fn apply(&self, args: &SchedArgs) -> Result<ItemId, String> {
        match args {
            SchedArgs::WarmupSet { body, .. } => crate::winter_precondition::apply_warmup_set(body).map(|()| ItemId::Warmup),
            _ => crate::battery_heat::apply_sm(args).map(ItemId::BatteryHeat),
        }
    }
    fn pi_invalid(&self) -> u64 {
        crate::battery_heat::hidden_count()
    }
}

/// Test sources: a list of Pi items and a zone the test sets.
#[cfg(test)]
pub(crate) struct FakeSources {
    pub items: Mutex<Vec<(ItemId, ItemBody)>>,
    pub tz: Mutex<Option<String>>,
    pub broker: std::sync::atomic::AtomicBool,
    pub mark: std::sync::atomic::AtomicU64,
    /// Fail the next `apply` (nothing written).
    pub fail_apply: std::sync::atomic::AtomicBool,
    /// The hidden battery-heat schedules (`pi_invalid`, Q108).
    pub invalid: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
impl FakeSources {
    pub(crate) fn wu() -> ItemBody {
        use sentryusb_carlink::payload::{How, WarmupMode};
        ItemBody::Warmup { on: false, mode: WarmupMode::Range, low_dc: 44, high_dc: 211, target_dc: 156, how: How::Manual, start: 300, end: 480, days: 127 }
    }
    pub(crate) fn new() -> Arc<FakeSources> {
        Arc::new(FakeSources {
            items: Mutex::new(vec![(ItemId::Warmup, Self::wu())]),
            tz: Mutex::new(Some("Europe/Amsterdam".into())),
            broker: std::sync::atomic::AtomicBool::new(true),
            mark: std::sync::atomic::AtomicU64::new(0),
            fail_apply: std::sync::atomic::AtomicBool::new(false),
            invalid: std::sync::atomic::AtomicU64::new(0),
        })
    }
}

#[cfg(test)]
impl PiSources for FakeSources {
    fn pi_items(&self) -> Vec<(ItemId, ItemBody)> {
        lock(&self.items).clone()
    }
    fn bh_ids(&self) -> Vec<u64> {
        lock(&self.items)
            .iter()
            .filter_map(|(i, _)| match i {
                ItemId::BatteryHeat(n) => Some(*n),
                _ => None,
            })
            .collect()
    }
    fn tz(&self) -> Option<String> {
        lock(&self.tz).clone()
    }
    fn set_bh_mark(&self, mark: u64) {
        self.mark.fetch_max(mark, std::sync::atomic::Ordering::SeqCst);
    }
    fn broker_configured(&self) -> bool {
        self.broker.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn pi_invalid(&self) -> u64 {
        self.invalid.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn apply(&self, args: &SchedArgs) -> Result<ItemId, String> {
        use std::sync::atomic::Ordering;
        if self.fail_apply.swap(false, Ordering::SeqCst) {
            return Err("the data file could not be written".into());
        }
        let mut items = lock(&self.items);
        let (id, body) = match args {
            SchedArgs::Add { body, .. } => {
                let in_use: Vec<u64> = self.bh_ids_of(&items);
                let id = helpers::next_bh_id(1_765_000_000, self.mark.load(Ordering::SeqCst), &in_use);
                self.mark.fetch_max(id, Ordering::SeqCst);
                (ItemId::BatteryHeat(id), Some(body.clone()))
            }
            SchedArgs::Edit { item, body, .. } => (*item, Some(body.clone())),
            SchedArgs::Delete { item, .. } => (*item, None),
            SchedArgs::WarmupSet { body, .. } => (ItemId::Warmup, Some(body.clone())),
        };
        items.retain(|(i, _)| *i != id);
        if let Some(b) = body {
            items.push((id, b));
        }
        Ok(id)
    }
}

#[cfg(test)]
impl FakeSources {
    fn bh_ids_of(&self, items: &[(ItemId, ItemBody)]) -> Vec<u64> {
        items
            .iter()
            .filter_map(|(i, _)| match i {
                ItemId::BatteryHeat(n) => Some(*n),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
