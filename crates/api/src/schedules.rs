//! The Schedules page: the Tesla app's charge and precondition schedules,
//! read and changed through the Pi's BLE key (`sentryusb-ble-action`).
//!
//! GET    /api/schedules?wake=1                 list (wake=1: "Wake and load")
//! POST   /api/schedules/charge                 add, or replace by id; body + `ver`
//! DELETE /api/schedules/charge/{id}?ver=N
//! POST   /api/schedules/precondition           add, or replace by id; body + `ver`
//! DELETE /api/schedules/precondition/{id}?ver=N
//!
//! Like the climate controls, every route needs a healthy authenticated BLE
//! link. Changes wake the car first when it sleeps.
//!
//! Piece 4 (P4.5, P4.8): every read of the car's lists is recorded in the
//! schedule store (S.2 normalised, `origin:"car"` for what changed in the car
//! or the Tesla app). An edit here takes the BLE slot and the store's edit
//! lock, reads both lists fresh, chooses a new id unique against that read
//! (B.1a), and reads the list back: the change is recorded with `origin:"pi"`
//! when the car kept it, as the car's when it did not (502), and kept as an
//! unconfirmed `pi` write when the read-back failed. v1.3 (Q106): these edits
//! are car actions, so they pass the E.2 Park gate (paired or not), carry the
//! list `ver` the page was loaded with (the S.3 conflict rule, before the wake
//! and after the fresh read) and have 75 s from the click: no send starts
//! after that. The page's own Pi items (battery heat, warm-up) stay editable
//! in any gear. While the car is awake, the lists are re-read every 10
//! minutes and right after a wake (never waking it).

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use sentryusb_carlink::encoding::ItemId;
use sentryusb_carlink::park::{self, BcsRead, DriveRead, Gate, GateInput, NeedRead, ParkRefusal, Read};
use sentryusb_carlink::payload::{CarReadState, Origin};
use sentryusb_carlink::sched::RawCarItem;
use sentryusb_tesla_ble::carlink::cmd::CarCmd;
use sentryusb_tesla_ble::carlink::lease::{CarReply, NotSent, Op, OpReply, Reply, SendOutcome};
use sentryusb_tesla_ble::carlink::read::{ReadWhat, Sleep, Snap};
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

/// The stored copy of the car's lists in the page's form, read only: a sleeping
/// car is not woken to show them.
fn last_read(store: Option<&crate::carlink::sched::SchedStore>) -> Option<serde_json::Value> {
    let (at, items, left_out) = store?.last_read()?;
    let (mut charge, mut precondition) = (Vec::new(), Vec::new());
    for item in items {
        match item {
            RawCarItem::Charge { id, name, days_of_week, start_enabled, start_time, end_enabled, end_time, one_time, enabled, lat, lon } => {
                charge.push(ChargeScheduleJson {
                    id, name, days_of_week, start_enabled, start_time, end_enabled, end_time, one_time, enabled, latitude: lat, longitude: lon,
                })
            }
            RawCarItem::Precond { id, name, days_of_week, precondition_time, one_time, enabled, lat, lon } => {
                precondition.push(PreconditionScheduleJson { id, name, days_of_week, precondition_time, one_time, enabled, latitude: lat, longitude: lon })
            }
        }
    }
    Some(serde_json::json!({ "atMs": at, "charge": charge, "precondition": precondition, "leftOut": left_out }))
}

/// The helper's one-shot verbs: the page's list reads (`schedules`, which
/// never wakes the car, or `schedules-wake` for "Wake and load") and, without
/// the car-control service (`--dev`), a plain send.
struct HelperCar;

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

impl HelperCar {
    fn read(&self, wake: bool, limit: Duration) -> BoxFuture<'_, Result<ScheduleSnapshot, String>> {
        Box::pin(async move {
            let verb = read_verb(wake);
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

/// The helper verb of a list read: `schedules` never wakes the car; only the
/// page's explicit "Wake and load" uses `schedules-wake` (S.2, I.9).
fn read_verb(wake: bool) -> &'static str {
    if wake { "schedules-wake" } else { "schedules" }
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
            // The list `ver` the page sends back with an edit (Q106) is this one.
            if let Some(view) = crate::carlink::sched_view() {
                body["sync"] = serde_json::json!(view);
            }
            (StatusCode::OK, Json(body))
        }
        Err(message) if message.starts_with("unreadable: ") => {
            let mut e = crate::json_error(StatusCode::BAD_GATEWAY, &format!("the car's schedule reply was {message}"));
            e.1.0["last"] = serde_json::json!(last_read(store));
            e
        }
        Err(message) => {
            let asleep = !wake && looks_asleep(&message);
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": if asleep { "The car didn't answer. It may be asleep.".to_string() } else { format!("reading schedules failed: {message}") },
                    "asleep": asleep,
                    "last": last_read(store),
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

    /// The item an edit or delete changes; None for an add (no id yet).
    fn target(&self) -> Option<ItemId> {
        match self {
            PageEdit::Charge(s) => (s.id != 0).then_some(ItemId::Charge(s.id)),
            PageEdit::Precond(s) => (s.id != 0).then_some(ItemId::Precond(s.id)),
            PageEdit::Remove(item) => Some(*item),
        }
    }

    /// The helper verb (the `--dev` path) and the answer.
    fn plan(&self) -> Result<(String, serde_json::Value), String> {
        fn json<T: serde::Serialize>(v: &T) -> Result<String, String> {
            serde_json::to_string(v).map_err(|e| e.to_string())
        }
        Ok(match self {
            PageEdit::Charge(s) => (format!("charge-schedule-add:{}", json(s)?), serde_json::json!({ "ok": true, "id": s.id })),
            PageEdit::Precond(s) => (format!("precondition-schedule-add:{}", json(s)?), serde_json::json!({ "ok": true, "id": s.id })),
            PageEdit::Remove(item) => {
                let (kind, id) = match item {
                    ItemId::Charge(id) => ("charge", id),
                    ItemId::Precond(id) => ("precondition", id),
                    _ => return Err("not a car schedule".into()),
                };
                (format!("{kind}-schedule-remove:{id}"), serde_json::json!({ "ok": true }))
            }
        })
    }

    /// The car command, what the car should show afterwards, and the answer.
    fn car_plan(&self) -> Result<(CarCmd, Expect, serde_json::Value), String> {
        Ok(match self {
            PageEdit::Charge(s) => {
                let raw = raw_charge(s);
                (crate::carlink::exec::write_cmd(&raw), Expect::Item(raw), serde_json::json!({ "ok": true, "id": s.id }))
            }
            PageEdit::Precond(s) => {
                let raw = raw_precond(s);
                (crate::carlink::exec::write_cmd(&raw), Expect::Item(raw), serde_json::json!({ "ok": true, "id": s.id }))
            }
            PageEdit::Remove(item) => {
                let cmd = match item {
                    ItemId::Charge(id) => CarCmd::ChargeScheduleRemove { id: *id },
                    ItemId::Precond(id) => CarCmd::PrecondScheduleRemove { id: *id },
                    _ => return Err("not a car schedule".into()),
                };
                (cmd, Expect::Gone(*item), serde_json::json!({ "ok": true }))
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
/// E.2 (Q106): the page's car edits need Park, like every car action.
pub(crate) const NOT_IN_PARK: &str = "Car schedules can be changed only in Park";
pub(crate) const GEAR_UNKNOWN: &str = "The car's gear could not be read, so nothing was sent";
/// The first read (is the car asleep?) failed: nothing was woken or sent.
pub(crate) const STATE_UNKNOWN: &str = "The car's state could not be read, so nothing was sent";
pub(crate) const CHANGED: &str = "This changed on the Pi or in the car since the page loaded. Nothing was sent; check it and try again";
pub(crate) const TIMED_OUT: &str = "Timed out: nothing was sent to the car";
/// S.3 step 2 (Q106): a page edit has the window of the matching S verb.
const PAGE_WINDOW_MS: u64 = 75_000;
/// A wake's send estimate (as the executor's).
const WAKE_EST_MS: u64 = sentryusb_tesla_ble::carlink::cmd::EST_MS_VCSEC;
/// The read-back must finish within this long after the write.
const READ_BACK_MS: u64 = 15_000;
/// After a wake, BCS is polled every second for at most this long.
const WAKE_POLL_MS: u64 = 1_000;
const WAKE_MAX_MS: u64 = 20_000;
/// Guarded sends (a send the guard stopped is gated again) and gate rounds.
const SENDS: u32 = 3;
const GATE_ROUNDS: u32 = 8;

/// What the page's car edit talks to: the executor's BLE lease and clocks
/// (the same port the Sentry Mate commands use), and the BLE mutex.
pub(crate) struct PageCtx<'a> {
    pub port: &'a dyn crate::carlink::port::CarPort,
    pub env: &'a dyn crate::carlink::env::Env,
    pub ble: &'a tokio::sync::Mutex<()>,
}

/// Why a page edit ended before anything was sent, or how the send went.
fn answer(code: StatusCode, msg: &str, key: Option<&str>) -> (StatusCode, Json<serde_json::Value>) {
    let mut body = serde_json::json!({ "error": msg });
    if let Some(k) = key {
        body[k] = serde_json::json!(true);
    }
    (code, Json(body))
}

fn changed(ver: u64) -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::CONFLICT, Json(serde_json::json!({ "error": CHANGED, "changed": true, "ver": ver })))
}

fn page_refusal(r: crate::carlink::sched::PageRefusal) -> (StatusCode, Json<serde_json::Value>) {
    match r {
        crate::carlink::sched::PageRefusal::Changed { ver } => changed(ver),
        crate::carlink::sched::PageRefusal::TooMany => {
            answer(StatusCode::CONFLICT, crate::carlink::sched::TOO_MANY, None)
        }
    }
}

/// The E.2 gate of one page edit, on its lease: the reads the gate asks for
/// (a BCS read, then a GVD.Drive read started after the click), at most
/// `GATE_ROUNDS` of them. `Ok`: the time the gate's reads stay fresh until.
struct Gated {
    fresh_until: u64,
}

struct PageSession<'a> {
    lease: Box<dyn crate::carlink::port::Lease>,
    env: &'a dyn crate::carlink::env::Env,
    clicked: u64,
    deadline: u64,
}

enum Stop {
    /// Nothing sent; answer with this.
    Answer((StatusCode, Json<serde_json::Value>)),
}

impl PageSession<'_> {
    async fn bcs(&mut self) -> Read<BcsRead> {
        match self.lease.op(Op::Bcs).await {
            Ok(OpReply { t1, r: Reply::Bcs(b), .. }) => Read::Ok(BcsRead {
                finished_ms: t1,
                asleep: b.sleep == Sleep::Asleep,
                user_present: b.user_present,
                locked: b.lock.locked(),
            }),
            _ => Read::Failed,
        }
    }

    async fn drive(&mut self) -> Read<DriveRead> {
        match self.lease.op(Op::Read { what: ReadWhat::Drive }).await {
            Ok(OpReply { t0, t1, r: Reply::Read(Snap::Drive(d)), .. }) => {
                Read::Ok(DriveRead { started_ms: t0, finished_ms: t1, shift: d.shift.map(|s| s.as_park()), speed: d.speed })
            }
            _ => Read::Failed,
        }
    }

    fn past_deadline(&self, est: u64) -> bool {
        self.env.mono_ms() + est > self.deadline
    }

    /// Wake a sleeping car (only before the deadline), then poll BCS until
    /// it is awake (at most 20 s, never past the deadline).
    async fn wake(&mut self) -> Result<(), Stop> {
        if self.past_deadline(WAKE_EST_MS) {
            return Err(Stop::Answer(answer(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT, Some("timedOut"))));
        }
        let not_after = self.deadline.saturating_sub(WAKE_EST_MS);
        let woke = match self.lease.op(Op::Wake { not_after }).await {
            Ok(OpReply { r: Reply::Send(SendOutcome::Replied(CarReply::Ok | CarReply::Already(_))), .. }) => Ok(()),
            Ok(OpReply { r: Reply::Send(SendOutcome::NotSent(NotSent::Guard)), .. }) => {
                return Err(Stop::Answer(answer(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT, Some("timedOut"))));
            }
            Ok(OpReply { r: Reply::Send(SendOutcome::Replied(CarReply::Refused(m))), .. }) => Err(m),
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => Err(msg),
            Ok(_) => Err("the wake was not sent".to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(m) = woke {
            return Err(Stop::Answer(crate::json_error(StatusCode::BAD_GATEWAY, &format!("The car did not wake up, so nothing was sent: {m}"))));
        }
        let start = self.env.mono_ms();
        loop {
            if let Read::Ok(b) = self.bcs().await
                && !b.asleep
            {
                return Ok(());
            }
            let now = self.env.mono_ms();
            if now.saturating_sub(start) >= WAKE_MAX_MS || now >= self.deadline {
                return Err(Stop::Answer(crate::json_error(StatusCode::BAD_GATEWAY, "The car did not wake up, so nothing was sent")));
            }
            tokio::time::sleep(Duration::from_millis(WAKE_POLL_MS)).await;
        }
    }

    /// E.2 on fresh reads for a send of `est` ms: BCS, then a GVD.Drive read
    /// started after the click, both finished ≤ 2 s before the send.
    async fn gate(&mut self, est: u64) -> Result<Gated, Stop> {
        let row = gate_row();
        let mut bcs = Read::NotRead;
        let mut drive = Read::NotRead;
        for _ in 0..GATE_ROUNDS {
            if self.past_deadline(est) {
                return Err(Stop::Answer(answer(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT, Some("timedOut"))));
            }
            let inp = GateInput { accepted_ms: self.clicked, send_ms: self.env.mono_ms() + SEND_ALLOWANCE_MS, bcs, drive };
            match park::gate(&row, &inp) {
                Gate::Need(NeedRead::Bcs) => bcs = self.bcs().await,
                Gate::Need(NeedRead::Drive) => drive = self.drive().await,
                Gate::Refuse(ParkRefusal::NotInPark) => {
                    return Err(Stop::Answer(answer(StatusCode::CONFLICT, NOT_IN_PARK, Some("notInPark"))));
                }
                Gate::Refuse(_) => return Err(Stop::Answer(answer(StatusCode::CONFLICT, GEAR_UNKNOWN, Some("gearUnknown")))),
                // A waking row never passes asleep; the caller woke the car.
                Gate::PassAsleep => return Err(Stop::Answer(crate::json_error(StatusCode::BAD_GATEWAY, "The car is asleep, so nothing was sent"))),
                Gate::Exempt | Gate::Pass => {
                    let finished = match (bcs, drive) {
                        (Read::Ok(b), Read::Ok(d)) => b.finished_ms.min(d.finished_ms),
                        (Read::Ok(b), _) => b.finished_ms,
                        _ => self.env.mono_ms(),
                    };
                    return Ok(Gated { fresh_until: finished + park::FRESH_MS });
                }
            }
        }
        Err(Stop::Answer(answer(StatusCode::CONFLICT, GEAR_UNKNOWN, Some("gearUnknown"))))
    }

    /// Both schedule lists (B.1a: a new id is unique against both).
    async fn lists(&mut self) -> Result<Vec<RawCarItem>, String> {
        let mut out = Vec::new();
        for what in [ReadWhat::ChargeSched, ReadWhat::PrecondSched] {
            match self.lease.op(Op::Read { what }).await {
                Ok(OpReply { r: Reply::Read(Snap::ChargeSched(l)), .. }) => out.extend(l.iter().map(raw_charge)),
                Ok(OpReply { r: Reply::Read(Snap::PrecondSched(l)), .. }) => out.extend(l.iter().map(raw_precond)),
                Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => return Err(msg),
                Ok(_) => return Err("unexpected answer".into()),
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(out)
    }
}

/// The gate's registry row for a car-schedule write (the internal builders
/// all share it: gated, wakes if asleep).
fn gate_row() -> sentryusb_carlink::registry::Resolved {
    use sentryusb_carlink::registry::{Lookup, lookup};
    let (Lookup::Internal(row) | Lookup::Row(row)) = lookup("charge-schedule-remove") else {
        unreachable!("charge-schedule-remove is a registry row")
    };
    let args = sentryusb_carlink::json::parse_object(br#"{"sched_id":"1"}"#, &sentryusb_carlink::json::ParseOptions::PAYLOAD)
        .unwrap_or_else(|_| unreachable!("fixed args"));
    row.resolve(&args).unwrap_or_else(|_| unreachable!("fixed args resolve"))
}

/// The allowance for an op to reach the session (as the executor's).
const SEND_ALLOWANCE_MS: u64 = 300;

/// The Pi page's car edit (S.3 step 2 with `origin:"pi"`, E.2, Q106), paired
/// or not:
/// 1. before any wake, the conflict rule with the list `ver` the page was
///    loaded with (`page_ver`) as `base_version`, and the add limit;
/// 2. the BLE slot (at most 2 s, else "busy"; nothing is queued or repeated);
/// 3. the 75 s deadline from the click (monotonic), checked before the wake
///    and before every send; after it nothing is sent;
/// 4. wake if asleep, then the E.2 Park gate (a GVD.Drive read started after
///    the click);
/// 5. the store's edit lock, a fresh read of both lists (a failed one sends
///    nothing), the conflict rule again, the new id unique against that read;
/// 6. the gate again on reads ≤ 2 s old, the send, then the read-back: kept →
///    one `pi` version; something else → the car's version and 502; the
///    read-back failed → "Sent; not read back yet" (unconfirmed `pi` write).
pub(crate) async fn edit_car(
    ctx: &PageCtx<'_>,
    store: &crate::carlink::sched::SchedStore,
    mut edit: PageEdit,
    page_ver: Option<u64>,
) -> (StatusCode, Json<serde_json::Value>) {
    let clicked = ctx.env.mono_ms();
    let deadline = clicked + PAGE_WINDOW_MS;
    // Answers before the wake (E.2): from the Pi's own list.
    let Some(page_ver) = page_ver else { return changed(store.ver()) };
    if let Err(r) = store.page_conflict(page_ver, edit.target()) {
        return page_refusal(r);
    }
    let Ok(_slot) = tokio::time::timeout(Duration::from_secs(2), ctx.ble.lock()).await else {
        return crate::json_error(StatusCode::CONFLICT, BUSY);
    };
    let lease = match ctx.port.lease(crate::carlink::port::Cancel::new()).await {
        Ok(l) => l,
        Err(e) => {
            return crate::json_error(StatusCode::BAD_GATEWAY, &format!("The Pi has no Bluetooth link to the car right now: {e}"));
        }
    };
    let mut s = PageSession { lease, env: ctx.env, clicked, deadline };
    let r = edit_on(&mut s, store, &mut edit, page_ver).await;
    s.lease.bye().await;
    match r {
        Ok(a) | Err(Stop::Answer(a)) => a,
    }
}

async fn edit_on(
    s: &mut PageSession<'_>,
    store: &crate::carlink::sched::SchedStore,
    edit: &mut PageEdit,
    page_ver: u64,
) -> Result<(StatusCode, Json<serde_json::Value>), Stop> {
    let est = sentryusb_tesla_ble::carlink::cmd::EST_MS_INFOTAINMENT;
    match s.bcs().await {
        Read::Ok(b) if b.asleep => s.wake().await?,
        Read::Ok(_) => {}
        // Not the gear: whether the car is asleep could not be read. The
        // page treats it like an unknown gear (nothing sent, try again).
        _ => return Err(Stop::Answer(answer(StatusCode::CONFLICT, STATE_UNKNOWN, Some("gearUnknown")))),
    }
    // The gate before anything is read: out of Park ends it here.
    s.gate(est).await?;
    // S.3 step 1's lock, held until the read-back is recorded.
    let remaining = s.deadline.saturating_sub(s.env.mono_ms());
    let Ok(_edit) = tokio::time::timeout(Duration::from_millis(remaining), store.edit.lock()).await else {
        return Err(Stop::Answer(answer(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT, Some("timedOut"))));
    };
    // S.3 step 2 / I.9: never a write without a fresh read.
    let fresh = match s.lists().await {
        Ok(f) => f,
        Err(m) => {
            return Ok(crate::json_error(StatusCode::BAD_GATEWAY, &format!("Could not read the car's schedules, so nothing was sent: {m}")));
        }
    };
    store.car_read(&fresh, crate::carlink::wall_ms());
    if let Err(r) = store.page_conflict(page_ver, edit.target()) {
        return Ok(page_refusal(r));
    }
    if let Some(id) = edit.id_mut() {
        let ids: Vec<u64> = fresh.iter().map(|r| raw_id(r).1).collect();
        assign_id(id, &ids);
    }
    let (cmd, expect, ok) = match edit.car_plan() {
        Ok(p) => p,
        Err(e) => return Ok(crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &e)),
    };
    let est = cmd.est_ms();
    store.begin_write();
    let mut written = false;
    for _ in 0..SENDS {
        let g = s.gate(est).await?;
        let not_after = g.fresh_until.min(s.deadline.saturating_sub(est));
        let reply = s.lease.op(Op::Send { cmd: cmd.clone(), not_after }).await;
        match reply {
            Ok(OpReply { r: Reply::Send(o), .. }) => match o {
                SendOutcome::Replied(CarReply::Ok | CarReply::Already(_)) => {
                    written = true;
                    break;
                }
                SendOutcome::Replied(CarReply::Refused(m)) => {
                    return Ok(crate::json_error(StatusCode::BAD_GATEWAY, &format!("The car refused the change: {m}")));
                }
                // The reads were too old by the send, or the car did not run
                // it: gated again, while the deadline allows.
                SendOutcome::NotSent(NotSent::Guard) | SendOutcome::NotExecuted(_) => continue,
                SendOutcome::NotSent(NotSent::Cancelled) => return Ok(answer(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT, Some("timedOut"))),
                SendOutcome::NotSent(NotSent::Connect(m) | NotSent::Handshake(m)) => {
                    return Ok(crate::json_error(StatusCode::BAD_GATEWAY, &format!("The car didn't answer, so nothing was sent: {m}")));
                }
                // Written, no usable answer: the read-back tells.
                SendOutcome::Unknown { .. } | SendOutcome::WaitingForTap => {
                    written = true;
                    break;
                }
            },
            Ok(OpReply { r: Reply::Err { msg, .. }, .. }) => {
                return Ok(crate::json_error(StatusCode::BAD_GATEWAY, &format!("the car refused or didn't answer: {msg}")));
            }
            Ok(_) => return Ok(crate::json_error(StatusCode::BAD_GATEWAY, "the car refused or didn't answer")),
            Err(e) => return Ok(crate::json_error(StatusCode::BAD_GATEWAY, &format!("the car refused or didn't answer: {e}"))),
        }
    }
    if !written {
        return Ok(answer(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT, Some("timedOut")));
    }
    // The read-back (not a send: it may run past the deadline).
    let target = expect.target();
    let back = tokio::time::timeout(Duration::from_millis(READ_BACK_MS), s.lists()).await;
    let now = crate::carlink::wall_ms();
    let Ok(Ok(raw)) = back else {
        if let Ok(body) = expect.unconfirmed_body() {
            store.set_unconfirmed(target, Origin::Pi, body.as_ref(), now);
        }
        let mut ok = ok;
        ok["readBack"] = serde_json::json!(false);
        ok["message"] = serde_json::json!("Sent; not read back yet");
        return Ok((StatusCode::OK, Json(ok)));
    };
    if !expect.kept(&raw) {
        store.car_read(&raw, now);
        return Ok(crate::json_error(StatusCode::BAD_GATEWAY, "The car did not keep the change"));
    }
    if expect.unconfirmed_body().is_ok() {
        store.car_write_read_back(&raw, target, Origin::Pi, now);
    } else {
        // Kept, but not an S.2 item: only the car copy changes (unaddressable).
        store.car_read(&raw, now);
    }
    Ok((StatusCode::OK, Json(ok)))
}

/// An edit from the page, in production. `page_ver`: the list `ver` the page
/// was loaded with.
async fn page_edit(edit: PageEdit, page_ver: Option<u64>) -> (StatusCode, Json<serde_json::Value>) {
    match crate::carlink::sched_store() {
        Some(store) => {
            let ble = crate::carlink::heat::ble();
            let (port, env) = crate::carlink::heat::prod_port_env();
            edit_car(&PageCtx { port, env, ble: &ble }, store, edit, page_ver).await
        }
        // Without the car-control service (`--dev`): send as before.
        None => {
            let mut edit = edit;
            if let Some(id) = edit.id_mut() {
                assign_id(id, &[]);
            }
            let (verb, ok) = match edit.plan() {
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

/// The list `ver` the page was loaded with (Q106), sent beside the schedule.
fn page_ver(body: &serde_json::Value) -> Option<u64> {
    body.get("ver").and_then(serde_json::Value::as_u64)
}

fn parse<T: serde::de::DeserializeOwned>(mut body: serde_json::Value) -> Result<T, (StatusCode, Json<serde_json::Value>)> {
    if let Some(o) = body.as_object_mut() {
        o.remove("ver");
    }
    serde_json::from_value(body).map_err(|e| crate::json_error(StatusCode::BAD_REQUEST, &format!("Invalid schedule: {e}")))
}

/// POST /api/schedules/charge (the schedule, plus the page's list `ver`)
pub async fn save_charge(State(state): State<AppState>, Json(body): Json<serde_json::Value>) -> (StatusCode, Json<serde_json::Value>) {
    let ver = page_ver(&body);
    let mut s: ChargeScheduleJson = match parse(body) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if let Err(e) = validated(&mut s, |s| &mut s.id, ChargeScheduleJson::validate) {
        return e;
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    page_edit(PageEdit::Charge(s), ver).await
}

/// POST /api/schedules/precondition (the schedule, plus the page's list `ver`)
pub async fn save_precondition(State(state): State<AppState>, Json(body): Json<serde_json::Value>) -> (StatusCode, Json<serde_json::Value>) {
    let ver = page_ver(&body);
    let mut s: PreconditionScheduleJson = match parse(body) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if let Err(e) = validated(&mut s, |s| &mut s.id, PreconditionScheduleJson::validate) {
        return e;
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    page_edit(PageEdit::Precond(s), ver).await
}

/// The page's list `ver` on a delete (`?ver=`).
#[derive(Deserialize)]
pub struct VerQuery {
    #[serde(default)]
    ver: Option<u64>,
}

async fn remove(state: AppState, kind: &str, id: u64, ver: Option<u64>) -> (StatusCode, Json<serde_json::Value>) {
    if id == 0 {
        return crate::json_error(StatusCode::BAD_REQUEST, "schedule id must be a positive whole number");
    }
    if let Err(e) = ble_ready(&state).await {
        return e;
    }
    page_edit(PageEdit::Remove(item_of((kind == "charge", id))), ver).await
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
pub async fn delete_charge(State(state): State<AppState>, Path(id): Path<u64>, Query(q): Query<VerQuery>) -> (StatusCode, Json<serde_json::Value>) {
    remove(state, "charge", id, q.ver).await
}

/// DELETE /api/schedules/precondition/{id}
pub async fn delete_precondition(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Query(q): Query<VerQuery>,
) -> (StatusCode, Json<serde_json::Value>) {
    remove(state, "precondition", id, q.ver).await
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

    // ---- the page's car edits (P4.8, Q106) on the simulated car -----------

    use crate::carlink::env::{Env as _, FakeEnv};
    use crate::carlink::sched::{FakeSources, PiSources, SchedInfo, SchedStore};
    use crate::carlink::sim::{SimCar, assert_fresh_reads};
    use sentryusb_tesla_ble::carlink::read::ShiftFull;
    use std::sync::{Arc, Mutex};

    struct Rig {
        _d: tempfile::TempDir,
        env: Arc<FakeEnv>,
        car: SimCar,
        st: SchedStore,
        ble: tokio::sync::Mutex<()>,
    }

    fn rig() -> Rig {
        let d = tempfile::tempdir().unwrap();
        let env = Arc::new(FakeEnv::new(1_765_000_000_000));
        env.follow_tokio();
        let car = SimCar::new(env.clone());
        let st = SchedStore::open(d.path(), 1_000, FakeSources::new() as Arc<dyn PiSources>, Arc::new(Mutex::new(SchedInfo::default())));
        Rig { _d: d, env, car, st, ble: tokio::sync::Mutex::new(()) }
    }

    impl Rig {
        async fn edit(&self, edit: PageEdit, ver: Option<u64>) -> (StatusCode, serde_json::Value) {
            let ctx = PageCtx { port: &self.car, env: &*self.env, ble: &self.ble };
            let (code, Json(body)) = edit_car(&ctx, &self.st, edit, ver).await;
            (code, body)
        }
        /// The page loaded: the car's list as read, and the `ver` it shows.
        fn loaded(&self, list: Vec<ChargeScheduleJson>) -> u64 {
            self.car.set(|c| c.charge_sched = list.clone());
            self.st.car_read(&raw_items(&snap(list)), self.env.now_ms());
            self.st.ver()
        }
        fn sends(&self) -> Vec<CarCmd> {
            self.car.sends().into_iter().filter_map(|e| e.cmd).collect()
        }
        fn wakes(&self) -> usize {
            self.car.events().iter().filter(|e| e.op == "wake").count()
        }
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

    #[tokio::test(start_paused = true)]
    async fn a_page_edit_in_park_reads_fresh_writes_and_records_a_pi_version() {
        let r = rig();
        let v = r.loaded(vec![charge(5, 60, None)]);
        let (code, body) = r.edit(PageEdit::Charge(charge(5, 90, None)), Some(v)).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(r.sends().len(), 1);
        let view = r.st.view();
        assert_eq!(view.items["ch-5"].origin, "pi");
        assert!(view.items["ch-5"].ver > v);
        // Every send had a BCS and a GVD.Drive read ≤ 2 s before it.
        assert_fresh_reads(&r.car);
        let ops = r.car.ops();
        let first_drive = ops.iter().position(|o| *o == "drive").unwrap();
        assert!(first_drive < ops.iter().position(|o| *o == "send").unwrap());
    }

    /// Q106, I.8: with the car in D a page edit sends nothing (and says why);
    /// so does a gear that cannot be read.
    #[tokio::test(start_paused = true)]
    async fn a_page_edit_out_of_park_sends_nothing() {
        let r = rig();
        let v = r.loaded(vec![charge(5, 60, None)]);
        r.car.set(|c| {
            c.shift = Some(ShiftFull::D);
            c.speed = Some(30.0);
        });
        let (code, body) = r.edit(PageEdit::Remove(ItemId::Charge(5)), Some(v)).await;
        assert_eq!((code, body["error"].as_str()), (StatusCode::CONFLICT, Some(NOT_IN_PARK)));
        assert_eq!(body["notInPark"], true);
        assert!(r.sends().is_empty());
        assert!(!r.car.ops().contains(&"read"), "not even the lists are read");
        r.car.set(|c| c.drive_fail = 50);
        let (code, body) = r.edit(PageEdit::Charge(charge(5, 90, None)), Some(v)).await;
        assert_eq!((code, body["error"].as_str()), (StatusCode::CONFLICT, Some(GEAR_UNKNOWN)));
        assert!(r.sends().is_empty());
        // A failed first read (is it asleep?) says so, not "gear".
        r.car.set(|c| {
            c.drive_fail = 0;
            c.bcs_fail = 50;
        });
        let (code, body) = r.edit(PageEdit::Charge(charge(5, 90, None)), Some(v)).await;
        assert_eq!((code, body["error"].as_str()), (StatusCode::CONFLICT, Some(STATE_UNKNOWN)));
        assert_eq!(body["gearUnknown"], true);
        assert!(r.sends().is_empty());
        assert!(!r.car.ops().contains(&"wake"), "nothing woken");
        // A Pi item stays editable while driving: the warm-up and battery
        // heat edits never come here (they are Pi-only, see battery_heat).
    }

    /// Q106, I.8: an edit from a page loaded before the item changed sends
    /// nothing, decided before any car contact; an edit of another item still
    /// goes through. A `ver` above the list's (a re-pair reset it) or none at
    /// all is refused the same way.
    #[tokio::test(start_paused = true)]
    async fn a_page_edit_from_an_old_page_is_changed_and_sends_nothing() {
        let r = rig();
        let v = r.loaded(vec![charge(5, 60, None), charge(6, 60, None)]);
        // The Tesla app changed ch-5 since the page loaded.
        let now = r.loaded(vec![charge(5, 30, None), charge(6, 60, None)]);
        assert!(now > v);
        r.car.set(|c| c.sleep = Sleep::Asleep);
        let (code, body) = r.edit(PageEdit::Charge(charge(5, 90, None)), Some(v)).await;
        assert_eq!((code, body["changed"].as_bool()), (StatusCode::CONFLICT, Some(true)));
        assert_eq!(body["ver"].as_u64(), Some(now));
        assert!(r.car.events().is_empty(), "no wake, no read, no send");
        for ver in [Some(now + 1), None] {
            let (code, body) = r.edit(PageEdit::Remove(ItemId::Charge(6)), ver).await;
            assert_eq!((code, body["changed"].as_bool()), (StatusCode::CONFLICT, Some(true)));
        }
        assert!(r.car.events().is_empty());
        // Deleted meanwhile: changed too.
        let (code, _) = r.edit(PageEdit::Remove(ItemId::Charge(7)), Some(now)).await;
        assert_eq!(code, StatusCode::CONFLICT);
        // Another item, from the same old page: woken, gated, written.
        let (code, body) = r.edit(PageEdit::Remove(ItemId::Charge(6)), Some(v)).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(r.wakes(), 1);
        assert_eq!(r.sends(), vec![CarCmd::ChargeScheduleRemove { id: 6 }]);
        // I.8: a Pi-page delete is a new `ver` with `origin:"pi"`, the item absent.
        let view = r.st.view();
        assert!(!view.items.contains_key("ch-6"));
        assert!(view.ver > now);
        assert_eq!(view.origin, "pi");
        assert_eq!(r.st.view().items.get("ch-5").map(|m| m.origin), Some("car"));
    }

    /// Q106: the conflict rule runs again after the fresh read: a change the
    /// Pi had not seen yet is recorded (`car`) and nothing is written.
    #[tokio::test(start_paused = true)]
    async fn a_change_found_by_the_fresh_read_writes_nothing() {
        let r = rig();
        let v = r.loaded(vec![charge(5, 60, None)]);
        r.car.set(|c| c.charge_sched = vec![charge(5, 45, None)]);
        let (code, body) = r.edit(PageEdit::Charge(charge(5, 90, None)), Some(v)).await;
        assert_eq!((code, body["changed"].as_bool()), (StatusCode::CONFLICT, Some(true)));
        assert!(r.sends().is_empty());
        assert_eq!(r.st.view().items["ch-5"].origin, "car");
    }

    /// Q106, I.8: nothing is sent more than 75 s after the click (here the
    /// wake and the reads take that long).
    #[tokio::test(start_paused = true)]
    async fn a_page_edit_whose_75_s_have_passed_sends_nothing() {
        let r = rig();
        let v = r.loaded(vec![charge(5, 60, None)]);
        *r.car.0.read_ms.lock().unwrap() = 30_000;
        let (code, body) = r.edit(PageEdit::Charge(charge(5, 90, None)), Some(v)).await;
        assert_eq!((code, body["timedOut"].as_bool()), (StatusCode::GATEWAY_TIMEOUT, Some(true)), "{body}");
        assert!(r.sends().is_empty());
        for e in r.car.events().iter().filter(|e| matches!(e.op, "send" | "wake")) {
            assert!(e.written.is_none_or(|w| w <= e.t0 + 75_000));
        }
    }

    /// The page's "Saving will wake the car": a sleeping car is woken once,
    /// then gated and written.
    #[tokio::test(start_paused = true)]
    async fn a_page_edit_wakes_a_sleeping_car_then_gates_it() {
        let r = rig();
        let v = r.loaded(vec![]);
        r.car.set(|c| c.sleep = Sleep::Asleep);
        let (code, body) = r.edit(PageEdit::Charge(charge(0, 120, None)), Some(v)).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(r.wakes(), 1);
        assert_eq!(r.sends().len(), 1);
        assert_fresh_reads(&r.car);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_read_back_keeps_the_write_as_an_unconfirmed_pi_change() {
        let r = rig();
        let v = r.loaded(vec![charge(5, 60, None)]);
        // The fresh read's two lists, then the read-back fails.
        r.car.set(|c| c.sched_reads_ok = Some(2));
        let (code, body) = r.edit(PageEdit::Charge(charge(5, 90, None)), Some(v)).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["readBack"], false);
        let view = r.st.view();
        assert_eq!(view.unconfirmed.as_deref(), Some("ch-5"));
        let before = view.items["ch-5"].ver;
        // The next complete read shows the write: recorded as the Pi's.
        r.st.car_read(&raw_items(&snap(vec![charge(5, 90, None)])), r.env.now_ms());
        let view = r.st.view();
        assert_eq!(view.unconfirmed, None);
        assert_eq!(view.items["ch-5"].origin, "pi");
        assert!(view.items["ch-5"].ver > before);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_fresh_read_sends_nothing() {
        let r = rig();
        let v = r.loaded(vec![charge(5, 60, None)]);
        r.car.set(|c| c.sched_reads_ok = Some(0));
        let (code, _) = r.edit(PageEdit::Remove(ItemId::Charge(5)), Some(v)).await;
        assert_eq!(code, StatusCode::BAD_GATEWAY);
        assert!(r.sends().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_id_is_unique_against_the_fresh_read_not_the_old_copy() {
        let r = rig();
        let v = r.loaded(vec![]);
        let now = now_secs() as u64;
        // The Tesla app added schedules with the ids the clock would give,
        // after the store last read the car.
        r.car.set(|c| c.charge_sched = (now..now + 5).map(|id| charge(id, 60, None)).collect());
        let (code, body) = r.edit(PageEdit::Charge(charge(0, 120, None)), Some(v)).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let id = body["id"].as_u64().unwrap();
        assert!(id >= now + 5, "{id}");
        assert!(matches!(r.sends()[0], CarCmd::ChargeScheduleAdd { id: sent, .. } if sent == id));
    }

    #[tokio::test(start_paused = true)]
    async fn a_schedule_s2_cannot_show_is_still_kept_when_the_car_kept_it() {
        let r = rig();
        let v = r.loaded(vec![]);
        // Start equal to end: the page accepts it, S.3 does not.
        let odd = charge(0, 120, Some(120));
        let (code, body) = r.edit(PageEdit::Charge(odd), Some(v)).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let id = body["id"].as_u64().unwrap();
        let view = r.st.view();
        assert_eq!(view.car_read.unaddressable, 1);
        assert!(!view.items.contains_key(&format!("ch-{id}")));
        // It has no version of its own, so editing it again passes the rule.
        let (code, body) = r.edit(PageEdit::Remove(ItemId::Charge(id)), Some(r.st.ver())).await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_edit_waits_at_most_2_s_for_the_ble() {
        let r = rig();
        let v = r.loaded(vec![charge(5, 60, None)]);
        let _held = r.ble.lock().await;
        let (code, _) = r.edit(PageEdit::Remove(ItemId::Charge(5)), Some(v)).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert!(r.car.events().is_empty());
    }

    /// I.9: no read wakes a sleeping car (the re-reads and the page's list),
    /// except the page's explicit "Wake and load".
    #[test]
    fn only_wake_and_load_reads_with_a_wake() {
        assert_eq!(read_verb(false), "schedules");
        assert_eq!(read_verb(true), "schedules-wake");
    }

    #[test]
    fn the_page_sends_its_ver_beside_the_schedule() {
        let body = serde_json::json!({ "id": 5, "name": "Home", "daysOfWeek": 62, "ver": 12 });
        assert_eq!(page_ver(&body), Some(12));
        let s: ChargeScheduleJson = parse(body).unwrap();
        assert_eq!((s.id, s.days_of_week), (5, 62));
        assert_eq!(page_ver(&serde_json::json!({ "id": 5 })), None);
    }

    fn store(dir: &std::path::Path) -> SchedStore {
        SchedStore::open(dir, 1_000, FakeSources::new() as Arc<dyn PiSources>, Arc::new(Mutex::new(SchedInfo::default())))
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
