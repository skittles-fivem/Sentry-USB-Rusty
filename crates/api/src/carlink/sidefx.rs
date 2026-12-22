//! The I.6 side effects (design P3.5): the auto-relock after `unlock`, the
//! re-lock after `remote-start`, and the persistent Sentry hold; plus the
//! cache of the newest readings for the status (P3.6).

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sentryusb_carlink::fsutil;
use sentryusb_carlink::json::Obj;
use sentryusb_carlink::payload::{self, Gear, ResStatus, StateItem, Vehicle};
use sentryusb_tesla_ble::carlink::SENTRY_HOLD_FILE;
use sentryusb_tesla_ble::carlink::cmd::CarCmd;
use sentryusb_tesla_ble::carlink::lease::{CarReply, NotSent, Op, OpReply, Reply, SendOutcome, UnknownWhy};
use sentryusb_tesla_ble::carlink::read::{
    Bcs, ChargeSnap, ClimateSnap, ClosuresSnap, DriveSnap, MediaSnap, ReadWhat, ShiftFull, Sleep, Snap, SwUpdateSnap,
};
use sentryusb_tesla_ble::carlink::readings::Readings;

use super::env::Env;
use super::exec::{Observed, SideFx};
use super::port::{CarPort, Cancel};
use super::verbs::{self, CarFacts, Reading};

// ---------------------------------------------------------------- Sentry hold

/// Write the hold (`{"v":1,"set_ms":…,"id":…}`, 0600) in the control folder,
/// unless one is there already (SPEC-Q83, SPEC-Q91: an older hold keeps its id
/// and `set_ms`, so a later `sentry-off` that the car refuses cannot remove
/// it). True when this call wrote it.
pub(crate) fn write_hold(root: &Path, id: &str, now_ms: u64) -> io::Result<bool> {
    match std::fs::symlink_metadata(root.join(SENTRY_HOLD_FILE)) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let j = serde_json::json!({ "v": 1, "set_ms": now_ms, "id": id });
    fsutil::write_atomic(root, SENTRY_HOLD_FILE, j.to_string().as_bytes(), 0o600)?;
    Ok(true)
}

/// The id in the hold file, when it can be read.
fn hold_id(root: &Path) -> Option<String> {
    let b = std::fs::read(root.join(SENTRY_HOLD_FILE)).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
    v.get("id").and_then(serde_json::Value::as_str).map(str::to_string)
}

/// Remove the hold only when command `id` wrote it (SPEC-Q83, SPEC-Q91).
pub(crate) fn clear_hold_of(root: &Path, id: &str, why: &str) -> io::Result<bool> {
    if hold_id(root).as_deref() != Some(id) {
        return Ok(false);
    }
    clear_hold(root, why)
}

/// Remove the hold. True when one was removed.
pub(crate) fn clear_hold(root: &Path, why: &str) -> io::Result<bool> {
    match std::fs::remove_file(root.join(SENTRY_HOLD_FILE)) {
        Ok(()) => {
            // SPEC-Q83: D.8 has no entry kind for it.
            tracing::info!("Sentry Mate control: the Sentry hold is released ({why})");
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The hold as the page shows it: None when there is none; `since_ms` when
/// the file says when it was set.
pub(crate) fn hold_state(root: &Path) -> Option<Option<u64>> {
    let p = root.join(SENTRY_HOLD_FILE);
    if !sentryusb_tesla_ble::carlink::sentry_hold_active_at(&p) {
        return None;
    }
    let since = std::fs::read(&p)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("set_ms").and_then(serde_json::Value::as_u64));
    Some(since)
}

/// A gear that means the car left Park.
pub(crate) fn left_park(shift: Option<ShiftFull>) -> bool {
    matches!(shift, Some(ShiftFull::R | ShiftFull::N | ShiftFull::D))
}

fn gear_left_park(g: Option<Gear>) -> bool {
    matches!(g, Some(Gear::R | Gear::N | Gear::D))
}

/// The telemetry gate file's gear when at most `max_age_ms` old and, when
/// `after_wall_ms` is given, read after that wall time (SPEC-Q92: a reading
/// from before the unlock or the `sentry-off` says nothing about since).
pub(crate) fn gate_file_gear(env: &dyn Env, max_age_ms: u64, after_wall_ms: Option<u64>) -> Option<Gear> {
    let now = env.now_ms();
    let v = env.car(now).vehicle;
    let age = v.gear_age_ms?;
    let read_at = now.saturating_sub(age);
    v.gear.filter(|_| age <= max_age_ms && after_wall_ms.is_none_or(|a| read_at > a))
}

// ---------------------------------------------------------------- the status cache

/// The newest reading of each kind, from a lease (P3.6) or the telemetry
/// daemon's file, with when it was made on `Env::mono_ms`.
#[derive(Debug, Clone, Default)]
pub(crate) struct CarCache {
    pub bcs: Option<(Bcs, u64)>,
    pub drive: Option<(DriveSnap, u64)>,
    pub hello: Option<(bool, bool, u64)>,
    pub charge: Option<(ChargeSnap, u64)>,
    pub climate: Option<(ClimateSnap, u64)>,
    pub closures: Option<(ClosuresSnap, u64)>,
    pub media: Option<(MediaSnap, u64)>,
    pub sw_update: Option<(SwUpdateSnap, u64)>,
}

/// Keep `s` unless the slot has a newer reading. A time later than `now` is
/// wrong (the clock never steps) and would hide every real reading: ignored.
fn keep<T: Copy>(slot: &mut Option<(T, u64)>, s: &T, at: u64, now: u64) {
    if at <= now && slot.is_none_or(|(_, old)| at >= old) {
        *slot = Some((*s, at));
    }
}

const CACHE_BCS_MS: u64 = 10 * 60_000;
const CACHE_SESSION_MS: u64 = 5 * 60_000;

impl CarCache {
    pub(crate) fn observe(&mut self, r: &Observed<'_>, now: u64) {
        match *r {
            Observed::Bcs { bcs, at_mono } => keep(&mut self.bcs, bcs, at_mono, now),
            Observed::Drive { drive, at_mono } => keep(&mut self.drive, drive, at_mono, now),
            Observed::Hello { vcsec, infotainment, at_mono } => self.hello = Some((vcsec, infotainment, at_mono)),
            Observed::Snap { snap, at_mono } => match snap {
                Snap::Charge(s) => keep(&mut self.charge, s, at_mono, now),
                Snap::Climate(s) => keep(&mut self.climate, s, at_mono, now),
                Snap::Closures(s) => keep(&mut self.closures, s, at_mono, now),
                Snap::Media(s) => keep(&mut self.media, s, at_mono, now),
                Snap::SwUpdate(s) => keep(&mut self.sw_update, s, at_mono, now),
                Snap::Drive(s) => keep(&mut self.drive, s, at_mono, now),
                Snap::Location(_) | Snap::ChargeSched(_) | Snap::PrecondSched(_) => {}
            },
        }
    }

    /// Take the daemon's readings that are newer than ours. The caller checked
    /// that they are of the paired car.
    pub(crate) fn merge(&mut self, r: &Readings, now: u64) {
        fn take<T: Copy>(slot: &mut Option<(T, u64)>, r: &Option<sentryusb_tesla_ble::carlink::readings::At<T>>, now: u64) {
            if let Some(a) = r {
                keep(slot, &a.s, a.at_mono, now);
            }
        }
        take(&mut self.bcs, &r.bcs, now);
        take(&mut self.charge, &r.charge, now);
        take(&mut self.climate, &r.climate, now);
        take(&mut self.closures, &r.closures, now);
        take(&mut self.media, &r.media, now);
        take(&mut self.sw_update, &r.software_update, now);
    }

    /// `vehicle.state`: every key the newest reading of its kind gives, with
    /// that reading's true age, however old. A key the reading does not give
    /// is left out, never filled from an older one.
    pub(crate) fn state(&self, car: &CarFacts, mono_now: u64) -> Vec<StateItem> {
        let mut out = Vec::new();
        let mut add = |keys: &[&str], r: &Reading<'_>, at: u64| {
            for (k, v) in verbs::state(keys, r, &Obj::new()).iter() {
                // A car without a tonneau leaves its field out, which decodes
                // as closed.
                if k != "tonneau_open" || car.cybertruck {
                    out.extend(StateItem::new(k, v, mono_now.saturating_sub(at)));
                }
            }
        };
        if let Some((b, at)) = &self.bcs {
            add(verbs::BCS_KEYS, &Reading::Bcs(b), *at);
        }
        let snaps = [
            self.charge.map(|(s, at)| (Snap::Charge(s), at)),
            self.climate.map(|(s, at)| (Snap::Climate(s), at)),
            self.closures.map(|(s, at)| (Snap::Closures(s), at)),
            self.media.map(|(s, at)| (Snap::Media(s), at)),
            self.sw_update.map(|(s, at)| (Snap::SwUpdate(s), at)),
        ];
        for (s, at) in snaps.iter().flatten() {
            add(verbs::status_keys(s), &Reading::Snap(s), *at);
        }
        out
    }

    /// The D.7 `session` flags (false once older than 5 min).
    pub(crate) fn session(&self, mono_now: u64) -> (bool, bool) {
        match self.hello {
            Some((v, i, at)) if mono_now.saturating_sub(at) <= CACHE_SESSION_MS => (v, i),
            _ => (false, false),
        }
    }

    /// Fill `vehicle` (from the gate file) with the cached readings (SPEC-Q49).
    pub(crate) fn vehicle(&self, mut v: Vehicle, mono_now: u64) -> Vehicle {
        if let Some((b, at)) = self.bcs.filter(|(_, at)| mono_now.saturating_sub(*at) <= CACHE_BCS_MS) {
            v.asleep = match b.sleep {
                Sleep::Asleep => Some(true),
                Sleep::Awake => Some(false),
                Sleep::Unknown => None,
            };
            v.user_present = b.user_present;
            let c = b.closures;
            let doors = [c.front_driver_door, c.front_passenger_door, c.rear_driver_door, c.rear_passenger_door];
            let mut mask = Some(0u8);
            for (bit, d) in doors.iter().enumerate() {
                mask = match (mask, d.open()) {
                    (Some(m), Some(true)) => Some(m | 1 << bit),
                    (Some(m), Some(false)) => Some(m),
                    _ => None,
                };
            }
            v.bcs = match (b.lock.locked(), mask, c.frunk.open(), c.trunk.open(), c.charge_port.open()) {
                (Some(locked), Some(doors_open), Some(frunk_open), Some(trunk_open), Some(charge_port_open)) => {
                    Some(payload::Bcs { locked, doors_open, frunk_open, trunk_open, charge_port_open, age_ms: mono_now.saturating_sub(at) })
                }
                _ => None,
            };
        }
        if let Some((d, at)) = self.drive {
            let age = mono_now.saturating_sub(at);
            let gear = d.shift.and_then(|s| match s {
                ShiftFull::P => Some(Gear::P),
                ShiftFull::R => Some(Gear::R),
                ShiftFull::N => Some(Gear::N),
                ShiftFull::D => Some(Gear::D),
                ShiftFull::Sna => Some(Gear::Sna),
                ShiftFull::Invalid => None,
            });
            if gear.is_some() && v.gear_age_ms.is_none_or(|g| age < g) {
                v.gear = gear;
                v.gear_age_ms = Some(age);
            }
        }
        v
    }
}

// ---------------------------------------------------------------- relock watches

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchKind {
    /// I.6 auto-relock after `unlock`.
    Unlock,
    /// I.6 re-lock 120 s after `remote-start` without D.
    RemoteStart,
}

impl WatchKind {
    /// The D.8 `relock` `why` of this watch.
    pub(crate) fn why(self) -> sentryusb_carlink::payload::RelockWhy {
        match self {
            WatchKind::Unlock => sentryusb_carlink::payload::RelockWhy::NoDoor,
            WatchKind::RemoteStart => sentryusb_carlink::payload::RelockWhy::RemoteStart,
        }
    }

    /// The verb that starts this kind of watch (`done`, or it may have run).
    pub(crate) fn of_verb(verb: &str) -> Option<WatchKind> {
        match verb {
            "unlock" => Some(WatchKind::Unlock),
            "remote-start" => Some(WatchKind::RemoteStart),
            _ => None,
        }
    }
    fn file(self) -> &'static str {
        match self {
            WatchKind::Unlock => "relock-unlock.json",
            WatchKind::RemoteStart => "relock-remote-start.json",
        }
    }
}

/// A saved watch (I.6, answer Q98): `{id, why, saved_ms}` written (fsync)
/// before the unlock or remote-start is sent, given its window end when the
/// watch starts, removed when the watch ends. A record with no `saved_ms` (an
/// older build's) fails the age check and is dropped.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct WatchRecord {
    pub v: u32,
    pub id: String,
    /// Wall ms the record was saved (the age check after a restart, on the
    /// synced clock).
    #[serde(default)]
    pub saved_ms: u64,
    /// Wall ms the window ends (display, and what is left after a restart);
    /// None while the command still runs.
    #[serde(default)]
    pub end_wall_ms: Option<u64>,
}

/// I.6: a record older than this at the (synced) restart is dropped.
pub(crate) const RECORD_MAX_AGE_MS: u64 = 15 * 60_000;

/// The push when the car was not locked again. `why`: the `relock` entry's
/// code, or `restart` when the Pi restarted before it could.
pub(crate) fn relock_notice(kind: WatchKind, why: &str) -> String {
    let after = match kind {
        WatchKind::Unlock => "an unlock",
        WatchKind::RemoteStart => "a remote start",
    };
    let why = match why {
        "car_refused" => "the car refused",
        "no_session" => "the car did not accept the Pi's key",
        "timeout" => "the car did not answer",
        "ble_down" => "no Bluetooth connection to the car",
        "restart" => "the Pi restarted",
        _ => "a Bluetooth error",
    };
    format!("The Pi could not lock the car again after {after} from Sentry Mate ({why}). Check that it is locked.")
}

/// What a running watch did so far (for the `relock` entry of a watch that
/// master off or unpair drops, D.8): lock frames written, the last try's code.
#[derive(Debug, Default)]
pub(crate) struct WatchProgress {
    attempts: std::sync::atomic::AtomicU64,
    code: std::sync::Mutex<Option<&'static str>>,
}

impl WatchProgress {
    pub(crate) fn new() -> Arc<WatchProgress> {
        Arc::new(WatchProgress::default())
    }
    fn set(&self, attempts: u64, code: &'static str) {
        self.attempts.store(attempts, std::sync::atomic::Ordering::SeqCst);
        *self.code.lock().unwrap_or_else(|e| e.into_inner()) = Some(code);
    }
    /// `(attempts, last code)`; no code while no lock was tried.
    pub(crate) fn get(&self) -> (u64, Option<&'static str>) {
        (self.attempts.load(std::sync::atomic::Ordering::SeqCst), *self.code.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

pub(crate) fn write_watch_record(
    root: &Path,
    kind: WatchKind,
    id: &str,
    saved_ms: u64,
    end_wall_ms: Option<u64>,
) -> io::Result<()> {
    let rec = WatchRecord { v: 2, id: id.to_string(), saved_ms, end_wall_ms };
    let bytes = serde_json::to_vec(&rec).map_err(io::Error::other)?;
    fsutil::write_atomic(root, kind.file(), &bytes, 0o600)
}

pub(crate) fn read_watch_record(root: &Path, kind: WatchKind) -> Option<WatchRecord> {
    let b = std::fs::read(root.join(kind.file())).ok()?;
    match serde_json::from_slice::<WatchRecord>(&b) {
        Ok(r) => Some(r),
        Err(e) => {
            tracing::warn!("Sentry Mate control: a damaged relock record is ignored: {e}");
            let _ = std::fs::remove_file(root.join(kind.file()));
            None
        }
    }
}

/// Remove the record when it is command `id`'s.
pub(crate) fn remove_watch_record(root: &Path, kind: WatchKind, id: &str) {
    if read_watch_record(root, kind).is_some_and(|r| r.id == id)
        && let Err(e) = std::fs::remove_file(root.join(kind.file()))
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("Sentry Mate control: could not remove the relock record: {e}");
    }
}

pub(crate) const REMOTE_START_WINDOW_MS: u64 = 120_000;
const POLL_MS: u64 = 5000;
/// SPEC-Q81: the gate file counts for a relock watch at this age or younger.
const GATE_FILE_MAX_MS: u64 = 10_000;
const LOCK_NOT_AFTER_MS: u64 = 5000;
const LOCK_RETRY_MS: u64 = 2000;
const LOCK_RETRY_FOR_MS: u64 = 30_000;

/// What a watch needs.
pub(crate) struct WatchDeps {
    pub port: Arc<dyn CarPort>,
    pub env: Arc<dyn Env>,
    /// The BLE mutex the executor holds for a whole command.
    pub ble: Arc<tokio::sync::Mutex<()>>,
    /// Set by master off and unpair (which write the watch's `dropped`
    /// entry), and for an unlock watch by a `lock` that ended `done`. Never
    /// by a cancel (I.6).
    pub stop: Arc<Cancel>,
    pub fx: Arc<dyn SideFx>,
    pub progress: Arc<WatchProgress>,
}

enum Poll {
    End,
    Go,
}

/// BCS, and the drive state when the car is awake, on an open lease.
async fn readings(lease: &mut Box<dyn super::port::Lease>, d: &WatchDeps) -> (Option<Bcs>, Option<DriveSnap>) {
    let bcs = match lease.op(Op::Bcs).await {
        Ok(OpReply { t1, r: Reply::Bcs(b), .. }) => {
            d.fx.observed(&Observed::Bcs { bcs: &b, at_mono: t1 });
            Some(b)
        }
        _ => None,
    };
    let mut drive = None;
    if bcs.is_some_and(|b| b.sleep == Sleep::Awake)
        && let Ok(OpReply { t1, r: Reply::Read(Snap::Drive(dr)), .. }) = lease.op(Op::Read { what: ReadWhat::Drive }).await
    {
        d.fx.observed(&Observed::Drive { drive: &dr, at_mono: t1 });
        drive = Some(dr);
    }
    (bcs, drive)
}

/// Whether a door, the trunk or the frunk reads open. One that is unknown, or a
/// BCS that could not be read, is not open: I.6 "An unreadable BCS does not
/// stop the lock."
fn something_open(bcs: Option<Bcs>) -> bool {
    bcs.is_some_and(|b| {
        let c = b.closures;
        [c.front_driver_door, c.front_passenger_door, c.rear_driver_door, c.rear_passenger_door, c.trunk, c.frunk]
            .iter()
            .any(|x| x.open() == Some(true))
    })
}

/// Whether these readings end a watch that started at wall `start_wall`
/// (I.6), apart from the car reading locked. The gate file counts only for
/// a reading made after the watch started (SPEC-Q92): any reading since then
/// of R/N/D means the car left P, even if this poll reads P again.
fn ends(kind: WatchKind, bcs: Option<Bcs>, drive: Option<DriveSnap>, d: &WatchDeps, start_wall: u64) -> bool {
    let shift = drive.and_then(|x| x.shift);
    let file = gate_file_gear(&*d.env, GATE_FILE_MAX_MS, Some(start_wall));
    match kind {
        WatchKind::Unlock => {
            something_open(bcs)
                || bcs.is_some_and(|b| b.user_present == Some(true))
                || left_park(shift)
                || gear_left_park(file)
        }
        // I.6, answer Q82: R, N or D ends it; `user_present` does not. A door,
        // the trunk or the frunk counts only right before a lock (`lock_now`).
        WatchKind::RemoteStart => left_park(shift) || gear_left_park(file),
    }
}

fn reads_locked(kind: WatchKind, bcs: Option<Bcs>) -> bool {
    kind == WatchKind::Unlock && bcs.is_some_and(|b| b.lock.locked() == Some(true))
}

/// One short lease: BCS, and the drive state when the car is awake.
async fn poll(kind: WatchKind, d: &WatchDeps, start_wall: u64) -> Poll {
    let _g = d.ble.lock().await;
    if d.stop.is_set() {
        return Poll::End;
    }
    let Ok(mut lease) = d.port.lease(Arc::clone(&d.stop)).await else { return Poll::Go };
    let (bcs, drive) = readings(&mut lease, d).await;
    lease.bye().await;
    if reads_locked(kind, bcs) || ends(kind, bcs, drive, d, start_wall) {
        return Poll::End;
    }
    Poll::Go
}

/// Run one watch (the window and polls on the monotonic clock, I.6). Returns
/// the `relock` entry's `(status, code, attempts)`; None when the watch ended
/// with no entry: an end condition before any lock was written, or a stop
/// (master off and unpair write their own `dropped` entry).
pub(crate) async fn watch(kind: WatchKind, window_ms: u64, d: &WatchDeps) -> Option<(ResStatus, &'static str, u64)> {
    let start_wall = d.env.now_ms();
    let end_at = d.env.mono_ms() + window_ms;
    loop {
        if d.stop.is_set() {
            return None;
        }
        let now = d.env.mono_ms();
        if now >= end_at {
            break;
        }
        tokio::time::sleep(Duration::from_millis(POLL_MS.min(end_at - now))).await;
        if d.stop.is_set() {
            return None;
        }
        if let Poll::End = poll(kind, d, start_wall).await {
            return None;
        }
    }
    // The window is over and the last poll (made at its end) did not end it:
    // lock, without the Park gate (I.6), reply checked (SPEC-Q81).
    lock_now(kind, d, start_wall).await
}

// SPEC-Q81, SPEC-Q90: the lock is retried for 30 s; any try that ends the watch is logged.
// SPEC-Q92: every try first reads BCS (and the drive state when awake) on its
// own lease, under the BLE mutex, and stops with no send on any of the
// watch's end conditions, so the one send that skips the Park gate never
// goes out after a door opened, someone got in or the car left P. After a
// remote start something open stops it here too; only `user_present` does not (I.6).
async fn lock_now(kind: WatchKind, d: &WatchDeps, start_wall: u64) -> Option<(ResStatus, &'static str, u64)> {
    let start = d.env.mono_ms();
    let mut written = false;
    // D.8 `relock` `attempts` (D.6 rule): lock frames written to the car, whatever came
    // back; a connect or handshake failure writes nothing and is not counted.
    let mut sends: u64 = 0;
    let mut last: &'static str = "ble_down";
    loop {
        if d.stop.is_set() {
            return None;
        }
        let outcome = {
            let _g = d.ble.lock().await;
            if d.stop.is_set() {
                return None;
            }
            match d.port.lease(Arc::clone(&d.stop)).await {
                Err(_) => SendOutcome::NotSent(NotSent::Connect("no lease".into())),
                Ok(mut lease) => {
                    let (bcs, drive) = readings(&mut lease, d).await;
                    if d.stop.is_set() {
                        lease.bye().await;
                        return None;
                    }
                    if reads_locked(kind, bcs) || ends(kind, bcs, drive, d, start_wall) || something_open(bcs) {
                        lease.bye().await;
                        // Locked: a lock written before has worked (or someone
                        // locked it); locked before any lock was written: no entry.
                        return if reads_locked(kind, bcs) {
                            written.then_some((ResStatus::Done, "ok", sends))
                        } else {
                            written.then_some((ResStatus::Failed, last, sends))
                        };
                    }
                    let not_after = d.env.mono_ms() + LOCK_NOT_AFTER_MS;
                    let o = match lease.op(Op::Send { cmd: CarCmd::Lock, not_after }).await {
                        Ok(OpReply { r: Reply::Send(o), .. }) => o,
                        Ok(_) => SendOutcome::NotSent(NotSent::Connect("unexpected answer".into())),
                        Err(e) => SendOutcome::Unknown { why: UnknownWhy::Transport, msg: e.to_string() },
                    };
                    lease.bye().await;
                    o
                }
            }
        };
        if matches!(
            outcome,
            SendOutcome::Replied(_) | SendOutcome::NotExecuted(_) | SendOutcome::Unknown { .. } | SendOutcome::WaitingForTap
        ) {
            sends += 1;
        }
        match outcome {
            SendOutcome::Replied(CarReply::Ok) => return Some((ResStatus::Done, "ok", sends)),
            // I.6: the car's "already locked" is `done`/`already`.
            SendOutcome::Replied(CarReply::Already(_)) => return Some((ResStatus::Done, "already", sends)),
            // D.8: a relock entry is `done` or `failed`.
            SendOutcome::Replied(CarReply::Refused(_)) => return Some((ResStatus::Failed, "car_refused", sends)),
            SendOutcome::NotSent(NotSent::Handshake(_)) => return Some((ResStatus::Failed, "no_session", sends)),
            SendOutcome::NotSent(NotSent::Cancelled) => return None,
            SendOutcome::NotSent(NotSent::Connect(_) | NotSent::Guard) => {
                if !written {
                    last = "ble_down";
                }
            }
            SendOutcome::NotExecuted(_) => {
                written = true;
                last = "ble_error";
            }
            SendOutcome::Unknown { why, .. } => {
                written = true;
                last = if why == UnknownWhy::Timeout { "timeout" } else { "ble_error" };
            }
            SendOutcome::WaitingForTap => {
                written = true;
                last = "ble_error";
            }
        }
        // D.8 `dropped`: the last try's code once a lock was written.
        if written {
            d.progress.set(sends, last);
        }
        if d.env.mono_ms().saturating_sub(start) + LOCK_RETRY_MS > LOCK_RETRY_FOR_MS {
            return Some((ResStatus::Failed, last, sends));
        }
        tokio::time::sleep(Duration::from_millis(LOCK_RETRY_MS)).await;
    }
}
