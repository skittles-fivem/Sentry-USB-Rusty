//! The E.3 verb table as data, with the arg-dependent columns (`tier`, `group`,
//! `wake`, Pi-only, Park exemption, opening verbs, `est_ms`, the resend class)
//! and the per-verb args validators of E.3 and S.3 (contract v1.2).
//!
//! Every row of E.3 is here, including the internal schedule builders (which
//! are never wire verbs: an envelope naming one is `unknown_verb`). The BLOCK
//! names and the reserved L names are kept out of the table and refused by
//! [`lookup`].

use crate::encoding::{self, ItemId, Ulid};
use crate::json::{MAX_SAFE, Obj, Value};
use crate::keys::{KeyRole, PublicKey};
use crate::payload::{self, DAY_NAMES, ItemBody};

// ---------------------------------------------------------------- columns

/// E.4 groups. `Internal` labels the internal schedule rows (E.3 "internal
/// (S.3)"); they are never wire verbs, so the label never reaches a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    Basic,
    Security,
    Access,
    Charging,
    Comfort,
    Schedules,
    Alerts,
    Media,
    Software,
    Admin,
    System,
    Internal,
}

impl Group {
    /// The groups the Pi's allow list can switch (I.7), the only names status
    /// `allow` may hold (D.7).
    pub const SWITCHABLE: [Group; 9] = [
        Group::Charging,
        Group::Comfort,
        Group::Security,
        Group::Access,
        Group::Alerts,
        Group::Media,
        Group::Software,
        Group::Admin,
        Group::Schedules,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Group::Basic => "basic",
            Group::Security => "security",
            Group::Access => "access",
            Group::Charging => "charging",
            Group::Comfort => "comfort",
            Group::Schedules => "schedules",
            Group::Alerts => "alerts",
            Group::Media => "media",
            Group::Software => "software",
            Group::Admin => "admin",
            Group::System => "system",
            Group::Internal => "internal",
        }
    }

    pub fn parse(s: &str) -> Option<Group> {
        [
            Group::Basic,
            Group::Security,
            Group::Access,
            Group::Charging,
            Group::Comfort,
            Group::Schedules,
            Group::Alerts,
            Group::Media,
            Group::Software,
            Group::Admin,
            Group::System,
            Group::Internal,
        ]
        .into_iter()
        .find(|g| g.as_str() == s)
    }

    /// A name status `allow` may hold (one of [`Group::SWITCHABLE`]).
    pub fn parse_allow(s: &str) -> Option<Group> {
        Group::SWITCHABLE.into_iter().find(|g| g.as_str() == s)
    }
}

/// E.3 wake column (the Pi's own table, I.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// The `wake` verb itself.
    IsWake,
    /// VCSEC only; works asleep, never wakes. Also the Pi-only cases.
    None,
    /// Wake first when BCS reports asleep.
    IfAsleep,
    /// Never wakes; refused `precondition` while the car is asleep (media rows).
    NoneRefusedIfAsleep,
    /// Never wakes; while BCS says asleep the answer is `done`/`already` with
    /// nothing sent (`sentry-off`). Awake, it is an infotainment send.
    NoneAlreadyIfAsleep,
    /// System verbs ("—"): no car involved.
    NotApplicable,
}

impl Wake {
    pub fn as_str(self) -> &'static str {
        match self {
            Wake::IsWake => "is_wake",
            Wake::None => "none",
            Wake::IfAsleep => "if_asleep",
            Wake::NoneRefusedIfAsleep => "none_refused_if_asleep",
            Wake::NoneAlreadyIfAsleep => "none_already_if_asleep",
            Wake::NotApplicable => "not_applicable",
        }
    }
}

/// The resend class (I.5, E.3 "resend"): whether a send that got no usable
/// answer from the car may be sent again before the deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resend {
    /// Sending twice leaves the car as sending once.
    Safe,
    /// Never resent after a send with no usable answer (every powered motion,
    /// one-shot actions, non-idempotent setters).
    Once,
}

impl Resend {
    pub fn as_str(self) -> &'static str {
        match self {
            Resend::Safe => "safe",
            Resend::Once => "once",
        }
    }
}

/// D.3 `est_ms` of a VCSEC send (wake `none`, and `wake` itself).
pub const EST_VCSEC_MS: u64 = 3000;
/// D.3 `est_ms` of an infotainment send (and the wake sent before one).
pub const EST_INFOTAINMENT_MS: u64 = 5000;

/// E.1 phase column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    P1,
    P2,
    P3,
    P4,
    PS,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::P1 => "P1",
            Phase::P2 => "P2",
            Phase::P3 => "P3",
            Phase::P4 => "P4",
            Phase::PS => "PS",
        }
    }
}

/// The columns that depend on args (E.3 intro).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dep {
    Fixed,
    /// open T2 / close T1 / stop T0; opening when open; `once` unless stop.
    Tonneau,
    /// vent/open T2 access, close T0 comfort; opening when vent/open.
    Sunroof,
    /// `dog` T1, else T0.
    Keeper,
    /// `delta` is `once`, `abs_x10` `safe`.
    Volume,
    /// Pi-only (and wake `none`) for `battery_heat`.
    SchedAdd,
    /// As SchedAdd by the item, and T1 unless `enabled` is true.
    SchedEdit,
    /// Pi-only by the `item` prefix.
    SchedDelete,
    /// Always Pi-only; T1 unless `on` is true.
    WarmupSet,
}

/// One arg as E.3 lists it (the `verb` vectors' `args`: name and required).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgName {
    pub name: &'static str,
    pub required: bool,
}

/// One E.3 row.
pub struct Row {
    pub verb: &'static str,
    /// The group (for `sunroof`, the open/vent group; see [`Resolved`]).
    pub group: Group,
    /// The tier; for the arg-dependent rows the highest (see [`Resolved`]).
    pub tier: u8,
    /// The wake rule (for `sched-*`, the car-item rule).
    pub wake: Wake,
    /// `exec_deadline_ms − issued_ms` upper bound, seconds.
    pub window_s: u32,
    /// The D.6 `before`/`after` whitelist ("state keys").
    pub state_keys: &'static [&'static str],
    pub phase: Phase,
    /// L: v1 accepts only `"pi"`.
    pub backend: &'static str,
    /// An internal S.3 builder: in the registry for its arg rules, never a wire verb.
    pub internal: bool,
    /// The E.3 args (S verbs: none listed; their fields depend on `type`).
    pub args: &'static [ArgName],
    dep: Dep,
    check: fn(&Obj) -> Result<(), ArgError>,
}

impl std::fmt::Debug for Row {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Row({})", self.verb)
    }
}

impl Row {
    /// Validate `args` exactly per E.3 / S.3 (unknown key → error).
    pub fn check_args(&self, args: &Obj) -> Result<(), ArgError> {
        (self.check)(args)
    }

    /// The S verbs (`sched-*`, `warmup-*`): only on SM's schedules endpoint.
    pub fn s_verb(&self) -> bool {
        self.phase == Phase::PS
    }

    /// The arg-dependent columns for valid `args` (validates first).
    pub fn resolve(&'static self, args: &Obj) -> Result<Resolved, ArgError> {
        self.check_args(args)?;
        let a = Args(args);
        let mut r = Resolved {
            row: self,
            tier: self.tier,
            group: self.group,
            wake: self.wake,
            pi_only: false,
            opening: OPENING.contains(&self.verb),
            resend: if ONCE.contains(&self.verb) { Resend::Once } else { Resend::Safe },
        };
        let item_pi_only = || a.str_("item").ok().and_then(|i| ItemId::parse(i).ok()).is_some_and(ItemId::pi_only);
        match self.dep {
            Dep::Fixed => {}
            Dep::Tonneau => {
                let act = a.str_("action")?;
                r.tier = match act {
                    "open" => 2,
                    "close" => 1,
                    _ => 0,
                };
                r.opening = act == "open";
                r.resend = if act == "stop" { Resend::Safe } else { Resend::Once };
            }
            Dep::Sunroof => {
                if a.str_("action")? == "close" {
                    r.tier = 0;
                    r.group = Group::Comfort;
                    r.opening = false;
                } else {
                    r.opening = true;
                }
            }
            Dep::Keeper => r.tier = u8::from(a.str_("mode")? == "dog"),
            Dep::Volume => {
                if a.has("delta") {
                    r.resend = Resend::Once;
                }
            }
            Dep::SchedAdd => r.pi_only = a.str_("type")? == "battery_heat",
            Dep::SchedEdit => {
                r.pi_only = item_pi_only();
                r.tier = u8::from(a.0.get_opt("enabled").and_then(Value::as_bool) != Some(true));
            }
            Dep::SchedDelete => r.pi_only = item_pi_only(),
            Dep::WarmupSet => {
                r.pi_only = true;
                r.tier = u8::from(!a.bool_("on")?);
            }
        }
        if r.pi_only {
            r.wake = Wake::None;
        }
        Ok(r)
    }

    pub fn is_system(&self) -> bool {
        self.group == Group::System
    }
}

/// A row with its arg-dependent columns worked out for one `args` object.
#[derive(Debug, Clone, Copy)]
pub struct Resolved {
    pub row: &'static Row,
    /// `tier(verb, args)`.
    pub tier: u8,
    /// `group(verb, args)`.
    pub group: Group,
    /// `wake(verb, args)` (`none` for the Pi-only cases).
    pub wake: Wake,
    /// E.1 Pi-only: changes only Pi data, no BLE send.
    pub pi_only: bool,
    /// I.4 opening verb (counts against the opening limit).
    pub opening: bool,
    /// `resend(verb, args)` (I.5).
    pub resend: Resend,
}

impl Resolved {
    /// E.2: exempt from the Park gate (`wake`, the system verbs, the Pi-only cases).
    pub fn park_exempt(&self) -> bool {
        self.row.wake == Wake::IsWake || self.row.is_system() || self.pi_only
    }

    /// A car verb: makes a BLE send (not a system verb, not a Pi-only case).
    pub fn touches_car(&self) -> bool {
        !self.row.is_system() && !self.pi_only
    }

    /// Safety first: each of these can only stop, lock or end something, never
    /// open, start or move anything, so refusing one could only leave the car
    /// open or acting.
    pub fn first(&self) -> bool {
        match self.row.verb {
            "cancel" | "lock" | "trunk-stop" | "warmup-test-stop" => true,
            // `stop` is the only T0 action of `tonneau`.
            "tonneau" => self.tier == 0,
            _ => false,
        }
    }

    /// I.4: counted against the owner's limits and refused `rate_limited` by
    /// them. Not [`Resolved::first`], and not `ping`, `log-sync` and
    /// `log-push-now`, which Sentry Mate sends itself and which do nothing to the car.
    // SPEC-Q27, SPEC-Q126
    pub fn limited(&self) -> bool {
        !self.first() && !matches!(self.row.verb, "ping" | "log-sync" | "log-push-now")
    }

    /// D.3 `est_ms`: what one BLE send of this verb may take, for the check
    /// `now + est_ms ≤ exec_deadline_ms` before the wake, every retry and the
    /// action. `None` when no BLE send is made. The wake sent before an
    /// infotainment verb uses that verb's value.
    pub fn est_ms(&self) -> Option<u64> {
        if self.pi_only {
            return None;
        }
        match self.wake {
            Wake::IsWake | Wake::None => Some(EST_VCSEC_MS),
            Wake::IfAsleep | Wake::NoneRefusedIfAsleep | Wake::NoneAlreadyIfAsleep => Some(EST_INFOTAINMENT_MS),
            Wake::NotApplicable => None,
        }
    }
}

// ---------------------------------------------------------------- cable check

/// The GVD.Charge `charging_state` values that mean a cable is plugged in.
pub const CABLE_PLUGGED: &[&str] = &["NoPower", "Starting", "Charging", "Complete", "Stopped", "Calibrating"];

/// E.3 cable check of the two verbs that send `ChargePortDoorOpen`, on the
/// GVD.Charge read taken for the command (`None`: the field is absent or the
/// read failed). `charge-port-open` needs exactly `Disconnected` (the same car
/// message releases a plugged-in cable); `charge-cable-unlatch` needs a
/// plugged-in state. Anything else is `precondition` with nothing sent (fail
/// closed). Other verbs: no check (`None`).
pub fn cable_check(verb: &str, charging_state: Option<&str>) -> Option<&'static str> {
    let plugged = charging_state.is_some_and(|c| CABLE_PLUGGED.contains(&c));
    match verb {
        "charge-port-open" if charging_state != Some("Disconnected") => Some("precondition"),
        "charge-cable-unlatch" if !plugged => Some("precondition"),
        _ => None,
    }
}

// ---------------------------------------------------------------- name lists

/// BLOCK (E.3 notes): never in the registry, refused `blocked_verb`.
pub const BLOCK: &[&str] = &[
    "erase-user-data",
    "speed-limit-clear-pin-admin",
    "pin-to-drive-reset-admin",
    "key-remove-all",
    "summon",
    "smart-summon",
    "come-to-me",
];

/// Reserved L names: refused `unknown_verb`, never used for anything else.
/// `nearby-chargers` is reserved in v1.2 until a typed result field exists.
pub const RESERVED: &[&str] = &["navigation-share", "boombox", "calendar-sync", "nearby-chargers"];

/// The system verbs (E.4): SM issues them itself.
pub const SYSTEM: &[&str] = &["ping", "cancel", "log-sync", "log-push-now", "rotate-key"];

/// I.4 opening verbs (tonneau and sunroof only for their opening args, see
/// [`Resolved::opening`]).
pub const OPENING: &[&str] = &[
    "unlock",
    "frunk-open",
    "trunk-open",
    "door-open",
    "windows-vent",
    "homelink",
    "remote-start",
];

/// The rows whose resend class is `once` for every args (I.5, E.3): one-shot
/// actions, non-idempotent setters and every powered motion. `tonneau`
/// (open/close) and `volume` (`delta`) are `once` by args.
pub const ONCE: &[&str] = &[
    "auto-secure",
    "remote-start",
    "trunk-open",
    "trunk-close",
    "door-open",
    "door-close",
    "charge-port-close",
    "windows-vent",
    "windows-close",
    "sunroof",
    "honk",
    "flash",
    "homelink",
    "media-toggle",
    "media-next",
    "media-prev",
    "media-fav-next",
    "media-fav-prev",
    "speed-limit-activate",
    "speed-limit-deactivate",
    "speed-limit-clear-pin",
    "valet-mode",
    "valet-reset-pin",
    "pin-to-drive",
    "pin-to-drive-reset",
    "sw-update-schedule",
    "key-add",
    "key-temporary",
];

/// The E.3 notes' list of T2 rows (`tonneau` and `sunroof` only for their
/// opening args). A test checks the table against it.
pub const T2_ROWS: &[&str] = &[
    "unlock",
    "remote-start",
    "frunk-open",
    "trunk-open",
    "door-open",
    "tonneau",
    "windows-vent",
    "sunroof",
    "sentry-off",
    "homelink",
    "speed-limit-activate",
    "speed-limit-deactivate",
    "speed-limit-clear-pin",
    "valet-mode",
    "valet-reset-pin",
    "pin-to-drive",
    "pin-to-drive-reset",
    "sw-update-schedule",
    "key-add",
    "key-remove",
    "key-temporary",
    "rotate-key",
];

/// E.4 admin-only verbs: `remote-start`, `pin-to-drive`, `pin-to-drive-reset`,
/// every `software` and `admin` verb and every `system` verb. (A permission
/// rule of SM; the Pi exports it for the vectors.)
pub fn admin_only_verb(verb: &str) -> bool {
    match find(verb) {
        Some(r) if !r.internal => {
            matches!(verb, "remote-start" | "pin-to-drive" | "pin-to-drive-reset")
                || matches!(r.group, Group::Software | Group::Admin | Group::System)
        }
        _ => false,
    }
}

// ---------------------------------------------------------------- lookup

/// What a verb name is.
#[derive(Debug, Clone, Copy)]
pub enum Lookup {
    /// A wire verb.
    Row(&'static Row),
    /// An internal S.3 builder (refused `unknown_verb` in an envelope).
    Internal(&'static Row),
    /// A BLOCK name (`blocked_verb`).
    Blocked,
    /// A reserved L name (`unknown_verb`).
    Reserved,
    /// Anything else (`unknown_verb`).
    Unknown,
}

pub fn lookup(verb: &str) -> Lookup {
    if BLOCK.contains(&verb) {
        return Lookup::Blocked;
    }
    if RESERVED.contains(&verb) {
        return Lookup::Reserved;
    }
    match find(verb) {
        Some(r) if r.internal => Lookup::Internal(r),
        Some(r) => Lookup::Row(r),
        None => Lookup::Unknown,
    }
}

fn find(verb: &str) -> Option<&'static Row> {
    ROWS.iter().find(|r| r.verb == verb)
}

/// Every row (wire and internal), in E.3 order.
pub fn rows() -> &'static [Row] {
    ROWS
}

/// The wire verbs (every non-internal row), in E.3 order.
pub fn wire_verbs() -> impl Iterator<Item = &'static Row> {
    ROWS.iter().filter(|r| !r.internal)
}

/// The verbs this build reports as supported: every wire verb except the S
/// verbs (`sched-*`, `warmup-*`), whose Pi-side store and sync are piece 4.
pub fn supported_v1(row: &Row) -> bool {
    !row.internal && row.phase != Phase::PS
}

/// Every wire verb (tests).
pub fn supported_all(row: &Row) -> bool {
    !row.internal
}

// ---------------------------------------------------------------- args

/// Why `args` was refused (`bad_args`): the field (`""` when no single field
/// is at fault) and a short word. Both are informative (the wire carries only
/// the code); they match Sentry Mate's words so the vectors compare them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgError {
    pub field: String,
    pub why: &'static str,
}

impl ArgError {
    pub fn new(field: &str, why: &'static str) -> Self {
        ArgError { field: field.to_string(), why }
    }
    pub fn field(&self) -> &str {
        &self.field
    }
    pub fn why(&self) -> &'static str {
        self.why
    }
}

impl std::fmt::Display for ArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.field.is_empty() { f.write_str(self.why) } else { write!(f, "args key {}: {}", self.field, self.why) }
    }
}

impl std::error::Error for ArgError {}

fn bad(field: &str, why: &'static str) -> ArgError {
    ArgError::new(field, why)
}

/// Typed access to an args object. Absent and `null` are the same (D.1).
#[derive(Clone, Copy)]
struct Args<'a>(&'a Obj);

impl<'a> Args<'a> {
    /// Unknown keys first (D.1: refused, `bad_args`).
    fn new(o: &'a Obj, allowed: &[&str]) -> Result<Self, ArgError> {
        o.only_keys(allowed).map_err(|k| bad(&k, "unknown_field"))?;
        Ok(Args(o))
    }
    fn has(&self, k: &str) -> bool {
        self.0.get_opt(k).is_some()
    }
    fn val(&self, k: &'static str) -> Result<&'a Value, ArgError> {
        self.0.get_opt(k).ok_or_else(|| bad(k, "missing"))
    }
    fn int(&self, k: &'static str, lo: i64, hi: i64) -> Result<i64, ArgError> {
        let v = self.val(k)?.as_int().ok_or_else(|| bad(k, "not_an_integer"))?;
        if (lo..=hi).contains(&v) { Ok(v) } else { Err(bad(k, "out_of_range")) }
    }
    fn opt_int(&self, k: &'static str, lo: i64, hi: i64) -> Result<Option<i64>, ArgError> {
        if self.has(k) { self.int(k, lo, hi).map(Some) } else { Ok(None) }
    }
    /// JSON `true`/`false` only (never 0/1).
    fn bool_(&self, k: &'static str) -> Result<bool, ArgError> {
        self.val(k)?.as_bool().ok_or_else(|| bad(k, "not_a_bool"))
    }
    fn str_(&self, k: &'static str) -> Result<&'a str, ArgError> {
        self.val(k)?.as_str().ok_or_else(|| bad(k, "not_a_string"))
    }
    fn enum_(&self, k: &'static str, allowed: &[&str]) -> Result<&'a str, ArgError> {
        let s = self.str_(k)?;
        if allowed.contains(&s) { Ok(s) } else { Err(bad(k, "not_in_list")) }
    }
    fn pin(&self, k: &'static str) -> Result<(), ArgError> {
        let s = self.val(k)?.as_str().ok_or_else(|| bad(k, "bad_pin"))?;
        if s.len() == 4 && s.bytes().all(|c| c.is_ascii_digit()) { Ok(()) } else { Err(bad(k, "bad_pin")) }
    }
}

const MINUTE_MAX: i64 = 1439;
const LAT: i64 = 90_000_000;
const LON: i64 = 180_000_000;

fn none(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &[]).map(|_| ())
}

fn bool_args(o: &Obj, keys: &'static [&'static str]) -> Result<(), ArgError> {
    let a = Args::new(o, keys)?;
    for k in keys {
        a.bool_(k)?;
    }
    Ok(())
}

fn on(o: &Obj) -> Result<(), ArgError> {
    bool_args(o, &["on"])
}

/// Doors by the car's own names (VCSEC `frontDriverDoor` … `rearPassengerDoor`).
pub const DOORS: &[&str] = &["driver_front", "passenger_front", "driver_rear", "passenger_rear"];

fn door(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["door"])?.enum_("door", DOORS).map(|_| ())
}

fn tonneau(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["action"])?.enum_("action", &["open", "close", "stop"]).map(|_| ())
}

fn sunroof(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["action"])?.enum_("action", &["vent", "open", "close"]).map(|_| ())
}

fn charge_limit(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["pct"])?.int("pct", 50, 100).map(|_| ())
}

fn charging_amps(o: &Obj) -> Result<(), ArgError> {
    // E.3: the Pi's range is 1..=80 (SM checks the car's live max, J.5).
    Args::new(o, &["amps"])?.int("amps", 1, 80).map(|_| ())
}

fn scheduled_charging(o: &Obj) -> Result<(), ArgError> {
    validate_fields(LEGACY_CHARGE_FIELDS, o, &[])
}

fn scheduled_departure(o: &Obj) -> Result<(), ArgError> {
    validate_fields(LEGACY_DEPARTURE_FIELDS, o, &[])
}

fn sched_id_arg(a: &Args<'_>) -> Result<u64, ArgError> {
    // Never "0": the Pi chooses the id before the add (v1.2).
    let s = a.val("sched_id")?.as_str().ok_or_else(|| bad("sched_id", "bad_sched_id"))?;
    encoding::sched_id(s, false).map_err(|_| bad("sched_id", "bad_sched_id"))
}

/// The internal `charge-schedule-add`: the `charge` item fields plus `sched_id`.
fn charge_schedule_add(o: &Obj) -> Result<(), ArgError> {
    validate_item_fields("charge", o, &["sched_id"])?;
    sched_id_arg(&Args(o)).map(|_| ())
}

/// The internal `precondition-schedule-add`: the `precond` item fields plus `sched_id`.
fn precondition_schedule_add(o: &Obj) -> Result<(), ArgError> {
    validate_item_fields("precond", o, &["sched_id"])?;
    sched_id_arg(&Args(o)).map(|_| ())
}

fn schedule_remove(o: &Obj) -> Result<(), ArgError> {
    sched_id_arg(&Args::new(o, &["sched_id"])?).map(|_| ())
}

fn schedule_remove_batch(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["home", "work", "other"])?;
    let (h, w, x) = (a.bool_("home")?, a.bool_("work")?, a.bool_("other")?);
    if !(h || w || x) {
        return Err(bad("", "no_flag"));
    }
    Ok(())
}

fn climate_set_temp(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["driver_dc", "passenger_dc"])?;
    a.int("driver_dc", 150, 280)?;
    a.opt_int("passenger_dc", 150, 280)?;
    Ok(())
}

fn seat_heater(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["seat", "level"])?;
    a.enum_("seat", &["fl", "fr", "rl", "rc", "rr", "3l", "3r"])?;
    a.int("level", 0, 3)?;
    Ok(())
}

fn seat_cooler(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["seat", "level"])?;
    a.enum_("seat", &["fl", "fr"])?;
    a.int("level", 0, 3)?;
    Ok(())
}

fn auto_seat_climate(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["seat", "on"])?;
    a.enum_("seat", &["fl", "fr"])?;
    a.bool_("on")?;
    Ok(())
}

fn climate_keeper(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["mode"])?.enum_("mode", &["off", "keep", "dog", "camp"]).map(|_| ())
}

fn cabin_overheat(o: &Obj) -> Result<(), ArgError> {
    bool_args(o, &["on", "fan_only"])
}

fn cop_temp(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["level"])?.enum_("level", &["low", "medium", "high"]).map(|_| ())
}

fn volume(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["abs_x10", "delta"])?;
    let abs = a.opt_int("abs_x10", 0, 110)?;
    let delta = a.opt_int("delta", -1, 1)?;
    match (abs, delta) {
        (Some(_), None) => Ok(()),
        (None, Some(0)) => Err(bad("delta", "out_of_range")),
        (None, Some(_)) => Ok(()),
        _ => Err(bad("", "exactly_one_of_abs_x10_delta")),
    }
}

fn speed_limit_set(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["mph"])?.int("mph", 50, 120).map(|_| ())
}

fn pin_only(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["pin"])?.pin("pin")
}

fn valet_mode(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["on", "pin"])?;
    // `pin` is optional only when `on` is false.
    if a.bool_("on")? || a.has("pin") {
        a.pin("pin")?;
    }
    Ok(())
}

fn pin_to_drive(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["on", "pin"])?;
    a.bool_("on")?;
    a.pin("pin")
}

fn sw_update_schedule(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["offset_s"])?.int("offset_s", 0, 86_400).map(|_| ())
}

fn set_vehicle_name(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["name"])?;
    encoding::check_name(a.str_("name")?, 20).map_err(|_| bad("name", "bad_name"))?;
    Ok(())
}

/// Whether text is base64url of a 65-byte uncompressed SEC1 P-256 point on the curve.
pub fn p256_point_ok(text: &str) -> bool {
    encoding::b64url_decode(text)
        .is_ok_and(|b| b.len() == 65 && b[0] == 0x04 && p256::PublicKey::from_sec1_bytes(&b).is_ok())
}

fn p256_pub(a: &Args<'_>) -> Result<(), ArgError> {
    if p256_point_ok(a.str_("pub")?) { Ok(()) } else { Err(bad("pub", "bad_pub")) }
}

/// Key roles `key-add`/`key-temporary` may give (never owner nor fleet manager:
/// those are the BLOCK args case of E.3).
pub const KEY_ROLES: &[&str] = &["driver", "charging_manager", "vehicle_monitor"];
/// Key form factors (KeyFormFactor 6, 7, 9).
pub const KEY_FORMS: &[&str] = &["ios_device", "android_device", "cloud_key"];

fn key_add(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["pub", "role", "form"])?;
    p256_pub(&a)?;
    a.enum_("role", KEY_ROLES)?;
    a.enum_("form", KEY_FORMS)?;
    Ok(())
}

fn key_remove(o: &Obj) -> Result<(), ArgError> {
    p256_pub(&Args::new(o, &["pub"])?)
}

fn key_temporary(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["pub", "seconds", "role", "form"])?;
    p256_pub(&a)?;
    a.int("seconds", 60, 604_800)?;
    a.enum_("role", KEY_ROLES)?;
    a.enum_("form", KEY_FORMS)?;
    Ok(())
}

fn cancel(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["ids", "all"])?;
    match (a.has("ids"), a.has("all")) {
        (true, false) => {
            let ids = a.val("ids")?.as_arr().ok_or_else(|| bad("ids", "bad_ids"))?;
            if ids.is_empty() || ids.len() > 32 {
                return Err(bad("ids", "bad_ids"));
            }
            for v in ids {
                Ulid::parse(v.as_str().ok_or_else(|| bad("ids", "bad_ids"))?).map_err(|_| bad("ids", "bad_ids"))?;
            }
            Ok(())
        }
        (false, true) => {
            if a.bool_("all")? { Ok(()) } else { Err(bad("all", "not_true")) }
        }
        _ => Err(bad("", "exactly_one_of_ids_all")),
    }
}

fn log_sync(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["from_n"])?.int("from_n", 1, MAX_SAFE).map(|_| ())
}

fn rotate_key(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["new_pub", "new_kid"])?;
    let k = PublicKey::parse_text(a.str_("new_pub")?, KeyRole::SentryMate).map_err(|_| bad("new_pub", "bad_key"))?;
    let kid = a.str_("new_kid")?;
    if !encoding::is_hex_lower(kid, 16) {
        return Err(bad("new_kid", "bad_kid"));
    }
    if kid != k.kid() {
        return Err(bad("new_kid", "kid_mismatch"));
    }
    Ok(())
}

// ---------------------------------------------------------------- S.3 item fields

/// How one S.3 field is checked.
#[derive(Debug, Clone, Copy)]
enum FieldKind {
    /// A JSON integer in `lo..=hi`.
    Int(i64, i64),
    /// JSON `true`/`false`.
    Bool,
    /// A string from the list.
    Enum(&'static [&'static str]),
    /// A name of 1..=n scalar values (B.1a "Names").
    Name(usize),
    /// `battery_heat` `times`: an object of day name (`sun`..`sat`) → 0..=1439.
    Times,
}

/// One S.3 field.
#[derive(Debug, Clone, Copy)]
struct Field {
    name: &'static str,
    kind: FieldKind,
    required: bool,
}

const fn req(name: &'static str, kind: FieldKind) -> Field {
    Field { name, kind, required: true }
}
const fn opt(name: &'static str, kind: FieldKind) -> Field {
    Field { name, kind, required: false }
}

use FieldKind as K;

const MINUTES: FieldKind = K::Int(0, MINUTE_MAX);
/// `days` of the Pi's own items: at least one day.
const DAYS: FieldKind = K::Int(1, 127);
/// `days` of the car's schedules: 0 only with `one_time` (checked by the rules).
const CAR_DAYS: FieldKind = K::Int(0, 127);
const NAME: FieldKind = K::Name(payload::NAME_MAX);
/// Deci-°C for 32..=100 °F.
const DC_32_100: FieldKind = K::Int(0, 378);
const DEPARTURE_MODES: &[&str] = &["off", "all", "weekdays"];

const CHARGE_FIELDS: &[Field] = &[
    opt("name", NAME),
    req("days", CAR_DAYS),
    opt("start", MINUTES),
    opt("end", MINUTES),
    req("one_time", K::Bool),
    req("enabled", K::Bool),
    req("lat", K::Int(-LAT, LAT)),
    req("lon", K::Int(-LON, LON)),
];
const PRECOND_FIELDS: &[Field] = &[
    opt("name", NAME),
    req("days", CAR_DAYS),
    req("precondition_time", MINUTES),
    req("one_time", K::Bool),
    req("enabled", K::Bool),
    req("lat", K::Int(-LAT, LAT)),
    req("lon", K::Int(-LON, LON)),
];
const LEGACY_CHARGE_FIELDS: &[Field] = &[req("enabled", K::Bool), req("minutes", MINUTES)];
const LEGACY_DEPARTURE_FIELDS: &[Field] = &[
    req("enabled", K::Bool),
    req("minutes", MINUTES),
    req("precond", K::Enum(DEPARTURE_MODES)),
    req("off_peak", K::Enum(DEPARTURE_MODES)),
    req("off_peak_end", MINUTES),
];
/// `battery_heat` (S.3 v1.2, the Pi's model): no `end`, no `how`.
const BATTERY_HEAT_FIELDS: &[Field] = &[
    opt("name", NAME),
    req("days", DAYS),
    req("start", MINUTES),
    opt("max_minutes", K::Int(5, 120)),
    req("one_time", K::Bool),
    opt("times", K::Times),
    opt("target_dc", DC_32_100),
    opt("start_below_dc", DC_32_100),
    req("enabled", K::Bool),
];
/// The warm-up (`wu`, `warmup-set`).
const WARMUP_FIELDS: &[Field] = &[
    req("on", K::Bool),
    req("mode", K::Enum(&["range", "once"])),
    req("low_dc", K::Int(-289, 267)),
    req("high_dc", K::Int(-262, 378)),
    req("target_dc", DC_32_100),
    req("how", K::Enum(&["manual", "climate", "max"])),
    req("start", MINUTES),
    req("end", MINUTES),
    req("days", DAYS),
];

fn item_fields(item_type: &str) -> Option<&'static [Field]> {
    Some(match item_type {
        "charge" => CHARGE_FIELDS,
        "precond" => PRECOND_FIELDS,
        "legacy_charge" => LEGACY_CHARGE_FIELDS,
        "legacy_departure" => LEGACY_DEPARTURE_FIELDS,
        "battery_heat" => BATTERY_HEAT_FIELDS,
        "warmup" => WARMUP_FIELDS,
        _ => return None,
    })
}

fn check_kind(name: &'static str, kind: FieldKind, v: &Value) -> Result<(), ArgError> {
    match kind {
        K::Int(lo, hi) => match v.as_int() {
            Some(n) if (lo..=hi).contains(&n) => Ok(()),
            Some(_) => Err(bad(name, "out_of_range")),
            None => Err(bad(name, "not_an_integer")),
        },
        K::Bool => v.as_bool().map(|_| ()).ok_or_else(|| bad(name, "not_a_bool")),
        K::Enum(list) => match v.as_str() {
            Some(x) if list.contains(&x) => Ok(()),
            Some(_) => Err(bad(name, "not_in_list")),
            None => Err(bad(name, "not_a_string")),
        },
        K::Name(max) => {
            let s = v.as_str().ok_or_else(|| bad(name, "bad_name"))?;
            encoding::check_name(s, max).map(|_| ()).map_err(|_| bad(name, "bad_name"))
        }
        K::Times => {
            let o = v.as_obj().ok_or_else(|| bad(name, "not_an_object"))?;
            for (k, x) in o.iter() {
                if !DAY_NAMES.contains(&k) {
                    return Err(bad(name, "unknown_day"));
                }
                check_kind(name, MINUTES, x)?;
            }
            Ok(())
        }
    }
}

/// No key outside `fields` and `extra`, then each field (absent = `null`).
fn validate_fields(fields: &[Field], o: &Obj, extra: &[&str]) -> Result<(), ArgError> {
    if let Some(k) = o.keys().find(|k| !fields.iter().any(|f| f.name == *k) && !extra.contains(k)) {
        return Err(bad(k, "unknown_field"));
    }
    for f in fields {
        match o.get_opt(f.name) {
            None if f.required => return Err(bad(f.name, "missing")),
            None => {}
            Some(v) => check_kind(f.name, f.kind, v)?,
        }
    }
    Ok(())
}

/// The rules across an item's fields (S.3):
/// - `charge`: `start` or `end`, not equal; `days` 0 only with `one_time`;
/// - `precond`: `days` 0 only with `one_time`;
/// - `battery_heat`: `target_dc ≥ start_below_dc` when both are present;
/// - `warmup`: `start ≠ end`, `high_dc ≥ low_dc + 27` (5 °F).
fn item_rules(item_type: &str, o: &Obj) -> Result<(), ArgError> {
    let int = |k: &str| o.get_opt(k).and_then(Value::as_int);
    let days_rule = || {
        if int("days") == Some(0) && o.get_opt("one_time").and_then(Value::as_bool) != Some(true) {
            Err(bad("days", "zero_needs_one_time"))
        } else {
            Ok(())
        }
    };
    match item_type {
        "charge" => {
            days_rule()?;
            match (int("start"), int("end")) {
                (None, None) => Err(bad("", "start_or_end_needed")),
                (Some(a), Some(b)) if a == b => Err(bad("end", "equals_start")),
                _ => Ok(()),
            }
        }
        "precond" => days_rule(),
        "battery_heat" => match (int("target_dc"), int("start_below_dc")) {
            (Some(t), Some(s)) if t < s => Err(bad("target_dc", "below_start_below")),
            _ => Ok(()),
        },
        "warmup" => {
            if int("start") == int("end") {
                return Err(bad("end", "equals_start"));
            }
            match (int("low_dc"), int("high_dc")) {
                (Some(l), Some(h)) if h < l + 27 => Err(bad("high_dc", "below_plus_27")),
                _ => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

/// The S.3 fields and rules of one item type, shared by the S command args and
/// the `sched` message items. `extra` are the other keys allowed beside the
/// type's fields (`base_version`, `item`, `type`, or the item's common keys).
pub fn validate_item_fields(item_type: &str, o: &Obj, extra: &[&str]) -> Result<(), ArgError> {
    let fields = item_fields(item_type).ok_or_else(|| bad("type", "not_in_list"))?;
    validate_fields(fields, o, extra)?;
    item_rules(item_type, o)
}

/// S command args only: a `battery_heat` `times` in its canonical form (at least
/// one key, only days set in `days`, no value equal to `start`), so what SM
/// sends is exactly what the Pi stores (`bad_args`, detail `not_normalized`).
fn canonical_times(o: &Obj) -> Result<(), ArgError> {
    let Some(times) = o.get_opt("times").and_then(Value::as_obj) else { return Ok(()) };
    let days = o.get_opt("days").and_then(Value::as_int).unwrap_or(0);
    let start = o.get_opt("start").and_then(Value::as_int);
    let ok = !times.is_empty()
        && times.iter().all(|(k, v)| {
            DAY_NAMES.iter().position(|d| *d == k).is_some_and(|bit| days & (1 << bit) != 0) && v.as_int() != start
        });
    if ok { Ok(()) } else { Err(bad("times", "not_normalized")) }
}

fn validate_item_args(item_type: &str, o: &Obj, extra: &[&str]) -> Result<(), ArgError> {
    validate_item_fields(item_type, o, extra)?;
    if item_type == "battery_heat" {
        canonical_times(o)?;
    }
    Ok(())
}

fn body_of(item_type: &str, o: &Obj) -> Result<ItemBody, ArgError> {
    ItemBody::read(item_type, o).map_err(|_| bad("", "item_fields"))
}

fn base_version(o: &Obj) -> Result<u64, ArgError> {
    Ok(Args(o).int("base_version", 0, MAX_SAFE)? as u64)
}

/// A parsed S command (for the schedule executor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedArgs {
    Add { base_version: u64, body: ItemBody },
    Edit { base_version: u64, item: ItemId, body: ItemBody },
    Delete { base_version: u64, item: ItemId },
    WarmupSet { base_version: u64, body: ItemBody },
}

/// Parse and validate the args of an S verb (`sched-add`, `sched-edit`,
/// `sched-delete`, `warmup-set`). `None` for any other verb.
pub fn sched_args(verb: &str, o: &Obj) -> Option<Result<SchedArgs, ArgError>> {
    Some(match verb {
        "sched-add" => sched_add_parse(o),
        "sched-edit" => sched_edit_parse(o),
        "sched-delete" => sched_delete_parse(o),
        "warmup-set" => warmup_set_parse(o),
        _ => return None,
    })
}

fn sched_add_parse(o: &Obj) -> Result<SchedArgs, ArgError> {
    let ty = Args(o).str_("type")?;
    if !matches!(ty, "charge" | "precond" | "battery_heat") {
        // `sched-add` takes only charge, precond, battery_heat (S.3).
        return Err(bad("type", "not_in_list"));
    }
    validate_item_args(ty, o, &["base_version", "type"])?;
    Ok(SchedArgs::Add { base_version: base_version(o)?, body: body_of(ty, o)? })
}

fn sched_edit_parse(o: &Obj) -> Result<SchedArgs, ArgError> {
    let a = Args(o);
    let item = ItemId::parse(a.str_("item")?).map_err(|_| bad("item", "bad_item_id"))?;
    if item == ItemId::Warmup {
        return Err(bad("item", "use_warmup_set"));
    }
    if a.str_("type")? != item.item_type() {
        return Err(bad("type", "does_not_match_item"));
    }
    validate_item_args(item.item_type(), o, &["base_version", "item", "type"])?;
    Ok(SchedArgs::Edit { base_version: base_version(o)?, item, body: body_of(item.item_type(), o)? })
}

fn sched_delete_parse(o: &Obj) -> Result<SchedArgs, ArgError> {
    let a = Args::new(o, &["base_version", "item"])?;
    let bv = base_version(o)?;
    let item = ItemId::parse(a.str_("item")?).map_err(|_| bad("item", "bad_item_id"))?;
    match item {
        ItemId::Charge(_) | ItemId::Precond(_) | ItemId::BatteryHeat(_) => Ok(SchedArgs::Delete { base_version: bv, item }),
        _ => Err(bad("item", "not_deletable")),
    }
}

fn warmup_set_parse(o: &Obj) -> Result<SchedArgs, ArgError> {
    validate_item_fields("warmup", o, &["base_version"])?;
    Ok(SchedArgs::WarmupSet { base_version: base_version(o)?, body: body_of("warmup", o)? })
}

fn sched_add(o: &Obj) -> Result<(), ArgError> {
    sched_add_parse(o).map(|_| ())
}
fn sched_edit(o: &Obj) -> Result<(), ArgError> {
    sched_edit_parse(o).map(|_| ())
}
fn sched_delete(o: &Obj) -> Result<(), ArgError> {
    sched_delete_parse(o).map(|_| ())
}
fn warmup_set(o: &Obj) -> Result<(), ArgError> {
    warmup_set_parse(o).map(|_| ())
}

// ---------------------------------------------------------------- the table

const fn a(name: &'static str) -> ArgName {
    ArgName { name, required: true }
}
const fn o(name: &'static str) -> ArgName {
    ArgName { name, required: false }
}

const NO_ARGS: &[ArgName] = &[];
const ON: &[ArgName] = &[a("on")];
const PIN: &[ArgName] = &[a("pin")];
const SCHED_ID: &[ArgName] = &[a("sched_id")];
const BATCH: &[ArgName] = &[a("home"), a("work"), a("other")];

macro_rules! row {
    ($verb:expr, $group:ident, $tier:expr, $wake:ident, $win:expr, [$($k:expr),*], $phase:ident, $args:expr, $check:expr) => {
        row!($verb, $group, $tier, $wake, $win, [$($k),*], $phase, $args, $check, Fixed, false)
    };
    ($verb:expr, $group:ident, $tier:expr, $wake:ident, $win:expr, [$($k:expr),*], $phase:ident, $args:expr, $check:expr, $dep:ident) => {
        row!($verb, $group, $tier, $wake, $win, [$($k),*], $phase, $args, $check, $dep, false)
    };
    ($verb:expr, $group:ident, $tier:expr, $wake:ident, $win:expr, [$($k:expr),*], $phase:ident, $args:expr, $check:expr, $dep:ident, $internal:expr) => {
        Row {
            verb: $verb,
            group: Group::$group,
            tier: $tier,
            wake: Wake::$wake,
            window_s: $win,
            state_keys: &[$($k),*],
            phase: Phase::$phase,
            backend: "pi",
            internal: $internal,
            args: $args,
            dep: Dep::$dep,
            check: $check,
        }
    };
}

#[rustfmt::skip]
static ROWS: &[Row] = &[
    row!("wake", Basic, 0, IsWake, 40, ["asleep"], P1, NO_ARGS, none),
    row!("lock", Security, 0, None, 25, ["locked"], P2, NO_ARGS, none),
    row!("unlock", Access, 2, None, 25, ["locked"], P2, NO_ARGS, none),
    row!("auto-secure", Security, 1, None, 40, ["locked", "doors_open"], P3, NO_ARGS, none),
    row!("remote-start", Access, 2, None, 25, ["drive_enabled"], P4, NO_ARGS, none),
    row!("frunk-open", Access, 2, None, 25, ["frunk_open"], P2, NO_ARGS, none),
    row!("trunk-open", Access, 2, None, 25, ["trunk_open"], P2, NO_ARGS, none),
    row!("trunk-close", Access, 1, None, 40, ["trunk_open"], P2, NO_ARGS, none),
    row!("trunk-stop", Access, 0, None, 25, ["trunk_open"], P2, NO_ARGS, none),
    row!("door-open", Access, 2, None, 25, ["doors_open"], P3, &[a("door")], door),
    row!("door-close", Access, 1, None, 40, ["doors_open"], P3, &[a("door")], door),
    row!("tonneau", Access, 2, None, 40, ["tonneau_open"], P3, &[a("action")], tonneau, Tonneau),
    row!("charge-port-open", Charging, 0, IfAsleep, 40, ["charge_port_open"], P1, NO_ARGS, none),
    row!("charge-port-close", Charging, 1, IfAsleep, 40, ["charge_port_open"], P1, NO_ARGS, none),
    row!("charge-cable-unlatch", Charging, 1, IfAsleep, 40, ["cable_latched"], P2, NO_ARGS, none),
    row!("charge-start", Charging, 0, IfAsleep, 40, ["charging"], P1, NO_ARGS, none),
    row!("charge-stop", Charging, 0, IfAsleep, 40, ["charging"], P1, NO_ARGS, none),
    row!("set-charge-limit", Charging, 0, IfAsleep, 40, ["limit_pct"], P1, &[a("pct")], charge_limit),
    row!("set-charging-amps", Charging, 0, IfAsleep, 40, ["amps"], P1, &[a("amps")], charging_amps),
    row!("scheduled-charging", Internal, 0, IfAsleep, 40, ["sched_on"], P3, &[a("enabled"), a("minutes")], scheduled_charging, Fixed, true),
    row!("scheduled-departure", Internal, 0, IfAsleep, 40, ["departure_on"], P3,
        &[a("enabled"), a("minutes"), a("precond"), a("off_peak"), a("off_peak_end")], scheduled_departure, Fixed, true),
    row!("charge-schedule-add", Internal, 0, IfAsleep, 40, [], P1,
        &[a("sched_id"), o("name"), a("days"), o("start"), o("end"), a("lat"), a("lon"), a("enabled"), a("one_time")],
        charge_schedule_add, Fixed, true),
    row!("charge-schedule-remove", Internal, 0, IfAsleep, 40, [], P1, SCHED_ID, schedule_remove, Fixed, true),
    row!("charge-schedule-remove-batch", Internal, 1, IfAsleep, 40, [], P3, BATCH, schedule_remove_batch, Fixed, true),
    row!("climate-on", Comfort, 0, IfAsleep, 40, ["hvac_on"], P1, NO_ARGS, none),
    row!("climate-off", Comfort, 0, IfAsleep, 40, ["hvac_on"], P1, NO_ARGS, none),
    row!("climate-set-temp", Comfort, 0, IfAsleep, 40, ["set_dc"], P1, &[a("driver_dc"), o("passenger_dc")], climate_set_temp),
    row!("defrost-max", Comfort, 0, IfAsleep, 40, ["defrost_on"], P1, ON, on),
    row!("battery-precondition", Comfort, 0, IfAsleep, 75, ["precond_on"], P1, ON, on),
    row!("seat-heater", Comfort, 0, IfAsleep, 40, ["seat_level"], P2, &[a("seat"), a("level")], seat_heater),
    row!("seat-cooler", Comfort, 0, IfAsleep, 40, ["seat_cool"], P2, &[a("seat"), a("level")], seat_cooler),
    row!("auto-seat-climate", Comfort, 0, IfAsleep, 40, ["auto_seat"], P2, &[a("seat"), a("on")], auto_seat_climate),
    row!("steering-heater", Comfort, 0, IfAsleep, 40, ["wheel_heat"], P2, ON, on),
    row!("climate-keeper", Comfort, 1, IfAsleep, 40, ["keeper"], P2, &[a("mode")], climate_keeper, Keeper),
    row!("bioweapon-mode", Comfort, 0, IfAsleep, 40, ["bioweapon"], P3, ON, on),
    row!("cabin-overheat", Comfort, 0, IfAsleep, 40, ["cop"], P2, &[a("on"), a("fan_only")], cabin_overheat),
    row!("cop-temp", Comfort, 0, IfAsleep, 40, ["cop_level"], P3, &[a("level")], cop_temp),
    row!("precondition-schedule-add", Internal, 0, IfAsleep, 40, [], P1,
        &[a("sched_id"), o("name"), a("days"), a("precondition_time"), a("lat"), a("lon"), a("enabled"), a("one_time")],
        precondition_schedule_add, Fixed, true),
    row!("precondition-schedule-remove", Internal, 0, IfAsleep, 40, [], P1, SCHED_ID, schedule_remove, Fixed, true),
    row!("precondition-schedule-remove-batch", Internal, 1, IfAsleep, 40, [], P3, BATCH, schedule_remove_batch, Fixed, true),
    row!("windows-vent", Access, 2, IfAsleep, 40, ["windows_open"], P2, NO_ARGS, none),
    row!("windows-close", Comfort, 0, IfAsleep, 40, ["windows_open"], P2, NO_ARGS, none),
    row!("sunroof", Access, 2, IfAsleep, 40, ["sunroof_pct"], P3, &[a("action")], sunroof, Sunroof),
    row!("sentry-on", Security, 0, IfAsleep, 40, ["sentry_on"], P1, NO_ARGS, none),
    // v1.2: never wakes; asleep it is done/already with nothing sent.
    row!("sentry-off", Security, 2, NoneAlreadyIfAsleep, 40, ["sentry_on"], P1, NO_ARGS, none),
    row!("honk", Alerts, 1, IfAsleep, 25, [], P2, NO_ARGS, none),
    row!("flash", Alerts, 1, IfAsleep, 25, [], P2, NO_ARGS, none),
    row!("homelink", Access, 2, IfAsleep, 40, [], P3, NO_ARGS, none),
    row!("media-toggle", Media, 0, NoneRefusedIfAsleep, 25, [], P3, NO_ARGS, none),
    row!("media-next", Media, 0, NoneRefusedIfAsleep, 25, [], P3, NO_ARGS, none),
    row!("media-prev", Media, 0, NoneRefusedIfAsleep, 25, [], P3, NO_ARGS, none),
    row!("media-fav-next", Media, 0, NoneRefusedIfAsleep, 25, [], P3, NO_ARGS, none),
    row!("media-fav-prev", Media, 0, NoneRefusedIfAsleep, 25, [], P3, NO_ARGS, none),
    row!("volume", Media, 0, NoneRefusedIfAsleep, 25, ["volume"], P3, &[o("abs_x10"), o("delta")], volume, Volume),
    row!("guest-mode", Security, 1, IfAsleep, 40, ["guest_on"], P4, ON, on),
    row!("keep-accessory", Admin, 1, IfAsleep, 40, ["keep_acc"], P1, ON, on),
    row!("low-power-mode", Admin, 1, IfAsleep, 40, ["low_power"], P4, ON, on),
    row!("speed-limit-set", Admin, 1, IfAsleep, 40, ["limit_mph"], P4, &[a("mph")], speed_limit_set),
    row!("speed-limit-activate", Admin, 2, IfAsleep, 40, ["limit_on"], P4, PIN, pin_only),
    row!("speed-limit-deactivate", Admin, 2, IfAsleep, 40, ["limit_on"], P4, PIN, pin_only),
    row!("speed-limit-clear-pin", Admin, 2, IfAsleep, 40, [], P4, PIN, pin_only),
    row!("valet-mode", Admin, 2, IfAsleep, 40, ["valet_on"], P4, &[a("on"), o("pin")], valet_mode),
    row!("valet-reset-pin", Admin, 2, IfAsleep, 40, [], P4, NO_ARGS, none),
    row!("pin-to-drive", Security, 2, IfAsleep, 40, ["p2d_on"], P4, &[a("on"), a("pin")], pin_to_drive),
    row!("pin-to-drive-reset", Security, 2, IfAsleep, 40, ["p2d_on"], P4, NO_ARGS, none),
    row!("sw-update-schedule", Software, 2, IfAsleep, 40, ["update_state"], P4, &[a("offset_s")], sw_update_schedule),
    row!("sw-update-cancel", Software, 1, IfAsleep, 40, ["update_state"], P4, NO_ARGS, none),
    row!("set-vehicle-name", Admin, 1, IfAsleep, 40, [], P4, &[a("name")], set_vehicle_name),
    row!("key-add", Admin, 2, None, 90, [], P4, &[a("pub"), a("role"), a("form")], key_add),
    row!("key-remove", Admin, 2, None, 40, [], P4, &[a("pub")], key_remove),
    row!("key-temporary", Admin, 2, None, 90, [], P4, &[a("pub"), a("seconds"), a("role"), a("form")], key_temporary),
    row!("sched-add", Schedules, 0, IfAsleep, 75, [], PS, NO_ARGS, sched_add, SchedAdd),
    row!("sched-edit", Schedules, 1, IfAsleep, 75, [], PS, NO_ARGS, sched_edit, SchedEdit),
    row!("sched-delete", Schedules, 1, IfAsleep, 75, [], PS, NO_ARGS, sched_delete, SchedDelete),
    row!("warmup-set", Schedules, 1, None, 25, [], PS, NO_ARGS, warmup_set, WarmupSet),
    row!("warmup-test-start", Comfort, 0, IfAsleep, 75, ["warmup_state"], PS, NO_ARGS, none),
    row!("warmup-test-stop", Comfort, 0, NoneAlreadyIfAsleep, 40, ["warmup_state"], PS, NO_ARGS, none),
    row!("ping", System, 0, NotApplicable, 25, [], P1, NO_ARGS, none),
    row!("cancel", System, 0, NotApplicable, 25, [], P1, &[o("ids"), o("all")], cancel),
    row!("log-sync", System, 0, NotApplicable, 25, [], P1, &[a("from_n")], log_sync),
    // v1.3.6: "send every log now" (docs/sentry-usb-logs.md section 6).
    row!("log-push-now", System, 0, NotApplicable, 25, [], P2, NO_ARGS, none),
    row!("rotate-key", System, 2, NotApplicable, 60, [], P1, &[a("new_pub"), a("new_kid")], rotate_key),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{ParseOptions, parse_object};

    fn obj(s: &str) -> Obj {
        parse_object(s.as_bytes(), &ParseOptions::PAYLOAD).unwrap()
    }

    fn row(v: &str) -> &'static Row {
        match lookup(v) {
            Lookup::Row(r) | Lookup::Internal(r) => r,
            other => panic!("{v}: {other:?}"),
        }
    }

    fn ok(v: &str, a: &str) -> Resolved {
        row(v).resolve(&obj(a)).unwrap_or_else(|e| panic!("{v} {a}: {e}"))
    }

    fn bad(v: &str, a: &str) {
        assert!(row(v).check_args(&obj(a)).is_err(), "{v} {a} should be bad_args");
    }

    #[test]
    fn verbs_are_unique_and_windows_bounded() {
        let mut seen = std::collections::BTreeSet::new();
        for r in rows() {
            assert!(seen.insert(r.verb), "duplicate {}", r.verb);
            assert!(r.window_s > 0 && r.window_s <= 120, "{}", r.verb);
            assert!(!BLOCK.contains(&r.verb) && !RESERVED.contains(&r.verb));
            assert_eq!(r.backend, "pi");
        }
        assert_eq!(rows().len(), 82);
        assert_eq!(wire_verbs().count(), 74);
    }

    #[test]
    fn t2_rows_match_the_notes() {
        let mut t2 = Vec::new();
        for r in wire_verbs() {
            if r.tier == 2 {
                t2.push(r.verb);
            }
        }
        let mut want = T2_ROWS.to_vec();
        want.sort_unstable();
        t2.sort_unstable();
        assert_eq!(t2, want);
    }

    #[test]
    fn arg_dependent_columns() {
        assert_eq!(ok("tonneau", r#"{"action":"open"}"#).tier, 2);
        assert!(ok("tonneau", r#"{"action":"open"}"#).opening);
        assert_eq!(ok("tonneau", r#"{"action":"close"}"#).tier, 1);
        assert_eq!(ok("tonneau", r#"{"action":"stop"}"#).tier, 0);
        let s = ok("sunroof", r#"{"action":"vent"}"#);
        assert_eq!((s.tier, s.group, s.opening), (2, Group::Access, true));
        let s = ok("sunroof", r#"{"action":"close"}"#);
        assert_eq!((s.tier, s.group, s.opening), (0, Group::Comfort, false));
        assert_eq!(ok("climate-keeper", r#"{"mode":"dog"}"#).tier, 1);
        assert_eq!(ok("climate-keeper", r#"{"mode":"camp"}"#).tier, 0);
        let bh = r#"{"base_version":3,"type":"battery_heat","days":127,"start":300,"one_time":false,"enabled":false}"#;
        let r = ok("sched-add", bh);
        assert!(r.pi_only && r.park_exempt() && r.wake == Wake::None && r.tier == 0 && r.est_ms().is_none());
        let r = ok("sched-edit", &bh.replace(r#""type""#, r#""item":"bh-1765380000","type""#));
        assert!(r.pi_only && r.tier == 1);
        let ch = r#"{"base_version":3,"item":"ch-1765300000","type":"charge","days":62,"start":120,"one_time":false,"enabled":true,"lat":-1,"lon":2}"#;
        let r = ok("sched-edit", ch);
        assert!(!r.pi_only && !r.park_exempt() && r.wake == Wake::IfAsleep && r.tier == 0);
        assert_eq!(r.est_ms(), Some(EST_INFOTAINMENT_MS));
        assert_eq!(ok("sched-edit", &ch.replace("true", "false")).tier, 1);
        assert!(ok("sched-delete", r#"{"base_version":1,"item":"bh-1"}"#).pi_only);
        let r = ok("sched-delete", r#"{"base_version":1,"item":"pc-5"}"#);
        assert!(!r.pi_only && r.tier == 1 && r.wake == Wake::IfAsleep);
        let w = r#"{"base_version":0,"on":true,"mode":"range","low_dc":-50,"high_dc":50,"target_dc":156,"how":"manual","start":240,"end":420,"days":127}"#;
        let r = ok("warmup-set", w);
        assert!(r.pi_only && r.tier == 0 && r.park_exempt() && r.wake == Wake::None);
        assert_eq!(ok("warmup-set", &w.replace("true", "false")).tier, 1);
        assert!(ok("wake", "{}").park_exempt());
        assert!(ok("ping", "{}").park_exempt());
        assert!(!ok("lock", "{}").park_exempt());
        assert!(!ok("warmup-test-start", "{}").park_exempt());
        // Resend classes (I.5): every powered motion is `once`.
        assert_eq!(ok("charge-port-close", "{}").resend, Resend::Once);
        assert_eq!(ok("charge-port-open", "{}").resend, Resend::Safe);
        assert_eq!(ok("tonneau", r#"{"action":"stop"}"#).resend, Resend::Safe);
        assert_eq!(ok("tonneau", r#"{"action":"close"}"#).resend, Resend::Once);
        assert_eq!(ok("volume", r#"{"delta":1}"#).resend, Resend::Once);
        assert_eq!(ok("volume", r#"{"abs_x10":3}"#).resend, Resend::Safe);
        assert_eq!(ok("sentry-off", "{}").wake, Wake::NoneAlreadyIfAsleep);
        assert_eq!(ok("sentry-off", "{}").est_ms(), Some(EST_INFOTAINMENT_MS));
        assert_eq!(ok("lock", "{}").est_ms(), Some(EST_VCSEC_MS));
    }

    #[test]
    fn cable_checks() {
        assert_eq!(cable_check("charge-port-open", Some("Disconnected")), None);
        assert_eq!(cable_check("charge-port-open", Some("Charging")), Some("precondition"));
        assert_eq!(cable_check("charge-port-open", None), Some("precondition"));
        assert_eq!(cable_check("charge-cable-unlatch", Some("Stopped")), None);
        assert_eq!(cable_check("charge-cable-unlatch", Some("Disconnected")), Some("precondition"));
        assert_eq!(cable_check("charge-port-close", None), None);
    }

    #[test]
    fn lookups() {
        for b in BLOCK {
            assert!(matches!(lookup(b), Lookup::Blocked));
        }
        for r in RESERVED {
            assert!(matches!(lookup(r), Lookup::Reserved));
        }
        assert!(matches!(lookup("charge-schedule-add"), Lookup::Internal(_)));
        assert!(matches!(lookup("nearby-chargers"), Lookup::Reserved));
        assert!(matches!(lookup("Lock"), Lookup::Unknown));
        assert!(admin_only_verb("remote-start") && admin_only_verb("key-add") && admin_only_verb("ping"));
        assert!(admin_only_verb("sw-update-cancel") && admin_only_verb("pin-to-drive"));
        assert!(!admin_only_verb("unlock") && !admin_only_verb("guest-mode") && !admin_only_verb("scheduled-charging"));
    }

    #[test]
    fn e3_range_edges() {
        ok("set-charge-limit", r#"{"pct":50}"#);
        ok("set-charge-limit", r#"{"pct":100}"#);
        bad("set-charge-limit", r#"{"pct":49}"#);
        bad("set-charge-limit", r#"{"pct":101}"#);
        bad("set-charge-limit", r#"{"pct":80,"x":1}"#);
        bad("set-charge-limit", r#"{"pct":"80"}"#);
        bad("set-charge-limit", "{}");
        ok("climate-set-temp", r#"{"driver_dc":150,"passenger_dc":280}"#);
        bad("climate-set-temp", r#"{"driver_dc":149}"#);
        bad("climate-set-temp", r#"{"driver_dc":281}"#);
        ok("set-charging-amps", r#"{"amps":1}"#);
        ok("set-charging-amps", r#"{"amps":80}"#);
        bad("set-charging-amps", r#"{"amps":0}"#);
        bad("set-charging-amps", r#"{"amps":81}"#);
        ok("speed-limit-set", r#"{"mph":50}"#);
        bad("speed-limit-set", r#"{"mph":121}"#);
        ok("set-vehicle-name", &format!(r#"{{"name":"{}"}}"#, "a".repeat(20)));
        bad("set-vehicle-name", &format!(r#"{{"name":"{}"}}"#, "a".repeat(21)));
        bad("set-vehicle-name", r#"{"name":"a\u202eb"}"#);
        bad("set-vehicle-name", r#"{"name":"   "}"#);
        ok("defrost-max", r#"{"on":false}"#);
        bad("defrost-max", r#"{"on":0}"#);
        ok("volume", r#"{"delta":-1}"#);
        bad("volume", r#"{"delta":0}"#);
        bad("volume", r#"{"delta":1,"abs_x10":3}"#);
        bad("volume", "{}");
        ok("valet-mode", r#"{"on":false}"#);
        bad("valet-mode", r#"{"on":true}"#);
        bad("valet-mode", r#"{"on":true,"pin":"12a4"}"#);
        ok("cancel", r#"{"all":true}"#);
        bad("cancel", r#"{"all":false}"#);
        bad("cancel", r#"{"ids":[]}"#);
        ok("cancel", r#"{"ids":["01JF3Q8V7Y5K2M9N4P6R8T0W2X"]}"#);
        bad("cancel", r#"{"ids":["01jf3q8v7y5k2m9n4p6r8t0w2x"]}"#);
        bad("log-sync", r#"{"from_n":0}"#);
        bad("key-add", r#"{"pub":"AA","role":"owner","form":"cloud_key"}"#);
        ok("door-open", r#"{"door":"driver_rear"}"#);
        bad("door-open", r#"{"door":"rl"}"#);
        ok("charge-schedule-add", r#"{"sched_id":"18446744073709551615","name":"Home","days":1,"start":5,"lat":0,"lon":0,"enabled":true,"one_time":false}"#);
        bad("charge-schedule-add", r#"{"sched_id":"0","days":1,"start":5,"lat":0,"lon":0,"enabled":true,"one_time":false}"#);
        bad("charge-schedule-add", r#"{"sched_id":"18446744073709551616","days":1,"start":5,"lat":0,"lon":0,"enabled":true,"one_time":false}"#);
        bad("charge-schedule-add", r#"{"sched_id":"5","days":0,"start":5,"lat":0,"lon":0,"enabled":true,"one_time":false}"#);
        ok("charge-schedule-add", r#"{"sched_id":"5","days":0,"start":5,"lat":0,"lon":0,"enabled":true,"one_time":true}"#);
        bad("charge-schedule-remove", r#"{"sched_id":"0"}"#);
        bad("charge-schedule-remove-batch", r#"{"home":false,"work":false,"other":false}"#);
    }

    #[test]
    fn s3_edges() {
        let w = |l: i64, h: i64| {
            format!(r#"{{"base_version":0,"on":true,"mode":"range","low_dc":{l},"high_dc":{h},"target_dc":156,"how":"manual","start":240,"end":420,"days":127}}"#)
        };
        ok("warmup-set", &w(-289, -262));
        bad("warmup-set", &w(-290, 0));
        bad("warmup-set", &w(0, 379));
        bad("warmup-set", &w(0, 26));
        ok("warmup-set", &w(0, 27));
        bad("warmup-set", &w(0, 50).replace("manual", "battery"));
        let bh = |extra: &str| {
            format!(r#"{{"base_version":0,"type":"battery_heat","days":65,"start":300,"one_time":false,"enabled":true{extra}}}"#)
        };
        ok("sched-add", &bh(""));
        ok("sched-add", &bh(r#","times":{"sun":420},"max_minutes":5,"target_dc":100,"start_below_dc":100"#));
        bad("sched-add", &bh(r#","times":{"mon":420}"#)); // a day not in `days`
        bad("sched-add", &bh(r#","times":{"sun":300}"#)); // equal to start
        bad("sched-add", &bh(r#","times":{}"#));
        bad("sched-add", &bh(r#","max_minutes":4"#));
        bad("sched-add", &bh(r#","target_dc":10,"start_below_dc":11"#));
        bad("sched-add", &bh(r#","end":360"#));
        bad("sched-edit", r#"{"base_version":0,"item":"wu","type":"warmup","on":true}"#);
        bad("sched-edit", r#"{"base_version":0,"item":"ch-5","type":"battery_heat","days":1,"start":1,"one_time":false,"enabled":true}"#);
        bad("sched-delete", r#"{"base_version":0,"item":"lc"}"#);
        bad("sched-delete", r#"{"base_version":0,"item":"ch-01"}"#);
        bad("sched-add", r#"{"base_version":0,"type":"legacy_charge","enabled":true,"minutes":1}"#);
        bad("sched-add", r#"{"base_version":0,"type":"charge","days":1,"one_time":false,"enabled":true,"lat":0,"lon":0}"#);
        ok("sched-edit", r#"{"base_version":0,"item":"lc","type":"legacy_charge","enabled":true,"minutes":1439}"#);
        bad("sched-edit", r#"{"base_version":0,"item":"lc","type":"legacy_charge","enabled":true,"minutes":1440}"#);
        // Names: 40 scalar values as received.
        let name = |n: &str| format!(r#"{{"base_version":0,"type":"charge","name":"{n}","days":1,"start":5,"one_time":false,"enabled":true,"lat":0,"lon":0}}"#);
        ok("sched-add", &name(&"a".repeat(40)));
        bad("sched-add", &name(&"a".repeat(41)));
    }
}
