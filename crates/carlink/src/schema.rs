//! The receiver's schema checks of D.6 to D.9 and S.2 (what Sentry Mate runs on
//! what the Pi publishes, and what the Pi runs on a `sched` it reads back), plus
//! SM's D.6 bookkeeping of a result (`res_sched`, `filter_state`).
//!
//! The Pi does not need most of these to act (it builds its payloads with the
//! typed writers in [`crate::payload`]); they exist so that the shared vectors
//! (`encoding.json` `schema`/`res_kept`, `sched.json` `sched_message`) run on the
//! Pi, and so the Pi's own payloads are tested against the receiver's rules.
//! The `req` shape ([`req_shape`]) is SM's: the Pi checks a `req` lazily in the
//! I.3 order ([`crate::check`]).

use crate::encoding::{self, ItemId};
use crate::json::{Obj, Value};
use crate::payload::{is_conn, is_short_enum, is_tz};
use crate::registry::{self, Group};

/// A schema refusal: the field and a short reason word (informative).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaError {
    pub field: String,
    pub why: &'static str,
}

fn err(field: impl Into<String>, why: &'static str) -> SchemaError {
    SchemaError { field: field.into(), why }
}

fn get<'a>(m: &'a Obj, k: &str) -> Option<&'a Value> {
    m.get_opt(k)
}

fn need_str<'a>(m: &'a Obj, k: &str) -> Result<&'a str, SchemaError> {
    get(m, k).and_then(Value::as_str).ok_or_else(|| err(k, "missing_or_not_a_string"))
}

fn need_uint(m: &Obj, k: &str, lo: u64) -> Result<u64, SchemaError> {
    match get(m, k).and_then(Value::as_u64) {
        Some(n) if n >= lo => Ok(n),
        Some(_) => Err(err(k, "out_of_range")),
        None => Err(err(k, "missing_or_not_a_non_negative_integer")),
    }
}

fn need_bool(m: &Obj, k: &str) -> Result<bool, SchemaError> {
    get(m, k).and_then(Value::as_bool).ok_or_else(|| err(k, "missing_or_not_a_bool"))
}

fn opt_bool(m: &Obj, k: &str) -> Result<(), SchemaError> {
    match get(m, k) {
        None | Some(Value::Bool(_)) => Ok(()),
        Some(_) => Err(err(k, "not_a_bool")),
    }
}

fn opt_uint(m: &Obj, k: &str) -> Result<(), SchemaError> {
    match get(m, k) {
        None => Ok(()),
        Some(v) if v.as_u64().is_some() => Ok(()),
        Some(_) => Err(err(k, "not_a_non_negative_integer")),
    }
}

fn car(m: &Obj) -> Result<(), SchemaError> {
    if encoding::is_car_slug(need_str(m, "car")?) { Ok(()) } else { Err(err("car", "bad_slug")) }
}

fn hex16(m: &Obj, k: &str) -> Result<(), SchemaError> {
    if encoding::is_hex_lower(need_str(m, k)?, 16) { Ok(()) } else { Err(err(k, "bad_hex")) }
}

fn is_ulid(s: &str) -> bool {
    encoding::Ulid::parse(s).is_ok()
}

/// D.6 result statuses.
pub const STATUSES: [&str; 6] = ["accepted", "done", "refused", "failed", "expired", "cancelled"];

/// Whether a result of this status and code may carry `sched` (D.6).
pub fn sched_allowed(status: &str, code: &str) -> bool {
    status == "done" || (status == "refused" && code == "changed_on_pi")
}

/// D.6 result schema.
pub fn check_res(m: &Obj) -> Result<(), SchemaError> {
    car(m)?;
    if !is_ulid(need_str(m, "id")?) {
        return Err(err("id", "bad_ulid"));
    }
    let seq = need_uint(m, "seq", 1)?;
    if seq > crate::json::MAX_SAFE as u64 {
        return Err(err("seq", "out_of_range"));
    }
    let status = need_str(m, "status")?;
    if !STATUSES.contains(&status) {
        return Err(err("status", "not_in_list"));
    }
    let code = need_str(m, "code")?;
    if get(m, "msg").is_some_and(|v| v.as_str().is_none()) {
        return Err(err("msg", "not_a_string"));
    }
    need_uint(m, "at_ms", 0)?;
    if status == "accepted" {
        let finals = ["took_ms", "woke", "attempts", "before", "after", "log_n"];
        if let Some(k) = finals.iter().find(|k| get(m, k).is_some()) {
            return Err(err(*k, "not_on_accepted"));
        }
        return Ok(());
    }
    need_uint(m, "took_ms", 0)?;
    need_bool(m, "woke")?;
    need_uint(m, "attempts", 0)?;
    need_uint(m, "log_n", 1)?;
    for k in ["before", "after"] {
        get(m, k).and_then(Value::as_obj).ok_or_else(|| err(k, "missing_or_not_an_object"))?;
    }
    if sched_allowed(status, code)
        && let Some(s) = get(m, "sched")
    {
        let s = s.as_obj().ok_or_else(|| err("sched", "not_an_object"))?;
        need_uint(s, "ver", 1).map_err(|e| err("sched.ver", e.why))?;
        if ItemId::parse(need_str(s, "item")?).is_err() {
            return Err(err("sched.item", "bad_item_id"));
        }
        if let Some(rb) = get(s, "read_back") {
            if rb.as_bool() != Some(false) {
                return Err(err("sched.read_back", "only_false"));
            }
            if status != "done" {
                return Err(err("sched.read_back", "only_on_done"));
            }
        }
    }
    Ok(())
}

/// The `sched` SM keeps from a result that passed [`check_res`] (D.6): only for
/// `sched-add`, `sched-edit`, `sched-delete` and `warmup-set`, and only where
/// [`sched_allowed`].
pub fn res_sched<'a>(verb: &str, m: &'a Obj) -> Option<&'a Obj> {
    let s_verb = ["sched-add", "sched-edit", "sched-delete", "warmup-set"].contains(&verb);
    let status = get(m, "status").and_then(Value::as_str).unwrap_or("");
    let code = get(m, "code").and_then(Value::as_str).unwrap_or("");
    if s_verb && sched_allowed(status, code) { get(m, "sched").and_then(Value::as_obj) } else { None }
}

/// A `before`/`after` value (D.6): bool, an integer 0..=2^53−1, a short enum
/// string, or null.
pub fn state_value_ok(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(_) => true,
        Value::Int(n) => (0..=crate::json::MAX_SAFE).contains(n),
        Value::Str(s) => is_short_enum(s),
        _ => false,
    }
}

/// SM's D.6 filter of `before`/`after`: keys from the verb's whitelist only,
/// values of the allowed types only; anything else is dropped.
pub fn filter_state(verb: &str, state: &Obj) -> Obj {
    let keys = registry::rows().iter().find(|r| r.verb == verb).map(|r| r.state_keys).unwrap_or(&[]);
    let mut out = Obj::new();
    for (k, v) in state.iter() {
        if keys.contains(&k) && state_value_ok(v) {
            out.push(k, v.clone());
        }
    }
    out
}

/// D.7 status schema.
pub fn check_status(m: &Obj) -> Result<(), SchemaError> {
    car(m)?;
    for k in ["vin_h", "pi_kid", "sm_kid"] {
        hex16(m, k)?;
    }
    if !is_conn(need_str(m, "conn")?) {
        return Err(err("conn", "bad_conn"));
    }
    if get(m, "prev_conn").is_some_and(|p| !p.as_str().is_some_and(is_conn)) {
        return Err(err("prev_conn", "bad_conn"));
    }
    need_uint(m, "n", 1)?;
    need_uint(m, "pi_ms", 0)?;
    need_bool(m, "clock_synced")?;
    need_bool(m, "control_on")?;
    need_bool(m, "car_code_required")?;
    let allow = get(m, "allow").and_then(Value::as_arr).ok_or_else(|| err("allow", "missing_or_not_an_array"))?;
    if !allow.iter().all(|g| g.as_str().and_then(Group::parse_allow).is_some()) {
        return Err(err("allow", "unknown_group"));
    }
    if !["connected", "connecting", "no_key", "adapter_off", "error"].contains(&need_str(m, "ble")?) {
        return Err(err("ble", "not_in_list"));
    }
    if get(m, "rssi").is_some_and(|r| r.as_int().is_none()) {
        return Err(err("rssi", "not_an_integer"));
    }
    let session = get(m, "session").and_then(Value::as_obj).ok_or_else(|| err("session", "missing"))?;
    need_bool(session, "vcsec")?;
    need_bool(session, "infotainment")?;
    let veh = get(m, "vehicle").and_then(Value::as_obj).ok_or_else(|| err("vehicle", "missing"))?;
    opt_bool(veh, "asleep")?;
    opt_bool(veh, "user_present")?;
    match get(veh, "gear") {
        None => {
            if get(veh, "gear_age_ms").is_some() {
                return Err(err("vehicle.gear_age_ms", "present_without_gear"));
            }
        }
        Some(g) => {
            if !g.as_str().is_some_and(|g| ["P", "R", "N", "D", "SNA"].contains(&g)) {
                return Err(err("vehicle.gear", "not_in_list"));
            }
            need_uint(veh, "gear_age_ms", 0)?;
        }
    }
    if let Some(bcs) = get(veh, "bcs") {
        let bcs = bcs.as_obj().ok_or_else(|| err("vehicle.bcs", "not_an_object"))?;
        for k in ["locked", "frunk_open", "trunk_open", "charge_port_open"] {
            opt_bool(bcs, k)?;
        }
        if get(bcs, "doors_open").is_some_and(|d| !d.as_u64().is_some_and(|d| d <= 15)) {
            return Err(err("vehicle.bcs.doors_open", "out_of_range"));
        }
        need_uint(bcs, "age_ms", 0)?;
    }
    if let Some(state) = get(veh, "state") {
        // SM skips a member it does not know or cannot read and keeps the rest,
        // so a member never fails the status (the writer's type is strict).
        state.as_obj().ok_or_else(|| err("vehicle.state", "not_an_object"))?;
    }
    if let Some(b) = get(m, "busy") {
        let b = b.as_obj().ok_or_else(|| err("busy", "not_an_object"))?;
        if !is_ulid(need_str(b, "id")?) {
            return Err(err("busy.id", "bad_ulid"));
        }
        need_str(b, "verb")?;
    }
    need_uint(m, "last_seq", 0)?;
    need_uint(m, "access_used_hour", 0)?;
    if need_uint(m, "car_code_slots", 0)? > crate::carcode::MAX_SLOTS as u64 {
        return Err(err("car_code_slots", "out_of_range"));
    }
    let verbs = get(m, "verbs").and_then(Value::as_arr).ok_or_else(|| err("verbs", "missing_or_not_an_array"))?;
    if !verbs.iter().all(|v| v.as_str().is_some()) {
        return Err(err("verbs", "not_strings"));
    }
    if need_str(m, "version")?.chars().count() > 32 {
        return Err(err("version", "too_long"));
    }
    need_uint(m, "log_n", 0)?;
    opt_uint(m, "sched_ver")?;
    if get(m, "relock_s").is_some_and(|r| !r.as_u64().is_some_and(|r| (30..=300).contains(&r))) {
        return Err(err("relock_s", "out_of_range"));
    }
    // Optional reasons; a word this build does not know is not an error.
    for k in ["ble_why", "sched_off"] {
        if get(m, k).is_some_and(|w| w.as_str().is_none()) {
            return Err(err(k, "not_a_string"));
        }
    }
    // I.4: the owner's limits, only from a build that sends them.
    if let Some(l) = get(m, "limits") {
        let l = l.as_obj().ok_or_else(|| err("limits", "not_an_object"))?;
        for k in ["opening_per_h", "risky_per_h", "all_per_min"] {
            opt_uint(l, k)?;
        }
    }
    if let Some(w) = get(m, "warmup") {
        let w = w.as_obj().ok_or_else(|| err("warmup", "not_an_object"))?;
        let state = need_str(w, "state")?;
        if !crate::payload::WarmupState::ALL.iter().any(|s| s.as_str() == state) {
            return Err(err("warmup.state", "not_in_list"));
        }
        need_bool(w, "test")?;
        match (state, get(w, "how")) {
            ("heating", Some(h)) if h.as_str().and_then(crate::payload::How::parse).is_some() => {}
            ("heating", Some(_)) => return Err(err("warmup.how", "not_in_list")),
            ("heating", None) => return Err(err("warmup.how", "missing_while_heating")),
            (_, Some(_)) => return Err(err("warmup.how", "only_while_heating")),
            (_, None) => {}
        }
        match (state, get(w, "msg")) {
            ("error", Some(Value::Str(t))) if t.chars().count() <= crate::payload::MSG_MAX => {}
            ("error", Some(Value::Str(_))) => return Err(err("warmup.msg", "too_long")),
            ("error", Some(_)) => return Err(err("warmup.msg", "not_a_string")),
            (_, Some(_)) => return Err(err("warmup.msg", "only_on_error")),
            (_, None) => {}
        }
        for k in ["pack_min_dc", "pack_max_dc"] {
            if get(w, k).is_some_and(|t| t.as_int().is_none()) {
                return Err(err(k, "not_an_integer"));
            }
        }
        need_bool(w, "in_window")?;
        opt_bool(w, "plugged_in")?;
        // S.5 v1.3 (Q111): true while a Stop holds automatic heating back.
        opt_bool(w, "held")?;
        need_uint(w, "since_ms", 0)?;
        opt_uint(w, "age_ms")?;
    }
    Ok(())
}

/// The will payload (C.1): `{v, car, conn, online:false}`.
pub fn check_will(m: &Obj) -> Result<(), SchemaError> {
    car(m)?;
    if !is_conn(need_str(m, "conn")?) {
        return Err(err("conn", "bad_conn"));
    }
    if get(m, "online").and_then(Value::as_bool) != Some(false) {
        return Err(err("online", "must_be_false"));
    }
    Ok(())
}

/// The log batch payload (D.8); the entries are checked by [`crate::log::check_batch`].
pub fn check_log(m: &Obj) -> Result<(), SchemaError> {
    car(m)?;
    need_uint(m, "first_n", 1)?;
    let e = get(m, "entries").and_then(Value::as_arr).ok_or_else(|| err("entries", "missing_or_not_an_array"))?;
    if e.is_empty() || e.len() > crate::payload::LOG_BATCH_MAX || !e.iter().all(|x| x.as_str().is_some()) {
        return Err(err("entries", "bad_entries"));
    }
    Ok(())
}

/// `cc` read strictly: exactly `slot` and `code`.
pub fn read_cc(v: &Value) -> Option<(&str, &str)> {
    let o = v.as_obj()?;
    if o.len() != 2 {
        return None;
    }
    let slot = o.get("slot")?.as_str().filter(|s| encoding::is_cc_slot(s))?;
    let code = o.get("code")?.as_str().filter(|c| encoding::is_cc_code(c))?;
    Some((slot, code))
}

/// The whole `req` shape as SM builds it (the first bad field). The Pi itself
/// checks lazily in the I.3 order.
pub fn req_shape(m: &Obj) -> Result<(), &'static str> {
    let str_of = |k: &str| m.get(k).and_then(Value::as_str);
    if !str_of("car").is_some_and(encoding::is_car_slug) {
        return Err("car");
    }
    if !str_of("vin_h").is_some_and(|v| encoding::is_hex_lower(v, 16)) {
        return Err("vin_h");
    }
    if !str_of("id").is_some_and(is_ulid) {
        return Err("id");
    }
    if !m.get("seq").and_then(Value::as_u64).is_some_and(|s| s >= 1) {
        return Err("seq");
    }
    if str_of("verb").is_none() {
        return Err("verb");
    }
    if !m.get("args").is_some_and(|a| a.as_obj().is_some()) {
        return Err("args");
    }
    if !m.get("tier").and_then(Value::as_int).is_some_and(|t| (0..=2).contains(&t)) {
        return Err("tier");
    }
    for k in ["issued_ms", "exec_deadline_ms"] {
        if m.get(k).and_then(Value::as_u64).is_none() {
            return Err(if k == "issued_ms" { "issued_ms" } else { "exec_deadline_ms" });
        }
    }
    let actor = str_of("actor").unwrap_or_default();
    if !encoding::is_actor(actor) {
        return Err("actor");
    }
    match get(m, "idem") {
        None if actor == "sys" => {}
        Some(v) if actor != "sys" && v.as_str().is_some_and(encoding::is_idem) => {}
        _ => return Err("idem"),
    }
    if get(m, "cc").is_some_and(|cc| read_cc(cc).is_none()) {
        return Err("cc");
    }
    Ok(())
}

/// The S.2 item `origin` values.
pub const ORIGINS: [&str; 4] = ["pi", "car", "app", "sm"];
const ITEM_COMMON: [&str; 5] = ["id", "type", "ver", "origin", "at_ms"];

fn sched_uint(m: &Obj, k: &str, min: u64) -> Result<u64, SchemaError> {
    match m.get_opt(k).and_then(Value::as_u64) {
        Some(n) if n >= min => Ok(n),
        Some(_) => Err(err(k, "out_of_range")),
        None => Err(err(k, "missing_or_not_an_integer")),
    }
}

/// The S.2 `sched` payload check (after the D.1 checks): fields, `car_read`,
/// and every item (S.3 field rules, common keys, id/type agreement, item `ver`
/// ≤ list `ver`, strict id order, at most 20 `battery_heat`, exactly one `wu`).
pub fn check_sched(m: &Obj) -> Result<(), SchemaError> {
    for k in ["car", "vin_h", "pi_kid", "origin", "tz"] {
        if m.get_opt(k).and_then(Value::as_str).is_none() {
            return Err(err(k, "missing_or_not_a_string"));
        }
    }
    let s = |k: &str| m.get_opt(k).and_then(Value::as_str).unwrap_or_default();
    if !encoding::is_car_slug(s("car")) {
        return Err(err("car", "bad_slug"));
    }
    if !encoding::is_hex_lower(s("vin_h"), 16) || !encoding::is_hex_lower(s("pi_kid"), 16) {
        return Err(err("vin_h/pi_kid", "bad_hex"));
    }
    if !ORIGINS.contains(&s("origin")) {
        return Err(err("origin", "not_in_list"));
    }
    if !is_tz(s("tz")) {
        return Err(err("tz", "bad_tz"));
    }
    sched_uint(m, "n", 1)?;
    let ver = sched_uint(m, "ver", 1)?;
    sched_uint(m, "pi_ms", 0)?;
    sched_uint(m, "at_ms", 0)?;
    let shared = m.get_opt("shared").and_then(Value::as_bool).ok_or_else(|| err("shared", "missing_or_not_a_bool"))?;
    let items = m.get_opt("items").and_then(Value::as_arr).ok_or_else(|| err("items", "missing_or_not_an_array"))?;
    let car_read = m.get_opt("car_read");
    // S.2 v1.3 (Q108): the Pi's own schedules left out of `items` because they
    // fail S.3; at least 1 (absent rather than 0), and absent while not shared.
    let pi_invalid = m.get_opt("pi_invalid");
    if pi_invalid.is_some_and(|v| v.as_u64().is_none_or(|n| n == 0)) {
        return Err(err("pi_invalid", "out_of_range"));
    }
    if !shared {
        if pi_invalid.is_some() {
            return Err(err("pi_invalid", "present_while_not_shared"));
        }
        if !items.is_empty() {
            return Err(err("items", "not_empty_while_not_shared"));
        }
        if car_read.is_some() {
            return Err(err("car_read", "present_while_not_shared"));
        }
        return Ok(());
    }
    let cr = car_read.and_then(Value::as_obj).ok_or_else(|| err("car_read", "missing_or_not_an_object"))?;
    let state = cr.get_opt("state").and_then(Value::as_str).unwrap_or_default();
    if !["ok", "asleep", "no_ble", "failed", "never"].contains(&state) {
        return Err(err("car_read.state", "not_in_list"));
    }
    match (state, cr.get_opt("ok_ms")) {
        ("never", Some(_)) => return Err(err("car_read.ok_ms", "present_when_never")),
        ("never", None) => {}
        (_, None) => return Err(err("car_read.ok_ms", "missing")),
        (_, Some(v)) if v.as_u64().is_none() => return Err(err("car_read.ok_ms", "not_an_integer")),
        _ => {}
    }
    if cr.get_opt("unaddressable").is_some_and(|v| v.as_u64().is_none_or(|n| n == 0)) {
        return Err(err("car_read.unaddressable", "out_of_range"));
    }
    if cr.get_opt("truncated").is_some_and(|v| v.as_bool().is_none()) {
        return Err(err("car_read.truncated", "not_a_bool"));
    }
    if items.len() > 64 {
        return Err(err("items", "more_than_64"));
    }
    let mut prev: Option<ItemId> = None;
    let (mut heat, mut wu) = (0, 0);
    for (i, it) in items.iter().enumerate() {
        let f = |w| err(format!("items[{i}]"), w);
        let o = it.as_obj().ok_or_else(|| f("not_an_object"))?;
        let id = o
            .get_opt("id")
            .and_then(Value::as_str)
            .and_then(|x| ItemId::parse(x).ok())
            .ok_or_else(|| f("bad_id"))?;
        if o.get_opt("type").and_then(Value::as_str) != Some(id.item_type()) {
            return Err(f("type_does_not_match_id"));
        }
        let iv = o.get_opt("ver").and_then(Value::as_u64).ok_or_else(|| f("bad_ver"))?;
        if !(1..=ver).contains(&iv) {
            return Err(f("item_ver_out_of_range"));
        }
        if !o.get_opt("origin").and_then(Value::as_str).is_some_and(|x| ORIGINS.contains(&x)) {
            return Err(f("bad_origin"));
        }
        if o.get_opt("at_ms").and_then(Value::as_u64).is_none() {
            return Err(f("bad_at_ms"));
        }
        registry::validate_item_fields(id.item_type(), o, &ITEM_COMMON)
            .map_err(|e| err(format!("items[{i}].{}", e.field()), e.why()))?;
        if prev.is_some_and(|p| p >= id) {
            return Err(f("out_of_order"));
        }
        prev = Some(id);
        match id {
            ItemId::BatteryHeat(_) => heat += 1,
            ItemId::Warmup => wu += 1,
            _ => {}
        }
    }
    if heat > crate::payload::BATTERY_HEAT_MAX {
        return Err(err("items", "more_than_20_battery_heat"));
    }
    if wu != 1 {
        return Err(err("items", "wu_missing"));
    }
    Ok(())
}

/// The schema check of a verified payload by its type (`req`, `res`, `status`,
/// `log`, `sched`, `will`).
pub fn check(t: &str, m: &Obj) -> Result<(), SchemaError> {
    match t {
        "req" => req_shape(m).map_err(|f| err(f, "bad_req")),
        "res" => check_res(m),
        "status" => check_status(m),
        "log" => check_log(m),
        "sched" => check_sched(m),
        "will" => check_will(m),
        _ => Err(err("t", "unknown_type")),
    }
}
