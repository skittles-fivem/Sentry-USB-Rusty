//! The E.3 verb table as data, with the arg-dependent columns (`tier`, `group`,
//! `wake`, Pi-only, Park exemption, opening verbs) and the per-verb args
//! validators of E.3 and S.3.
//!
//! Every row of E.3 is here, including the internal schedule builders (which
//! are never wire verbs: an envelope naming one is `unknown_verb`). The BLOCK
//! names and the reserved L names are kept out of the table and refused by
//! [`lookup`].

use crate::encoding::{self, ItemId, Ulid};
use crate::json::{MAX_SAFE, Obj, Value};
use crate::keys::{KeyRole, PublicKey};
use crate::payload::{self, DepartureMode, How, ItemBody};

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
    /// The groups the Pi's allow list can switch (I.7), in that order.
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
}

/// E.3 wake column (the Pi's own table, I.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// The `wake` verb itself.
    IsWake,
    /// VCSEC only; works asleep, never wakes.
    None,
    /// Never wakes; refused `precondition` while the car is asleep (media rows).
    NoneRefuseAsleep,
    /// Wake first when BCS reports asleep.
    IfAsleep,
    /// No car involved: system verbs ("—") and the Pi-only cases.
    NoCar,
}

impl Wake {
    pub fn as_str(self) -> &'static str {
        match self {
            Wake::IsWake => "is_wake",
            Wake::None => "none",
            Wake::NoneRefuseAsleep => "none_refuse_asleep",
            Wake::IfAsleep => "if_asleep",
            Wake::NoCar => "no_car",
        }
    }
}

/// E.1 phase column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    P1,
    P2,
    P3,
    P4,
    PS,
}

/// The columns that depend on args (E.3 intro).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dep {
    Fixed,
    /// open T2 / close T1 / stop T0; opening when open.
    Tonneau,
    /// vent/open T2 access, close T0 comfort; opening when vent/open.
    Sunroof,
    /// `dog` T1, else T0.
    Keeper,
    /// wake and Pi-only by `type`.
    SchedAdd,
    /// as SchedAdd, and T1 when `enabled` is false.
    SchedEdit,
    /// wake and Pi-only by the `item` prefix.
    SchedDelete,
    /// T1 when `on` is false.
    WarmupSet,
}

/// One E.3 row.
pub struct Row {
    pub verb: &'static str,
    /// The group (for `sunroof`, the open/vent group; see [`Resolved`]).
    pub group: Group,
    /// The tier with no args dependency (for the arg-dependent rows, the
    /// lowest; see [`Resolved`]).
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
    dep: Dep,
    args: fn(&Obj) -> Result<(), ArgError>,
}

impl std::fmt::Debug for Row {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Row({})", self.verb)
    }
}

impl Row {
    /// Validate `args` exactly per E.3 / S.3 (unknown key → error).
    pub fn check_args(&self, args: &Obj) -> Result<(), ArgError> {
        (self.args)(args)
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
        };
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
            }
            Dep::Sunroof => {
                let act = a.str_("action")?;
                if act == "close" {
                    r.tier = 0;
                    r.group = Group::Comfort;
                    r.opening = false;
                } else {
                    r.tier = 2;
                    r.group = Group::Access;
                    r.opening = true;
                }
            }
            Dep::Keeper => r.tier = if a.str_("mode")? == "dog" { 1 } else { 0 },
            Dep::SchedAdd | Dep::SchedEdit => {
                if a.str_("type")? == "battery_heat" {
                    r.pi_only = true;
                    r.wake = Wake::NoCar;
                }
                if self.dep == Dep::SchedEdit && !a.bool_("enabled")? {
                    r.tier = 1;
                }
            }
            Dep::SchedDelete => {
                if matches!(ItemId::parse(a.str_("item")?), Ok(ItemId::BatteryHeat(_))) {
                    r.pi_only = true;
                    r.wake = Wake::NoCar;
                }
            }
            Dep::WarmupSet => {
                r.pi_only = true;
                r.wake = Wake::NoCar;
                if !a.bool_("on")? {
                    r.tier = 1;
                }
            }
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
    /// `wake(verb, args)`.
    pub wake: Wake,
    /// E.1 Pi-only: changes only Pi data, no BLE send.
    pub pi_only: bool,
    /// I.4 opening verb (counts against the opening cap).
    pub opening: bool,
}

impl Resolved {
    /// E.2: exempt from the Park gate (`wake`, the system verbs, the Pi-only cases).
    pub fn park_exempt(&self) -> bool {
        self.row.verb == "wake" || self.row.is_system() || self.pi_only
    }

    /// A car verb: makes a BLE send (not a system verb, not a Pi-only case).
    pub fn touches_car(&self) -> bool {
        !self.row.is_system() && !self.pi_only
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
pub const RESERVED: &[&str] = &["navigation-share", "boombox", "calendar-sync"];

/// The system verbs (E.4): SM issues them itself.
pub const SYSTEM: &[&str] = &["ping", "cancel", "log-sync", "rotate-key"];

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

/// The S edits of I.4 (30/h).
pub const S_EDITS: &[&str] = &["sched-add", "sched-edit", "sched-delete", "warmup-set"];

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

/// The verbs this build reports as supported until the S questions are
/// answered: every wire verb except the S verbs (`sched-*`, `warmup-*`).
// SPEC-Q2..Q18: S.3 says the Pi branch wins for battery_heat and warmup; until the
// differences are settled the Pi does not offer any S verb (questions doc intro).
pub fn supported_v1(row: &Row) -> bool {
    !row.internal && row.phase != Phase::PS
}

/// Every wire verb (tests).
pub fn supported_all(row: &Row) -> bool {
    !row.internal
}

// ---------------------------------------------------------------- args

/// Why `args` was refused (`bad_args`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArgError {
    #[error("unknown args key {0:?}")]
    Unknown(String),
    #[error("args key {0}: missing")]
    Missing(&'static str),
    #[error("args key {0}: wrong JSON type")]
    Type(&'static str),
    #[error("args key {0}: out of range or not an allowed value")]
    Range(&'static str),
    #[error("{0}")]
    Rule(&'static str),
}

/// Typed access to an args object. Absent and `null` are the same (D.1).
#[derive(Clone, Copy)]
struct Args<'a>(&'a Obj);

impl<'a> Args<'a> {
    /// Unknown keys first (D.1: refused, `bad_args`).
    fn new(o: &'a Obj, allowed: &[&str]) -> Result<Self, ArgError> {
        o.only_keys(allowed).map_err(ArgError::Unknown)?;
        Ok(Args(o))
    }
    fn has(&self, k: &str) -> bool {
        self.0.get_opt(k).is_some()
    }
    fn val(&self, k: &'static str) -> Result<&'a Value, ArgError> {
        self.0.get_opt(k).ok_or(ArgError::Missing(k))
    }
    fn int(&self, k: &'static str, lo: i64, hi: i64) -> Result<i64, ArgError> {
        let v = self.val(k)?.as_int().ok_or(ArgError::Type(k))?;
        if (lo..=hi).contains(&v) { Ok(v) } else { Err(ArgError::Range(k)) }
    }
    fn opt_int(&self, k: &'static str, lo: i64, hi: i64) -> Result<Option<i64>, ArgError> {
        if self.has(k) { self.int(k, lo, hi).map(Some) } else { Ok(None) }
    }
    /// JSON `true`/`false` only (never 0/1).
    fn bool_(&self, k: &'static str) -> Result<bool, ArgError> {
        self.val(k)?.as_bool().ok_or(ArgError::Type(k))
    }
    fn str_(&self, k: &'static str) -> Result<&'a str, ArgError> {
        self.val(k)?.as_str().ok_or(ArgError::Type(k))
    }
    fn enum_(&self, k: &'static str, allowed: &[&str]) -> Result<&'a str, ArgError> {
        let s = self.str_(k)?;
        if allowed.contains(&s) { Ok(s) } else { Err(ArgError::Range(k)) }
    }
    fn pin(&self, k: &'static str) -> Result<(), ArgError> {
        let s = self.str_(k)?;
        if s.len() == 4 && s.bytes().all(|c| c.is_ascii_digit()) { Ok(()) } else { Err(ArgError::Range(k)) }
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

fn door(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["door"])?.enum_("door", &["fl", "fr", "rl", "rr"]).map(|_| ())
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
    // E.3: the Pi's range is 1..=80 (SM checks the car's live max).
    Args::new(o, &["amps"])?.int("amps", 1, 80).map(|_| ())
}

fn scheduled_charging(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["enabled", "minutes"])?;
    a.bool_("enabled")?;
    a.int("minutes", 0, MINUTE_MAX)?;
    Ok(())
}

const DEPARTURE_MODES: &[&str] = &["off", "all", "weekdays"];

fn scheduled_departure(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["enabled", "minutes", "precond", "off_peak", "off_peak_end"])?;
    a.bool_("enabled")?;
    a.int("minutes", 0, MINUTE_MAX)?;
    a.enum_("precond", DEPARTURE_MODES)?;
    a.enum_("off_peak", DEPARTURE_MODES)?;
    a.int("off_peak_end", 0, MINUTE_MAX)?;
    Ok(())
}

fn sched_id(a: &Args<'_>, allow_zero: bool) -> Result<u64, ArgError> {
    let id = encoding::parse_sched_id(a.str_("sched_id")?).map_err(|_| ArgError::Range("sched_id"))?;
    if id == 0 && !allow_zero {
        return Err(ArgError::Range("sched_id"));
    }
    Ok(id)
}

// SPEC-Q20: the internal builders take exactly the E.3 fields (no `name`;
// `precondition-schedule-add` has no `start`/`end`). They are never wire verbs.
fn charge_schedule_add(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["sched_id", "days", "start", "end", "lat", "lon", "enabled", "one_time"])?;
    sched_id(&a, true)?;
    a.int("days", 1, 127)?;
    a.opt_int("start", 0, MINUTE_MAX)?;
    a.opt_int("end", 0, MINUTE_MAX)?;
    a.int("lat", -LAT, LAT)?;
    a.int("lon", -LON, LON)?;
    a.bool_("enabled")?;
    a.bool_("one_time")?;
    Ok(())
}

fn precondition_schedule_add(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["sched_id", "days", "precondition_time", "lat", "lon", "enabled", "one_time"])?;
    sched_id(&a, true)?;
    a.int("days", 1, 127)?;
    a.int("precondition_time", 0, MINUTE_MAX)?;
    a.int("lat", -LAT, LAT)?;
    a.int("lon", -LON, LON)?;
    a.bool_("enabled")?;
    a.bool_("one_time")?;
    Ok(())
}

fn schedule_remove(o: &Obj) -> Result<(), ArgError> {
    sched_id(&Args::new(o, &["sched_id"])?, false).map(|_| ())
}

fn schedule_remove_batch(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["home", "work", "other"])?;
    let (h, w, x) = (a.bool_("home")?, a.bool_("work")?, a.bool_("other")?);
    if !(h || w || x) {
        return Err(ArgError::Rule("at least one of home, work, other must be true"));
    }
    Ok(())
}

fn nearby_chargers(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["count", "radius_km"])?;
    a.int("count", 1, 10)?;
    a.int("radius_km", 1, 200)?;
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
    match (a.has("abs_x10"), a.has("delta")) {
        (true, false) => a.int("abs_x10", 0, 110).map(|_| ()),
        (false, true) => match a.int("delta", -1, 1)? {
            0 => Err(ArgError::Range("delta")),
            _ => Ok(()),
        },
        _ => Err(ArgError::Rule("exactly one of abs_x10, delta")),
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
    encoding::check_name(a.str_("name")?, 20).map_err(|_| ArgError::Range("name"))?;
    Ok(())
}

/// `pub`: base64url of a 65-byte uncompressed SEC1 P-256 point on the curve.
fn p256_pub(a: &Args<'_>) -> Result<(), ArgError> {
    let b = encoding::b64url_decode(a.str_("pub")?).map_err(|_| ArgError::Range("pub"))?;
    if b.len() != 65 || b[0] != 0x04 || p256::PublicKey::from_sec1_bytes(&b).is_err() {
        return Err(ArgError::Range("pub"));
    }
    Ok(())
}

fn key_add(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["pub", "role"])?;
    p256_pub(&a)?;
    // Never owner (nor FM): those are the BLOCK args case of E.3.
    a.enum_("role", &["driver", "charging_manager", "vehicle_monitor"])?;
    Ok(())
}

fn key_remove(o: &Obj) -> Result<(), ArgError> {
    p256_pub(&Args::new(o, &["pub"])?)
}

fn key_temporary(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["pub", "seconds"])?;
    p256_pub(&a)?;
    a.int("seconds", 60, 604_800)?;
    Ok(())
}

fn cancel(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["ids", "all"])?;
    match (a.has("ids"), a.has("all")) {
        (true, false) => {
            let ids = a.val("ids")?.as_arr().ok_or(ArgError::Type("ids"))?;
            if ids.is_empty() || ids.len() > 32 {
                return Err(ArgError::Range("ids"));
            }
            for v in ids {
                Ulid::parse(v.as_str().ok_or(ArgError::Type("ids"))?).map_err(|_| ArgError::Range("ids"))?;
            }
            Ok(())
        }
        (false, true) => {
            if a.bool_("all")? { Ok(()) } else { Err(ArgError::Range("all")) }
        }
        _ => Err(ArgError::Rule("exactly one of ids, all")),
    }
}

fn log_sync(o: &Obj) -> Result<(), ArgError> {
    Args::new(o, &["from_n"])?.int("from_n", 1, MAX_SAFE).map(|_| ())
}

fn rotate_key(o: &Obj) -> Result<(), ArgError> {
    let a = Args::new(o, &["new_pub", "new_kid"])?;
    let k = PublicKey::parse_text(a.str_("new_pub")?, KeyRole::SentryMate).map_err(|_| ArgError::Range("new_pub"))?;
    let kid = a.str_("new_kid")?;
    if !encoding::is_hex_lower(kid, 16) || kid != k.kid() {
        return Err(ArgError::Range("new_kid"));
    }
    Ok(())
}

// ---------------------------------------------------------------- S.3 args

/// S.3 fields per item type, as `args` keys.
fn sched_fields(ty: &str) -> Option<&'static [&'static str]> {
    Some(match ty {
        "charge" => &["name", "days", "start", "end", "one_time", "enabled", "lat", "lon"],
        "precond" => &["name", "days", "precondition_time", "one_time", "enabled", "lat", "lon"],
        "legacy_charge" => &["enabled", "minutes"],
        "legacy_departure" => &["enabled", "minutes", "precond", "off_peak", "off_peak_end"],
        "battery_heat" => &["name", "days", "start", "end", "how", "enabled"],
        _ => return None,
    })
}

fn minute(a: &Args<'_>, k: &'static str) -> Result<u16, ArgError> {
    Ok(a.int(k, 0, MINUTE_MAX)? as u16)
}

fn opt_minute(a: &Args<'_>, k: &'static str) -> Result<Option<u16>, ArgError> {
    Ok(a.opt_int(k, 0, MINUTE_MAX)?.map(|v| v as u16))
}

fn days(a: &Args<'_>) -> Result<u8, ArgError> {
    Ok(a.int("days", 1, 127)? as u8)
}

/// Optional S.3 name: 1..=32 scalar values after NFC, `set-vehicle-name` rules.
fn opt_name(a: &Args<'_>) -> Result<Option<String>, ArgError> {
    if !a.has("name") {
        return Ok(None);
    }
    encoding::check_name(a.str_("name")?, payload::NAME_MAX)
        .map(Some)
        .map_err(|_| ArgError::Range("name"))
}

fn how(a: &Args<'_>) -> Result<How, ArgError> {
    How::parse(a.str_("how")?).ok_or(ArgError::Range("how"))
}

fn departure(a: &Args<'_>, k: &'static str) -> Result<DepartureMode, ArgError> {
    DepartureMode::parse(a.str_(k)?).ok_or(ArgError::Range(k))
}

fn body_rule(b: ItemBody) -> Result<ItemBody, ArgError> {
    b.validate().map_err(|e| match e {
        payload::PayloadError::Rule(r) => ArgError::Rule(r),
        payload::PayloadError::Range(k) | payload::PayloadError::Field(k) => ArgError::Range(k),
        payload::PayloadError::Json(_) => ArgError::Rule("json"),
    })?;
    Ok(b)
}

/// The S.3 fields of `ty` from `args` (whose unknown keys were already refused),
/// as the item body the Pi would store.
fn item_body(ty: &str, a: &Args<'_>) -> Result<ItemBody, ArgError> {
    let lat = || a.int("lat", -LAT, LAT);
    let lon = || a.int("lon", -LON, LON);
    let b = match ty {
        "charge" => ItemBody::Charge {
            name: opt_name(a)?,
            days: days(a)?,
            start: opt_minute(a, "start")?,
            end: opt_minute(a, "end")?,
            one_time: a.bool_("one_time")?,
            enabled: a.bool_("enabled")?,
            lat: lat()?,
            lon: lon()?,
        },
        "precond" => ItemBody::Precond {
            name: opt_name(a)?,
            days: days(a)?,
            precondition_time: minute(a, "precondition_time")?,
            one_time: a.bool_("one_time")?,
            enabled: a.bool_("enabled")?,
            lat: lat()?,
            lon: lon()?,
        },
        "legacy_charge" => ItemBody::LegacyCharge { enabled: a.bool_("enabled")?, minutes: minute(a, "minutes")? },
        "legacy_departure" => ItemBody::LegacyDeparture {
            enabled: a.bool_("enabled")?,
            minutes: minute(a, "minutes")?,
            precond: departure(a, "precond")?,
            off_peak: departure(a, "off_peak")?,
            off_peak_end: minute(a, "off_peak_end")?,
        },
        // SPEC-Q2..Q8: the spec's v1 battery_heat row.
        "battery_heat" => ItemBody::BatteryHeat {
            name: opt_name(a)?,
            days: days(a)?,
            start: minute(a, "start")?,
            end: minute(a, "end")?,
            how: how(a)?,
            enabled: a.bool_("enabled")?,
        },
        _ => return Err(ArgError::Range("type")),
    };
    body_rule(b)
}

fn keys_with(common: &[&'static str], ty: &str) -> Result<Vec<&'static str>, ArgError> {
    let mut k = common.to_vec();
    k.extend_from_slice(sched_fields(ty).ok_or(ArgError::Range("type"))?);
    Ok(k)
}

fn base_version(a: &Args<'_>) -> Result<u64, ArgError> {
    Ok(a.int("base_version", 0, MAX_SAFE)? as u64)
}

/// The type named by `args.type` (before the unknown-key check, which needs it).
fn type_of(o: &Obj) -> Result<&str, ArgError> {
    o.get_opt("type").ok_or(ArgError::Missing("type"))?.as_str().ok_or(ArgError::Type("type"))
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
    let ty = type_of(o)?;
    if !matches!(ty, "charge" | "precond" | "battery_heat") {
        // `sched-add` takes only charge, precond, battery_heat (S.3).
        return Err(ArgError::Range("type"));
    }
    let a = Args::new(o, &keys_with(&["base_version", "type"], ty)?)?;
    Ok(SchedArgs::Add { base_version: base_version(&a)?, body: item_body(ty, &a)? })
}

fn sched_edit_parse(o: &Obj) -> Result<SchedArgs, ArgError> {
    let ty = type_of(o)?;
    let a = Args::new(o, &keys_with(&["base_version", "item", "type"], ty)?)?;
    let bv = base_version(&a)?;
    let item = ItemId::parse(a.str_("item")?).map_err(|_| ArgError::Range("item"))?;
    if item == ItemId::Warmup {
        return Err(ArgError::Rule("wu is changed with warmup-set"));
    }
    let body = item_body(ty, &a)?;
    if !body.matches_id(&item) {
        return Err(ArgError::Rule("type does not match the item id"));
    }
    Ok(SchedArgs::Edit { base_version: bv, item, body })
}

fn sched_delete_parse(o: &Obj) -> Result<SchedArgs, ArgError> {
    let a = Args::new(o, &["base_version", "item"])?;
    let bv = base_version(&a)?;
    let item = ItemId::parse(a.str_("item")?).map_err(|_| ArgError::Range("item"))?;
    match item {
        ItemId::Charge(_) | ItemId::Precond(_) | ItemId::BatteryHeat(_) => Ok(SchedArgs::Delete { base_version: bv, item }),
        _ => Err(ArgError::Rule("lc, ld and wu are turned off with an edit, never deleted")),
    }
}

fn warmup_set_parse(o: &Obj) -> Result<SchedArgs, ArgError> {
    let a = Args::new(o, &["base_version", "on", "below_dc", "stop_dc", "how", "start", "end", "days"])?;
    let bv = base_version(&a)?;
    // SPEC-Q9..Q11: the spec's v1 warm-up row.
    let body = body_rule(ItemBody::Warmup {
        on: a.bool_("on")?,
        below_dc: a.int("below_dc", -300, 100)? as i32,
        stop_dc: a.int("stop_dc", -200, 250)? as i32,
        how: how(&a)?,
        start: minute(&a, "start")?,
        end: minute(&a, "end")?,
        days: days(&a)?,
    })?;
    Ok(SchedArgs::WarmupSet { base_version: bv, body })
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

macro_rules! row {
    ($verb:expr, $group:ident, $tier:expr, $wake:ident, $win:expr, [$($k:expr),*], $phase:ident, $args:expr) => {
        row!($verb, $group, $tier, $wake, $win, [$($k),*], $phase, $args, Fixed, false)
    };
    ($verb:expr, $group:ident, $tier:expr, $wake:ident, $win:expr, [$($k:expr),*], $phase:ident, $args:expr, $dep:ident) => {
        row!($verb, $group, $tier, $wake, $win, [$($k),*], $phase, $args, $dep, false)
    };
    ($verb:expr, $group:ident, $tier:expr, $wake:ident, $win:expr, [$($k:expr),*], $phase:ident, $args:expr, $dep:ident, $internal:expr) => {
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
            dep: Dep::$dep,
            args: $args,
        }
    };
}

#[rustfmt::skip]
static ROWS: &[Row] = &[
    row!("wake", Basic, 0, IsWake, 40, ["asleep"], P1, none),
    row!("lock", Security, 0, None, 25, ["locked"], P2, none),
    row!("unlock", Access, 2, None, 25, ["locked"], P2, none),
    row!("auto-secure", Security, 1, None, 40, ["locked", "doors_open"], P3, none),
    row!("remote-start", Access, 2, None, 25, ["drive_enabled"], P4, none),
    row!("frunk-open", Access, 2, None, 25, ["frunk_open"], P2, none),
    row!("trunk-open", Access, 2, None, 25, ["trunk_open"], P2, none),
    row!("trunk-close", Access, 1, None, 40, ["trunk_open"], P2, none),
    row!("trunk-stop", Access, 0, None, 25, ["trunk_open"], P2, none),
    row!("door-open", Access, 2, None, 25, ["doors_open"], P3, door),
    row!("door-close", Access, 1, None, 40, ["doors_open"], P3, door),
    row!("tonneau", Access, 0, None, 40, ["tonneau_open"], P3, tonneau, Tonneau),
    row!("charge-port-open", Charging, 0, IfAsleep, 40, ["charge_port_open"], P1, none),
    row!("charge-port-close", Charging, 1, IfAsleep, 40, ["charge_port_open"], P1, none),
    row!("charge-cable-unlatch", Charging, 1, IfAsleep, 40, ["cable_latched"], P1, none),
    row!("charge-start", Charging, 0, IfAsleep, 40, ["charging"], P1, none),
    row!("charge-stop", Charging, 0, IfAsleep, 40, ["charging"], P1, none),
    row!("set-charge-limit", Charging, 0, IfAsleep, 40, ["limit_pct"], P1, charge_limit),
    row!("set-charging-amps", Charging, 0, IfAsleep, 40, ["amps"], P1, charging_amps),
    row!("scheduled-charging", Internal, 0, IfAsleep, 40, ["sched_on"], P3, scheduled_charging, Fixed, true),
    row!("scheduled-departure", Internal, 0, IfAsleep, 40, ["departure_on"], P3, scheduled_departure, Fixed, true),
    row!("charge-schedule-add", Internal, 0, IfAsleep, 40, [], P1, charge_schedule_add, Fixed, true),
    row!("charge-schedule-remove", Internal, 0, IfAsleep, 40, [], P1, schedule_remove, Fixed, true),
    row!("charge-schedule-remove-batch", Internal, 1, IfAsleep, 40, [], P3, schedule_remove_batch, Fixed, true),
    row!("nearby-chargers", Charging, 0, IfAsleep, 40, [], P3, nearby_chargers),
    row!("climate-on", Comfort, 0, IfAsleep, 40, ["hvac_on"], P1, none),
    row!("climate-off", Comfort, 0, IfAsleep, 40, ["hvac_on"], P1, none),
    row!("climate-set-temp", Comfort, 0, IfAsleep, 40, ["set_dc"], P1, climate_set_temp),
    row!("defrost-max", Comfort, 0, IfAsleep, 40, ["defrost_on"], P1, on),
    row!("battery-precondition", Comfort, 0, IfAsleep, 75, ["precond_on"], P1, on),
    row!("seat-heater", Comfort, 0, IfAsleep, 40, ["seat_level"], P2, seat_heater),
    row!("seat-cooler", Comfort, 0, IfAsleep, 40, ["seat_cool"], P2, seat_cooler),
    row!("auto-seat-climate", Comfort, 0, IfAsleep, 40, ["auto_seat"], P2, auto_seat_climate),
    row!("steering-heater", Comfort, 0, IfAsleep, 40, ["wheel_heat"], P2, on),
    row!("climate-keeper", Comfort, 0, IfAsleep, 40, ["keeper"], P2, climate_keeper, Keeper),
    row!("bioweapon-mode", Comfort, 0, IfAsleep, 40, ["bioweapon"], P3, on),
    row!("cabin-overheat", Comfort, 0, IfAsleep, 40, ["cop"], P2, cabin_overheat),
    row!("cop-temp", Comfort, 0, IfAsleep, 40, ["cop_level"], P3, cop_temp),
    row!("precondition-schedule-add", Internal, 0, IfAsleep, 40, [], P1, precondition_schedule_add, Fixed, true),
    row!("precondition-schedule-remove", Internal, 0, IfAsleep, 40, [], P1, schedule_remove, Fixed, true),
    row!("precondition-schedule-remove-batch", Internal, 1, IfAsleep, 40, [], P3, schedule_remove_batch, Fixed, true),
    row!("windows-vent", Access, 2, IfAsleep, 40, ["windows_open"], P2, none),
    row!("windows-close", Comfort, 0, IfAsleep, 40, ["windows_open"], P2, none),
    row!("sunroof", Access, 0, IfAsleep, 40, ["sunroof_pct"], P3, sunroof, Sunroof),
    row!("sentry-on", Security, 0, IfAsleep, 40, ["sentry_on"], P1, none),
    // SPEC-Q34: the spec's if-asleep, not the Pi branch's "no wake".
    row!("sentry-off", Security, 2, IfAsleep, 40, ["sentry_on"], P1, none),
    row!("honk", Alerts, 1, IfAsleep, 25, [], P2, none),
    row!("flash", Alerts, 1, IfAsleep, 25, [], P2, none),
    row!("homelink", Access, 2, IfAsleep, 40, [], P3, none),
    row!("media-toggle", Media, 0, NoneRefuseAsleep, 25, [], P3, none),
    row!("media-next", Media, 0, NoneRefuseAsleep, 25, [], P3, none),
    row!("media-prev", Media, 0, NoneRefuseAsleep, 25, [], P3, none),
    row!("media-fav-next", Media, 0, NoneRefuseAsleep, 25, [], P3, none),
    row!("media-fav-prev", Media, 0, NoneRefuseAsleep, 25, [], P3, none),
    row!("volume", Media, 0, NoneRefuseAsleep, 25, ["volume"], P3, volume),
    row!("guest-mode", Security, 1, IfAsleep, 40, ["guest_on"], P4, on),
    row!("keep-accessory", Admin, 1, IfAsleep, 40, ["keep_acc"], P1, on),
    row!("low-power-mode", Admin, 1, IfAsleep, 40, ["low_power"], P4, on),
    row!("speed-limit-set", Admin, 1, IfAsleep, 40, ["limit_mph"], P4, speed_limit_set),
    row!("speed-limit-activate", Admin, 2, IfAsleep, 40, ["limit_on"], P4, pin_only),
    row!("speed-limit-deactivate", Admin, 2, IfAsleep, 40, ["limit_on"], P4, pin_only),
    row!("speed-limit-clear-pin", Admin, 2, IfAsleep, 40, [], P4, pin_only),
    row!("valet-mode", Admin, 2, IfAsleep, 40, ["valet_on"], P4, valet_mode),
    row!("valet-reset-pin", Admin, 2, IfAsleep, 40, [], P4, none),
    row!("pin-to-drive", Security, 2, IfAsleep, 40, ["p2d_on"], P4, pin_to_drive),
    row!("pin-to-drive-reset", Security, 2, IfAsleep, 40, ["p2d_on"], P4, none),
    row!("sw-update-schedule", Software, 2, IfAsleep, 40, ["update_state"], P4, sw_update_schedule),
    row!("sw-update-cancel", Software, 1, IfAsleep, 40, ["update_state"], P4, none),
    row!("set-vehicle-name", Admin, 1, IfAsleep, 40, [], P4, set_vehicle_name),
    row!("key-add", Admin, 2, None, 90, [], P4, key_add),
    row!("key-remove", Admin, 2, None, 40, [], P4, key_remove),
    row!("key-temporary", Admin, 2, None, 40, [], P4, key_temporary),
    row!("sched-add", Schedules, 0, IfAsleep, 75, [], PS, sched_add, SchedAdd),
    row!("sched-edit", Schedules, 0, IfAsleep, 75, [], PS, sched_edit, SchedEdit),
    row!("sched-delete", Schedules, 1, IfAsleep, 75, [], PS, sched_delete, SchedDelete),
    row!("warmup-set", Schedules, 0, NoCar, 25, [], PS, warmup_set, WarmupSet),
    row!("warmup-test-start", Comfort, 0, IfAsleep, 75, ["warmup_state"], PS, none),
    row!("warmup-test-stop", Comfort, 0, IfAsleep, 40, ["warmup_state"], PS, none),
    row!("ping", System, 0, NoCar, 25, [], P1, none),
    row!("cancel", System, 0, NoCar, 25, [], P1, cancel),
    row!("log-sync", System, 0, NoCar, 25, [], P1, log_sync),
    row!("rotate-key", System, 2, NoCar, 60, [], P1, rotate_key),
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
            let max = match r.dep {
                Dep::Tonneau | Dep::Sunroof => 2,
                _ => r.tier,
            };
            if max == 2 {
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
        let bh = r#"{"base_version":3,"type":"battery_heat","days":127,"start":300,"end":360,"how":"battery","enabled":false}"#;
        let r = ok("sched-add", bh);
        assert!(r.pi_only && r.park_exempt() && r.wake == Wake::NoCar && r.tier == 0);
        let r = ok("sched-edit", &bh.replace(r#""type""#, r#""item":"bh-1a2b3c4d","type""#));
        assert!(r.pi_only && r.tier == 1);
        let ch = r#"{"base_version":3,"item":"ch-1765300000","type":"charge","days":62,"start":120,"one_time":false,"enabled":true,"lat":-1,"lon":2}"#;
        let r = ok("sched-edit", ch);
        assert!(!r.pi_only && !r.park_exempt() && r.wake == Wake::IfAsleep && r.tier == 0);
        assert_eq!(ok("sched-edit", &ch.replace("true", "false")).tier, 1);
        assert!(ok("sched-delete", r#"{"base_version":1,"item":"bh-00000001"}"#).pi_only);
        let r = ok("sched-delete", r#"{"base_version":1,"item":"pc-5"}"#);
        assert!(!r.pi_only && r.tier == 1 && r.wake == Wake::IfAsleep);
        let w = r#"{"base_version":0,"on":true,"below_dc":-50,"stop_dc":50,"how":"battery","start":240,"end":420,"days":127}"#;
        let r = ok("warmup-set", w);
        assert!(r.pi_only && r.tier == 0 && r.park_exempt());
        assert_eq!(ok("warmup-set", &w.replace("true", "false")).tier, 1);
        assert!(ok("wake", "{}").park_exempt());
        assert!(ok("ping", "{}").park_exempt());
        assert!(!ok("lock", "{}").park_exempt());
        assert!(!ok("warmup-test-start", "{}").park_exempt());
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
        bad("key-add", r#"{"pub":"AA","role":"owner"}"#);
        ok("charge-schedule-add", r#"{"sched_id":"18446744073709551615","days":1,"lat":0,"lon":0,"enabled":true,"one_time":false}"#);
        bad("charge-schedule-add", r#"{"sched_id":"18446744073709551616","days":1,"lat":0,"lon":0,"enabled":true,"one_time":false}"#);
        bad("charge-schedule-remove", r#"{"sched_id":"0"}"#);
        bad("charge-schedule-remove-batch", r#"{"home":false,"work":false,"other":false}"#);
    }

    #[test]
    fn s3_edges() {
        let w = |b: i64, s: i64| {
            format!(r#"{{"base_version":0,"on":true,"below_dc":{b},"stop_dc":{s},"how":"battery","start":240,"end":420,"days":127}}"#)
        };
        ok("warmup-set", &w(-300, -200));
        bad("warmup-set", &w(-301, 0));
        bad("warmup-set", &w(100, 251));
        ok("warmup-set", &w(100, 250).replace(r#""below_dc":100"#, r#""below_dc":90"#));
        bad("warmup-set", &w(0, 9));
        ok("warmup-set", &w(0, 10));
        bad("sched-edit", r#"{"base_version":0,"item":"wu","type":"battery_heat","days":1,"start":1,"end":2,"how":"battery","enabled":true}"#);
        bad("sched-edit", r#"{"base_version":0,"item":"ch-5","type":"battery_heat","days":1,"start":1,"end":2,"how":"battery","enabled":true}"#);
        bad("sched-delete", r#"{"base_version":0,"item":"lc"}"#);
        bad("sched-delete", r#"{"base_version":0,"item":"ch-01"}"#);
        bad("sched-add", r#"{"base_version":0,"type":"legacy_charge","enabled":true,"minutes":1}"#);
        bad("sched-add", r#"{"base_version":0,"type":"charge","days":1,"one_time":false,"enabled":true,"lat":0,"lon":0}"#);
        bad("sched-add", r#"{"base_version":0,"type":"battery_heat","days":1,"start":5,"end":5,"how":"battery","enabled":true}"#);
        bad("sched-add", r#"{"base_version":0,"type":"battery_heat","days":1,"start":5,"end":6,"how":"battery","enabled":true,"x":1}"#);
        ok("sched-edit", r#"{"base_version":0,"item":"lc","type":"legacy_charge","enabled":true,"minutes":1439}"#);
        bad("sched-edit", r#"{"base_version":0,"item":"lc","type":"legacy_charge","enabled":true,"minutes":1440}"#);
    }
}
