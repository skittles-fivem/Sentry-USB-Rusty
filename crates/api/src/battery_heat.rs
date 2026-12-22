//! Battery heat schedules: heat only the battery at set times, run by the Pi.
//!
//! Tesla's own precondition schedules always warm the cabin. These use the
//! car's manual battery preconditioning instead (`manual-precondition-start`
//! / `-stop` through `sentryusb-ble-action`), which heats only the battery.
//! They live on the Pi, not in the car.
//!
//! A schedule has days (Sunday = 1 … Saturday = 64, as the car's schedules),
//! a start time (minutes after midnight, the Pi's local time) and optional
//! per-day start times (`times: {"mon": 360}`) for days that start earlier
//! or later. At the start time on a matching day, while the car is plugged
//! in (a current reading says so) and in Park (checked on fresh reads by
//! `carlink::heat`, E.2: an unknown gear never starts heating), the Pi sends
//! the start; that wakes the car. With no current plug reading it
//! waits, trying every pass, until the start window (the schedule's
//! `maxMinutes`, or 2 hours) has passed. A Pi that was busy at the start
//! time catches up inside that window. Each occurrence runs at most once,
//! across restarts; a one-time schedule turns itself off after its run.
//!
//! Options:
//! Temperatures are stored in deci-°C (`targetDc`, `startBelowDc`, S.3); the
//! `…F` fields are whole °F for display, and an older page's °F is converted.
//!
//! - `startBelowDc`: only heat when a live Sentry Mate reading shows the
//!   coldest cell below this. Already at or above it: that occurrence is
//!   done without heating. No live reading yet: wait inside the window.
//!   The car is never woken to read it.
//! - `targetDc`: stop early once a live reading shows the coldest cell at or
//!   above this.
//! - `maxMinutes` (5 to 120): stop after this long. Left out, the car ends
//!   preconditioning by itself; 2 hours is the safety net.
//!
//! The car ending preconditioning by itself ends the run with nothing sent.
//! The telemetry daemon already reads the car's charge state while it is
//! awake (it is, while preconditioning) and writes its manual
//! preconditioning status to the gate file; `Idle` read a while after the
//! start means the car is done. No read is made for this.
//!
//! Safety: heating a run holds stops at once when the car is positively
//! unplugged or shifted out of Park. A stop that fails is retried every
//! minute; a stop the car refuses (it already stopped) counts as done.
//! A start the car refuses shows the car's reason and is not sent again for
//! that occurrence for 10 minutes.
//!
//! Sharing manual battery preconditioning with Winter battery warm-up (and
//! between overlapping schedules): the car has one manual preconditioning,
//! and either feature may be heating with it. The rule is "the first one
//! in sends the start, the last one out sends the stop":
//! - a feature (or schedule) that wants heat while another already holds
//!   manual preconditioning does not send a second start; it records its
//!   heating as running and holds it too;
//! - an ordinary stop (time limit, target, window end, turned off, edited,
//!   deleted, Stop button) is only sent when nothing else holds it;
//!   otherwise the feature just lets go, and the heating carries on for the
//!   other, which sends the stop when it is done;
//! - safety stops (unplugged, out of Park) are always sent, whoever started
//!   the heating: both features would stop then anyway.
//!
//! Each side publishes whether it holds manual preconditioning in an atomic
//! flag here, so neither has to lock the other's state. The check of the
//! other side's flag, the command and the update of its own flag happen
//! while holding one shared turn (`manual_turn`), so the two can't both let
//! go at once (and nobody stops), and neither decides while the other's
//! start or stop is still on its way to the car. Only manual preconditioning
//! commands take the turn; Winter's climate commands don't.
//!
//! GET    /api/battery-heat            schedules, status, Sentry Mate state
//! POST   /api/battery-heat            add, or replace by id
//! DELETE /api/battery-heat/{id}
//! POST   /api/battery-heat/{id}/run   start this schedule's run now
//! POST   /api/battery-heat/{id}/stop  end this schedule's run now
//! POST   /api/battery-heat/{id}/seen  put away the "could not confirm that the
//!                                     heating stopped" of a deleted schedule

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::extract::Path;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Notify;

use crate::carlink::heat::{self, HeatKey, StartOutcome, StopOutcome};
use crate::winter_precondition::{self as winter, LiveCar, Loaded, LocalTime, Outcome, Plug};
use sentryusb_carlink::encoding::ItemId;
use sentryusb_carlink::payload::{How, ItemBody, Origin};

const STORE_PATH: &str = "/mutable/sentryusb-battery-heat.json";
const START_VERB: &str = "manual-precondition-start";
const STOP_VERB: &str = "manual-precondition-stop";
/// The control loop's regular pace.
const TICK: Duration = Duration::from_secs(30);
/// Heating never runs longer than this, whatever the schedule says.
const SAFETY_CAP_MINUTES: u16 = 120;
const MIN_MINUTES: u16 = 5;
/// After a failed command, wait this long before sending another.
const RETRY_SECS: u64 = 60;
/// After the car refuses a start, don't ask again for this long.
const REFUSED_RETRY_SECS: u64 = 10 * 60;
/// The car's `Idle` must be read at least this long after heating began to
/// mean it finished: right after the start it may not have begun yet.
const CAR_DONE_GRACE_SECS: u64 = 2 * 60;
/// The Pi gives up on heating this long after it began, whatever limit the
/// schedule has now or had then: the 2 h no heating passes, plus 30 min of
/// trying to stop it. Never without an off tried first.
const GIVE_UP_SECS: u64 = SAFETY_CAP_MINUTES as u64 * 60 + 30 * 60;
/// How long a start with no usable answer waits for the readings its next try
/// needs, before the off goes out.
const MAYBE_NO_DATA_SECS: u64 = 5 * 60;
/// A manual preconditioning status older than this is not used.
const PRECON_MAX_AGE_SECS: i64 = 5 * 60;
const MAX_SCHEDULES: usize = 20;
const EVERY_DAY: u8 = 127;
/// Keys of the per-day start times, Sunday first like the day mask.
pub(crate) const DAY_KEYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

// ---- Sharing manual preconditioning with Winter warm-up --------------------

static WINTER_HOLDS_MANUAL: AtomicBool = AtomicBool::new(false);
/// The B.1a high-water mark of `bh` ids: the highest id ever given out. The
/// schedule store keeps it in `sync.json` and raises it at every load.
pub(crate) static BH_MARK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static BATTERY_HEAT_HOLDS_MANUAL: AtomicBool = AtomicBool::new(false);

/// Winter warm-up says whether it is heating with manual preconditioning.
pub(crate) fn set_winter_holds_manual(holds: bool) {
    WINTER_HOLDS_MANUAL.store(holds, Ordering::SeqCst);
}

/// Whether a battery heat run is heating now.
pub(crate) fn battery_heat_holds_manual() -> bool {
    BATTERY_HEAT_HOLDS_MANUAL.load(Ordering::SeqCst)
}

/// The one turn for deciding and sending manual preconditioning commands,
/// shared by Winter warm-up and battery heat (see the module docs). Held
/// from reading the other side's hold, across the command, until this
/// side's own hold is published.
pub(crate) async fn manual_turn() -> tokio::sync::MutexGuard<'static, ()> {
    static TURN: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    TURN.get_or_init(|| tokio::sync::Mutex::new(())).lock().await
}

/// [`manual_turn`], waited for at most `limit` (the page's start, the two test
/// verbs). Never call it while holding the BLE: the order is turn, then BLE.
pub(crate) async fn try_manual_turn(limit: std::time::Duration) -> Option<tokio::sync::MutexGuard<'static, ()>> {
    tokio::time::timeout(limit, manual_turn()).await.ok()
}

/// A manual preconditioning command one feature is about to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManualCommand {
    Start,
    Stop { safety: bool },
}

/// The sharing rule (see the module docs): whether the command must really
/// be sent, given whether something else holds manual preconditioning.
/// When it needn't, the caller counts it as done without sending it.
pub(crate) fn manual_command_needed(cmd: ManualCommand, others_hold: bool) -> bool {
    match cmd {
        ManualCommand::Start => !others_hold,
        ManualCommand::Stop { safety: true } => true,
        ManualCommand::Stop { safety: false } => !others_hold,
    }
}

// ---- Schedules -------------------------------------------------------------

fn yes() -> bool {
    true
}

/// One battery heat schedule, as the API and the saved file have it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Schedule {
    /// 0 in a POST adds a new schedule.
    #[serde(default)]
    pub(crate) id: u64,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default = "yes")]
    pub(crate) enabled: bool,
    pub(crate) days_of_week: u8,
    /// Runs at its next start time (on any day), then turns itself off.
    #[serde(default)]
    pub(crate) one_time: bool,
    /// Minutes after local midnight on the Pi.
    pub(crate) start_time: u16,
    /// Per-day start times for days that differ: `{"mon": 360}`.
    #[serde(default)]
    pub(crate) times: BTreeMap<String, u16>,
    /// Stop after this long; None lets the car finish (2-hour safety net).
    #[serde(default)]
    pub(crate) max_minutes: Option<u16>,
    /// Stop when the coldest cell is at least this (deci-°C, live reading).
    /// The stored truth since piece 4 (S.3 `target_dc`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_dc: Option<i32>,
    /// Only start when the coldest cell is below this (deci-°C, live reading).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start_below_dc: Option<i32>,
    /// `target_dc` in whole °F, for display and for an older page or file that
    /// only knows °F ([`Schedule::resolve_temps`] converts it once).
    #[serde(default)]
    pub(crate) target_f: Option<f64>,
    #[serde(default)]
    pub(crate) start_below_f: Option<f64>,
}

/// One temperature of a schedule from what was sent or saved (P4.4): the
/// deci-°C value wins, unless a °F value that disagrees with it came too (an
/// older page edited the °F field); a °F value equal to what the GET showed for
/// the current value keeps that value, so an untouched field never drifts.
fn resolve_dc(dc: Option<i32>, f: Option<f64>, current: Option<i32>) -> Result<Option<i32>, String> {
    let shown = |d: i32| f64::from(sentryusb_carlink::encoding::f_from_dc(d));
    match (dc, f) {
        (Some(d), None) => Ok(Some(d)),
        (Some(d), Some(f)) if shown(d) == f => Ok(Some(d)),
        (None, None) => Ok(None),
        (_, Some(f)) if current.is_some_and(|c| shown(c) == f) => Ok(current),
        (_, Some(f)) => sentryusb_carlink::sched::dc_from_f_float(f)
            .map(Some)
            .ok_or_else(|| "Battery temperatures must be numbers".to_string()),
    }
}

impl Schedule {
    /// Tidy what the owner sent on the Pi's page: trim the name, then
    /// [`Schedule::normalize_times`].
    fn normalize(&mut self) {
        self.name = self.name.trim().to_string();
        self.normalize_times();
    }

    /// Drop per-day times for days that aren't picked or that equal the main
    /// start time (the canonical S.3 `times`). Also run at every load.
    pub(crate) fn normalize_times(&mut self) {
        let (mask, start) = (self.days_of_week, self.start_time);
        self.times.retain(|day, minute| {
            DAY_KEYS.iter().position(|k| k == day).is_none_or(|i| mask & (1 << i) != 0 && *minute != start)
        });
    }

    /// The deci-°C temperatures from what was sent or saved (`current`: the
    /// schedule being replaced), then the °F display values from them.
    pub(crate) fn resolve_temps(&mut self, current: Option<&Schedule>) -> Result<(), String> {
        self.target_dc = resolve_dc(self.target_dc, self.target_f, current.and_then(|c| c.target_dc))?;
        self.start_below_dc = resolve_dc(self.start_below_dc, self.start_below_f, current.and_then(|c| c.start_below_dc))?;
        self.set_display_f();
        Ok(())
    }

    fn set_display_f(&mut self) {
        let f = |d: i32| f64::from(sentryusb_carlink::encoding::f_from_dc(d));
        self.target_f = self.target_dc.map(f);
        self.start_below_f = self.start_below_dc.map(f);
    }

    /// The form written to the file: the pre-piece-4 shape (no deci-°C
    /// keys; `Schedule` refuses unknown fields in an older build), with the
    /// temperatures as the float °F that converts back to exactly the same
    /// deci-°C at the next load. A downgrade (channel switch, reinstall)
    /// still reads every schedule.
    pub(crate) fn stored(&self) -> Schedule {
        let f = |d: i32| sentryusb_carlink::sched::f_float_from_dc(d);
        Schedule {
            target_dc: None,
            start_below_dc: None,
            target_f: self.target_dc.map(f).or(self.target_f),
            start_below_f: self.start_below_dc.map(f).or(self.start_below_f),
            ..self.clone()
        }
    }

    /// The load-time migration (P4.4, idempotent): deci-°C from °F, the name
    /// through the B.1a character rules (never trimmed here), canonical
    /// `times`. True when anything changed (the file is then rewritten once).
    pub(crate) fn migrate(&mut self) -> bool {
        let before = self.clone();
        // At load a stored deci-°C value wins (P4.4); the °F one is display.
        if self.target_dc.is_some() {
            self.target_f = None;
        }
        if self.start_below_dc.is_some() {
            self.start_below_f = None;
        }
        let _ = self.resolve_temps(None);
        self.name = sentryusb_carlink::encoding::sanitise_name(&self.name, 40).unwrap_or_default();
        self.normalize_times();
        *self != before
    }

    /// `sentry_mate`: a Sentry Mate broker is set up, so live battery
    /// temperatures can arrive.
    fn validate(&self, sentry_mate: bool) -> Result<(), String> {
        if self.name.chars().count() > 40 {
            return Err("Name can be at most 40 characters".into());
        }
        if self.name.chars().any(char::is_control) {
            return Err("Name can't contain control characters".into());
        }
        if !(1..=EVERY_DAY).contains(&self.days_of_week) {
            return Err("Pick at least one day".into());
        }
        if self.start_time > 1439 {
            return Err("The start time must be a time of day (00:00 to 23:59)".into());
        }
        for (day, minute) in &self.times {
            if !DAY_KEYS.contains(&day.as_str()) {
                return Err(format!("Unknown day \"{day}\" in the per-day times (use sun, mon, … sat)"));
            }
            if *minute > 1439 {
                return Err(format!("The start time for {day} must be a time of day (00:00 to 23:59)"));
            }
        }
        if let Some(m) = self.max_minutes {
            if !(MIN_MINUTES..=SAFETY_CAP_MINUTES).contains(&m) {
                return Err(format!("Heat for up to must be {MIN_MINUTES} to {SAFETY_CAP_MINUTES} minutes"));
            }
        }
        // S.3 in deci-°C: 0..=378 (32..=100 °F).
        for (what, v) in [("Stop at battery temperature", self.target_dc), ("Start only below", self.start_below_dc)] {
            if let Some(d) = v {
                if !(0..=378).contains(&d) {
                    return Err(format!("{what} must be from 32 to 100 °F"));
                }
            }
        }
        if let (Some(target), Some(below)) = (self.target_dc, self.start_below_dc) {
            if target < below {
                return Err("Stop at battery temperature can't be below the start-below temperature".into());
            }
        }
        if self.start_below_dc.is_some() && !sentry_mate {
            return Err("Start only below a battery temperature needs Sentry Mate: set up its connection in Winter battery warm-up first".into());
        }
        Ok(())
    }

    /// The S.3 rules (Sentry Mate's broker aside): a stored schedule that fails
    /// them (a hand edit) never runs and is not published (Q108).
    pub(crate) fn s3_ok(&self) -> bool {
        self.validate(true).is_ok() && self.id != 0
    }

    /// The start time on a day of the week (Sunday = 0).
    fn start_on(&self, weekday: u8) -> u16 {
        self.times.get(DAY_KEYS[(weekday % 7) as usize]).copied().unwrap_or(self.start_time)
    }

    /// A one-time schedule runs at its next start on any day; its days are
    /// only kept so that switching it back to weekly brings them back.
    fn day_on(&self, weekday: u8) -> bool {
        self.one_time || self.days_of_week & (1 << (weekday % 7)) != 0
    }

    /// How long heating may run, and how long after the start time a start
    /// may still be sent, in minutes.
    fn limit_minutes(&self) -> u16 {
        self.max_minutes.unwrap_or(SAFETY_CAP_MINUTES).min(SAFETY_CAP_MINUTES)
    }

    /// The occurrence whose start window `t` is in: the local day it started
    /// on, and how many minutes ago it started. A window can run past
    /// midnight (a 23:30 start with 2 hours).
    fn due_occurrence(&self, t: LocalTime) -> Option<(i32, u16)> {
        let window = i32::from(self.limit_minutes());
        (0..=1u8).find_map(|back| {
            let weekday = (t.weekday + 7 - back) % 7;
            if !self.day_on(weekday) {
                return None;
            }
            let since = i32::from(back) * 1440 + i32::from(t.minute) - i32::from(self.start_on(weekday));
            (0..window).contains(&since).then_some((t.day - i32::from(back), since as u16))
        })
    }

    /// The next start after `t` (days from today, minute), skipping an
    /// occurrence already run. Only for an enabled schedule.
    fn next_start(&self, t: LocalTime, last_occurrence: Option<i32>) -> Option<(i32, u16)> {
        (0..=7).find_map(|ahead: i32| {
            let weekday = ((i32::from(t.weekday) + ahead) % 7) as u8;
            let minute = self.start_on(weekday);
            let ok = self.day_on(weekday)
                && (ahead > 0 || minute > t.minute)
                && last_occurrence != Some(t.day + ahead);
            ok.then_some((ahead, minute))
        })
    }

    /// Whether an edit changes how the schedule runs (anything but its name).
    fn runs_differently(&self, other: &Schedule) -> bool {
        let mut a = self.clone();
        a.name = other.name.clone();
        a != *other
    }
}

// ---- The schedule store (piece 4) -----------------------------------------

/// The S.3 `battery_heat` item of a schedule (P4.3), None when it fails S.3
/// (Q108: kept on the Pi, never run, not published).
#[cfg_attr(test, allow(dead_code))] // ProdSources; the tests use FakeSources
pub(crate) fn wire_body(s: &Schedule) -> Option<ItemBody> {
    if !s.s3_ok() {
        return None;
    }
    let mut times = [None; 7];
    for (k, v) in &s.times {
        let i = DAY_KEYS.iter().position(|d| d == k)?;
        times[i] = Some(*v);
    }
    let body = ItemBody::BatteryHeat {
        name: (!s.name.is_empty()).then(|| s.name.clone()),
        days: s.days_of_week,
        start: s.start_time,
        max_minutes: s.max_minutes,
        one_time: s.one_time,
        times: (!s.times.is_empty()).then_some(times),
        target_dc: s.target_dc,
        start_below_dc: s.start_below_dc,
        enabled: s.enabled,
    };
    body.validate().is_ok().then_some(body)
}

/// The publishable battery-heat items (`bh-<id>`) of `entries`, and how many
/// stored schedules are left out (S.2 v1.3, Q108): one that fails S.3, or a
/// valid one after the first 20 by id. Both are kept in the file, never run
/// and counted in `pi_invalid`.
fn wire_split(entries: &[Entry]) -> (Vec<(ItemId, ItemBody)>, u64) {
    let mut live: Vec<&Entry> = entries.iter().filter(|e| !e.deleted).collect();
    live.sort_by_key(|e| e.schedule.id);
    let mut items = Vec::new();
    let mut hidden = 0u64;
    for e in live {
        match wire_body(&e.schedule) {
            Some(b) if items.len() < MAX_SCHEDULES => items.push((ItemId::BatteryHeat(e.schedule.id), b)),
            _ => hidden += 1,
        }
    }
    (items, hidden)
}

/// Why a stored schedule is left out of `items` (Q108), for the Pi page:
/// it fails S.3 (`needs_fixing`), or it is valid but after the first 20 by id
/// (`over_limit`). Either way it never runs and is counted in `pi_invalid`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LeftOut {
    needs_fixing: bool,
    over_limit: bool,
}

fn left_out(entries: &[Entry]) -> std::collections::HashMap<u64, LeftOut> {
    let published: std::collections::HashSet<u64> = wire_split(entries)
        .0
        .into_iter()
        .filter_map(|(id, _)| match id {
            ItemId::BatteryHeat(n) => Some(n),
            _ => None,
        })
        .collect();
    entries
        .iter()
        .filter(|e| !e.deleted)
        .map(|e| {
            let needs_fixing = wire_body(&e.schedule).is_none();
            let over_limit = !needs_fixing && !published.contains(&e.schedule.id);
            (e.schedule.id, LeftOut { needs_fixing, over_limit })
        })
        .collect()
}

/// Every publishable battery-heat item (`bh-<id>`), from the entries in memory.
#[cfg_attr(test, allow(dead_code))] // ProdSources; the tests use FakeSources
pub(crate) fn wire_items() -> Vec<(ItemId, ItemBody)> {
    wire_split(&lock(&shared().entries)).0
}

/// S.2 `pi_invalid` (Q108): the stored schedules left out of `items`.
#[cfg_attr(test, allow(dead_code))] // ProdSources; the tests use FakeSources
pub(crate) fn hidden_count() -> u64 {
    wire_split(&lock(&shared().entries)).1
}

/// Every id in the battery-heat file (deleted-while-heating ones included).
#[cfg_attr(test, allow(dead_code))] // ProdSources; the tests use FakeSources
pub(crate) fn all_ids() -> Vec<u64> {
    lock(&shared().entries).iter().map(|e| e.schedule.id).collect()
}

/// Run a page change under the schedule store's lock, so it is recorded at
/// once as one `pi` version (I.9 order: data, counters, log, publish).
fn change_recorded(f: impl FnOnce(&mut Vec<Entry>) -> Result<u64, (StatusCode, String)>) -> Result<u64, (StatusCode, String)> {
    match crate::carlink::sched_store() {
        Some(store) => store.pi_change(Origin::Pi, crate::carlink::wall_ms(), || change(f)).map(|(id, _)| id),
        None => change(f),
    }
}

// ---- Runs ------------------------------------------------------------------

/// One run of a schedule: its occurrence, then waiting, then heating.
/// Times are monotonic seconds (`winter::mono_now`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Run {
    /// The scheduled occurrence (local day it started), None for Run now.
    occurrence: Option<i32>,
    /// A start may be sent until this.
    start_by: u64,
    /// Heating since: the car accepted our start, or we joined heating
    /// that was already running.
    heating_since: Option<u64>,
    /// "May be heating" since: a start was written and the car's answer never
    /// came (saved right before the frame goes out, so a power cut leaves it
    /// too). Not heating for the status or the sharing rule, but the run never
    /// ends without an off while it is set.
    maybe_since: Option<u64>,
    /// The car refused the off of that start, which does not say that it is
    /// not heating: no other off before this (not saved; a Stop clears it).
    off_after: Option<u64>,
    /// An off did not get through (not saved, so a restart tries once more; a
    /// Stop clears it): only then may the run end at [`GIVE_UP_SECS`].
    off_failed: bool,
    /// The run was read from the file ([`Loaded`]).
    loaded: Option<Loaded>,
    /// The owner ended the run: Stop, an edit, turned off or deleted.
    cancel: bool,
    /// No command before this, after one failed.
    hold_until: Option<u64>,
    /// The car refused a start: none before this.
    refused_until: Option<u64>,
    /// The last start was not sent: the E.2 gate (or the BLE) said why, as a
    /// reason code shown while `hold_until` lasts.
    gate: Option<&'static str>,
}

/// What became of a schedule's last run, for the status.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Last {
    /// "done" or "error".
    error: bool,
    /// A reason code the page puts in words.
    reason: &'static str,
    /// The car's or helper's own words, when there are any.
    detail: Option<String>,
    at: i64,
}

/// A run ended, but its start had no usable answer and the car refused the off
/// since, so the car may still be heating. Kept apart from the run: the
/// schedule's next run (Run now, or one that is due) begins as usual. The off is
/// sent again every REFUSED_RETRY_SECS until the car accepts it, a later start
/// is answered OK, the car is asleep, or `until`: then it ends as an error.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Left {
    /// GIVE_UP_SECS after the start of the run that left it: it ends with
    /// nothing sent, unless an off is `owed` or it was `loaded` just now.
    until: u64,
    /// It (or its run) was read from the file ([`Loaded`]).
    loaded: Option<Loaded>,
    /// One off goes out before it ends, even after `until`: it was read from
    /// the file (whose time can be wrong, the clock may have jumped), or the
    /// owner asked for a Stop.
    owed: bool,
    /// No other off before this (not saved; a Stop of the owner clears it).
    off_after: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Track {
    /// The scheduled occurrence last begun: it never runs again.
    last_occurrence: Option<i32>,
    run: Option<Run>,
    /// "May be heating" left by a run that is over ([`Left`]).
    left: Option<Left>,
    last: Option<Last>,
    /// The last run heated the battery (not saved).
    last_heated: bool,
    /// A command failed and its reason is shown until the next success.
    error: Option<String>,
}

/// The car as one pass sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Car {
    plug: Plug,
    out_of_park: bool,
    /// Coldest cell, deci-°C, only from a live reading.
    coldest_dc: Option<i32>,
    /// When the car last said its manual preconditioning is Idle
    /// (monotonic), from the telemetry daemon's own reads.
    precon_idle_at: Option<u64>,
    /// D.3: no heating start is sent now (a car-control storage failure).
    starts_blocked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopWhy {
    Limit,
    Target,
    Cancelled,
    Unplugged,
    NotInPark,
    /// A start had no usable answer and is not repeated now: the off goes out
    /// in case the car is heating. How the run then ends (reason, error), or
    /// None when it goes on waiting.
    Unanswered(Option<(&'static str, bool)>),
    /// The off for what an earlier run left ([`Left`]).
    Earlier,
}

impl StopWhy {
    fn is_safety(self) -> bool {
        matches!(self, StopWhy::Unplugged | StopWhy::NotInPark)
    }

    fn reason(self, s: &Schedule) -> &'static str {
        match self {
            StopWhy::Limit if s.max_minutes.is_none() => "safety-limit",
            StopWhy::Limit => "time-limit",
            StopWhy::Target => "target",
            StopWhy::Cancelled => "stopped",
            StopWhy::Unplugged => "unplugged",
            StopWhy::NotInPark => "not-in-park",
            StopWhy::Unanswered(end) => end.map_or("missed", |(reason, _)| reason),
            // Ends no run.
            StopWhy::Earlier => "stopped",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// An occurrence is due: a run begins (nothing sent).
    Begin { occurrence: i32, start_by: u64 },
    Start,
    Stop(StopWhy),
    /// The run ends without a command; the reason code says why.
    End { reason: &'static str, error: bool },
    /// What an earlier run left ([`Left`]) is over: nothing is sent.
    Forget,
}

/// Why a waiting run is waiting, as a reason code, or None when it may start.
fn waiting_for(s: &Schedule, run: &Run, car: &Car, now: u64) -> Option<&'static str> {
    if car.out_of_park {
        return Some("not-in-park");
    }
    match car.plug {
        Plug::Yes => {}
        Plug::Unplugged => return Some("not-plugged-in"),
        Plug::LastKnown | Plug::Unknown => return Some("plug-unknown"),
    }
    if s.start_below_dc.is_some() && car.coldest_dc.is_none() {
        return Some("no-temperature");
    }
    if run.refused_until.is_some_and(|t| now < t) {
        return Some("refused");
    }
    if run.hold_until.is_some_and(|t| now < t) {
        return Some(run.gate.unwrap_or("retry"));
    }
    None
}

/// One pass of the rules for one schedule. Pure, so every rule is tested.
/// `deleted`: the schedule is gone and only its run is being ended.
/// What an earlier run left ([`Left`]) comes after the schedule's own steps, so
/// it holds back no start.
pub(crate) fn decide(s: &Schedule, deleted: bool, t: &Track, car: &Car, now: u64, local: LocalTime) -> Option<Step> {
    decide_run(s, deleted, t, car, now, local).or_else(|| {
        let left = t.left?;
        if left.over(now) {
            // Not under another run, whose end would hide the error (or whose
            // start, once accepted, settles it).
            return t.run.is_none().then_some(Step::Forget);
        }
        (now >= left.off_after).then_some(Step::Stop(StopWhy::Earlier))
    })
}

fn decide_run(s: &Schedule, deleted: bool, t: &Track, car: &Car, now: u64, local: LocalTime) -> Option<Step> {
    if let Some(run) = t.run {
        if let Some(since) = run.heating_since {
            if run.given_up(since, now) {
                return Some(STOP_FAILED);
            }
            let held = run.hold_until.is_some_and(|h| now < h);
            let stop = |why| (!held).then_some(Step::Stop(why));
            // Safety first: heating never goes on off the plug or out of Park.
            if car.out_of_park {
                return stop(StopWhy::NotInPark);
            }
            if car.plug == Plug::Unplugged {
                return stop(StopWhy::Unplugged);
            }
            if run.cancel || deleted {
                return stop(StopWhy::Cancelled);
            }
            // The car ended it by itself: nothing to send.
            if car.precon_idle_at.is_some_and(|at| at >= since + CAR_DONE_GRACE_SECS) {
                return Some(Step::End { reason: "car-finished", error: false });
            }
            if now >= since + u64::from(s.limit_minutes()) * 60 {
                return stop(StopWhy::Limit);
            }
            if let (Some(target), Some(t)) = (s.target_dc, car.coldest_dc) {
                if t >= target {
                    return stop(StopWhy::Target);
                }
            }
            return None;
        }
        let unsaved = t.error.as_deref().is_some_and(|e| e.ends_with(heat::NOT_SAVED));
        let step = decide_waiting(s, deleted, &run, unsaved, car, now);
        let Some(since) = run.maybe_since else { return step };
        // A start had no usable answer, so the car may be heating. Until the
        // next try resolves it, the end rules of a heating run hold, and where
        // the run would end (or not start again) the off goes out first.
        let limit = u64::from(s.limit_minutes()) * 60;
        if run.given_up(since, now) {
            return Some(STOP_FAILED);
        }
        let no_data = matches!(waiting_for(s, &run, car, now), Some("plug-unknown" | "no-temperature" | "gear-unknown"));
        let why = if car.out_of_park {
            StopWhy::NotInPark
        } else if car.plug == Plug::Unplugged {
            StopWhy::Unplugged
        } else if let Some(Step::End { reason, error }) = step {
            StopWhy::Unanswered(Some((reason, error)))
        } else if now >= since + limit {
            StopWhy::Limit
        } else if car.starts_blocked || run.refused_until.is_some_and(|t| now < t) || (no_data && now >= since + MAYBE_NO_DATA_SECS) {
            StopWhy::Unanswered(None)
        } else {
            return step;
        };
        return [run.hold_until, run.off_after].iter().flatten().all(|h| now >= *h).then_some(Step::Stop(why));
    }
    // Q108: a stored schedule that fails S.3 (a hand edit) is kept and shown
    // as needing a fix, but never runs.
    if !s.enabled || deleted || !s.s3_ok() {
        return None;
    }
    match s.due_occurrence(local) {
        Some((occurrence, since)) if t.last_occurrence != Some(occurrence) => {
            let left = u64::from(s.limit_minutes().saturating_sub(since)) * 60;
            Some(Step::Begin { occurrence, start_by: now + left })
        }
        _ => None,
    }
}

/// How a run ends whose off never got through (see [`GIVE_UP_SECS`]).
const STOP_FAILED: Step = Step::End { reason: STOP_FAILED_REASON, error: true };
/// "The Pi could not confirm that the heating stopped, check the car."
const STOP_FAILED_REASON: &str = "stop-failed";

/// The rules of a run that has no heating on record yet. `unsaved`: its last
/// start was not sent because the Pi could not save its state.
fn decide_waiting(s: &Schedule, deleted: bool, run: &Run, unsaved: bool, car: &Car, now: u64) -> Option<Step> {
    if run.cancel || deleted {
        return Some(Step::End { reason: "stopped", error: false });
    }
    if now >= run.start_by {
        // The window passed without a start: say what it waited for.
        // A start the car refused (and never accepted since) is an error.
        // So is one that only the Pi's own storage held back: the owner has to
        // free it, or the next runs go the same way.
        let (reason, error) = match waiting_for(s, run, car, now) {
            None | Some("retry" | "asleep" | "refused") if unsaved => ("missed", true),
            None | Some("retry" | "asleep") if run.refused_until.is_some() => ("refused", true),
            None | Some("retry" | "asleep") => ("missed", false),
            Some(r) => (r, r == "refused"),
        };
        return Some(Step::End { reason, error });
    }
    let waiting = waiting_for(s, run, car, now);
    if matches!(waiting, Some("not-in-park" | "not-plugged-in" | "plug-unknown" | "no-temperature" | "gear-unknown" | "asleep")) {
        return None;
    }
    // Warm enough already: this occurrence is done without heating.
    if let (Some(below), Some(t)) = (s.start_below_dc, car.coldest_dc) {
        if t >= below {
            return Some(Step::End { reason: "already-warm", error: false });
        }
    }
    if let (Some(target), Some(t)) = (s.target_dc, car.coldest_dc) {
        if t >= target {
            return Some(Step::End { reason: "already-warm", error: false });
        }
    }
    waiting.is_none().then_some(Step::Start)
}

impl Run {
    /// The owner ends the run (Stop, an edit, a delete): its off goes out even
    /// when the car just refused one.
    fn end(&mut self) {
        self.cancel = true;
        self.off_after = None;
        self.off_failed = false;
        count_again(&mut self.loaded);
    }

    /// The heating began (or may have) at `since`, long ago, and an off was
    /// tried in vain. A time from before a clock jump and a restart can look
    /// that old too, so a run read from the file has its offs first ([`Loaded`]).
    fn given_up(&self, since: u64, now: u64) -> bool {
        self.loaded.is_some_and(Loaded::worn_out)
            || (self.off_failed && now >= since + GIVE_UP_SECS && !self.loaded.is_some_and(|l| l.waits(now)))
    }
}

impl Left {
    /// The Pi gives up on it: as [`Run::given_up`].
    fn over(&self, now: u64) -> bool {
        self.loaded.is_some_and(Loaded::worn_out)
            || (now >= self.until && !self.owed && !self.loaded.is_some_and(|l| l.waits(now)))
    }
}

/// The owner asked for a Stop: its offs are counted from the start.
fn count_again(loaded: &mut Option<Loaded>) {
    if let Some(l) = loaded {
        l.offs = 0;
    }
}

impl Track {
    /// Neither a run nor what an earlier one left is on record.
    fn over(&self) -> bool {
        self.run.is_none() && self.left.is_none()
    }

    /// The last run's off never got through, and nothing settled that since.
    fn stop_failed(&self) -> Option<&Last> {
        self.last.as_ref().filter(|l| l.error && l.reason == STOP_FAILED_REASON)
    }

    /// An off failed or was refused since the last [`Track::end`], and it is
    /// tried again.
    fn off_retried(&self) -> bool {
        self.run.is_some_and(|r| r.off_failed) || self.left.is_some_and(|l| l.off_after > 0)
    }

    /// The owner ends what is on record (see [`Run::end`]): the run, and what an
    /// earlier one left. Returns whether there was anything.
    fn end(&mut self) -> bool {
        if let Some(left) = self.left.as_mut() {
            left.off_after = 0;
            left.owed = true;
            count_again(&mut left.loaded);
        }
        if let Some(run) = self.run.as_mut() {
            run.end();
        }
        !self.over()
    }

    /// The off `step` goes out next: counted for what was read from the file
    /// ([`Loaded::offs`]). Returns whether it was.
    fn count_off(&mut self, step: Step) -> bool {
        let loaded = match step {
            Step::Stop(StopWhy::Earlier) => self.left.as_mut().and_then(|l| l.loaded.as_mut()),
            Step::Stop(_) => self.run.as_mut().and_then(|r| r.loaded.as_mut()),
            _ => None,
        };
        loaded.map(|l| l.offs = l.offs.saturating_add(1)).is_some()
    }
}

/// What the owner's "Run now" begins: a run with the full start window.
fn run_now(s: &Schedule, now: u64) -> Run {
    Run { occurrence: None, start_by: now + u64::from(s.limit_minutes()) * 60, ..Run::default() }
}

/// What a step did, for `apply`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sent {
    /// No command was needed (Begin, End, or the sharing rule).
    Nothing,
    /// The command went out with this outcome.
    Command(Outcome),
    /// A start was not sent (`carlink::heat`): the gate refused (`not-in-park`,
    /// `gear-unknown`), no wake was allowed (`asleep`) or the BLE was busy
    /// (`retry`). Tried again after RETRY_SECS; not an error.
    Gated(&'static str),
}

/// Record a step and what became of it. Returns true when the run ended,
/// so the caller can turn off a one-time schedule and drop a deleted one.
pub(crate) fn apply(s: &Schedule, t: &mut Track, step: Step, sent: Sent, detail: Option<String>, now: u64, now_unix: i64) -> bool {
    let end = |t: &mut Track, reason: &'static str, error: bool, detail: Option<String>| {
        t.last_heated = t.run.is_some_and(|r| r.heating_since.is_some());
        t.run = None;
        t.last = Some(Last { error, reason, detail, at: now_unix });
        true
    };
    match step {
        Step::Begin { occurrence, start_by } => {
            t.last_occurrence = Some(occurrence);
            t.run = Some(Run { occurrence: Some(occurrence), start_by, ..Run::default() });
            t.last = None;
            t.error = None;
            false
        }
        Step::End { reason, error } => {
            // A refusal that outlived the window: the car's own words.
            let detail = detail.or_else(|| if error { t.error.take() } else { None });
            t.error = None;
            end(t, reason, error, detail)
        }
        Step::Forget => {
            t.left = None;
            // Nothing else tells the owner that the car may still be heating.
            t.last = Some(Last { error: true, reason: STOP_FAILED_REASON, detail: None, at: now_unix });
            false
        }
        Step::Stop(StopWhy::Earlier) => {
            let wait = match sent {
                Sent::Command(Outcome::Failed | Outcome::Unknown) => Some(RETRY_SECS),
                Sent::Command(Outcome::Refused) => Some(REFUSED_RETRY_SECS),
                _ => None,
            };
            match (wait, t.left.as_mut()) {
                (Some(wait), Some(left)) => {
                    left.off_after = now + wait;
                    left.owed = false;
                }
                _ => {
                    t.left = None;
                    // The refused off is no longer an error of the last run.
                    if let Some(last) = t.last.as_mut().filter(|_| t.run.is_none()) {
                        last.error = last.reason == "refused";
                        last.detail = None;
                    }
                }
            }
            false
        }
        Step::Start => {
            // Heating on record from here, or the run's own "may be heating".
            if matches!(sent, Sent::Nothing | Sent::Command(Outcome::Ok | Outcome::Unknown)) {
                t.left = None;
            }
            let Some(run) = t.run.as_mut() else { return false };
            match sent {
                Sent::Nothing | Sent::Command(Outcome::Ok) => {
                    // A start with no usable answer may have begun it before.
                    run.heating_since = Some(run.maybe_since.take().unwrap_or(now));
                    run.hold_until = None;
                    run.off_failed = false;
                    t.error = None;
                }
                Sent::Command(Outcome::Failed | Outcome::Unknown) => {
                    run.hold_until = Some(now + RETRY_SECS);
                    if sent == Sent::Command(Outcome::Unknown) {
                        run.off_after = None;
                        run.off_failed = false;
                    }
                    t.error = detail;
                }
                Sent::Command(Outcome::Refused) => {
                    run.refused_until = Some(now + REFUSED_RETRY_SECS);
                    run.hold_until = None;
                    t.error = detail;
                }
                Sent::Gated(why) => {
                    run.hold_until = Some(now + RETRY_SECS);
                    run.gate = Some(why);
                }
            }
            false
        }
        Step::Stop(why) => match sent {
            Sent::Command(Outcome::Failed | Outcome::Unknown) => {
                if let Some(run) = t.run.as_mut() {
                    run.hold_until = Some(now + RETRY_SECS);
                    run.off_failed = true;
                }
                t.error = detail;
                false
            }
            // Refused, with only a start with no usable answer: the car may
            // still be heating, and its off is sent again later. A run that can
            // still start stays; one that is over ends here as with any refused
            // off, and leaves the rest to `Left`, so it blocks no other run.
            Sent::Command(Outcome::Refused) if t.run.is_some_and(|r| r.heating_since.is_none() && r.maybe_since.is_some()) => {
                let Some(run) = t.run.as_mut() else { return false };
                let off_after = now + REFUSED_RETRY_SECS;
                if run.cancel || now >= run.start_by || matches!(why, StopWhy::Limit | StopWhy::Unanswered(Some(_))) {
                    let since = run.maybe_since.unwrap_or(now);
                    t.left = Some(Left { until: since + GIVE_UP_SECS, loaded: run.loaded, owed: false, off_after });
                    t.error = None;
                    return end(t, why.reason(s), true, detail);
                }
                run.hold_until = None;
                run.off_after = Some(off_after);
                t.error = detail;
                false
            }
            // The start with no usable answer is dealt with; the run still
            // waits for a start of its own.
            _ if why == StopWhy::Unanswered(None) => {
                if let Some(run) = t.run.as_mut() {
                    run.maybe_since = None;
                    run.off_after = None;
                    run.hold_until = None;
                }
                t.left = None;
                false
            }
            // Sent, refused while heating (the car already stopped), or left
            // to the other holder: this run is over.
            _ => {
                if sent != Sent::Command(Outcome::Refused) {
                    t.left = None;
                }
                let error = matches!(why, StopWhy::Unanswered(Some((_, true))));
                let detail = t.error.take().filter(|_| error);
                end(t, why.reason(s), error, detail)
            }
        },
    }
}

// ---- Saved state -----------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedRun {
    occurrence: Option<i32>,
    start_by: i64,
    heating_since: Option<i64>,
    /// A start with no usable answer ([`Run::maybe_since`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    maybe_since: Option<i64>,
    #[serde(default)]
    cancel: bool,
    /// The offs tried after a restart ([`Loaded::offs`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    loaded_offs: Option<u32>,
}

/// The last run ended with [`STOP_FAILED_REASON`] ([`Last`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedStopFailed {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedEntry {
    schedule: Schedule,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    last_occurrence: Option<i32>,
    #[serde(default)]
    run: Option<SavedRun>,
    /// What an earlier run left ([`Left::until`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    maybe_until: Option<i64>,
    /// `maybe_until` counts [`GIVE_UP_SECS`]. A file of an older version, which
    /// counted the schedule's own limit and 30 min, has no such word.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    maybe_full: bool,
    /// The offs tried for it after a restart ([`Loaded::offs`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    maybe_offs: Option<u32>,
    /// Nothing else tells the owner to check the car, so it outlives a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_failed: Option<SavedStopFailed>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    entries: Vec<SavedEntry>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    schedule: Schedule,
    /// Deleted while heating: kept until its stop went out, and if that never
    /// got through until the owner was told ([`settle_stop_failed`]). On the page
    /// it is only a message: from the first off that failed ([`stopping_body`]),
    /// then when the Pi gave up ([`stop_failed_body`]).
    deleted: bool,
    track: Track,
}

fn to_saved(entries: &[Entry], now: u64, now_unix: i64) -> Saved {
    let unix = |t: u64| now_unix - (now as i64 - t as i64);
    let offs = |l: Option<Loaded>| l.map(|l| l.offs).filter(|n| *n > 0);
    Saved {
        entries: entries
            .iter()
            .map(|e| SavedEntry {
                schedule: e.schedule.stored(),
                deleted: e.deleted,
                last_occurrence: e.track.last_occurrence,
                run: e.track.run.map(|r| SavedRun {
                    occurrence: r.occurrence,
                    start_by: unix(r.start_by),
                    heating_since: r.heating_since.map(unix),
                    maybe_since: r.maybe_since.map(unix),
                    cancel: r.cancel,
                    loaded_offs: offs(r.loaded),
                }),
                maybe_until: e.track.left.map(|l| unix(l.until)),
                maybe_full: e.track.left.is_some(),
                maybe_offs: offs(e.track.left.and_then(|l| l.loaded)),
                stop_failed: e.track.stop_failed().map(|l| SavedStopFailed { detail: l.detail.clone(), at: l.at }),
            })
            .collect(),
    }
}

/// Times the wall clock puts in the future count as now for the past
/// (heating since), and keep their distance for the future (start by).
fn from_saved(saved: Saved, now: u64, now_unix: i64) -> Vec<Entry> {
    let past = |t: i64| now.saturating_sub(now_unix.saturating_sub(t).max(0) as u64);
    let future = |t: i64| (now as i64 + t.saturating_sub(now_unix)).max(0) as u64;
    let loaded = |offs: Option<u32>| Some(Loaded { at: now, offs: offs.unwrap_or(0) });
    saved
        .entries
        .into_iter()
        .map(|e| Entry {
            deleted: e.deleted,
            track: Track {
                last_occurrence: e.last_occurrence,
                run: e.run.map(|r| Run {
                    occurrence: r.occurrence,
                    start_by: future(r.start_by),
                    heating_since: r.heating_since.map(past),
                    maybe_since: r.maybe_since.map(past),
                    cancel: r.cancel,
                    loaded: loaded(r.loaded_offs),
                    ..Run::default()
                }),
                // Never longer than a run could leave it (a clock set back).
                left: e.maybe_until.map(|t| {
                    let more = if e.maybe_full { 0 } else { SAFETY_CAP_MINUTES - e.schedule.limit_minutes() };
                    let until = future(t + i64::from(more) * 60).min(now + GIVE_UP_SECS);
                    Left { until, loaded: loaded(e.maybe_offs), owed: true, off_after: 0 }
                }),
                last: e.stop_failed.map(|l| Last { error: true, reason: STOP_FAILED_REASON, detail: l.detail, at: l.at }),
                ..Track::default()
            },
            schedule: e.schedule,
        })
        .collect()
}

fn read_saved() -> Option<Saved> {
    serde_json::from_slice(&std::fs::read(STORE_PATH).ok()?).ok()
}

/// Written atomically with fsync of the file and its folder (I.9: the data is
/// on disk before the schedule store records the change).
fn write_saved(saved: &Saved) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(saved).map_err(|e| e.to_string())?;
    winter::write_state(STORE_PATH, &bytes).map_err(|e| e.to_string())
}

// ---- Runtime ---------------------------------------------------------------

struct Shared {
    entries: Mutex<Vec<Entry>>,
    wake: Notify,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The entries, loaded from the file on first use (also in --dev, where
/// the loop doesn't run).
fn shared() -> &'static Shared {
    SHARED.get_or_init(|| {
        let saved = read_saved();
        let mut entries = saved.map(|s| from_saved(s, winter::mono_now(), winter::unix_now())).unwrap_or_default();
        // P4.4: deci-°C, names and `times`, at every load (idempotent), so a
        // restored backup migrates again; written back once when it changed.
        let migrated = entries.iter_mut().fold(false, |m, e| {
            let read = e.schedule.clone();
            e.schedule.migrate();
            (e.schedule.stored() != read) | m
        });
        if migrated {
            save(&entries);
        }
        if let Some(max) = entries.iter().map(|e| e.schedule.id).max() {
            BH_MARK.fetch_max(max, Ordering::SeqCst);
        }
        Shared { entries: Mutex::new(entries), wake: Notify::new() }
    })
}

fn publish_hold(entries: &[Entry]) {
    let holds = entries.iter().any(|e| e.track.run.is_some_and(|r| r.heating_since.is_some()));
    BATTERY_HEAT_HOLDS_MANUAL.store(holds, Ordering::SeqCst);
}

/// Whether the entries are on disk now.
fn save(entries: &[Entry]) -> bool {
    let saved = write_saved(&to_saved(entries, winter::mono_now(), winter::unix_now()));
    if let Err(e) = &saved {
        tracing::warn!("[battery-heat] could not save the schedules: {e}");
    }
    saved.is_ok()
}

/// When the car last said its manual preconditioning is Idle, from the
/// telemetry daemon's gate file, as a monotonic time.
fn precon_idle_at(gate: &str, now: u64, now_unix: i64) -> Option<u64> {
    let value = |key: &str| gate.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='));
    if value("manual_precon_status") != Some("Idle") {
        return None;
    }
    let updated = value("updated")?.parse::<i64>().ok()?;
    let age = value("manual_precon_status_age_s")?.parse::<i64>().ok()?;
    let ago = now_unix.checked_sub(updated)?.checked_add(age)?;
    (0..=PRECON_MAX_AGE_SECS).contains(&ago).then(|| now.saturating_sub(ago as u64))
}

fn car_now(live: LiveCar, gate: Option<&str>, now: u64, now_unix: i64) -> Car {
    Car {
        plug: live.plug,
        out_of_park: live.out_of_park,
        coldest_dc: live.coldest_dc,
        precon_idle_at: gate.and_then(|g| precon_idle_at(g, now, now_unix)),
        starts_blocked: heat::starts_blocked(),
    }
}

/// Whether a start of a battery heat run had no usable answer, so the car may
/// be heating with it.
#[cfg_attr(test, allow(dead_code))] // ProdWarm; the service tests use FakeWarm
pub(crate) fn may_be_heating() -> bool {
    lock(&shared().entries).iter().any(|e| e.track.left.is_some() || e.track.run.is_some_and(|r| r.maybe_since.is_some()))
}

/// The last word before a start's frame goes out: whether the run it was
/// decided for is still there and still waiting (not stopped, edited or
/// deleted meanwhile), and if so "may be heating" is set. The caller saves.
/// Returns whether an earlier start had already left it.
fn start_wanted(entries: &mut [Entry], id: u64, decided: &Run, now: u64) -> Option<bool> {
    let e = entries.iter_mut().find(|e| e.schedule.id == id && !e.deleted)?;
    let run = e.track.run.as_mut()?;
    if (run.occurrence, run.start_by) != (decided.occurrence, decided.start_by) || run.cancel || run.heating_since.is_some() {
        return None;
    }
    let had = run.maybe_since.is_some();
    run.maybe_since.get_or_insert(now);
    Some(had)
}

/// The start certainly did not run: "may be heating" goes again.
fn start_not_run(entries: &mut [Entry], id: u64) {
    if let Some(run) = entries.iter_mut().find(|e| e.schedule.id == id).and_then(|e| e.track.run.as_mut()) {
        run.maybe_since = None;
        run.off_after = None;
    }
}

/// [`start_wanted`], with the mark saved (`save`) before the frame may go out.
/// When it cannot be, it is taken back and nothing is sent: a restart would
/// forget the heating. `marked`: this start set the mark.
fn ready_to_start(entries: &mut [Entry], id: u64, decided: &Run, now: u64, marked: &AtomicBool, save: impl FnOnce(&[Entry]) -> bool) -> heat::Ready {
    match start_wanted(entries, id, decided, now) {
        None => heat::Ready::NotWanted,
        // The earlier start's mark is on disk already.
        Some(true) => heat::Ready::Go,
        Some(false) if save(entries) => {
            marked.store(true, Ordering::SeqCst);
            heat::Ready::Go
        }
        Some(false) => {
            start_not_run(entries, id);
            heat::Ready::NotSaved
        }
    }
}

/// Whether something other than entry `index` holds manual preconditioning.
fn others_hold(entries: &[Entry], index: usize) -> bool {
    WINTER_HOLDS_MANUAL.load(Ordering::SeqCst)
        || entries.iter().enumerate().any(|(i, e)| i != index && e.track.run.is_some_and(|r| r.heating_since.is_some()))
}

/// What a push tells the owner after a step, or None. Once per run: it is made
/// only when a step ends one ([`apply`]), so a restart does not repeat it.
/// Not for a run the owner ended, a battery already warm or a run that heated
/// and ended as it should.
fn notice(s: &Schedule, scheduled: bool, before: Option<&Last>, t: &Track) -> Option<String> {
    let last = t.last.as_ref().filter(|l| before != Some(*l))?;
    let name = if s.name.is_empty() { "Battery heat".to_string() } else { format!("Battery heat '{}'", s.name) };
    if last.reason == STOP_FAILED_REASON {
        return Some(format!("{name} may still be on. Check the car."));
    }
    // Its off is sent again; how that ends is told then.
    if !scheduled || t.last_heated || t.left.is_some() {
        return None;
    }
    let why = match last.reason {
        "refused" => "the car refused",
        "missed" => "it could not start in time",
        "not-plugged-in" => "the car was not plugged in",
        "plug-unknown" => "the Pi could not tell whether the car was plugged in",
        "not-in-park" => "the car was not in Park",
        "gear-unknown" => "the Pi could not tell whether the car was in Park",
        "no-temperature" => "there was no battery temperature",
        _ => return None,
    };
    Some(format!("{name} didn't run: {why}."))
}

/// Sends a push of the `battery_heat` type on its own task: a slow provider
/// never holds up a stop. It tells what is on record; the car is not contacted.
pub(crate) fn push_notice(text: String) {
    if cfg!(test) {
        return;
    }
    tokio::spawn(async move {
        let title = std::env::var("NOTIFICATION_TITLE").unwrap_or_else(|_| "SentryUSB".into());
        crate::notifications::dispatch_and_record(&format!("{title}:"), &text, Some("battery_heat"), Some("warning"), None, Some(&text)).await;
    });
}

/// Finish an ended run: a one-time schedule turns off; a deleted one goes.
/// A Run now that ends inside a scheduled occurrence's start window uses
/// that occurrence up, so the battery isn't heated twice in a row.
fn after_end(entries: &mut Vec<Entry>, index: usize, scheduled: bool, local: LocalTime) {
    if !scheduled {
        let e = &mut entries[index];
        if let Some((occurrence, _)) = e.schedule.due_occurrence(local) {
            e.track.last_occurrence = Some(occurrence);
            if e.schedule.one_time {
                e.schedule.enabled = false;
            }
        }
    }
    if entries[index].deleted {
        drop_deleted(entries);
    } else if scheduled && entries[index].schedule.one_time {
        entries[index].schedule.enabled = false;
    }
}

/// Deleted schedules go once neither a run nor what one left is on record. One
/// whose off never got through stays as a message ([`Entry::deleted`]).
fn drop_deleted(entries: &mut Vec<Entry>) {
    entries.retain(|e| !e.deleted || !e.track.over() || e.track.stop_failed().is_some());
}

/// The heating is off for sure: "check the car" goes, the error of a schedule
/// and the message of a deleted one. Returns whether there were any.
fn settle_stop_failed(entries: &mut Vec<Entry>) -> bool {
    let before = entries.len();
    entries.retain(|e| !e.deleted || !e.track.over());
    let mut any = entries.len() != before;
    for e in entries.iter_mut().filter(|e| e.track.stop_failed().is_some()) {
        e.track.last = None;
        any = true;
    }
    any
}

/// The car accepted an off of battery heating, whoever sent it: see
/// [`settle_stop_failed`].
pub(crate) fn off_accepted() {
    if let Some(shared) = SHARED.get() {
        settle_and_save(shared);
    }
}

fn settle_and_save(shared: &Shared) {
    let mut entries = lock(&shared.entries);
    if settle_stop_failed(&mut entries) {
        save(&entries);
    }
}

/// A BCS reading said ASLEEP (E.2 v1.3, Q105, Q110): a sleeping car is not
/// heating, so every run with heating on record has ended ("the car
/// finished"), with nothing sent and no wake. Runs still waiting to start are
/// left alone, without the "may be heating" of an earlier try. "Check the car"
/// goes ([`settle_stop_failed`]). Returns whether any of that was on record.
pub(crate) fn heating_ended_asleep() -> bool {
    let shared = shared();
    let ended = {
        let mut entries = lock(&shared.entries);
        let ended = end_heating_runs(&mut entries, winter::mono_now(), winter::unix_now(), winter::local_now());
        if ended {
            publish_hold(&entries);
            save(&entries);
        }
        ended
    };
    if ended {
        shared.wake.notify_one();
    }
    ended
}

fn end_heating_runs(entries: &mut Vec<Entry>, now: u64, now_unix: i64, local: LocalTime) -> bool {
    let mut any = false;
    for e in entries.iter_mut() {
        any |= e.track.left.take().is_some();
    }
    for index in (0..entries.len()).rev() {
        let Some(run) = entries[index].track.run else { continue };
        if run.heating_since.is_none() {
            if run.maybe_since.is_some() {
                let id = entries[index].schedule.id;
                start_not_run(entries, id);
                any = true;
            }
            continue;
        }
        any = true;
        let schedule = entries[index].schedule.clone();
        let step = Step::End { reason: "car-finished", error: false };
        if apply(&schedule, &mut entries[index].track, step, Sent::Nothing, None, now, now_unix) {
            after_end(entries, index, run.occurrence.is_some(), local);
        }
    }
    settle_stop_failed(entries) || any
}

/// Record the result of one command for `schedule`. `asleep`: the stop found
/// the car asleep (E.2 v1.3, Q105, Q110), so every other run with heating on
/// record ends too, with nothing sent.
#[allow(clippy::too_many_arguments)]
fn record_step(
    entries: &mut Vec<Entry>,
    schedule: &Schedule,
    step: Step,
    sent: Sent,
    detail: Option<String>,
    asleep: bool,
    now: u64,
    now_unix: i64,
    local: LocalTime,
) -> Option<String> {
    let mut told = None;
    if let Some(index) = entries.iter().position(|e| e.schedule.id == schedule.id) {
        let scheduled = entries[index].track.run.is_some_and(|r| r.occurrence.is_some());
        let before = entries[index].track.last.clone();
        let ended = apply(schedule, &mut entries[index].track, step, sent, detail, now, now_unix);
        told = notice(schedule, scheduled, before.as_ref(), &entries[index].track);
        if ended {
            after_end(entries, index, scheduled, local);
        }
    }
    drop_deleted(entries);
    if asleep {
        end_heating_runs(entries, now, now_unix, local);
        // A sleeping car is not heating.
        told = None;
    }
    told
}

/// One pass over every schedule. Commands go out one at a time, without
/// the lock held.
async fn tick(shared: &Shared) {
    let gate = tokio::fs::read_to_string(crate::auto_update::GATE_PATH).await.ok();
    // "Check the car" also ends when the telemetry daemon saw the car asleep: no
    // read of our own for it.
    let message = lock(&shared.entries).iter().any(|e| e.track.stop_failed().is_some());
    if message && heat::car_seen_asleep() {
        settle_and_save(shared);
    }
    let ids: Vec<u64> = lock(&shared.entries).iter().map(|e| e.schedule.id).collect();
    for id in ids {
        // A few steps per schedule: Begin, then Start in the same pass.
        for _ in 0..3 {
            // Held across the command (see the module docs).
            let _turn = manual_turn().await;
            let now_unix = winter::unix_now();
            let live = winter::live_car(gate.as_deref(), now_unix);
            let now = winter::mono_now();
            let car = car_now(live, gate.as_deref(), now, now_unix);
            let local = winter::local_now();
            let (step, schedule, needed) = {
                let mut entries = lock(&shared.entries);
                let Some(index) = entries.iter().position(|e| e.schedule.id == id) else { break };
                let e = &entries[index];
                let Some(step) = decide(&e.schedule, e.deleted, &e.track, &car, now, local) else { break };
                // Q108: a valid schedule after the first 20 (a hand edit) is
                // hidden like a broken one, so it never begins a run.
                if matches!(step, Step::Begin { .. })
                    && !wire_split(&entries).0.iter().any(|(i, _)| *i == ItemId::BatteryHeat(id))
                {
                    break;
                }
                let command = match step {
                    Step::Start => Some(ManualCommand::Start),
                    Step::Stop(why) => Some(ManualCommand::Stop { safety: why.is_safety() }),
                    _ => None,
                };
                let needed = command.is_some_and(|c| manual_command_needed(c, others_hold(&entries, index)));
                if !needed {
                    if command.is_some() {
                        tracing::info!("[battery-heat] schedule {id}: {step:?} not sent, manual battery preconditioning is shared");
                    } else if step == Step::Forget {
                        tracing::warn!("[battery-heat] schedule {id}: could not confirm that the heating stopped, giving up");
                    } else {
                        tracing::info!("[battery-heat] schedule {id}: {step:?}");
                    }
                    let scheduled = e.track.run.is_some_and(|r| r.occurrence.is_some());
                    let schedule = e.schedule.clone();
                    let before = entries[index].track.last.clone();
                    let ended = apply(&schedule, &mut entries[index].track, step, Sent::Nothing, None, now, now_unix);
                    if let Some(text) = notice(&schedule, scheduled, before.as_ref(), &entries[index].track) {
                        push_notice(text);
                    }
                    if ended {
                        after_end(&mut entries, index, scheduled, local);
                    }
                    drop_deleted(&mut entries);
                    publish_hold(&entries);
                    save(&entries);
                    continue;
                }
                let schedule = e.schedule.clone();
                // On disk before the off goes out, which goes out in any case.
                if entries[index].track.count_off(step) {
                    save(&entries);
                }
                (step, schedule, needed)
            };
            debug_assert!(needed);
            let verb = if step == Step::Start { START_VERB } else { STOP_VERB };
            match step {
                Step::Stop(why) if why.is_safety() => tracing::warn!("[battery-heat] schedule {id}: {why:?} while heating, sending {verb}"),
                _ => tracing::info!("[battery-heat] schedule {id}: sending {verb}"),
            }
            // P4.11: every start through the E.2 gate on fresh reads (an
            // unknown gear never starts), every stop through `heat_stop`
            // (`manual` is always sent; a sleeping car is not heating).
            let mut asleep = false;
            let (sent, detail) = if step == Step::Start {
                let Some(run) = lock(&shared.entries).iter().find(|e| e.schedule.id == id).and_then(|e| e.track.run) else { break };
                // Whether this start set "may be heating" (not an earlier one).
                let marked = AtomicBool::new(false);
                let before_send = || {
                    ready_to_start(&mut lock(&shared.entries), id, &run, winter::mono_now(), &marked, save)
                };
                let key = HeatKey::BatteryHeat { id, occurrence: run.occurrence };
                // A mark an earlier start left is on disk already.
                let can_save = || run.maybe_since.is_some() || winter::savable(STORE_PATH, || save(&lock(&shared.entries)));
                let r = heat::start(How::Manual, key, heat::StartKind::First, &can_save, &before_send).await;
                // Saved below, with the outcome.
                if marked.load(Ordering::SeqCst) && !matches!(r, StartOutcome::Sent(Outcome::Ok | Outcome::Unknown, _)) {
                    start_not_run(&mut lock(&shared.entries), id);
                }
                match r {
                    StartOutcome::Sent(o, d) => (Sent::Command(o), d),
                    // Stopped, edited or deleted while it was on its way (or no
                    // longer on record): the rules look again.
                    StartOutcome::NotWanted | StartOutcome::Asleep => {
                        tracing::info!("[battery-heat] schedule {id}: start not sent, no longer wanted");
                        save(&lock(&shared.entries));
                        continue;
                    }
                    StartOutcome::Blocked => (Sent::Gated("retry"), None),
                    StartOutcome::NotInPark => (Sent::Gated("not-in-park"), None),
                    StartOutcome::GearUnknown => (Sent::Gated("gear-unknown"), None),
                    StartOutcome::NoWake => (Sent::Gated("asleep"), None),
                    StartOutcome::Busy => (Sent::Gated("retry"), None),
                    StartOutcome::Unplugged => (Sent::Gated("not-plugged-in"), None),
                }
            } else {
                // Always `manual`, so an unread gear never holds its off back
                // and `last_try` (the 2 h of the E.2 rule) is never looked at:
                // a run whose offs all failed ends at GIVE_UP_SECS instead.
                match heat::stop(How::Manual, heat::HeatOwner::BatteryHeat, false, &|| true).await {
                    StopOutcome::Sent(o, d) => (Sent::Command(o), d),
                    // `manual` is never released.
                    StopOutcome::Released | StopOutcome::NotWanted => (Sent::Command(Outcome::Ok), None),
                    // Nor held back or given up here; a stop that did not go
                    // out is a failed one.
                    StopOutcome::Retry(m) | StopOutcome::GaveUp(m) => (Sent::Command(Outcome::Failed), Some(m)),
                    // A sleeping car is not heating (Q105, Q110): every
                    // battery-heat run on record ends, not only this one.
                    StopOutcome::NothingToStop => {
                        asleep = true;
                        (Sent::Command(Outcome::Ok), None)
                    }
                }
            };
            let outcome = match sent {
                Sent::Command(o) => o,
                _ => Outcome::Failed,
            };
            if let Some(e) = &detail {
                tracing::warn!("[battery-heat] schedule {id}: {e}");
            } else if let Sent::Gated(why) = sent {
                tracing::info!("[battery-heat] schedule {id}: start not sent ({why})");
            }
            let now = winter::mono_now();
            let now_unix = winter::unix_now();
            let local = winter::local_now();
            let mut entries = lock(&shared.entries);
            if let Some(text) = record_step(&mut entries, &schedule, step, sent, detail, asleep, now, now_unix, local) {
                push_notice(text);
            }
            publish_hold(&entries);
            save(&entries);
            if outcome != Outcome::Ok {
                break;
            }
        }
    }
}

/// Start the control loop. Not used in --dev.
pub fn spawn() {
    let shared = shared();
    publish_hold(&lock(&shared.entries));
    tokio::spawn(async move {
        loop {
            tick(shared).await;
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {}
                _ = shared.wake.notified() => {}
            }
        }
    });
}

// ---- API -------------------------------------------------------------------

/// A local start (days from today, minute) as unix seconds.
fn local_to_unix(ahead: i32, minute: u16) -> Option<i64> {
    use chrono::{Duration as D, Local, TimeZone};
    let date = Local::now().date_naive() + D::days(i64::from(ahead));
    let naive = date.and_hms_opt(u32::from(minute / 60), u32::from(minute % 60), 0)?;
    Local.from_local_datetime(&naive).earliest().map(|t| t.timestamp())
}

fn status_body(e: &Entry, now: u64, now_unix: i64, local: LocalTime, car: Option<&Car>) -> serde_json::Value {
    let unix = |t: u64| now_unix - (now as i64 - t as i64);
    let next_run = if e.schedule.enabled {
        e.schedule.next_start(local, e.track.last_occurrence).and_then(|(ahead, minute)| local_to_unix(ahead, minute))
    } else {
        None
    };
    let base = json!({
        "nextRun": next_run,
        "error": e.track.error,
    });
    let mut body = match (e.track.run, &e.track.last) {
        (Some(run), _) => match run.heating_since {
            Some(since) => json!({
                "state": "heating",
                "since": unix(since),
                "until": unix(since) + i64::from(e.schedule.limit_minutes()) * 60,
            }),
            None => {
                let reason = car.and_then(|c| waiting_for(&e.schedule, &run, c, now));
                json!({
                    "state": if e.track.error.is_some() { "error" } else { "waiting" },
                    "reason": reason,
                    "until": unix(run.start_by),
                })
            }
        },
        (None, Some(last)) => json!({
            "state": if last.error { "error" } else { "done" },
            "reason": last.reason,
            "detail": last.detail,
            "at": last.at,
            // The reason alone can't tell for "not in Park" and the like.
            "heated": e.track.last_heated,
        }),
        (None, None) => json!({ "state": "idle" }),
    };
    if let (Some(b), Some(extra)) = (body.as_object_mut(), base.as_object()) {
        for (k, v) in extra {
            b.insert(k.clone(), v.clone());
        }
        // The run is over, but the car refused its off ([`Left`]).
        if e.track.left.is_some() {
            b.insert("maybeHeating".into(), json!(true));
        }
    }
    body
}

/// The deleted schedules whose heating could not be confirmed as stopped.
fn stop_failed_body(entries: &[Entry]) -> Vec<serde_json::Value> {
    let gone = entries.iter().filter(|e| e.deleted && e.track.over());
    gone.filter_map(|e| Some(json!({ "id": e.schedule.id, "name": e.schedule.name, "at": e.track.stop_failed()?.at }))).collect()
}

/// The deleted schedules whose heating the Pi still tries to stop, once an off
/// did not work: not in the normal moment between the delete and its off.
fn stopping_body(entries: &[Entry]) -> Vec<serde_json::Value> {
    let trying = entries.iter().filter(|e| e.deleted && e.track.off_retried());
    trying.map(|e| json!({ "id": e.schedule.id, "name": e.schedule.name })).collect()
}

fn full_body() -> serde_json::Value {
    let gate = std::fs::read_to_string(crate::auto_update::GATE_PATH).ok();
    let now_unix = winter::unix_now();
    let live = winter::live_car(gate.as_deref(), now_unix);
    let now = winter::mono_now();
    let car = car_now(live, gate.as_deref(), now, now_unix);
    let local = winter::local_now();
    // Before the entries' lock: the store's lock is always taken first.
    let sync = crate::carlink::sched_view();
    let entries = lock(&shared().entries);
    let left = left_out(&entries);
    let items: Vec<serde_json::Value> = entries
        .iter()
        .filter(|e| !e.deleted)
        .map(|e| {
            let l = left.get(&e.schedule.id).copied().unwrap_or_default();
            json!({
                "schedule": e.schedule,
                "status": status_body(e, now, now_unix, local, Some(&car)),
                // Q108: kept on the Pi, never run, not shared with Sentry Mate.
                "needsFixing": l.needs_fixing,
                "overLimit": l.over_limit,
            })
        })
        .collect();
    json!({
        "items": items,
        "stopping": stopping_body(&entries),
        "stopFailed": stop_failed_body(&entries),
        "maxSchedules": MAX_SCHEDULES,
        // Sentry Mate's broker is set up (Winter battery warm-up), and
        // whether a live battery temperature is coming in now.
        "sentryMateConfigured": live.sentry_mate,
        "coldestF": live.coldest_f,
        "coldestDc": live.coldest_dc,
        // Piece 4: how these are shared with Sentry Mate (P4.12).
        "sync": sync,
    })
}

/// GET /api/battery-heat
pub async fn get() -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::OK, Json(full_body()))
}

/// Add or replace a schedule in `entries`. Returns its id.
fn upsert(entries: &mut Vec<Entry>, s: Schedule, sentry_mate: bool, now_unix: i64, local: LocalTime) -> Result<u64, (StatusCode, String)> {
    upsert_with(entries, s, sentry_mate, now_unix, local, true)
}

/// [`upsert`]; `page`: the owner typed it on the Pi page (the name is
/// trimmed). A Sentry Mate edit stores its name exactly as received (S.3).
fn upsert_with(
    entries: &mut Vec<Entry>,
    mut s: Schedule,
    sentry_mate: bool,
    now_unix: i64,
    local: LocalTime,
    page: bool,
) -> Result<u64, (StatusCode, String)> {
    let current = entries.iter().find(|e| s.id != 0 && e.schedule.id == s.id && !e.deleted).map(|e| e.schedule.clone());
    s.resolve_temps(current.as_ref()).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    if page {
        s.normalize();
    } else {
        s.normalize_times();
    }
    s.validate(sentry_mate).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    if s.id == 0 {
        if entries.iter().filter(|e| !e.deleted).count() >= MAX_SCHEDULES {
            return Err((StatusCode::CONFLICT, format!("There can be at most {MAX_SCHEDULES} battery heat schedules")));
        }
        // B.1a: never an id used before, even after a delete or a clock step.
        let in_use: Vec<u64> = entries.iter().map(|e| e.schedule.id).collect();
        let id = sentryusb_carlink::sched::next_bh_id(now_unix.max(0) as u64, BH_MARK.load(Ordering::SeqCst), &in_use);
        BH_MARK.fetch_max(id, Ordering::SeqCst);
        s.id = id;
        entries.push(Entry { schedule: s.clone(), deleted: false, track: Track::default() });
        return Ok(s.id);
    }
    let Some(e) = entries.iter_mut().find(|e| e.schedule.id == s.id && !e.deleted) else {
        return Err((StatusCode::NOT_FOUND, "No battery heat schedule with that id".into()));
    };
    if e.schedule.runs_differently(&s) {
        e.track.end();
        match e.track.run {
            // A run in progress ends (with a stop, if it is heating). Its
            // occurrence stays used, so it doesn't start over at once.
            Some(_) => {}
            // Nothing running: an edited (or re-enabled) schedule may run
            // its next start, even later today. But an occurrence that
            // already ran (or was stopped) stays used while the edited
            // schedule is still inside that same occurrence's window, so an
            // edit right after a Stop doesn't start it again.
            None => {
                if s.due_occurrence(local).map(|(o, _)| o) != e.track.last_occurrence {
                    e.track.last_occurrence = None;
                }
            }
        }
    }
    e.schedule = s.clone();
    Ok(s.id)
}

fn reply(result: Result<u64, (StatusCode, String)>) -> (StatusCode, Json<serde_json::Value>) {
    match result {
        Ok(id) => {
            if let Some(s) = SHARED.get() {
                s.wake.notify_one();
            }
            let mut body = full_body();
            body["ok"] = json!(true);
            body["id"] = json!(id);
            (StatusCode::OK, Json(body))
        }
        Err((status, e)) => crate::json_error(status, &e),
    }
}

/// Change the entries and save them, or nothing on an error. When the change
/// would end a run (an edit, turned off, deleted) and cannot be saved, the
/// heating is stopped all the same: a full disk never keeps the car heating.
fn change(f: impl FnOnce(&mut Vec<Entry>) -> Result<u64, (StatusCode, String)>) -> Result<u64, (StatusCode, String)> {
    let mut entries = lock(&shared().entries);
    let mut next = entries.clone();
    let id = f(&mut next)?;
    // (the store is on /mutable: the root stays read-only)
    if let Err(e) = write_saved(&to_saved(&next, winter::mono_now(), winter::unix_now())) {
        let mut words = format!("Couldn't save the schedules: {e}");
        if stop_anyway(&mut entries, &next) {
            words += ". The heating is being stopped";
            shared().wake.notify_one();
        }
        return Err((StatusCode::INTERNAL_SERVER_ERROR, words));
    }
    *entries = next;
    publish_hold(&entries);
    Ok(id)
}

/// End in `live` what `next`, which could not be saved, ends. Whether there
/// was anything.
fn stop_anyway(live: &mut [Entry], next: &[Entry]) -> bool {
    let mut any = false;
    for e in live {
        let ends = match next.iter().find(|n| n.schedule.id == e.schedule.id) {
            None => true,
            Some(n) if n.track == e.track => n.deleted && !e.deleted,
            Some(n) => n.track.run.is_some_and(|r| r.cancel) || (n.track.run.is_none() && n.track.left.is_some()),
        };
        any |= ends && e.track.end();
    }
    any
}

/// POST /api/battery-heat
pub async fn save_schedule(Json(body): Json<serde_json::Value>) -> (StatusCode, Json<serde_json::Value>) {
    let s: Schedule = match serde_json::from_value(body) {
        Ok(s) => s,
        Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &format!("Invalid schedule: {e}")),
    };
    let result = tokio::task::spawn_blocking(move || {
        let sentry_mate = winter::sentry_mate_configured();
        change_recorded(|entries| upsert(entries, s, sentry_mate, winter::unix_now(), winter::local_now()))
    })
    .await
    .unwrap_or_else(|e| Err((StatusCode::INTERNAL_SERVER_ERROR, format!("save task failed: {e}"))));
    reply(result)
}

fn remove(entries: &mut Vec<Entry>, id: u64) -> Result<u64, (StatusCode, String)> {
    let Some(index) = entries.iter().position(|e| e.schedule.id == id && !e.deleted) else {
        return Err((StatusCode::NOT_FOUND, "No battery heat schedule with that id".into()));
    };
    // A run in progress is kept (hidden) until the next pass ends it: with a
    // stop if it is heating, or once a start that is on its way to the car right
    // now has landed (then it is heating, and stopped). So is what an earlier
    // run left, and "check the car" from a run already given up: whoever deletes
    // the schedule in Sentry Mate never saw it.
    let track = &mut entries[index].track;
    if track.end() || track.stop_failed().is_some() {
        entries[index].deleted = true;
    } else {
        entries.remove(index);
    }
    Ok(id)
}

/// A Sentry Mate S command on a `battery_heat` item (S.3, P4.8), run by the
/// schedule store under its lock (so not through `change_recorded`): the S.3
/// body becomes a schedule (the name exactly as received, `times` from the
/// array), then the same add, replace or delete as the page's, with its run
/// rules (an edit that changes anything but the name, a disable or a delete
/// of a heating schedule ends its run). Returns the schedule's id.
#[cfg_attr(test, allow(dead_code))] // ProdSources; the tests use FakeSources
pub(crate) fn apply_sm(args: &sentryusb_carlink::registry::SchedArgs) -> Result<u64, String> {
    use sentryusb_carlink::registry::SchedArgs;
    let schedule = |id: u64, body: &ItemBody| -> Result<Schedule, String> {
        let ItemBody::BatteryHeat { name, days, start, max_minutes, one_time, times, target_dc, start_below_dc, enabled } = body else {
            return Err("not a battery heat item".into());
        };
        let times = times
            .iter()
            .flat_map(|t| t.iter().enumerate())
            .filter_map(|(i, m)| Some((DAY_KEYS[i].to_string(), (*m)?)))
            .collect();
        Ok(Schedule {
            id,
            name: name.clone().unwrap_or_default(),
            enabled: *enabled,
            days_of_week: *days,
            one_time: *one_time,
            start_time: *start,
            times,
            max_minutes: *max_minutes,
            target_dc: *target_dc,
            start_below_dc: *start_below_dc,
            target_f: None,
            start_below_f: None,
        })
    };
    // S.3: a saved broker URL is enough for `start_below_dc` (sm_apply checked it).
    let sentry_mate = winter::broker_url_saved();
    let err = |(_, e): (StatusCode, String)| e;
    let id = match args {
        SchedArgs::Add { body, .. } => {
            let s = schedule(0, body)?;
            change(|entries| upsert_with(entries, s, sentry_mate, winter::unix_now(), winter::local_now(), false)).map_err(err)?
        }
        SchedArgs::Edit { item: ItemId::BatteryHeat(id), body, .. } => {
            let s = schedule(*id, body)?;
            change(|entries| upsert_with(entries, s, sentry_mate, winter::unix_now(), winter::local_now(), false)).map_err(err)?
        }
        SchedArgs::Delete { item: ItemId::BatteryHeat(id), .. } => change(|entries| remove(entries, *id)).map_err(err)?,
        _ => return Err("not a battery heat command".into()),
    };
    if let Some(s) = SHARED.get() {
        s.wake.notify_one();
    }
    Ok(id)
}

/// DELETE /api/battery-heat/{id}
pub async fn delete_schedule(Path(id): Path<u64>) -> (StatusCode, Json<serde_json::Value>) {
    let result = tokio::task::spawn_blocking(move || change_recorded(|entries| remove(entries, id)))
        .await
        .unwrap_or_else(|e| Err((StatusCode::INTERNAL_SERVER_ERROR, format!("delete task failed: {e}"))));
    reply(result)
}

fn begin_now(entries: &mut [Entry], id: u64, now: u64) -> Result<u64, (StatusCode, String)> {
    let Some(e) = entries.iter_mut().find(|e| e.schedule.id == id && !e.deleted) else {
        return Err((StatusCode::NOT_FOUND, "No battery heat schedule with that id".into()));
    };
    if e.track.run.is_some() {
        return Err((StatusCode::CONFLICT, "This schedule is already running".into()));
    }
    e.track.run = Some(run_now(&e.schedule, now));
    e.track.last = None;
    e.track.error = None;
    Ok(id)
}

fn end_now(entries: &mut [Entry], id: u64) -> Result<u64, (StatusCode, String)> {
    let Some(e) = entries.iter_mut().find(|e| e.schedule.id == id && !e.deleted) else {
        return Err((StatusCode::NOT_FOUND, "No battery heat schedule with that id".into()));
    };
    if !e.track.end() {
        return Err((StatusCode::CONFLICT, "This schedule isn't running".into()));
    }
    Ok(id)
}

/// POST /api/battery-heat/{id}/run: start this schedule's run now, under
/// the same rules (plugged in, in Park, the start-below temperature).
pub async fn run(Path(id): Path<u64>) -> (StatusCode, Json<serde_json::Value>) {
    let result = tokio::task::spawn_blocking(move || change(|entries| begin_now(entries, id, winter::mono_now())))
        .await
        .unwrap_or_else(|e| Err((StatusCode::INTERNAL_SERVER_ERROR, format!("run task failed: {e}"))));
    reply(result)
}

/// The Stop counts at once and wakes the runner; saving comes after it, and a
/// failure is only logged. A restart in between is safe: the file still has the
/// heating, with its end rules.
fn stop_now(id: u64) -> Result<u64, (StatusCode, String)> {
    let shared = shared();
    end_now(&mut lock(&shared.entries), id)?;
    shared.wake.notify_one();
    save(&lock(&shared.entries));
    Ok(id)
}

/// POST /api/battery-heat/{id}/stop: end this schedule's run now.
pub async fn stop(Path(id): Path<u64>) -> (StatusCode, Json<serde_json::Value>) {
    let result = tokio::task::spawn_blocking(move || stop_now(id))
        .await
        .unwrap_or_else(|e| Err((StatusCode::INTERNAL_SERVER_ERROR, format!("stop task failed: {e}"))));
    reply(result)
}

/// The owner read a deleted schedule's message. One that is gone already is fine.
fn put_away(entries: &mut Vec<Entry>, id: u64) -> u64 {
    entries.retain(|e| e.schedule.id != id || !e.deleted || !e.track.over());
    id
}

/// POST /api/battery-heat/{id}/seen: put away that message.
pub async fn seen(Path(id): Path<u64>) -> (StatusCode, Json<serde_json::Value>) {
    let result = tokio::task::spawn_blocking(move || change(|entries| Ok(put_away(entries, id))))
        .await
        .unwrap_or_else(|e| Err((StatusCode::INTERNAL_SERVER_ERROR, format!("save task failed: {e}"))));
    reply(result)
}

/// How many schedules say "check the car"; `add`: first put a deleted one and
/// one that still exists there, else take the latter away after.
#[cfg(test)]
pub(crate) fn test_stop_failed(add: bool) -> usize {
    let mut entries = lock(&shared().entries);
    for (id, deleted) in [(800_001, true), (800_002, false)].into_iter().filter(|_| add) {
        let schedule = serde_json::from_value(json!({"id": id, "daysOfWeek": 62, "startTime": 360})).unwrap();
        let last = Some(Last { error: true, reason: STOP_FAILED_REASON, detail: None, at: 0 });
        entries.push(Entry { schedule, deleted, track: Track { last, ..Track::default() } });
    }
    let count = entries.iter().filter(|e| e.track.stop_failed().is_some()).count();
    if !add {
        entries.retain(|e| e.schedule.id != 800_002);
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local day that is a Sunday (weekday 0).
    const SUN: i32 = 740_000;

    fn at(weekday: u8, hh: u16, mm: u16) -> LocalTime {
        LocalTime { day: SUN + i32::from(weekday), weekday, minute: hh * 60 + mm }
    }

    fn sched() -> Schedule {
        Schedule {
            id: 1,
            name: "Work".into(),
            enabled: true,
            days_of_week: 62, // weekdays
            one_time: false,
            start_time: 6 * 60,
            times: BTreeMap::new(),
            max_minutes: Some(30),
            target_dc: None,
            start_below_dc: None,
            target_f: None,
            start_below_f: None,
        }
    }

    fn car() -> Car {
        Car { plug: Plug::Yes, out_of_park: false, coldest_dc: Some(44), precon_idle_at: None, starts_blocked: false }
    }

    const NOW: u64 = 1_000_000;

    /// Run the rules from an empty track at `t` until they settle, the way a
    /// pass does, with every command accepted. Returns the steps.
    fn steps(s: &mut Schedule, track: &mut Track, car: &Car, now: u64, t: LocalTime) -> Vec<Step> {
        let mut out = vec![];
        for _ in 0..3 {
            let Some(step) = decide(s, false, track, car, now, t) else { break };
            out.push(step);
            let scheduled = track.run.is_some_and(|r| r.occurrence.is_some());
            if apply(s, track, step, Sent::Command(Outcome::Ok), None, now, 0) && scheduled && s.one_time {
                s.enabled = false;
            }
        }
        out
    }

    // ---- sharing with Winter warm-up

    #[test]
    fn first_in_starts_last_out_stops_and_safety_always_stops() {
        use ManualCommand::*;
        assert!(manual_command_needed(Start, false));
        assert!(!manual_command_needed(Start, true));
        assert!(manual_command_needed(Stop { safety: false }, false));
        assert!(!manual_command_needed(Stop { safety: false }, true));
        assert!(manual_command_needed(Stop { safety: true }, true));
        assert!(manual_command_needed(Stop { safety: true }, false));
    }

    #[tokio::test]
    async fn a_run_joins_winter_heating_and_leaves_it_running() {
        let _g = winter::test_runtime().await;
        let s = sched();
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: Track::default() }];
        set_winter_holds_manual(true);
        assert!(others_hold(&entries, 0));
        // The start isn't sent: the run is heating, sharing Winter's.
        let mut t = Track::default();
        assert_eq!(steps(&mut s.clone(), &mut t, &car(), NOW, at(1, 6, 0)).len(), 2);
        assert!(!manual_command_needed(ManualCommand::Start, others_hold(&entries, 0)));
        apply(&s, &mut entries[0].track, Step::Begin { occurrence: SUN + 1, start_by: NOW + 1800 }, Sent::Nothing, None, NOW, 0);
        apply(&s, &mut entries[0].track, Step::Start, Sent::Nothing, None, NOW, 0);
        assert_eq!(entries[0].track.run.unwrap().heating_since, Some(NOW));
        publish_hold(&entries);
        assert!(battery_heat_holds_manual());
        // Its time limit: the stop isn't sent while Winter still heats.
        let step = decide(&s, false, &entries[0].track, &car(), NOW + 1800, at(1, 6, 30)).unwrap();
        assert_eq!(step, Step::Stop(StopWhy::Limit));
        assert!(!manual_command_needed(ManualCommand::Stop { safety: false }, others_hold(&entries, 0)));
        assert!(apply(&s, &mut entries[0].track, step, Sent::Nothing, None, NOW + 1800, 0));
        publish_hold(&entries);
        assert!(!battery_heat_holds_manual());
        // Winter gone: our own stop goes out.
        set_winter_holds_manual(false);
        assert!(!others_hold(&entries, 0));
        // Another schedule heating counts too.
        let mut other = Entry { schedule: Schedule { id: 2, ..sched() }, deleted: false, track: Track::default() };
        other.track.run = Some(Run { heating_since: Some(NOW), ..Run::default() });
        entries.push(other);
        assert!(others_hold(&entries, 0));
        assert!(!others_hold(&entries, 1));
    }

    // ---- when a run begins

    #[test]
    fn starts_at_the_start_time_on_a_matching_day() {
        let mut s = sched();
        let mut t = Track::default();
        // Monday 05:59: not yet.
        assert_eq!(decide(&s, false, &t, &car(), NOW, at(1, 5, 59)), None);
        // Monday 06:00: begins and starts in the same pass.
        assert_eq!(steps(&mut s, &mut t, &car(), NOW, at(1, 6, 0)), vec![
            Step::Begin { occurrence: SUN + 1, start_by: NOW + 30 * 60 },
            Step::Start,
        ]);
        assert_eq!(t.run.unwrap().heating_since, Some(NOW));
        // Sunday isn't picked.
        let mut t = Track::default();
        assert_eq!(steps(&mut s, &mut t, &car(), NOW, at(0, 6, 0)), vec![]);
        // Disabled never begins.
        s.enabled = false;
        assert_eq!(steps(&mut s, &mut t, &car(), NOW, at(1, 6, 0)), vec![]);
    }

    #[test]
    fn per_day_times_override_the_start_time() {
        let mut s = sched();
        s.times.insert("tue".into(), 5 * 60);
        s.times.insert("fri".into(), 7 * 60 + 30);
        assert_eq!(s.due_occurrence(at(2, 5, 0)), Some((SUN + 2, 0)));
        assert_eq!(s.due_occurrence(at(2, 6, 0)), None, "Tuesday ran from 05:00 for 30 min");
        assert_eq!(s.due_occurrence(at(1, 6, 0)), Some((SUN + 1, 0)));
        assert_eq!(s.due_occurrence(at(5, 6, 0)), None);
        assert_eq!(s.due_occurrence(at(5, 7, 45)), Some((SUN + 5, 15)));
        // Next start from Monday 07:00 is Tuesday 05:00.
        assert_eq!(s.next_start(at(1, 7, 0), Some(SUN + 1)), Some((1, 300)));
        // From Thursday 07:00, Friday 07:30.
        assert_eq!(s.next_start(at(4, 7, 0), None), Some((1, 450)));
        // Friday 07:00, before its own time.
        assert_eq!(s.next_start(at(5, 7, 0), None), Some((0, 450)));
        // Friday already run: next Monday 06:00.
        assert_eq!(s.next_start(at(5, 7, 0), Some(SUN + 5)), Some((3, 360)));
    }

    #[test]
    fn day_mask_and_a_window_past_midnight() {
        let mut s = sched();
        s.days_of_week = 1 << 1; // Monday only
        s.start_time = 23 * 60 + 30;
        s.max_minutes = None; // 2-hour window
        assert_eq!(s.due_occurrence(at(1, 23, 45)), Some((SUN + 1, 15)));
        // Early Tuesday belongs to Monday's occurrence.
        assert_eq!(s.due_occurrence(at(2, 1, 0)), Some((SUN + 1, 90)));
        assert_eq!(s.due_occurrence(at(2, 1, 30)), None);
        // Sunday night isn't Monday's.
        assert_eq!(s.due_occurrence(at(0, 23, 45)), None);
    }

    #[test]
    fn catches_up_inside_the_window_only() {
        let mut s = sched();
        let mut t = Track::default();
        // The Pi was busy: at 06:20 it begins with 10 minutes left to start.
        assert_eq!(steps(&mut s, &mut t, &car(), NOW, at(1, 6, 20))[0], Step::Begin { occurrence: SUN + 1, start_by: NOW + 600 });
        // At 06:30 the window has passed.
        let mut t = Track::default();
        assert_eq!(steps(&mut s, &mut t, &car(), NOW, at(1, 6, 30)), vec![]);
    }

    #[test]
    fn each_occurrence_runs_once_even_after_a_restart() {
        let mut s = sched();
        let mut t = Track::default();
        steps(&mut s, &mut t, &car(), NOW, at(1, 6, 0));
        // It ended (the car finished) at 06:10.
        let idle = Car { precon_idle_at: Some(NOW + 600), ..car() };
        assert_eq!(steps(&mut s, &mut t, &idle, NOW + 600, at(1, 6, 10)), vec![Step::End { reason: "car-finished", error: false }]);
        // Still inside the window: no second run.
        assert_eq!(steps(&mut s, &mut t, &car(), NOW + 660, at(1, 6, 11)), vec![]);
        // A restart: the saved state keeps the occurrence.
        let entries = vec![Entry { schedule: s.clone(), deleted: false, track: t.clone() }];
        let saved = to_saved(&entries, NOW + 660, 2_000_000);
        let json = serde_json::to_string(&saved).unwrap();
        let back = from_saved(serde_json::from_str(&json).unwrap(), 50, 2_000_100);
        let mut t2 = back[0].track.clone();
        assert_eq!(t2.last_occurrence, Some(SUN + 1));
        assert_eq!(steps(&mut s, &mut t2, &car(), 50, at(1, 6, 12)), vec![]);
        // The next day runs.
        assert_eq!(steps(&mut s, &mut t2, &car(), 50, at(2, 6, 0)).len(), 2);
    }

    #[test]
    fn heating_survives_a_restart_and_is_still_stopped() {
        let mut s = sched();
        let mut t = Track::default();
        steps(&mut s, &mut t, &car(), NOW, at(1, 6, 0));
        let entries = vec![Entry { schedule: s.clone(), deleted: false, track: t }];
        // Saved 10 minutes into heating, restored 5 minutes later on a new clock.
        let saved = to_saved(&entries, NOW + 600, 2_000_000);
        let back = from_saved(saved, 10_000, 2_000_300);
        let run = back[0].track.run.unwrap();
        assert_eq!(run.heating_since, Some(10_000 - 15 * 60));
        assert_eq!(run.start_by, 10_000 + 1800 - 900);
        assert_eq!(decide(&s, false, &back[0].track, &car(), 10_000 + 14 * 60, at(1, 6, 29)), None);
        assert_eq!(decide(&s, false, &back[0].track, &car(), 10_000 + 15 * 60, at(1, 6, 30)), Some(Step::Stop(StopWhy::Limit)));
    }

    #[test]
    fn one_time_runs_once_then_turns_off() {
        let mut s = Schedule { one_time: true, days_of_week: EVERY_DAY, ..sched() };
        let mut t = Track::default();
        steps(&mut s, &mut t, &car(), NOW, at(3, 6, 0));
        assert!(s.enabled, "still on while heating");
        assert_eq!(steps(&mut s, &mut t, &car(), NOW + 1800, at(3, 6, 30)), vec![Step::Stop(StopWhy::Limit)]);
        assert!(!s.enabled);
        assert_eq!(steps(&mut s, &mut t, &car(), NOW, at(4, 6, 0)), vec![]);
        assert_eq!(s.next_start(at(4, 7, 0), t.last_occurrence), Some((1, 360)), "computed, but the page shows none while off");
    }

    // ---- waiting

    #[test]
    fn an_unknown_plug_waits_until_the_window_passes() {
        let mut s = sched();
        let mut t = Track::default();
        let unknown = Car { plug: Plug::Unknown, ..car() };
        assert_eq!(steps(&mut s, &mut t, &unknown, NOW, at(1, 6, 0)), vec![Step::Begin { occurrence: SUN + 1, start_by: NOW + 1800 }]);
        assert_eq!(waiting_for(&s, &t.run.unwrap(), &unknown, NOW), Some("plug-unknown"));
        // Old "plugged in" isn't enough either.
        let last_known = Car { plug: Plug::LastKnown, ..car() };
        assert_eq!(decide(&s, false, &t, &last_known, NOW + 60, at(1, 6, 1)), None);
        // A current reading arrives at 06:20: start.
        assert_eq!(decide(&s, false, &t, &car(), NOW + 1200, at(1, 6, 20)), Some(Step::Start));
        // None by 06:30: done, said why.
        assert_eq!(decide(&s, false, &t, &unknown, NOW + 1800, at(1, 6, 30)), Some(Step::End { reason: "plug-unknown", error: false }));
        let unplugged = Car { plug: Plug::Unplugged, ..car() };
        assert_eq!(decide(&s, false, &t, &unplugged, NOW + 1800, at(1, 6, 30)), Some(Step::End { reason: "not-plugged-in", error: false }));
        // Out of Park waits too; an unknown gear doesn't.
        let driving = Car { out_of_park: true, ..car() };
        assert_eq!(decide(&s, false, &t, &driving, NOW + 60, at(1, 6, 1)), None);
    }

    #[test]
    fn start_below_needs_a_live_reading_and_skips_a_warm_battery() {
        let mut s = Schedule { start_below_dc: Some(100), ..sched() };
        let mut t = Track::default();
        let no_temp = Car { coldest_dc: None, ..car() };
        assert_eq!(steps(&mut s, &mut t, &no_temp, NOW, at(1, 6, 0)).len(), 1, "begins, then waits for a reading");
        assert_eq!(waiting_for(&s, &t.run.unwrap(), &no_temp, NOW), Some("no-temperature"));
        // Cold: start.
        assert_eq!(decide(&s, false, &t, &Car { coldest_dc: Some(94), ..car() }, NOW + 30, at(1, 6, 0)), Some(Step::Start));
        // Already at 50: done without heating.
        let warm = Car { coldest_dc: Some(100), ..car() };
        assert_eq!(decide(&s, false, &t, &warm, NOW + 30, at(1, 6, 0)), Some(Step::End { reason: "already-warm", error: false }));
        // No reading by the end: done, said why.
        assert_eq!(decide(&s, false, &t, &no_temp, NOW + 1800, at(1, 6, 30)), Some(Step::End { reason: "no-temperature", error: false }));
    }

    // ---- stopping

    fn heating_track(since: u64) -> Track {
        Track {
            last_occurrence: Some(SUN + 1),
            run: Some(Run { occurrence: Some(SUN + 1), start_by: since + 1800, heating_since: Some(since), ..Run::default() }),
            ..Track::default()
        }
    }

    #[test]
    fn unplugging_or_leaving_park_stops_at_once() {
        let s = sched();
        let t = heating_track(NOW);
        let unplugged = Car { plug: Plug::Unplugged, ..car() };
        assert_eq!(decide(&s, false, &t, &unplugged, NOW + 60, at(1, 6, 1)), Some(Step::Stop(StopWhy::Unplugged)));
        let driving = Car { out_of_park: true, ..car() };
        assert_eq!(decide(&s, false, &t, &driving, NOW + 60, at(1, 6, 1)), Some(Step::Stop(StopWhy::NotInPark)));
        // An unknown or old plug reading holds heating.
        for plug in [Plug::Unknown, Plug::LastKnown] {
            assert_eq!(decide(&s, false, &t, &Car { plug, ..car() }, NOW + 60, at(1, 6, 1)), None);
        }
        assert!(StopWhy::Unplugged.is_safety() && StopWhy::NotInPark.is_safety());
        assert!(!StopWhy::Limit.is_safety() && !StopWhy::Target.is_safety() && !StopWhy::Cancelled.is_safety());
    }

    #[test]
    fn max_minutes_or_the_safety_net_stops_heating() {
        let s = sched();
        let t = heating_track(NOW);
        assert_eq!(decide(&s, false, &t, &car(), NOW + 1799, at(1, 6, 29)), None);
        assert_eq!(decide(&s, false, &t, &car(), NOW + 1800, at(1, 6, 30)), Some(Step::Stop(StopWhy::Limit)));
        assert_eq!(StopWhy::Limit.reason(&s), "time-limit");
        // Left to the car: 2 hours at most.
        let open = Schedule { max_minutes: None, ..sched() };
        assert_eq!(decide(&open, false, &t, &car(), NOW + 7199, at(1, 7, 59)), None);
        assert_eq!(decide(&open, false, &t, &car(), NOW + 7200, at(1, 8, 0)), Some(Step::Stop(StopWhy::Limit)));
        assert_eq!(StopWhy::Limit.reason(&open), "safety-limit");
    }

    #[test]
    fn the_target_stops_on_a_live_reading() {
        let s = Schedule { target_dc: Some(156), ..sched() };
        let t = heating_track(NOW);
        assert_eq!(decide(&s, false, &t, &Car { coldest_dc: Some(150), ..car() }, NOW + 60, at(1, 6, 1)), None);
        assert_eq!(decide(&s, false, &t, &Car { coldest_dc: Some(156), ..car() }, NOW + 60, at(1, 6, 1)), Some(Step::Stop(StopWhy::Target)));
        // No live reading: only the time limit.
        assert_eq!(decide(&s, false, &t, &Car { coldest_dc: None, ..car() }, NOW + 60, at(1, 6, 1)), None);
        // Already at the target when the start time comes: no heating.
        let mut fresh = Track::default();
        let mut s2 = s.clone();
        let warm = Car { coldest_dc: Some(161), ..car() };
        assert_eq!(steps(&mut s2, &mut fresh, &warm, NOW, at(1, 6, 0))[1], Step::End { reason: "already-warm", error: false });
    }

    #[test]
    fn the_car_finishing_by_itself_ends_the_run_without_a_command() {
        let s = Schedule { max_minutes: None, ..sched() };
        let t = heating_track(NOW);
        // An Idle read before the car got going doesn't count.
        let early = Car { precon_idle_at: Some(NOW + 60), ..car() };
        assert_eq!(decide(&s, false, &t, &early, NOW + 90, at(1, 6, 1)), None);
        let idle = Car { precon_idle_at: Some(NOW + 2400), ..car() };
        assert_eq!(decide(&s, false, &t, &idle, NOW + 2410, at(1, 6, 40)), Some(Step::End { reason: "car-finished", error: false }));
        // Safety still comes first.
        let gone = Car { plug: Plug::Unplugged, ..idle };
        assert_eq!(decide(&s, false, &t, &gone, NOW + 2410, at(1, 6, 40)), Some(Step::Stop(StopWhy::Unplugged)));
    }

    #[test]
    fn the_gate_files_idle_status_is_read_with_its_age() {
        let gate = |status: &str, age: i64| format!("charging_state=Charging\nshift_state=P\nmanual_precon_status={status}\nmanual_precon_status_age_s={age}\nupdated=1000\n");
        assert_eq!(precon_idle_at(&gate("Idle", 20), 5000, 1030), Some(5000 - 50));
        assert_eq!(precon_idle_at(&gate("Heating", 20), 5000, 1030), None);
        assert_eq!(precon_idle_at(&gate("KeepHot", 20), 5000, 1030), None);
        assert_eq!(precon_idle_at(&gate("Idle", 400), 5000, 1030), None, "too old");
        assert_eq!(precon_idle_at("charging_state=Charging\nupdated=1000\n", 5000, 1030), None);
        assert_eq!(precon_idle_at("manual_precon_status=Idle\nupdated=1000\n", 5000, 1030), None, "no age");
    }

    #[test]
    fn a_push_tells_only_what_the_owner_should_check() {
        let s = sched();
        let ended = |reason: &'static str, error: bool| Last { error, reason, detail: None, at: 5 };
        let track = |last: Last| Track { last: Some(last), ..Track::default() };
        let text = |t: &Track| notice(&s, true, None, t);
        assert_eq!(text(&track(ended("refused", true))).as_deref(), Some("Battery heat 'Work' didn't run: the car refused."));
        assert_eq!(text(&track(ended("not-plugged-in", false))).as_deref(), Some("Battery heat 'Work' didn't run: the car was not plugged in."));
        assert_eq!(text(&track(ended(STOP_FAILED_REASON, true))).as_deref(), Some("Battery heat 'Work' may still be on. Check the car."));
        for quiet in ["already-warm", "stopped", "car-finished", "time-limit", "target"] {
            assert_eq!(text(&track(ended(quiet, false))), None, "{quiet}");
        }
        // Once: the same end is not told again. A run by hand is watched by its owner.
        let refused = ended("refused", true);
        assert_eq!(notice(&s, true, Some(&refused), &track(refused.clone())), None);
        assert_eq!(notice(&s, false, None, &track(refused.clone())), None);
        assert!(notice(&s, false, None, &track(ended(STOP_FAILED_REASON, true))).is_some(), "may still heat, however it began");
        // It did heat: leaving Park ended it.
        assert_eq!(text(&Track { last_heated: true, ..track(ended("not-in-park", false)) }), None);
        assert_eq!(notice(&Schedule { name: String::new(), ..s.clone() }, true, None, &track(refused)).as_deref(), Some("Battery heat didn't run: the car refused."));
    }

    #[test]
    fn disabling_editing_or_deleting_stops_heating() {
        let s = sched();
        let mut t = heating_track(NOW);
        assert_eq!(decide(&s, true, &t, &car(), NOW + 60, at(1, 6, 1)), Some(Step::Stop(StopWhy::Cancelled)));
        t.run.as_mut().unwrap().cancel = true;
        assert_eq!(decide(&s, false, &t, &car(), NOW + 60, at(1, 6, 1)), Some(Step::Stop(StopWhy::Cancelled)));
        // A waiting run just ends.
        let mut waiting = Track { run: Some(Run { start_by: NOW + 1800, cancel: true, ..Run::default() }), ..Track::default() };
        assert_eq!(decide(&s, false, &waiting, &car(), NOW, at(1, 6, 1)), Some(Step::End { reason: "stopped", error: false }));
        waiting.run.as_mut().unwrap().cancel = false;
        assert_eq!(decide(&s, false, &waiting, &car(), NOW, at(1, 6, 1)), Some(Step::Start));

        // Through the API helpers: an edit that changes how it runs cancels.
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: heating_track(NOW) }];
        upsert(&mut entries, Schedule { name: "New name".into(), ..s.clone() }, false, 5, at(1, 6, 40)).unwrap();
        assert!(!entries[0].track.run.unwrap().cancel, "a rename doesn't stop it");
        upsert(&mut entries, Schedule { max_minutes: Some(45), ..s.clone() }, false, 5, at(1, 6, 40)).unwrap();
        assert!(entries[0].track.run.unwrap().cancel);
        // Turning it off does too.
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: heating_track(NOW) }];
        upsert(&mut entries, Schedule { enabled: false, ..s.clone() }, false, 5, at(1, 6, 40)).unwrap();
        assert!(entries[0].track.run.unwrap().cancel);
        // Deleting a heating schedule keeps it hidden until stopped.
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: heating_track(NOW) }];
        remove(&mut entries, 1).unwrap();
        assert!(entries[0].deleted && entries[0].track.run.unwrap().cancel);
        entries[0].track.run = None;
        after_end(&mut entries, 0, true, at(1, 6, 1));
        assert!(entries.is_empty());
        // Deleting an idle one removes it at once.
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: Track::default() }];
        remove(&mut entries, 1).unwrap();
        assert!(entries.is_empty());
        assert_eq!(remove(&mut entries, 1).unwrap_err().0, StatusCode::NOT_FOUND);
    }

    /// E.2 v1.3 (Q105, Q110): an ASLEEP reading ends every run with heating
    /// on record ("the car finished", nothing sent); a run still waiting to
    /// start is left alone.
    #[test]
    fn an_asleep_reading_ends_heating_runs_only() {
        let s = sched();
        let waiting = Track { run: Some(Run { start_by: NOW + 1800, ..Run::default() }), ..Track::default() };
        let mut entries = vec![
            Entry { schedule: s.clone(), deleted: false, track: heating_track(NOW) },
            Entry { schedule: Schedule { id: 2, ..s.clone() }, deleted: false, track: waiting.clone() },
            Entry { schedule: Schedule { id: 3, ..s.clone() }, deleted: true, track: heating_track(NOW) },
        ];
        assert!(end_heating_runs(&mut entries, NOW + 60, 5, at(1, 6, 1)));
        assert_eq!(entries.len(), 2, "a deleted schedule goes once its run ended");
        assert!(entries[0].track.run.is_none());
        assert_eq!(entries[0].track.last.as_ref().map(|l| (l.reason, l.error)), Some(("car-finished", false)));
        assert_eq!(entries[1].track, waiting);
        assert!(!end_heating_runs(&mut entries, NOW + 120, 5, at(1, 6, 2)), "nothing heats any more");
    }

    /// Q105, Q110: a run's own stop that finds the car asleep ends every
    /// battery-heat run on record, not only the stopping one; runs still
    /// waiting to start are left alone. An ordinary stop ends only its own.
    #[test]
    fn a_stop_that_finds_the_car_asleep_ends_every_heating_run() {
        let s = sched();
        let waiting = Track { run: Some(Run { start_by: NOW + 1800, ..Run::default() }), ..Track::default() };
        let make = || {
            vec![
                Entry { schedule: s.clone(), deleted: false, track: heating_track(NOW) },
                Entry { schedule: Schedule { id: 2, ..s.clone() }, deleted: false, track: heating_track(NOW) },
                Entry { schedule: Schedule { id: 3, ..s.clone() }, deleted: false, track: waiting.clone() },
            ]
        };
        let stop = Step::Stop(StopWhy::Limit);
        let mut entries = make();
        record_step(&mut entries, &s, stop, Sent::Command(Outcome::Ok), None, true, NOW + 60, 5, at(1, 6, 1));
        assert!(entries[0].track.run.is_none());
        assert!(entries[1].track.run.is_none(), "the other heating run ended too");
        assert_eq!(entries[1].track.last.as_ref().map(|l| l.reason), Some("car-finished"));
        assert_eq!(entries[2].track, waiting);
        let mut entries = make();
        record_step(&mut entries, &s, stop, Sent::Command(Outcome::Ok), None, false, NOW + 60, 5, at(1, 6, 1));
        assert!(entries[0].track.run.is_none());
        assert!(entries[1].track.run.is_some_and(|r| r.heating_since.is_some()), "an awake stop ends only its own run");
    }

    #[test]
    fn an_edit_with_nothing_running_may_run_again_today() {
        let s = sched();
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: Track { last_occurrence: Some(SUN + 1), ..Track::default() } }];
        upsert(&mut entries, Schedule { start_time: 7 * 60, ..s.clone() }, false, 5, at(1, 6, 40)).unwrap();
        assert_eq!(entries[0].track.last_occurrence, None);
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: Track { last_occurrence: Some(SUN + 1), ..Track::default() } }];
        upsert(&mut entries, Schedule { name: "x".into(), ..s }, false, 5, at(1, 6, 40)).unwrap();
        assert_eq!(entries[0].track.last_occurrence, Some(SUN + 1));
    }

    #[test]
    fn an_edit_after_a_stop_does_not_start_the_same_occurrence_again() {
        let s = Schedule { max_minutes: None, ..sched() }; // 2-hour window
        // Monday's 06:00 run was stopped by the owner at 06:10.
        let used = Track { last_occurrence: Some(SUN + 1), ..Track::default() };
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: used.clone() }];
        // 06:20: the target changes, and the toggle goes off and on again.
        upsert(&mut entries, Schedule { target_dc: Some(156), ..s.clone() }, false, 5, at(1, 6, 20)).unwrap();
        upsert(&mut entries, Schedule { enabled: false, target_dc: Some(156), ..s.clone() }, false, 5, at(1, 6, 20)).unwrap();
        upsert(&mut entries, Schedule { target_dc: Some(156), ..s.clone() }, false, 5, at(1, 6, 20)).unwrap();
        assert_eq!(entries[0].track.last_occurrence, Some(SUN + 1));
        assert_eq!(decide(&entries[0].schedule, false, &entries[0].track, &car(), NOW, at(1, 6, 21)), None, "no second start today");
        // Moved to later today: that start is a new one and runs.
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: used }];
        upsert(&mut entries, Schedule { start_time: 9 * 60, ..s.clone() }, false, 5, at(1, 6, 20)).unwrap();
        assert_eq!(entries[0].track.last_occurrence, None);
        let begin = decide(&entries[0].schedule, false, &entries[0].track, &car(), NOW, at(1, 9, 0));
        assert!(matches!(begin, Some(Step::Begin { occurrence, .. }) if occurrence == SUN + 1));
    }

    #[test]
    fn deleting_while_a_start_is_on_its_way_still_stops_it() {
        let s = sched();
        // Waiting: the tick has decided Start and is sending it now.
        let waiting = Track { last_occurrence: Some(SUN + 1), run: Some(Run { occurrence: Some(SUN + 1), start_by: NOW + 1800, ..Run::default() }), ..Track::default() };
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: waiting }];
        remove(&mut entries, 1).unwrap();
        assert_eq!(entries.len(), 1, "kept until its run is over");
        assert!(entries[0].deleted && entries[0].track.run.unwrap().cancel);
        assert_eq!(remove(&mut entries, 1).unwrap_err().0, StatusCode::NOT_FOUND, "hidden from the API");
        // The start lands: the run is heating, so the next pass stops it.
        assert!(!apply(&s, &mut entries[0].track, Step::Start, Sent::Command(Outcome::Ok), None, NOW, 0));
        assert_eq!(decide(&s, true, &entries[0].track, &car(), NOW + 30, at(1, 6, 1)), Some(Step::Stop(StopWhy::Cancelled)));
        assert!(apply(&s, &mut entries[0].track, Step::Stop(StopWhy::Cancelled), Sent::Command(Outcome::Ok), None, NOW + 30, 0));
        after_end(&mut entries, 0, true, at(1, 6, 1));
        assert!(entries.is_empty());
        // Had the start failed instead, the run just ends.
        let mut t = Track { run: Some(Run { start_by: NOW + 1800, cancel: true, ..Run::default() }), ..Track::default() };
        apply(&s, &mut t, Step::Start, Sent::Command(Outcome::Failed), Some("timed out".into()), NOW, 0);
        assert_eq!(decide(&s, true, &t, &car(), NOW + 30, at(1, 6, 1)), Some(Step::End { reason: "stopped", error: false }));
    }

    #[test]
    fn a_run_now_that_ends_inside_a_window_uses_that_occurrence_up() {
        let s = sched();
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: Track::default() }];
        // Run now at 05:50; it ends at 06:20, inside the 06:00 window.
        begin_now(&mut entries, 1, NOW).unwrap();
        apply(&s, &mut entries[0].track, Step::Start, Sent::Command(Outcome::Ok), None, NOW, 0);
        assert!(apply(&s, &mut entries[0].track, Step::Stop(StopWhy::Limit), Sent::Command(Outcome::Ok), None, NOW + 1800, 0));
        after_end(&mut entries, 0, false, at(1, 6, 20));
        assert_eq!(entries[0].track.last_occurrence, Some(SUN + 1));
        assert_eq!(decide(&s, false, &entries[0].track, &car(), NOW + 1800, at(1, 6, 20)), None, "no second heat right after");
        // Ending outside any window changes nothing.
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: Track::default() }];
        after_end(&mut entries, 0, false, at(1, 12, 0));
        assert_eq!(entries[0].track.last_occurrence, None);
        // A one-time schedule whose occurrence a Run now used is done.
        let mut entries = vec![Entry { schedule: Schedule { one_time: true, ..s }, deleted: false, track: Track::default() }];
        after_end(&mut entries, 0, false, at(1, 6, 20));
        assert!(!entries[0].schedule.enabled);
    }

    /// P4.4: an old file's °F temperatures become deci-°C, names are cleaned
    /// (not trimmed), `times` is renormalised, and the migration is idempotent.
    #[test]
    fn bh_target_f_start_below_f_migrate_and_names_are_cleaned() {
        let old: Schedule = serde_json::from_str(
            r#"{"id":7,"name":"Work\u0007\u2028","daysOfWeek":2,"startTime":360,"times":{"mon":360,"tue":400},"targetF":50.0,"startBelowF":41.5}"#,
        )
        .unwrap();
        let mut s = old.clone();
        assert!(s.migrate());
        assert_eq!(s.target_dc, Some(100));
        assert_eq!(s.start_below_dc, Some(53), "41.5 °F = 5.28 °C");
        assert_eq!(s.name, "Work");
        assert!(s.times.is_empty(), "only days in `days`, never equal to the start time");
        let again = s.clone();
        assert!(!s.migrate(), "idempotent");
        assert_eq!(s, again);
        // A dc value present wins over an old °F one.
        let mut both: Schedule = serde_json::from_str(r#"{"id":8,"daysOfWeek":2,"startTime":360,"targetDc":120,"targetF":50.0}"#).unwrap();
        both.migrate();
        assert_eq!(both.target_dc, Some(120));
        // A whitespace-only name becomes unnamed; an inner space stays.
        let mut n = Schedule { name: "  ".into(), ..sched() };
        n.migrate();
        assert_eq!(n.name, "");
        let mut n = Schedule { name: " Early run ".into(), ..sched() };
        n.migrate();
        assert_eq!(n.name, " Early run ", "S.3: names are kept as received, never trimmed");
    }

    /// The executor holds the BLE when it asks for the turn, while a runner
    /// holds the turn and waits for the BLE (a safety stop): the executor
    /// gives up quickly instead of holding that stop up.
    #[tokio::test]
    async fn the_executor_waits_only_briefly_for_the_manual_turn() {
        let held = manual_turn().await;
        assert!(try_manual_turn(Duration::from_millis(20)).await.is_none());
        drop(held);
    }

    /// The file keeps the pre-piece-4 shape (an older build's `Schedule`
    /// refuses unknown fields), and the next load gets back exactly the same
    /// deci-°C.
    #[test]
    fn the_saved_file_stays_readable_by_an_older_build_and_round_trips_dc() {
        /// The schedule as a build before piece 4 parsed it.
        #[allow(dead_code)]
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Old {
            #[serde(default)]
            id: u64,
            #[serde(default)]
            name: String,
            #[serde(default)]
            enabled: bool,
            days_of_week: u8,
            #[serde(default)]
            one_time: bool,
            start_time: u16,
            #[serde(default)]
            times: BTreeMap<String, u16>,
            #[serde(default)]
            max_minutes: Option<u16>,
            #[serde(default)]
            target_f: Option<f64>,
            #[serde(default)]
            start_below_f: Option<f64>,
        }
        for (t, b) in [(100, Some(53)), (44, None), (378, Some(0)), (1, Some(-1))] {
            let mut s = Schedule { target_dc: Some(t), start_below_dc: b, ..sched() };
            s.resolve_temps(None).unwrap();
            let file = serde_json::to_string(&s.stored()).unwrap();
            assert!(!file.contains("Dc"), "{file}");
            let old: Old = serde_json::from_str(&file).unwrap();
            assert!(old.target_f.is_some());
            let mut back: Schedule = serde_json::from_str(&file).unwrap();
            back.migrate();
            assert_eq!((back.target_dc, back.start_below_dc), (Some(t), b));
            assert_eq!(back.stored(), s.stored(), "nothing to rewrite at the next load");
        }
        for dc in -400..=400 {
            let f = sentryusb_carlink::sched::f_float_from_dc(dc);
            assert_eq!(sentryusb_carlink::sched::dc_from_f_float(f), Some(dc));
        }
    }

    /// S.2 v1.3 (Q108): `pi_invalid` counts the broken schedules and the
    /// valid ones after the first 20 by id; deleted-while-heating ones are
    /// not counted.
    #[test]
    fn hidden_schedules_are_the_broken_ones_and_those_after_the_first_20() {
        let entry = |id: u64, broken: bool, deleted: bool| {
            let mut schedule = Schedule { id, ..sched() };
            if broken {
                schedule.target_dc = Some(50);
                schedule.start_below_dc = Some(100);
            }
            Entry { schedule, deleted, track: Track::default() }
        };
        let mut entries: Vec<Entry> = (0..3).map(|i| entry(100 + i, false, false)).collect();
        entries.push(entry(50, true, false));
        entries.push(entry(60, false, true));
        let (items, hidden) = wire_split(&entries);
        assert_eq!((items.len(), hidden), (3, 1));
        let mut many: Vec<Entry> = (0..22).rev().map(|i| entry(1_000 + i, false, false)).collect();
        many.push(entry(5, true, false));
        let (items, hidden) = wire_split(&many);
        assert_eq!((items.len(), hidden), (20, 3));
        assert_eq!(items[0].0, ItemId::BatteryHeat(1_000), "the first 20 by id are shown");
        assert_eq!(items[19].0, ItemId::BatteryHeat(1_019));
        // The Pi page flags every hidden one, with its reason.
        let left = left_out(&many);
        assert_eq!(left[&5], LeftOut { needs_fixing: true, over_limit: false });
        assert_eq!(left[&1_019], LeftOut::default());
        assert_eq!(left[&1_020], LeftOut { needs_fixing: false, over_limit: true });
        assert_eq!(left[&1_021], LeftOut { needs_fixing: false, over_limit: true });
        assert_eq!(left.values().filter(|l| l.needs_fixing || l.over_limit).count(), 3, "as many as pi_invalid");
    }

    /// Q108: a hand-broken schedule stays in the file but is never run nor
    /// published.
    #[test]
    fn a_hand_broken_bh_item_is_kept_not_run_not_published() {
        let broken = Schedule { target_dc: Some(50), start_below_dc: Some(100), ..sched() };
        assert!(!broken.s3_ok());
        assert!(wire_body(&broken).is_none());
        let t = Track::default();
        assert_eq!(decide(&broken, false, &t, &car(), NOW, at(1, 6, 1)), None);
        let ok = sched();
        assert!(ok.s3_ok());
        match wire_body(&ok) {
            Some(ItemBody::BatteryHeat { name, days, start, max_minutes, .. }) => {
                assert_eq!((name.as_deref(), days, start, max_minutes), (Some("Work"), 62, 360, Some(30)));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_off_that_never_gets_through_ends_in_an_error_after_two_and_a_half_hours() {
        let unplugged = Car { plug: Plug::Unplugged, ..car() };
        let t = at(1, 7, 0);
        // The same bound whatever the schedule's limit, confirmed or not.
        for max_minutes in [Some(5), Some(30), None] {
            let s = Schedule { max_minutes, ..sched() };
            let limit = u64::from(s.limit_minutes()) * 60;
            for (car, confirmed) in [(car(), true), (unplugged, true), (car(), false), (unplugged, false)] {
                let mut track = heating_track(NOW);
                if !confirmed {
                    let run = track.run.as_mut().unwrap();
                    run.maybe_since = run.heating_since.take();
                }
                let mut now = NOW + limit;
                while now < NOW + GIVE_UP_SECS {
                    let step = decide(&s, false, &track, &car, now, t);
                    assert!(matches!(step, Some(Step::Stop(_))), "{max_minutes:?} {confirmed} {now}: {step:?}");
                    assert!(!apply(&s, &mut track, step.unwrap(), Sent::Command(Outcome::Failed), Some("out of range".into()), now, 0));
                    now += RETRY_SECS;
                }
                assert_eq!(decide(&s, false, &track, &car, now, t), Some(STOP_FAILED));
                assert!(apply(&s, &mut track, STOP_FAILED, Sent::Nothing, None, now, 7));
                assert_eq!(track.last, Some(Last { error: true, reason: "stop-failed", detail: Some("out of range".into()), at: 7 }));
                // A Stop pressed right then still gets its off.
                let mut late = heating_track(NOW);
                late.run.as_mut().unwrap().off_failed = true;
                late.end();
                assert_eq!(decide(&s, false, &late, &self::car(), now, t), Some(Step::Stop(StopWhy::Cancelled)));
            }
        }
    }

    /// Review of bcaef67a: a limit made shorter than the heating already took
    /// ends it with an off.
    #[test]
    fn shortening_the_limit_while_heating_still_sends_the_off() {
        for confirmed in [true, false] {
            let long = Schedule { max_minutes: None, ..sched() };
            let mut track = heating_track(NOW);
            if !confirmed {
                let run = track.run.as_mut().unwrap();
                run.maybe_since = run.heating_since.take();
            }
            let mut entries = vec![Entry { schedule: long.clone(), deleted: false, track }];
            upsert(&mut entries, Schedule { max_minutes: Some(5), ..long }, false, 0, at(1, 6, 40)).unwrap();
            let e = &entries[0];
            let step = decide(&e.schedule, false, &e.track, &car(), NOW + 40 * 60, at(1, 6, 40));
            let want = if confirmed { StopWhy::Cancelled } else { StopWhy::Unanswered(Some(("stopped", false))) };
            assert_eq!(step, Some(Step::Stop(want)));
        }
    }

    /// The clock jumped forward, then a restart: what looks hours old has its
    /// off tried every minute for 30 min before it ends, as an error. Restarts
    /// begin those 30 min again, but not for ever.
    #[test]
    fn heating_that_looks_hours_old_after_a_restart_is_tried_for_half_an_hour() {
        let s = sched();
        let t = at(1, 11, 0);
        let jumped = |track: Track| {
            let saved = to_saved(&[Entry { schedule: sched(), deleted: false, track }], NOW + 600, 2_000_000);
            from_saved(saved, 1_000_000_000, 2_000_000 + 5 * 3600).remove(0).track
        };
        let now = 1_000_000_000;
        let restart = |track: Track, now: u64| {
            let saved = to_saved(&[Entry { schedule: sched(), deleted: false, track }], now, 3_000_000);
            from_saved(serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap(), now, 3_000_000).remove(0).track
        };
        // The offs (none gets through) until it is over, a restart every so often.
        let offs = |mut track: Track, every: u64| {
            let (mut at, mut offs) = (now, 0);
            loop {
                let step = decide(&s, false, &track, &car(), at, t).unwrap();
                if !matches!(step, Step::Stop(_)) {
                    apply(&s, &mut track, step, Sent::Nothing, None, at, 7);
                    assert!(track.run.is_none() && track.left.is_none());
                    let last = track.last.unwrap();
                    assert_eq!((last.error, last.reason, last.at), (true, "stop-failed", 7), "the owner is told");
                    return (offs, at - now);
                }
                assert!(track.count_off(step));
                apply(&s, &mut track, step, Sent::Command(Outcome::Failed), Some("out of range".into()), at, 0);
                offs += 1;
                assert!(offs < 1000, "for ever");
                assert_eq!(decide(&s, false, &track, &car(), at + RETRY_SECS - 1, t).filter(|s| matches!(s, Step::Stop(_))), None);
                at += RETRY_SECS;
                if (at - now).is_multiple_of(every) {
                    track = restart(track, at);
                }
            }
        };
        for (confirmed, cancel) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut track = heating_track(NOW);
            track.run.as_mut().unwrap().cancel = cancel;
            if !confirmed {
                let run = track.run.as_mut().unwrap();
                run.maybe_since = run.heating_since.take();
            }
            let track = jumped(track);
            let step = decide(&s, false, &track, &car(), now, t).unwrap();
            assert!(matches!(step, Step::Stop(_)), "{confirmed}: {step:?}");
            let mut done = track.clone();
            assert!(apply(&s, &mut done, step, Sent::Command(Outcome::Ok), None, now, 0));
            assert!(!done.last.unwrap().error);
            assert_eq!(offs(track.clone(), u64::MAX), (30, 30 * 60), "{confirmed} {cancel}");
            assert_eq!(offs(track.clone(), 10 * 60).0, winter::LOADED_OFFS_MAX, "{confirmed} {cancel}");
            // A Stop of the owner then counts from the start.
            let mut worn = track;
            worn.run.as_mut().unwrap().loaded.as_mut().unwrap().offs = winter::LOADED_OFFS_MAX;
            assert_eq!(decide(&s, false, &worn, &car(), now, t), Some(STOP_FAILED));
            worn.end();
            assert!(matches!(decide(&s, false, &worn, &car(), now, t), Some(Step::Stop(_))));
            // Refused: what a start with no answer leaves keeps those 30 min.
            if !confirmed {
                let mut refused = worn;
                let step = decide(&s, false, &refused, &car(), now, t).unwrap();
                assert!(apply(&s, &mut refused, step, Sent::Command(Outcome::Refused), None, now, 0));
                assert_eq!(decide(&s, true, &refused, &car(), now + 1, t), None);
                assert_eq!(decide(&s, true, &refused, &car(), now + REFUSED_RETRY_SECS, t), Some(Step::Stop(StopWhy::Earlier)));
                assert_eq!(decide(&s, true, &refused, &car(), now + 30 * 60, t), Some(Step::Forget));
            }
        }
        // What an earlier run left.
        let off = Step::Stop(StopWhy::Earlier);
        let mut track = jumped(Track { left: Some(Left { until: NOW + 900, loaded: None, owed: false, off_after: 0 }), ..Track::default() });
        assert_eq!(decide(&s, true, &track, &car(), now, t), Some(off));
        assert_eq!(offs(track.clone(), u64::MAX), (30, 30 * 60));
        assert_eq!(offs(track.clone(), 10 * 60).0, winter::LOADED_OFFS_MAX);
        apply(&s, &mut track, off, Sent::Command(Outcome::Refused), None, now, 0);
        assert_eq!(decide(&s, true, &track, &car(), now + 1, t), None);
        assert_eq!(decide(&s, true, &track, &car(), now + 30 * 60, t), Some(Step::Forget));
        // Another run of the schedule is on: it ends first, so it does not
        // hide the error.
        track.run = Some(run_now(&s, now + 30 * 60));
        let unplugged = Car { plug: Plug::Unplugged, ..car() };
        assert_eq!(decide(&s, false, &track, &unplugged, now + 30 * 60, t), None);
    }

    /// The mark test.59 and test.60 saved counted the schedule's limit: it gets
    /// the full time too.
    #[test]
    fn a_saved_mark_of_an_older_version_gets_the_full_time() {
        let left = Some(Left { until: NOW + 3000, loaded: None, owed: false, off_after: 0 });
        let entry = Entry { schedule: sched(), deleted: false, track: Track { left, ..Track::default() } };
        let mut v = serde_json::to_value(to_saved(&[entry], NOW, 2_000_000)).unwrap();
        let until = |v: &serde_json::Value| from_saved(serde_json::from_value(v.clone()).unwrap(), NOW, 2_000_000)[0].track.left.unwrap().until;
        assert_eq!(until(&v), NOW + 3000);
        assert!(v["entries"][0].as_object_mut().unwrap().remove("maybeFull").is_some());
        assert_eq!(until(&v), NOW + 3000 + 90 * 60, "30 min limit: 90 min more");
    }

    #[test]
    fn one_time_runs_on_any_day_and_keeps_its_days() {
        let s = Schedule { one_time: true, ..sched() }; // weekdays picked before
        assert_eq!(s.due_occurrence(at(0, 6, 0)), Some((SUN, 0)), "Sunday too");
        assert_eq!(s.days_of_week, 62);
    }

    #[tokio::test]
    async fn the_manual_turn_is_one_at_a_time() {
        let first = manual_turn().await;
        let second = tokio::time::timeout(Duration::from_millis(50), manual_turn()).await;
        assert!(second.is_err(), "the other side waits while one holds the turn");
        drop(first);
        assert!(tokio::time::timeout(Duration::from_millis(50), manual_turn()).await.is_ok());
    }

    // ---- command outcomes

    #[test]
    fn a_refused_start_shows_the_reason_and_backs_off_ten_minutes() {
        let s = sched();
        let mut t = Track { run: Some(Run { occurrence: Some(SUN + 1), start_by: NOW + 3600, ..Run::default() }), ..Track::default() };
        let why = Some("The car refused to start battery heating: not allowed".to_string());
        apply(&s, &mut t, Step::Start, Sent::Command(Outcome::Refused), why.clone(), NOW, 0);
        assert_eq!(t.error, why);
        assert_eq!(t.run.unwrap().heating_since, None);
        assert_eq!(decide(&s, false, &t, &car(), NOW + 599, at(1, 6, 9)), None);
        assert_eq!(waiting_for(&s, &t.run.unwrap(), &car(), NOW + 599), Some("refused"));
        assert_eq!(decide(&s, false, &t, &car(), NOW + 600, at(1, 6, 10)), Some(Step::Start));
        // Still refused when the window ends: an error, with the car's words.
        let end = decide(&s, false, &t, &car(), NOW + 3600, at(1, 7, 0)).unwrap();
        assert_eq!(end, Step::End { reason: "refused", error: true });
        let mut ended = t.clone();
        assert!(apply(&s, &mut ended, end, Sent::Nothing, None, NOW + 3600, 9));
        assert_eq!(ended.last, Some(Last { error: true, reason: "refused", detail: why.clone(), at: 9 }));
        // A failed start retries after a minute.
        let mut t = Track { run: Some(Run { start_by: NOW + 3600, ..Run::default() }), ..Track::default() };
        apply(&s, &mut t, Step::Start, Sent::Command(Outcome::Failed), Some("timed out".into()), NOW, 0);
        assert_eq!(decide(&s, false, &t, &car(), NOW + 59, at(1, 6, 1)), None);
        assert_eq!(decide(&s, false, &t, &car(), NOW + 60, at(1, 6, 1)), Some(Step::Start));
        apply(&s, &mut t, Step::Start, Sent::Command(Outcome::Ok), None, NOW + 60, 0);
        assert_eq!(t.error, None);
        assert_eq!(t.run.unwrap().heating_since, Some(NOW + 60));
    }

    #[test]
    fn a_failed_stop_is_retried_every_minute_and_a_refused_one_is_done() {
        let s = sched();
        let mut t = heating_track(NOW);
        let unplugged = Car { plug: Plug::Unplugged, ..car() };
        let step = decide(&s, false, &t, &unplugged, NOW + 60, at(1, 6, 1)).unwrap();
        assert!(!apply(&s, &mut t, step, Sent::Command(Outcome::Failed), Some("no answer".into()), NOW + 60, 0));
        assert_eq!(decide(&s, false, &t, &unplugged, NOW + 119, at(1, 6, 2)), None);
        assert_eq!(decide(&s, false, &t, &unplugged, NOW + 120, at(1, 6, 2)), Some(Step::Stop(StopWhy::Unplugged)));
        assert!(apply(&s, &mut t, step, Sent::Command(Outcome::Refused), Some("already stopped".into()), NOW + 120, 7));
        assert_eq!(t.error, None);
        assert_eq!(t.run, None);
        assert_eq!(t.last, Some(Last { error: false, reason: "unplugged", detail: None, at: 7 }));
    }

    // ---- validation and API shapes

    fn parse(v: serde_json::Value) -> Result<Schedule, String> {
        let mut s: Schedule = serde_json::from_value(v).map_err(|e| e.to_string())?;
        s.resolve_temps(None)?;
        s.normalize();
        s.validate(true)?;
        Ok(s)
    }

    #[test]
    fn validation() {
        let base = json!({"daysOfWeek": 62, "startTime": 360});
        let with = |extra: serde_json::Value| {
            let mut v = base.clone();
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            parse(v)
        };
        let s = with(json!({})).unwrap();
        assert!(s.enabled && !s.one_time && s.max_minutes.is_none() && s.target_dc.is_none());
        assert!(with(json!({"maxMinutes": 5})).is_ok() && with(json!({"maxMinutes": 120})).is_ok());
        assert!(with(json!({"maxMinutes": 4})).is_err() && with(json!({"maxMinutes": 121})).is_err());
        assert!(with(json!({"maxMinutes": null})).is_ok());
        assert!(with(json!({"targetF": 32})).is_ok() && with(json!({"targetF": 100})).is_ok());
        assert!(with(json!({"targetF": 31})).is_err() && with(json!({"targetF": 101})).is_err());
        assert!(with(json!({"startBelowF": 50, "targetF": 45})).is_err());
        assert!(with(json!({"startBelowF": 50, "targetF": 60})).is_ok());
        assert!(with(json!({"daysOfWeek": 0})).is_err() && with(json!({"daysOfWeek": 128})).is_err());
        assert!(with(json!({"startTime": 1440})).is_err() && with(json!({"startTime": -1})).is_err());
        assert!(with(json!({"startTime": 360.5})).is_err());
        assert!(with(json!({"times": {"mon": 300}})).is_ok());
        assert!(with(json!({"times": {"monday": 300}})).is_err());
        assert!(with(json!({"times": {"mon": 1440}})).is_err());
        assert!(with(json!({"name": "x".repeat(41)})).is_err());
        assert!(with(json!({"name": "a\nb"})).is_err());
        assert!(with(json!({"surprise": 1})).is_err());
        // Start-below needs Sentry Mate.
        let mut s: Schedule = serde_json::from_value(json!({"daysOfWeek": 62, "startTime": 360, "startBelowF": 50})).unwrap();
        s.resolve_temps(None).unwrap();
        s.normalize();
        let e = s.validate(false).unwrap_err();
        assert!(e.contains("Sentry Mate"), "{e}");
        assert!(s.validate(true).is_ok());
        // A target alone works without it (the time limit still ends it).
        let mut t: Schedule = serde_json::from_value(json!({"daysOfWeek": 62, "startTime": 360, "targetF": 60})).unwrap();
        t.resolve_temps(None).unwrap();
        assert!(t.validate(false).is_ok());
    }

    #[test]
    fn per_day_times_are_tidied() {
        // Saturday isn't picked; Tuesday equals the main time.
        let s = parse(json!({"daysOfWeek": 62, "startTime": 360, "name": "  Work ", "times": {"mon": 300, "tue": 360, "sat": 600}})).unwrap();
        assert_eq!(s.name, "Work");
        assert_eq!(s.times, BTreeMap::from([("mon".to_string(), 300)]));
    }

    #[test]
    fn new_schedules_get_ids_and_a_limit() {
        let mut entries = vec![];
        let s = parse(json!({"daysOfWeek": 62, "startTime": 360})).unwrap();
        let a = upsert(&mut entries, s.clone(), false, 1000, at(1, 6, 40)).unwrap();
        let b = upsert(&mut entries, s.clone(), false, 1000, at(1, 6, 40)).unwrap();
        assert_eq!((a, b), (1000, 1001));
        assert_eq!(upsert(&mut entries, Schedule { id: 99, ..s.clone() }, false, 1000, at(1, 6, 40)).unwrap_err().0, StatusCode::NOT_FOUND);
        for _ in 2..MAX_SCHEDULES {
            upsert(&mut entries, s.clone(), false, 1000, at(1, 6, 40)).unwrap();
        }
        assert_eq!(upsert(&mut entries, s.clone(), false, 1000, at(1, 6, 40)).unwrap_err().0, StatusCode::CONFLICT);
        // Invalid input is a 400.
        assert_eq!(upsert(&mut entries, Schedule { id: 1000, days_of_week: 0, ..s }, false, 1000, at(1, 6, 40)).unwrap_err().0, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn run_now_and_stop() {
        let s = sched();
        let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track: Track::default() }];
        begin_now(&mut entries, 1, NOW).unwrap();
        let run = entries[0].track.run.unwrap();
        assert_eq!((run.occurrence, run.start_by), (None, NOW + 1800));
        assert_eq!(begin_now(&mut entries, 1, NOW).unwrap_err().0, StatusCode::CONFLICT);
        // Same rules: it starts when plugged in, even on a day it isn't set for.
        assert_eq!(decide(&s, false, &entries[0].track, &car(), NOW, at(0, 12, 0)), Some(Step::Start));
        // And a run-now never uses up a scheduled occurrence.
        let mut t = entries[0].track.clone();
        apply(&s, &mut t, Step::Start, Sent::Command(Outcome::Ok), None, NOW, 0);
        assert_eq!(t.last_occurrence, None);
        end_now(&mut entries, 1).unwrap();
        assert!(entries[0].track.run.unwrap().cancel);
        entries[0].track.run = None;
        assert_eq!(end_now(&mut entries, 1).unwrap_err().0, StatusCode::CONFLICT);
        // A one-time schedule's run-now doesn't turn it off.
        let mut entries = vec![Entry { schedule: Schedule { one_time: true, ..s }, deleted: false, track: Track::default() }];
        after_end(&mut entries, 0, false, at(0, 12, 0));
        assert!(entries[0].schedule.enabled);
        after_end(&mut entries, 0, true, at(0, 12, 0));
        assert!(!entries[0].schedule.enabled);
    }

    #[test]
    fn status_shapes() {
        let s = sched();
        let local = at(1, 7, 0);
        let idle = Entry { schedule: s.clone(), deleted: false, track: Track::default() };
        let b = status_body(&idle, NOW, 10_000, local, Some(&car()));
        assert_eq!(b["state"], "idle");
        assert!(b["nextRun"].is_i64());
        let heating = Entry { schedule: s.clone(), deleted: false, track: heating_track(NOW - 60) };
        let b = status_body(&heating, NOW, 10_000, local, Some(&car()));
        assert_eq!((b["state"].as_str(), b["since"].as_i64(), b["until"].as_i64()), (Some("heating"), Some(9_940), Some(9_940 + 1800)));
        let waiting = Entry {
            schedule: s.clone(),
            deleted: false,
            track: Track { run: Some(Run { start_by: NOW + 600, ..Run::default() }), ..Track::default() },
        };
        let b = status_body(&waiting, NOW, 10_000, local, Some(&Car { plug: Plug::Unknown, ..car() }));
        assert_eq!((b["state"].as_str(), b["reason"].as_str(), b["until"].as_i64()), (Some("waiting"), Some("plug-unknown"), Some(10_600)));
        let done = Entry {
            schedule: Schedule { enabled: false, ..s },
            deleted: false,
            track: Track { last: Some(Last { error: false, reason: "car-finished", detail: None, at: 5 }), ..Track::default() },
        };
        let b = status_body(&done, NOW, 10_000, local, None);
        assert_eq!((b["state"].as_str(), b["reason"].as_str(), b["nextRun"].is_null()), (Some("done"), Some("car-finished"), true));
    }

    #[test]
    fn schedules_round_trip_as_json() {
        let s = Schedule { times: BTreeMap::from([("fri".into(), 450)]), target_dc: Some(156), target_f: Some(60.0), ..sched() };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v, json!({
            "id": 1, "name": "Work", "enabled": true, "daysOfWeek": 62, "oneTime": false, "startTime": 360,
            "times": {"fri": 450}, "maxMinutes": 30, "targetDc": 156, "targetF": 60.0, "startBelowF": null,
        }));
        assert_eq!(serde_json::from_value::<Schedule>(v).unwrap(), s);
    }

    // ---- a start with no usable answer (review item 1)

    /// A run with a start that had no usable answer `ago` seconds before `NOW`.
    fn unanswered(ago: u64) -> Track {
        let run = Run { maybe_since: Some(NOW - ago), ..run_now(&sched(), NOW - ago) };
        Track { run: Some(run), ..Track::default() }
    }

    /// The next try resolves it; wherever the run would end or not start again
    /// the off goes out first, and a failed off is tried again.
    #[test]
    fn a_run_never_ends_without_an_off_after_a_start_with_no_answer() {
        let s = sched();
        let t = at(1, 6, 0);
        let next = |track: &Track, car: &Car, now| decide(&s, false, track, car, now, t);
        assert_eq!(next(&unanswered(60), &car(), NOW), Some(Step::Start), "tried again");
        let stopped = Step::Stop(StopWhy::Unanswered(Some(("stopped", false))));
        let mut cancelled = unanswered(60);
        cancelled.run.as_mut().unwrap().cancel = true;
        cancelled.last_occurrence = Some(SUN + 1);
        assert_eq!(next(&cancelled, &car(), NOW), Some(stopped));
        assert_eq!(decide(&s, true, &unanswered(60), &car(), NOW, t), Some(stopped), "deleted");
        // The start window is over.
        let mut over = unanswered(60);
        over.run.as_mut().unwrap().start_by = NOW;
        assert!(matches!(next(&over, &car(), NOW), Some(Step::Stop(StopWhy::Unanswered(Some(("missed", _)))))));
        // Warm enough by now.
        let warm = Schedule { target_dc: Some(100), ..sched() };
        let hot = Car { coldest_dc: Some(120), ..car() };
        assert_eq!(decide(&warm, false, &unanswered(60), &hot, NOW, t), Some(Step::Stop(StopWhy::Unanswered(Some(("already-warm", false))))));
        // The safety rules, the limit, a block, a refusal, long without data.
        assert_eq!(next(&unanswered(60), &Car { plug: Plug::Unplugged, ..car() }, NOW), Some(Step::Stop(StopWhy::Unplugged)));
        assert_eq!(next(&unanswered(60), &Car { out_of_park: true, ..car() }, NOW), Some(Step::Stop(StopWhy::NotInPark)));
        let mut long = unanswered(30 * 60);
        long.run.as_mut().unwrap().start_by = NOW + 600;
        assert_eq!(next(&long, &car(), NOW), Some(Step::Stop(StopWhy::Limit)));
        let off = Step::Stop(StopWhy::Unanswered(None));
        assert_eq!(next(&unanswered(60), &Car { starts_blocked: true, ..car() }, NOW), Some(off));
        let mut refused = unanswered(60);
        refused.run.as_mut().unwrap().refused_until = Some(NOW + 60);
        assert_eq!(next(&refused, &car(), NOW), Some(off));
        let blind = Car { plug: Plug::Unknown, ..car() };
        assert_eq!(next(&unanswered(60), &blind, NOW), None, "a short gap waits");
        assert_eq!(next(&unanswered(MAYBE_NO_DATA_SECS), &blind, NOW), Some(off));

        // The off: failed or unanswered it stays and is tried again in a
        // minute, refused in ten (the run is over, the mark is not).
        for (o, retry) in [(Outcome::Failed, RETRY_SECS), (Outcome::Unknown, RETRY_SECS), (Outcome::Refused, REFUSED_RETRY_SECS), (Outcome::Ok, 0)] {
            let ended = matches!(o, Outcome::Refused | Outcome::Ok);
            let mut track = cancelled.clone();
            assert_eq!(apply(&s, &mut track, stopped, Sent::Command(o), None, NOW, 0), ended, "{o:?}");
            if ended {
                assert!(track.run.is_none());
                assert_eq!(track.last.as_ref().unwrap().reason, "stopped");
                assert_eq!(track.left.is_some(), o == Outcome::Refused);
            }
            let stopped = if o == Outcome::Refused { Step::Stop(StopWhy::Earlier) } else { stopped };
            if o != Outcome::Ok {
                assert_eq!(next(&track, &car(), NOW + retry - 1), None, "{o:?}");
                assert_eq!(next(&track, &car(), NOW + retry), Some(stopped), "{o:?}");
            }
            if o == Outcome::Refused {
                // Another Stop sends one at once.
                let mut entries = vec![Entry { schedule: s.clone(), deleted: false, track }];
                end_now(&mut entries, 1).unwrap();
                assert_eq!(next(&entries[0].track, &car(), NOW + 1), Some(stopped));
            }
        }
        // Refused every time, whatever the reason: the run is over, and what it
        // left ends after GIVE_UP_SECS, not before.
        for car in [car(), Car { plug: Plug::Unplugged, ..car() }] {
            let (mut track, mut now, mut offs) = (cancelled.clone(), NOW, 0);
            while track.run.is_some() || track.left.is_some() {
                let step = next(&track, &car, now).unwrap();
                let over = now >= NOW - 60 + GIVE_UP_SECS;
                assert_eq!(step == Step::Forget, over, "{now}");
                let sent = if over { Sent::Nothing } else { Sent::Command(Outcome::Refused) };
                assert_eq!(apply(&s, &mut track, step, sent, Some("no".into()), now, 0), offs == 0, "{now}");
                assert!(track.run.is_none());
                offs += 1;
                now += REFUSED_RETRY_SECS;
            }
            assert_eq!(offs, 16);
            assert_eq!(track.last, Some(Last { error: true, reason: "stop-failed", detail: None, at: 0 }));
        }
        // A refused off in the middle of the run holds back no start of it.
        let mut track = refused.clone();
        assert!(!apply(&s, &mut track, off, Sent::Command(Outcome::Refused), None, NOW, 0));
        assert_eq!(next(&track, &car(), NOW + 59), None);
        assert_eq!(next(&track, &car(), NOW + 60), Some(Step::Start));
        assert!(track.run.is_some_and(|r| r.maybe_since.is_some()));
        // Confirmed heating: a refused off ends the run, as before.
        let mut track = cancelled.clone();
        let run = track.run.as_mut().unwrap();
        run.heating_since = run.maybe_since.take();
        assert!(apply(&s, &mut track, Step::Stop(StopWhy::Cancelled), Sent::Command(Outcome::Refused), None, NOW, 0));
        // An off in the middle of the run: it goes on waiting for a start.
        let mut track = refused.clone();
        assert!(!apply(&s, &mut track, off, Sent::Command(Outcome::Ok), None, NOW, 0));
        assert!(track.run.is_some_and(|r| r.maybe_since.is_none()));
    }

    /// What a stopped run with a refused off leaves ([`Left`]) holds back
    /// neither Run now nor an occurrence that is due, and ends with a start
    /// the car answered, an accepted off or the car asleep.
    #[test]
    fn a_refused_off_of_a_stopped_run_blocks_no_other_run() {
        let off = Step::Stop(StopWhy::Earlier);
        let entry = |track| Entry { schedule: sched(), deleted: false, track };
        // Stopped at 5:50, before the 6:00 start; the car refused the off.
        let early = at(1, 5, 50);
        let stopped = || {
            let mut entries = vec![entry(unanswered(60))];
            end_now(&mut entries, 1).unwrap();
            let e = &entries[0];
            let step = decide(&e.schedule, false, &e.track, &car(), NOW, early).unwrap();
            record_step(&mut entries, &sched(), step, Sent::Command(Outcome::Refused), Some("no".into()), false, NOW, 0, early);
            entries
        };
        let next = |e: &Entry, now, t| decide(&e.schedule, e.deleted, &e.track, &car(), now, t);
        let entries = stopped();
        let body = status_body(&entries[0], NOW, 0, early, None);
        assert_eq!((body["state"].clone(), body["maybeHeating"].clone(), body["detail"].clone()), (json!("error"), json!(true), json!("no")));
        assert_eq!(next(&entries[0], NOW + 1, early), None);

        // Run now starts at once, with its full limit, and its heating ends the mark.
        let mut entries = stopped();
        begin_now(&mut entries, 1, NOW + 1).unwrap();
        assert_eq!(next(&entries[0], NOW + 1, early), Some(Step::Start));
        for (o, left) in [(Outcome::Failed, true), (Outcome::Refused, true), (Outcome::Unknown, false), (Outcome::Ok, false)] {
            let mut t = entries[0].track.clone();
            apply(&sched(), &mut t, Step::Start, Sent::Command(o), None, NOW + 1, 0);
            assert_eq!(t.left.is_some(), left, "{o:?}");
            assert_eq!(t.run.unwrap().heating_since, (o == Outcome::Ok).then_some(NOW + 1));
        }
        // While that run waits, the off still goes out and does not end it.
        entries[0].track.run.as_mut().unwrap().hold_until = Some(NOW + 5000);
        assert_eq!(next(&entries[0], NOW + REFUSED_RETRY_SECS, early), Some(off));
        assert!(!apply(&sched(), &mut entries[0].track, off, Sent::Command(Outcome::Ok), None, NOW + 600, 0));
        assert!(entries[0].track.left.is_none() && entries[0].track.run.is_some());

        // A due occurrence begins and starts.
        let mut entries = stopped();
        let begin = next(&entries[0], NOW + 600, at(1, 6, 0)).unwrap();
        assert!(matches!(begin, Step::Begin { .. }), "{begin:?}");
        apply(&sched(), &mut entries[0].track, begin, Sent::Nothing, None, NOW + 600, 0);
        assert_eq!(next(&entries[0], NOW + 600, at(1, 6, 0)), Some(Step::Start));
        // But a Stop inside the window uses that occurrence up, as any end does.
        let mut entries = vec![entry(unanswered(60))];
        entries[0].track.run.as_mut().unwrap().cancel = true;
        let step = next(&entries[0], NOW, at(1, 6, 5)).unwrap();
        record_step(&mut entries, &sched(), step, Sent::Command(Outcome::Refused), None, false, NOW, 0, at(1, 6, 5));
        assert_eq!(next(&entries[0], NOW + 1, at(1, 6, 5)), None);

        // Stop, an edit and a delete send the off at once; a deleted one goes
        // with it.
        for what in ["stop", "edit", "delete"] {
            let mut entries = stopped();
            match what {
                "stop" => end_now(&mut entries, 1).unwrap(),
                "edit" => upsert(&mut entries, Schedule { start_time: 12 * 60, ..sched() }, false, 0, early).unwrap(),
                _ => remove(&mut entries, 1).unwrap(),
            };
            assert_eq!(next(&entries[0], NOW + 1, early), Some(off), "{what}");
            record_step(&mut entries, &sched(), off, Sent::Command(Outcome::Failed), None, false, NOW + 1, 0, early);
            assert_eq!(next(&entries[0], NOW + RETRY_SECS, early), None, "{what}");
            assert_eq!(next(&entries[0], NOW + 1 + RETRY_SECS, early), Some(off), "{what}");
            record_step(&mut entries, &sched(), off, Sent::Command(Outcome::Ok), None, false, NOW + 61, 0, early);
            assert_eq!(entries.len(), usize::from(what != "delete"));
            assert!(entries.iter().all(|e| e.track.left.is_none() && e.track.last.as_ref().is_some_and(|l| !l.error)));
        }

        // Saved; asleep ends it.
        let entries = stopped();
        let text = serde_json::to_string(&to_saved(&entries, NOW, 1_700_000_000)).unwrap();
        let mut back = from_saved(serde_json::from_str(&text).unwrap(), 5_000_000, 1_700_000_060);
        assert_eq!(back[0].track.left, Some(Left { until: 5_000_000 - 120 + GIVE_UP_SECS, loaded: Some(Loaded { at: 5_000_000, offs: 0 }), owed: true, off_after: 0 }));
        assert!(end_heating_runs(&mut back, NOW, 0, early));
        assert_eq!(back[0].track.left, None);
        assert!(!serde_json::to_string(&to_saved(&back, NOW, 0)).unwrap().contains("maybeUntil"));
    }

    /// Accepted later it is heating since the first try; a restart keeps it;
    /// it is not heating for the sharing rule; asleep ends it.
    #[test]
    fn a_start_with_no_answer_is_saved_and_counts_from_its_first_try() {
        let mut track = unanswered(120);
        apply(&sched(), &mut track, Step::Start, Sent::Command(Outcome::Ok), None, NOW, 0);
        let run = track.run.unwrap();
        assert_eq!((run.heating_since, run.maybe_since), (Some(NOW - 120), None));
        for o in [Outcome::Failed, Outcome::Unknown, Outcome::Refused] {
            let mut track = unanswered(120);
            apply(&sched(), &mut track, Step::Start, Sent::Command(o), None, NOW, 0);
            assert_eq!(track.run.unwrap().maybe_since, Some(NOW - 120), "{o:?}");
        }
        let entry = |track| Entry { schedule: sched(), deleted: false, track };
        let mut entries = vec![entry(unanswered(120)), Entry { schedule: Schedule { id: 2, ..sched() }, ..entry(Track::default()) }];
        assert!(!others_hold(&entries, 1), "not heating for the sharing rule");
        let text = serde_json::to_string(&to_saved(&entries, NOW, 1_700_000_000)).unwrap();
        let back = from_saved(serde_json::from_str(&text).unwrap(), 5_000_000, 1_700_000_060);
        assert_eq!(back[0].track.run.unwrap().maybe_since, Some(5_000_000 - 180));
        assert!(end_heating_runs(&mut entries, NOW, 0, at(1, 6, 0)));
        assert!(entries[0].track.run.is_some_and(|r| r.maybe_since.is_none()), "the run still waits for its start");
    }

    /// Through the runner: marked before the frame goes out, kept when the car
    /// did not answer and taken back when nothing ran; "Stop" then sends the
    /// off only when the car may be heating.
    #[tokio::test(start_paused = true)]
    async fn a_start_with_no_answer_then_stop_sends_the_off() {
        use crate::carlink::heat::{command, set_test_car};
        use sentryusb_tesla_ble::carlink::lease::{CarReply, NotSent, SendOutcome, UnknownWhy};
        for (what, o, may) in [
            ("not written", SendOutcome::NotSent(NotSent::Connect("out of range".into())), false),
            ("refused", SendOutcome::Replied(CarReply::Refused("no".into())), false),
            ("written, no answer", SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no answer".into() }, true),
        ] {
            let _g = winter::test_runtime().await;
            let env = std::sync::Arc::new(crate::carlink::env::FakeEnv::new(1_790_000_000_000));
            env.follow_tokio();
            let t = set_test_car(crate::carlink::sim::SimCar::new(env.clone()), env);
            let sent = || -> Vec<_> { t.car.sends().into_iter().filter_map(|e| e.cmd).collect() };
            let track = Track { run: Some(run_now(&sched(), winter::mono_now())), ..Track::default() };
            let entries = Mutex::new(vec![Entry { schedule: sched(), deleted: false, track }]);
            let sh = Shared { entries, wake: Notify::new() };
            t.car.outcomes(vec![o; 4]);
            tick(&sh).await;
            let run = lock(&sh.entries)[0].track.run.unwrap();
            assert_eq!((run.heating_since, run.maybe_since.is_some()), (None, may), "{what}");
            // The page shows this error as it is.
            let error = status_body(&lock(&sh.entries)[0], winter::mono_now(), winter::unix_now(), winter::local_now(), None)["error"].clone();
            assert_eq!(error, json!(match what {
                "not written" => "Could not start battery heating: out of range",
                "refused" => "The car refused to start battery heating: no",
                _ => "The car did not answer when asked to start battery heating; it may have happened",
            }));
            t.car.0.outcomes.lock().unwrap().clear();
            let before = sent().len();
            {
                let mut entries = lock(&sh.entries);
                let run = entries[0].track.run.as_mut().unwrap();
                run.cancel = true;
                run.hold_until = None;
            }
            tick(&sh).await;
            let want = if may { vec![command(How::Manual, false)] } else { vec![] };
            assert_eq!(sent()[before..], want, "{what}");
            assert!(lock(&sh.entries)[0].track.run.is_none(), "{what}");
        }
    }

    /// The mark cannot be saved: no start goes out, and the page says why. A
    /// Stop of heating on record goes out all the same, from the page too; a
    /// delete or an edit that cannot be saved stops the heating and says both.
    #[tokio::test(start_paused = true)]
    async fn a_full_disk_holds_back_starts_and_no_stop() {
        use crate::carlink::heat::{command, set_test_car};
        let _g = winter::test_runtime().await;
        let env = std::sync::Arc::new(crate::carlink::env::FakeEnv::new(1_790_000_000_000));
        env.follow_tokio();
        let t = set_test_car(crate::carlink::sim::SimCar::new(env.clone()), env);
        let sent = || -> Vec<_> { t.car.sends().into_iter().filter_map(|e| e.cmd).collect() };
        let now = winter::mono_now();
        let track = Track { run: Some(run_now(&sched(), now)), ..Track::default() };
        let sh = Shared { entries: Mutex::new(vec![Entry { schedule: sched(), deleted: false, track: track.clone() }]), wake: Notify::new() };
        // Full only once the gate reads: nothing is sent either.
        *t.car.0.read_ms.lock().unwrap() = 1000;
        let fills_up = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            winter::test_disk_fills_up();
        };
        tokio::join!(tick(&sh), fills_up);
        assert!(sent().is_empty() && t.car.ops().contains(&"drive"), "{:?}", t.car.ops());
        assert!(lock(&sh.entries)[0].track.run.unwrap().maybe_since.is_none());
        // Full before that: the car is not contacted at all.
        lock(&sh.entries)[0].track = track;
        let contact = t.car.ops().len();
        tick(&sh).await;
        assert_eq!(t.car.ops().len(), contact);
        {
            let entries = lock(&sh.entries);
            let run = entries[0].track.run.unwrap();
            assert_eq!((run.heating_since, run.maybe_since, run.hold_until.is_some()), (None, None, true));
            assert_eq!(entries[0].track.error.as_deref(), Some("Could not start battery heating: the Pi could not save its state (storage full or read-only)"));
        }
        // Still full when the start window closes: the run ends as an error that
        // says so, also after the car was found asleep in between.
        {
            let entry = lock(&sh.entries)[0].clone();
            let end = entry.track.run.unwrap().start_by;
            for gate in [None, Some("asleep")] {
                let mut t = entry.track.clone();
                if let Some(why) = gate {
                    apply(&entry.schedule, &mut t, Step::Start, Sent::Gated(why), None, end - 10, 0);
                }
                let step = decide(&entry.schedule, false, &t, &car(), end, at(1, 7, 0)).unwrap();
                assert_eq!(step, Step::End { reason: "missed", error: true }, "{gate:?}");
                assert!(apply(&entry.schedule, &mut t, step, Sent::Nothing, None, end, 9));
                let body = status_body(&Entry { track: t, ..entry.clone() }, end, 9, at(1, 7, 0), None);
                assert_eq!(body["state"], "error");
                assert_eq!(body["detail"], "Could not start battery heating: the Pi could not save its state (storage full or read-only)");
            }
            // Unplugged by then: that is why, and no error.
            let unplugged = Car { plug: Plug::Unplugged, ..car() };
            assert_eq!(
                decide(&entry.schedule, false, &entry.track, &unplugged, end, at(1, 7, 0)),
                Some(Step::End { reason: "not-plugged-in", error: false })
            );
        }
        // Saved again: it starts.
        winter::test_disk_full(false);
        lock(&sh.entries)[0].track.run.as_mut().unwrap().hold_until = None;
        tick(&sh).await;
        assert_eq!(sent(), [command(How::Manual, true)]);
        winter::test_disk_full(true);

        let id = |n: u64| 900_000 + n;
        for (n, what) in [(1, "stop"), (2, "delete"), (3, "edit")] {
            let schedule = Schedule { id: id(n), ..sched() };
            lock(&shared().entries).push(Entry { schedule: schedule.clone(), deleted: false, track: heating_track(now) });
            let (code, body) = match what {
                "stop" => stop(Path(id(n))).await,
                "delete" => delete_schedule(Path(id(n))).await,
                _ => save_schedule(Json(json!({"id": id(n), "daysOfWeek": 62, "startTime": 420}))).await,
            };
            assert_eq!(code.is_success(), what == "stop", "{what}: {}", body.0);
            if what != "stop" {
                assert!(body.0.to_string().contains("The heating is being stopped"), "{what}: {}", body.0);
            }
            assert_eq!(lock(&shared().entries).last().unwrap().schedule, schedule, "{what}");
            let before = sent().len();
            tick(shared()).await;
            assert_eq!(sent()[before..], [command(How::Manual, false)], "{what}");
            lock(&shared().entries).clear();
        }
        publish_hold(&[]);
    }

    /// One schedule whose off never got through, at the end of its last try.
    fn gives_up(deleted: bool) -> Vec<Entry> {
        let mut entries = vec![Entry { schedule: sched(), deleted: false, track: heating_track(NOW) }];
        if deleted {
            remove(&mut entries, 1).unwrap();
        }
        let (now, t) = (NOW + GIVE_UP_SECS, at(1, 9, 0));
        record_step(&mut entries, &sched(), Step::Stop(StopWhy::Cancelled), Sent::Command(Outcome::Failed), Some("out of range".into()), false, now - 60, 0, t);
        let e = &entries[0];
        let step = decide(&e.schedule, e.deleted, &e.track, &car(), now, t).unwrap();
        assert_eq!(step, STOP_FAILED);
        record_step(&mut entries, &sched(), step, Sent::Nothing, None, false, now, 1_700_000_000, t);
        entries
    }

    fn restarted(entries: &[Entry]) -> Vec<Entry> {
        let text = serde_json::to_string(&to_saved(entries, NOW, 1_700_000_000)).unwrap();
        from_saved(serde_json::from_str(&text).unwrap(), 50, 1_700_000_600)
    }

    /// "Check the car" outlives a restart, until the next run begins. Any other
    /// end is not saved, and a file without it (an older version) loads.
    #[test]
    fn a_stop_that_never_got_through_is_still_said_after_a_restart() {
        let entries = gives_up(false);
        let mut back = restarted(&entries);
        assert_eq!(back[0].track.last, entries[0].track.last);
        let body = status_body(&back[0], 50, 1_700_000_600, at(1, 9, 10), None);
        assert_eq!((&body["state"], &body["reason"], &body["detail"], &body["at"]), (&json!("error"), &json!("stop-failed"), &json!("out of range"), &json!(1_700_000_000)));
        assert!(stop_failed_body(&back).is_empty(), "said by the schedule itself");
        begin_now(&mut back, 1, 60).unwrap();
        assert_eq!(restarted(&back)[0].track.last, None);
        back[0].track = Track { last: Some(Last { error: true, reason: "refused", detail: None, at: 7 }), ..Track::default() };
        let text = serde_json::to_string(&to_saved(&back, NOW, 0)).unwrap();
        assert!(!text.contains("stop_failed") && !text.contains("stopFailed"), "{text}");
    }

    /// A schedule deleted while it heats whose off never gets through: the page
    /// says so, also after a restart, until it is settled. Nothing else sees it.
    #[test]
    fn a_deleted_schedule_whose_off_never_got_through_is_said_until_settled() {
        let t = at(1, 9, 10);
        let entries = restarted(&gives_up(true));
        assert_eq!(stop_failed_body(&entries), [json!({"id": 1, "name": "Work", "at": 1_700_000_000})]);
        assert!(wire_split(&entries).0.is_empty() && wire_split(&entries).1 == 0);
        assert_eq!(decide(&sched(), true, &entries[0].track, &car(), NOW, at(2, 6, 0)), None);
        assert!(begin_now(&mut entries.clone(), 1, NOW).is_err() && remove(&mut entries.clone(), 1).is_err());
        // Another schedule, and one still being stopped, are left alone.
        let live = Entry { schedule: Schedule { id: 2, ..sched() }, deleted: false, track: Track::default() };
        let stopping = Entry { schedule: Schedule { id: 3, ..sched() }, deleted: true, track: heating_track(NOW) };
        let all = || [entries.clone(), vec![live.clone(), stopping.clone()]].concat();
        assert_eq!(stop_failed_body(&all()).len(), 1);
        let ids = |e: &[Entry]| e.iter().map(|e| e.schedule.id).collect::<Vec<_>>();
        let mut kept = all();
        drop_deleted(&mut kept);
        assert_eq!(ids(&kept), [1, 2, 3]);
        assert!(settle_stop_failed(&mut kept) && !settle_stop_failed(&mut kept));
        assert_eq!(ids(&kept), [2, 3], "an accepted off");
        let mut read = all();
        for id in [1, 2, 3, 9] {
            put_away(&mut read, id);
        }
        assert_eq!(ids(&read), [2, 3], "the owner");
        let mut asleep = entries.clone();
        assert!(end_heating_runs(&mut asleep, NOW, 0, t) && asleep.is_empty(), "asleep");
        // Deleted only after it was given up: the same message.
        let mut later = restarted(&gives_up(false));
        assert!(remove(&mut later, 1).is_ok());
        assert_eq!(stop_failed_body(&restarted(&later)).len(), 1);
        // What a refused off left ends the same way.
        let left = Left { until: NOW, loaded: None, owed: false, off_after: 0 };
        let mut entries = vec![Entry { schedule: sched(), deleted: true, track: Track { left: Some(left), ..Track::default() } }];
        assert_eq!(decide(&sched(), true, &entries[0].track, &car(), NOW, t), Some(Step::Forget));
        record_step(&mut entries, &sched(), Step::Forget, Sent::Nothing, None, false, NOW, 5, t);
        assert_eq!(stop_failed_body(&entries).len(), 1);
    }

    /// While the offs of a deleted schedule fail, the page says so: from the
    /// first one that failed until one works or the Pi gives up.
    #[test]
    fn a_deleted_schedule_whose_offs_still_fail_is_said() {
        let t = at(1, 6, 30);
        let mut maybe = heating_track(NOW);
        let run = maybe.run.as_mut().unwrap();
        run.maybe_since = run.heating_since.take();
        let left = Left { until: NOW + GIVE_UP_SECS, loaded: None, owed: false, off_after: 0 };
        let left = Track { left: Some(left), ..Track::default() };
        let stopped = StopWhy::Unanswered(Some(("stopped", false)));
        for (what, track, failed, why) in [
            ("heating", heating_track(NOW), Outcome::Failed, StopWhy::Cancelled),
            ("no answer", heating_track(NOW), Outcome::Unknown, StopWhy::Cancelled),
            ("may be heating, refused", maybe, Outcome::Refused, stopped),
            ("left by an earlier run, refused", left, Outcome::Refused, StopWhy::Earlier),
        ] {
            let off = |e: &mut Vec<Entry>, o| {
                let (now, track) = (NOW + 60, &e[0].track);
                let why = if track.run.is_some() { why } else { StopWhy::Earlier };
                record_step(e, &sched(), Step::Stop(why), Sent::Command(o), None, false, now, 0, t);
            };
            let mut entries = vec![Entry { schedule: sched(), deleted: false, track }];
            // A schedule that still exists says it itself.
            let mut earlier = entries.clone();
            off(&mut earlier, failed);
            assert!(earlier[0].track.off_retried() && stopping_body(&earlier).is_empty(), "{what}: not deleted");
            // Deleted, also after an off that failed before: its own off is next.
            for e in [&mut entries, &mut earlier] {
                remove(e, 1).unwrap();
                assert!(stopping_body(e).is_empty(), "{what}: no off failed since the delete");
                let mut ok = e.clone();
                off(&mut ok, Outcome::Ok);
                assert!(ok.is_empty(), "{what}: the normal case");
                off(e, failed);
                assert_eq!(stopping_body(e), [json!({"id": 1, "name": "Work"})], "{what}");
                assert!(stop_failed_body(e).is_empty(), "{what}: not given up");
                assert!(wire_split(e).0.is_empty() && wire_split(e).1 == 0, "{what}: not for Sentry Mate");
                off(e, Outcome::Ok);
                assert!(e.is_empty(), "{what}: it got through");
            }
        }
        let given_up = gives_up(true);
        assert!(stopping_body(&given_up).is_empty() && stop_failed_body(&given_up).len() == 1);
        assert!(full_body()["stopping"].is_array(), "the page gets it");
    }

    /// A one-time schedule that ended with "check the car" runs no more by
    /// itself: an accepted off or a sleeping car settles it, also on disk. Any
    /// other end stays.
    #[test]
    fn check_the_car_of_a_schedule_that_still_exists_is_settled_too() {
        let mut once = restarted(&gives_up(false));
        once[0].schedule.one_time = true;
        once[0].schedule.enabled = false;
        let refused = Some(Last { error: true, reason: "refused", detail: None, at: 7 });
        once.push(Entry { schedule: Schedule { id: 2, ..sched() }, deleted: false, track: Track { last: refused.clone(), ..Track::default() } });
        let settles: [fn(&mut Vec<Entry>) -> bool; 2] = [settle_stop_failed, |e| end_heating_runs(e, NOW, 0, at(1, 9, 10))];
        for settle in settles {
            let mut entries = once.clone();
            assert!(settle(&mut entries) && !settle(&mut entries));
            assert_eq!(entries.len(), 2);
            assert_eq!((&entries[0].track.last, &entries[1].track.last), (&None, &refused));
            assert_eq!(entries[0].schedule, once[0].schedule);
            assert_eq!(restarted(&entries)[0].track.last, None);
            assert_eq!(status_body(&entries[0], NOW, 0, at(1, 9, 10), None)["state"], "idle");
        }
    }

    /// "Check the car" goes with an off that the warm-up sent, and with the
    /// telemetry daemon's own reading that this car is asleep now.
    #[tokio::test(start_paused = true)]
    async fn an_off_or_a_sleeping_car_settles_check_the_car() {
        use crate::carlink::env::Env as _;
        use crate::carlink::heat::set_test_car;
        use sentryusb_tesla_ble::carlink::read::{Bcs, Sleep};
        use sentryusb_tesla_ble::carlink::readings::{At, Readings};
        use sentryusb_tesla_ble::proto::vcsec;
        let _g = winter::test_runtime().await;
        let env = std::sync::Arc::new(crate::carlink::env::FakeEnv::new(1_790_000_000_000));
        env.follow_tokio();
        let t = set_test_car(crate::carlink::sim::SimCar::new(env.clone()), env.clone());
        // A schedule that still exists, turned off so that it begins no new run.
        let live = || {
            let mut e = gives_up(false);
            e[0].schedule.enabled = false;
            e
        };
        for entries in [gives_up(true), live()] {
            *lock(&shared().entries) = entries;
            assert_eq!(heat::stop(How::Manual, heat::HeatOwner::Warmup, false, &|| true).await, StopOutcome::Sent(Outcome::Ok, None));
            assert!(lock(&shared().entries).iter().all(|e| !e.deleted && e.track.last.is_none()));
        }
        lock(&shared().entries).clear();

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("r.json");
        *env.readings.lock().unwrap() = Some(file.clone());
        let [gone_sh, live_sh] = [gives_up(true), live()].map(|e| Shared { entries: Mutex::new(e), wake: Notify::new() });
        let contact = t.car.ops().len();
        let ours = sentryusb_carlink::keys::vin_h(&env.vin().unwrap()).unwrap();
        for (what, car, sleep, age, gone) in [
            ("awake", &ours, Sleep::Awake, 0, false),
            ("long ago", &ours, Sleep::Asleep, 11 * 60_000, false),
            ("another car", &"00".repeat(16), Sleep::Asleep, 0, false),
            ("asleep", &ours, Sleep::Asleep, 60_000, true),
        ] {
            let mut r = Readings::new(car.clone());
            let status = vcsec::VehicleStatus { vehicle_sleep_status: if sleep == Sleep::Asleep { 2 } else { 1 }, ..Default::default() };
            let s = Bcs::from_proto(&status);
            assert_eq!(s.sleep, sleep);
            r.bcs = Some(At { at_mono: env.mono_ms() - age, s });
            r.store(&file).unwrap();
            tick(&gone_sh).await;
            assert_eq!(lock(&gone_sh.entries).is_empty(), gone, "{what}");
            tick(&live_sh).await;
            assert_eq!(lock(&live_sh.entries)[0].track.last.is_none(), gone, "{what}");
        }
        assert_eq!(t.car.ops().len(), contact, "the car is not asked");
    }

    /// Item 6: a run stopped, edited or deleted while its gate reads sends no
    /// start, and leaves no mark.
    #[test]
    fn a_run_changed_meanwhile_is_not_started() {
        let run = run_now(&sched(), NOW);
        let entry = |run| Entry { schedule: sched(), deleted: false, track: Track { run, ..Track::default() } };
        let mut ok = vec![entry(Some(run))];
        assert_eq!(start_wanted(&mut ok, 1, &run, NOW), Some(false));
        assert_eq!(start_wanted(&mut ok, 1, &run, NOW + 5), Some(true), "an earlier try left it");
        assert_eq!(ok[0].track.run.unwrap().maybe_since, Some(NOW));
        let gone = Entry { deleted: true, ..entry(Some(run)) };
        for e in [entry(None), gone, entry(Some(Run { cancel: true, ..run })), entry(Some(Run { start_by: run.start_by + 1, ..run }))] {
            let mut entries = vec![e];
            assert_eq!(start_wanted(&mut entries, 1, &run, NOW), None);
            assert!(entries[0].track.run.is_none_or(|r| r.maybe_since.is_none()));
        }
    }
}
