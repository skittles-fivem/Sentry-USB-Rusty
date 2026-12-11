//! The Schedules page: the Tesla app's charge and precondition schedules,
//! read and changed through the Pi's BLE key (`sentryusb-ble-action`).
//!
//! GET    /api/schedules?wake=1             list (wake=1 wakes a sleeping car)
//! POST   /api/schedules/charge             add, or replace by id
//! DELETE /api/schedules/charge/{id}
//! POST   /api/schedules/precondition       add, or replace by id
//! DELETE /api/schedules/precondition/{id}
//!
//! Like the climate controls, every route needs a healthy authenticated BLE
//! link. Changes wake the car first (see `actions::wakes_car_first`).
//!
//! Piece 4 (P4.5, P4.8): every read of the car's lists is recorded in the
//! schedule store (S.2 normalised, `origin:"car"` for what changed in the car
//! or the Tesla app). An edit here takes the BLE slot and the store's edit
//! lock, reads both lists fresh, chooses a new id unique against that read
//! (B.1a), and reads the list back: the change is recorded with `origin:"pi"`
//! when the car kept it, as the car's when it did not (502), and kept as an
//! unconfirmed `pi` write when the read-back failed. The Pi page's own edits
//! stay without the Park gate (Q106). While the car is awake, the lists are
//! re-read every 10 minutes and right after a wake (never waking it).

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use sentryusb_carlink::encoding::ItemId;
use sentryusb_carlink::payload::{CarReadState, Origin};
use sentryusb_carlink::sched::RawCarItem;
use sentryusb_tesla_ble::schedules::{ChargeScheduleJson, PreconditionScheduleJson, ScheduleSnapshot};

use crate::router::AppState;

const BLE_ACTION: &str = "/root/bin/sentryusb-ble-action";

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// The same BLE health gate as the climate and charge-limit controls.
pub(crate) async fn ble_ready(state: &AppState) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let now = now_secs();
    let store = state.drives.store.clone();
    let ok = tokio::task::spawn_blocking(move || {
        store.with_read_conn(|conn| -> rusqlite::Result<bool> { Ok(crate::ble::wake_controls_health_is_ok(conn, now)) })
    })
    .await;
    match ok {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(crate::json_error(
            StatusCode::CONFLICT,
            "schedules need a healthy, paired BLE connection to the car",
        )),
        Ok(Err(e)) => Err(crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("BLE health read failed: {e}"))),
        Err(e) => Err(crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("BLE health task failed: {e}"))),
    }
}

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    wake: Option<String>,
}

/// A failed read of a car that is asleep: the page offers "Wake and load".
fn looks_asleep(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("asleep") || m.contains("unreachable") || m.contains("timed out") || m.contains("did not respond")
}

/// The car's two lists as the store's raw items (raw names, f32 degrees).
pub(crate) fn raw_items(s: &ScheduleSnapshot) -> Vec<RawCarItem> {
    let charge = s.charge.iter().map(raw_charge);
    let precond = s.precondition.iter().map(raw_precond);
    charge.chain(precond).collect()
}

pub(crate) fn raw_charge(c: &ChargeScheduleJson) -> RawCarItem {
    RawCarItem::Charge {
        id: c.id,
        name: c.name.clone(),
        days_of_week: c.days_of_week,
        start_enabled: c.start_enabled,
        start_time: c.start_time,
        end_enabled: c.end_enabled,
        end_time: c.end_time,
        one_time: c.one_time,
        enabled: c.enabled,
        lat: c.latitude,
        lon: c.longitude,
    }
}

pub(crate) fn raw_precond(p: &PreconditionScheduleJson) -> RawCarItem {
    RawCarItem::Precond {
        id: p.id,
        name: p.name.clone(),
        days_of_week: p.days_of_week,
        precondition_time: p.precondition_time,
        one_time: p.one_time,
        enabled: p.enabled,
        lat: p.latitude,
        lon: p.longitude,
    }
}

/// The BLE side of the page, so the edit logic is testable: the real one
/// runs `sentryusb-ble-action`.
pub(crate) trait PageCar: Send + Sync {
    /// Read both lists (`wake`: `schedules-wake`, else `schedules`, which
    /// never wakes the car), within `limit`.
    fn read(&self, wake: bool, limit: Duration) -> BoxFuture<'_, Result<ScheduleSnapshot, String>>;
    /// Send one change (the helper wakes the car first).
    fn send(&self, verb: String) -> BoxFuture<'_, Result<(), String>>;
}

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

struct HelperCar;

impl PageCar for HelperCar {
    fn read(&self, wake: bool, limit: Duration) -> BoxFuture<'_, Result<ScheduleSnapshot, String>> {
        Box::pin(async move {
            let verb = if wake { "schedules-wake" } else { "schedules" };
            match sentryusb_shell::run_with_timeout(limit, BLE_ACTION, &[verb]).await {
                Ok(out) => serde_json::from_str::<ScheduleSnapshot>(out.trim()).map_err(|e| format!("unreadable: {e}")),
                Err(e) => Err(format!("{e:#}")),
            }
        })
    }
    fn send(&self, verb: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            sentryusb_shell::run_with_timeout(Duration::from_secs(45), BLE_ACTION, &[verb.as_str()]).await.map(|_| ()).map_err(|e| format!("{e:#}"))
        })
    }
}

fn read_limit(wake: bool) -> Duration {
    Duration::from_secs(if wake { 80 } else { 45 })
}

/// Record a read's outcome in the store. `since`: the read did not hold the
/// store's edit lock, so it is recorded only if no car write started since
/// (P4.5/P4.8: an older snapshot never lands over a newer write).
fn record_read(store: &crate::carlink::sched::SchedStore, r: &Result<ScheduleSnapshot, String>, since: Option<u64>) {
    match r {
        Ok(snapshot) => {
            let now = crate::carlink::wall_ms();
            match since {
                Some(g) => {
                    if store.car_read_unless_written(g, &raw_items(snapshot), now).is_none() {
                        tracing::debug!("schedules: a read older than a car write was not recorded");
                    }
                }
                None => {
                    store.car_read(&raw_items(snapshot), now);
                }
            }
        }
        Err(m) if looks_asleep(m) => store.car_read_failed(CarReadState::Asleep),
        Err(_) => store.car_read_failed(CarReadState::Failed),
    }
}

/// GET /api/schedules
pub async fn list(State(state): State<AppState>, Query(q): Query<ListQuery>) -> (StatusCode, Json<serde_json::Value>) {
    if let Err(e) = ble_ready(&state).await {
        if let Some(store) = crate::carlink::sched_store() {
            store.car_read_failed(CarReadState::NoBle);
        }
        return e;
    }
    let wake = matches!(q.wake.as_deref(), Some("1" | "true"));
    let store = crate::carlink::sched_store();
    let since = store.map(|s| s.write_gen());
    let r = HelperCar.read(wake, read_limit(wake)).await;
    if let Some(store) = store {
        record_read(store, &r, since);
    }
    match r {
        Ok(snapshot) => {
            let mut body = serde_json::json!(snapshot);
            if let Some(view) = crate::carlink::sched_view() {
                body["sync"] = serde_json::json!(view);
            }
            (StatusCode::OK, Json(body))
        }
        Err(message) if message.starts_with("unreadable: ") => {
            crate::json_error(StatusCode::BAD_GATEWAY, &format!("the car's schedule reply was {message}"))
        }
        Err(message) => {
            let asleep = !wake && looks_asleep(&message);
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": if asleep { "The car didn't answer. It may be asleep.".to_string() } else { format!("reading schedules failed: {message}") },
                    "asleep": asleep,
                })),
            )
        }
    }
}

/// A new schedule gets the current time as its id, as tesla-control does,
/// +1 while it is in either of the car's lists (B.1a).
fn assign_id(id: &mut u64, raw_ids: &[u64]) {
    if *id == 0 {
        *id = sentryusb_carlink::sched::next_car_id(now_secs().max(1) as u64, raw_ids);
    }
}

/// One edit from this page.
pub(crate) enum PageEdit {
    Charge(ChargeScheduleJson),
    Precond(PreconditionScheduleJson),
    Remove(ItemId),
}

impl PageEdit {
    fn id_mut(&mut self) -> Option<&mut u64> {
        match self {
            PageEdit::Charge(s) => Some(&mut s.id),
            PageEdit::Precond(s) => Some(&mut s.id),
            PageEdit::Remove(_) => None,
        }
    }

    /// The helper verb, what the car should show afterwards, and the answer.
    fn plan(&self) -> Result<(String, Expect, serde_json::Value), String> {
        fn json<T: serde::Serialize>(v: &T) -> Result<String, String> {
            serde_json::to_string(v).map_err(|e| e.to_string())
        }
        Ok(match self {
            PageEdit::Charge(s) => (format!("charge-schedule-add:{}", json(s)?), Expect::Item(raw_charge(s)), serde_json::json!({ "ok": true, "id": s.id })),
            PageEdit::Precond(s) => {
                (format!("precondition-schedule-add:{}", json(s)?), Expect::Item(raw_precond(s)), serde_json::json!({ "ok": true, "id": s.id }))
            }
            PageEdit::Remove(item) => {
                let (kind, id) = match item {
                    ItemId::Charge(id) => ("charge", id),
                    ItemId::Precond(id) => ("precondition", id),
                    _ => return Err("not a car schedule".into()),
                };
                (format!("{kind}-schedule-remove:{id}"), Expect::Gone(*item), serde_json::json!({ "ok": true }))
            }
        })
    }
}

/// What one edit from this page expects the car to show afterwards.
enum Expect {
    Item(RawCarItem),
    Gone(ItemId),
}

impl Expect {
    fn target(&self) -> ItemId {
        match self {
            Expect::Item(w) => item_of(raw_id(w)),
            Expect::Gone(id) => *id,
        }
    }

    /// The read-back shows the edit: normalised values with the S.2
    /// tolerance; an item S.2 cannot address (the page still accepts a few,
    /// such as a start equal to the end) by its raw values.
    fn kept(&self, raw: &[RawCarItem]) -> bool {
        use sentryusb_carlink::sched::{body_equal, normalise_car_item};
        match self {
            Expect::Item(want) => {
                let Some(got) = raw.iter().find(|r| raw_id(r) == raw_id(want)) else { return false };
                match (normalise_car_item(want), normalise_car_item(got)) {
                    (Ok((_, w)), Ok((_, g))) => body_equal(&w, &g),
                    (Err(_), _) => got == want,
                    (Ok(_), Err(_)) => false,
                }
            }
            Expect::Gone(id) => !raw.iter().any(|r| item_of(raw_id(r)) == *id),
        }
    }

    /// The normalised body an unconfirmed write should show (`None`: gone).
    /// `Err`: the item is one S.2 cannot address, so nothing is kept for it.
    fn unconfirmed_body(&self) -> Result<Option<sentryusb_carlink::payload::ItemBody>, ()> {
        match self {
            Expect::Item(want) => sentryusb_carlink::sched::normalise_car_item(want).map(|(_, b)| Some(b)).map_err(|_| ()),
            Expect::Gone(_) => Ok(None),
        }
    }
}

const BUSY: &str = "The Pi is busy talking to the car; try again";

/// The Pi page's car edit (P4.8, Q106): the BLE slot (at most 2 s, else
/// 409), the store's edit lock, a fresh read of both lists (it wakes the car,
/// as a page edit always has; a failed read sends nothing), the new id unique
/// against that read (B.1a), the send, then the read-back: the car kept it →
/// one `pi` version; it shows something else → the car's version and 502; the
/// read-back failed → "Sent; not read back yet", with the write kept as
/// unconfirmed (`origin:"pi"`), resolved by the next complete read. Not
/// Park-gated (Q106).
pub(crate) async fn edit_car(
    car: &dyn PageCar,
    store: &crate::carlink::sched::SchedStore,
    ble: &tokio::sync::Mutex<()>,
    mut edit: PageEdit,
    now_ms: &(dyn Fn() -> u64 + Send + Sync),
) -> (StatusCode, Json<serde_json::Value>) {
    let Ok(_slot) = tokio::time::timeout(Duration::from_secs(2), ble.lock()).await else {
        return crate::json_error(StatusCode::CONFLICT, BUSY);
    };
    let _edit = store.edit.lock().await;
    // S.3 step 2 / I.9: never a write without a fresh read.
    let fresh = car.read(true, read_limit(true)).await;
    record_read(store, &fresh, None);
    let fresh = match fresh {
        Ok(f) => f,
        Err(m) => {
            return crate::json_error(StatusCode::BAD_GATEWAY, &format!("Could not read the car's schedules, so nothing was sent: {m}"));
        }
    };
    if let Some(id) = edit.id_mut() {
        let ids: Vec<u64> = raw_items(&fresh).iter().map(|r| raw_id(r).1).collect();
        assign_id(id, &ids);
    }
    let (verb, expect, ok) = match edit.plan() {
        Ok(p) => p,
        Err(e) => return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    store.begin_write();
    if let Err(e) = car.send(verb).await {
        return crate::json_error(StatusCode::BAD_GATEWAY, &format!("the car refused or didn't answer: {e}"));
    }
    let target = expect.target();
    let Ok(back) = car.read(false, Duration::from_secs(15)).await else {
        if let Ok(body) = expect.unconfirmed_body() {
            store.set_unconfirmed(target, Origin::Pi, body.as_ref(), now_ms());
        }
        let mut ok = ok;
        ok["readBack"] = serde_json::json!(false);
        ok["message"] = serde_json::json!("Sent; not read back yet");
        return (StatusCode::OK, Json(ok));
    };
    let raw = raw_items(&back);
    let now = now_ms();
    if !expect.kept(&raw) {
        store.car_read(&raw, now);
        return crate::json_error(StatusCode::BAD_GATEWAY, "The car did not keep the change");
    }
    if expect.unconfirmed_body().is_ok() {
        store.car_write_read_back(&raw, target, Origin::Pi, now);
    } else {
        // Kept, but not an S.2 item: only the car copy changes (unaddressable).
        store.car_read(&raw, now);
    }
    (StatusCode::OK, Json(ok))
}

/// An edit from the page, in production.
async fn page_edit(edit: PageEdit) -> (StatusCode, Json<serde_json::Value>) {
    match crate::carlink::sched_store() {
        Some(store) => {
            let ble = crate::carlink::heat::ble();
            edit_car(&HelperCar, store, &ble, edit, &crate::carlink::wall_ms).await
        }
        // Without the car-control service (`--dev`): send as before.
        None => {
            let mut edit = edit;
            if let Some(id) = edit.id_mut() {
                assign_id(id, &[]);
            }
            let (verb, _, ok) = match edit.plan() {
                Ok(p) => p,
                Err(e) => return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
            };
            match HelperCar.send(verb).await {
                Ok(()) => (StatusCode::OK, Json(ok)),
                Err(e) => crate::json_error(StatusCode::BAD_GATEWAY, &format!("the car refused or didn't answer: {e}")),
            }
        }
    }
}

/// The list and id of a raw item.
fn raw_id(r: &RawCarItem) -> (bool, u64) {
    match r {
        RawCarItem::Charge { id, .. } => (true, *id),
        RawCarItem::Precond { id, .. } => (false, *id),
    }
}

fn item_of((charge, id): (bool, u64)) -> ItemId {
    if charge { ItemId::Charge(id) } else { ItemId::Precond(id) }
}

/// The checks of an add with no id yet: the id comes from the fresh read.
fn validated<T>(s: &mut T, id: impl Fn(&mut T) -> &mut u64, check: impl Fn(&T) -> anyhow::Result<()>) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let new = *id(s) == 0;
    if new {
        *id(s) = 1;
    }
    let r = check(s);
    if new {
        *id(s) = 0;
    }
    r.map_err(|e| crate::json_error(StatusCode::BAD_REQUEST, &format!("{e}")))
}

/// POST /api/schedules/charge
pub async fn save_charge(State(state): State<AppState>, Json(mut s): Json<ChargeScheduleJson>) -> (StatusCode, Json<serde_json::Value>) {
    if let Err(e) = validated(&mut s, |s| &mut s.id, ChargeScheduleJson::validate) {
        return e;
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    page_edit(PageEdit::Charge(s)).await
}

/// POST /api/schedules/precondition
pub async fn save_precondition(
    State(state): State<AppState>,
    Json(mut s): Json<PreconditionScheduleJson>,
) -> (StatusCode, Json<serde_json::Value>) {
    if let Err(e) = validated(&mut s, |s| &mut s.id, PreconditionScheduleJson::validate) {
        return e;
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    page_edit(PageEdit::Precond(s)).await
}

async fn remove(state: AppState, kind: &str, id: u64) -> (StatusCode, Json<serde_json::Value>) {
    if id == 0 {
        return crate::json_error(StatusCode::BAD_REQUEST, "schedule id must be a positive whole number");
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    page_edit(PageEdit::Remove(item_of((kind == "charge", id)))).await
}

/// The gate file says the car is awake now: the telemetry daemon read its
/// gear within the last 2 minutes (it only reads while the car is awake).
fn gate_says_awake(gate: &str, now: i64) -> bool {
    let value = |key: &str| gate.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='));
    let number = |key: &str| value(key).and_then(|v| v.parse::<i64>().ok());
    let age = number("updated").and_then(|u| now.checked_sub(u)).zip(number("shift_state_age_s")).map(|(a, b)| a + b);
    value("shift_state_stale") != Some("true") && value("shift_state").is_some_and(|v| v != "absent") && age.is_some_and(|a| (0..=120).contains(&a))
}

/// P4.5 / S.2: re-read the car's lists every 10 minutes while the car is
/// awake, and right after it wakes up (the gate file is checked every 10 s,
/// so the re-read starts within about 10 s of the gate file showing the wake).
/// Never wakes the car (the `schedules` verb does not), and never while
/// another BLE user holds the slot.
pub(crate) async fn reread_loop() {
    const EVERY: Duration = Duration::from_secs(10 * 60);
    const POLL: Duration = Duration::from_secs(10);
    let mut last: Option<std::time::Instant> = None;
    let mut was_awake = false;
    // A wake edge whose re-read could not start yet (BLE busy) is retried.
    let mut edge_owed = false;
    loop {
        tokio::time::sleep(POLL).await;
        let gate = tokio::fs::read_to_string(crate::auto_update::GATE_PATH).await.unwrap_or_default();
        let awake = gate_says_awake(&gate, now_secs());
        edge_owed = awake && (edge_owed || !was_awake);
        was_awake = awake;
        if !awake || !(edge_owed || last.is_none_or(|t| t.elapsed() >= EVERY)) {
            continue;
        }
        let Some(svc) = crate::carlink::service() else { continue };
        // A Sentry Mate command or a heating send wins the BLE.
        let ble = svc.ble_mutex();
        let Ok(_slot) = ble.try_lock() else { continue };
        let Some(store) = crate::carlink::sched_store() else { continue };
        let _edit = match store.edit.try_lock() {
            Ok(g) => g,
            Err(_) => continue,
        };
        last = Some(std::time::Instant::now());
        edge_owed = false;
        let r = HelperCar.read(false, read_limit(false)).await;
        record_read(store, &r, None);
    }
}

/// DELETE /api/schedules/charge/{id}
pub async fn delete_charge(State(state): State<AppState>, Path(id): Path<u64>) -> (StatusCode, Json<serde_json::Value>) {
    remove(state, "charge", id).await
}

/// DELETE /api/schedules/precondition/{id}
pub async fn delete_precondition(State(state): State<AppState>, Path(id): Path<u64>) -> (StatusCode, Json<serde_json::Value>) {
    remove(state, "precondition", id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asleep_failures_are_recognised() {
        assert!(looks_asleep("command failed (exit 3): UNREACHABLE: car reported no gear"));
        assert!(looks_asleep("command timed out after 45s"));
        assert!(looks_asleep("daemon did not respond within 60s"));
        assert!(!looks_asleep("command failed (exit 2): TESLA_BLE_VIN not set"));
    }

    // ---- the page's car edits (P4.8, Q106) on a fake car -----------------

    use crate::carlink::sched::{FakeSources, PiSources, SchedInfo, SchedStore};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeCar {
        reads: Mutex<VecDeque<Result<ScheduleSnapshot, String>>>,
        sent: Mutex<Vec<String>>,
        wakes: Mutex<Vec<bool>>,
    }

    impl PageCar for FakeCar {
        fn read(&self, wake: bool, _limit: Duration) -> BoxFuture<'_, Result<ScheduleSnapshot, String>> {
            self.wakes.lock().unwrap().push(wake);
            let r = self.reads.lock().unwrap().pop_front().unwrap_or_else(|| Err("no answer".into()));
            Box::pin(async move { r })
        }
        fn send(&self, verb: String) -> BoxFuture<'_, Result<(), String>> {
            self.sent.lock().unwrap().push(verb);
            Box::pin(async { Ok(()) })
        }
    }

    fn car(reads: Vec<Result<ScheduleSnapshot, String>>) -> FakeCar {
        FakeCar { reads: Mutex::new(reads.into()), ..FakeCar::default() }
    }

    fn store(dir: &std::path::Path) -> SchedStore {
        SchedStore::open(dir, 1_000, FakeSources::new() as Arc<dyn PiSources>, Arc::new(Mutex::new(SchedInfo::default())))
    }

    fn charge(id: u64, start: i32, end: Option<i32>) -> ChargeScheduleJson {
        ChargeScheduleJson {
            id,
            name: "Home".into(),
            days_of_week: 62,
            start_enabled: true,
            start_time: start,
            end_enabled: end.is_some(),
            end_time: end.unwrap_or(0),
            enabled: true,
            latitude: 52.0,
            longitude: 4.9,
            ..Default::default()
        }
    }

    fn snap(charge: Vec<ChargeScheduleJson>) -> ScheduleSnapshot {
        ScheduleSnapshot { charge, ..Default::default() }
    }

    async fn run(car: &FakeCar, st: &SchedStore, edit: PageEdit, now: u64) -> (StatusCode, serde_json::Value) {
        let ble = tokio::sync::Mutex::new(());
        let (code, Json(body)) = edit_car(car, st, &ble, edit, &move || now).await;
        (code, body)
    }

    #[tokio::test]
    async fn a_page_edit_reads_fresh_and_keeps_an_unread_write_as_pi() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        // The fresh read (woken), then the read-back fails.
        let c = car(vec![Ok(snap(vec![charge(5, 60, None)]))]);
        let (code, body) = run(&c, &st, PageEdit::Charge(charge(5, 90, None)), 2_000).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["readBack"], false);
        assert_eq!(*c.wakes.lock().unwrap(), vec![true, false], "fresh read (waking), then the read-back");
        let v = st.view();
        assert_eq!(v.unconfirmed.as_deref(), Some("ch-5"));
        let before = v.items["ch-5"].ver;
        // The next complete read shows the write: recorded as the Pi's.
        st.car_read(&raw_items(&snap(vec![charge(5, 90, None)])), 3_000);
        let v = st.view();
        assert_eq!(v.unconfirmed, None);
        assert_eq!(v.items["ch-5"].origin, "pi");
        assert!(v.items["ch-5"].ver > before);
    }

    #[tokio::test]
    async fn a_failed_fresh_read_sends_nothing() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        let c = car(vec![Err("command timed out after 80s".into())]);
        let (code, _) = run(&c, &st, PageEdit::Remove(ItemId::Charge(5)), 2_000).await;
        assert_eq!(code, StatusCode::BAD_GATEWAY);
        assert!(c.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_new_id_is_unique_against_the_fresh_read_not_the_old_copy() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        let now = now_secs() as u64;
        // The Tesla app added schedules with the ids the clock would give,
        // after the store last read the car.
        let taken: Vec<ChargeScheduleJson> = (now..now + 5).map(|id| charge(id, 60, None)).collect();
        let c = car(vec![Ok(snap(taken.clone()))]);
        let (code, body) = run(&c, &st, PageEdit::Charge(charge(0, 120, None)), 2_000).await;
        assert_eq!(code, StatusCode::OK);
        let id = body["id"].as_u64().unwrap();
        assert!(id >= now + 5, "{id}");
        assert!(c.sent.lock().unwrap()[0].contains(&format!("\"id\":{id}")));
    }

    #[tokio::test]
    async fn a_schedule_s2_cannot_show_is_still_kept_when_the_car_kept_it() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        // Start equal to end: the page accepts it, S.3 does not.
        let odd = charge(9, 120, Some(120));
        let c = car(vec![Ok(snap(vec![])), Ok(snap(vec![odd.clone()]))]);
        let (code, _) = run(&c, &st, PageEdit::Charge(odd), 2_000).await;
        assert_eq!(code, StatusCode::OK);
        let v = st.view();
        assert_eq!(v.car_read.unaddressable, 1);
        assert!(!v.items.contains_key("ch-9"));
    }

    #[tokio::test]
    async fn a_page_edit_waits_at_most_2_s_for_the_ble() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        let c = car(vec![]);
        let ble = tokio::sync::Mutex::new(());
        let _held = ble.lock().await;
        tokio::time::pause();
        let (code, _) = edit_car(&c, &st, &ble, PageEdit::Remove(ItemId::Charge(5)), &|| 2_000).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert!(c.wakes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_read_older_than_a_car_write_is_not_recorded() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        st.car_read(&raw_items(&snap(vec![charge(5, 60, None)])), 2_000);
        let since = st.write_gen();
        // A page or Sentry Mate edit of ch-5 lands while the list GET reads.
        st.begin_write();
        st.car_write_read_back(&raw_items(&snap(vec![charge(5, 90, None)])), ItemId::Charge(5), Origin::Pi, 3_000);
        let ver = st.ver();
        assert_eq!(st.car_read_unless_written(since, &raw_items(&snap(vec![charge(5, 60, None)])), 4_000), None);
        assert_eq!(st.ver(), ver);
        assert_eq!(st.view().items["ch-5"].origin, "pi");
        // A read begun after the write is recorded.
        let since = st.write_gen();
        assert!(st.car_read_unless_written(since, &raw_items(&snap(vec![charge(5, 30, None)])), 5_000).is_some());
        assert_eq!(st.view().items["ch-5"].origin, "car");
    }

    #[test]
    fn new_schedules_get_a_time_id_and_edits_keep_theirs() {
        let mut id = 0;
        assign_id(&mut id, &[]);
        assert!(id > 1_700_000_000);
        let mut id = 42;
        assign_id(&mut id, &[]);
        assert_eq!(id, 42);
        // Unique against both lists (B.1a).
        let now = now_secs() as u64;
        let mut id = 0;
        assign_id(&mut id, &[now, now + 1, now + 2]);
        assert!(id >= now + 3, "{id}");
    }

    #[test]
    fn the_gate_file_tells_when_the_car_is_awake() {
        let gate = |age: i64, stale: bool| {
            format!("updated=1000\nshift_state=P\nshift_state_age_s={age}\n{}", if stale { "shift_state_stale=true\n" } else { "" })
        };
        assert!(gate_says_awake(&gate(10, false), 1030));
        assert!(!gate_says_awake(&gate(10, true), 1030));
        assert!(!gate_says_awake(&gate(100, false), 1100));
        assert!(!gate_says_awake("updated=1000\nshift_state=absent\nshift_state_age_s=0\n", 1000));
        assert!(!gate_says_awake("", 1000));
    }

    #[test]
    fn snapshots_become_raw_items() {
        let snap = ScheduleSnapshot {
            charge: vec![ChargeScheduleJson { id: 5, name: "Home".into(), days_of_week: 62, start_enabled: true, start_time: 60, latitude: 1.5, longitude: 2.5, enabled: true, ..Default::default() }],
            precondition: vec![PreconditionScheduleJson { id: 6, days_of_week: 1, precondition_time: 400, latitude: 1.0, longitude: 1.0, ..Default::default() }],
            ..Default::default()
        };
        let raw = raw_items(&snap);
        assert_eq!(raw.len(), 2);
        assert!(matches!(sentryusb_carlink::sched::normalise_car_item(&raw[0]), Ok((ItemId::Charge(5), _))));
        assert!(matches!(sentryusb_carlink::sched::normalise_car_item(&raw[1]), Ok((ItemId::Precond(6), _))));
    }
}
