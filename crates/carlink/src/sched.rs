//! Small S/B.1a helpers with shared vectors (`sched.json`): the `days` mapping,
//! clock-of-day windows, the `lat`/`lon` normalisation and tolerance, and the
//! S.4 mirror acceptance rule (SM's rule, kept here so both sides test the same
//! cases).

/// B.1a `days` → the protocol's `days_of_week`. Both are bit 0 = Sunday …
/// bit 6 = Saturday (`crates/tesla_ble/src/schedules.rs`), so the map is the
/// identity on 1..=127.
pub fn days_to_protocol(days: u8) -> Option<i32> {
    (1..=127).contains(&days).then_some(i32::from(days))
}

pub fn days_from_protocol(d: i32) -> Option<u8> {
    u8::try_from(d).ok().filter(|d| (1..=127).contains(d))
}

/// Is local minute `minute` (0..=1439) of weekday `weekday` (0 = Sunday) inside
/// the window `start`..`end` on `days`? A window with `end < start` crosses
/// midnight and its bit names the day it **starts** (B.1a).
// SPEC-Q40: `start` is inclusive and `end` exclusive; `start == end` never occurs (S.3 refuses it).
pub fn in_window(start: u16, end: u16, days: u8, weekday: u8, minute: u16) -> bool {
    let bit = |d: u8| days & (1 << (d % 7)) != 0;
    if start <= end {
        bit(weekday) && minute >= start && minute < end
    } else {
        (bit(weekday) && minute >= start) || (bit((weekday + 6) % 7) && minute < end)
    }
}

/// A car schedule's `name` as the Pi publishes it (S.2 "Car field values"):
/// every Cc, Cf, U+2028 and U+2029 removed, then cut to 40 scalar values;
/// `None` ("Unnamed", no `name` key) when nothing or only White_Space is left.
pub fn car_name(name: &str) -> Option<String> {
    crate::encoding::sanitise_name(name, crate::payload::NAME_MAX)
}

/// S.2: the car's float degrees × 10^6, rounded half away from zero.
// SPEC-Q40: the product is taken in f64 from the exact f32 value.
pub fn micro_degrees(deg: f32) -> i64 {
    (f64::from(deg) * 1e6).round() as i64
}

/// S.2: `lat`/`lon` are equal when within 20 micro-degrees.
// SPEC-Q40: "within" is inclusive (a difference of exactly 20 is equal).
pub fn latlon_equal(a: i64, b: i64) -> bool {
    a.abs_diff(b) <= 20
}

/// The S.4 decision for one verified `sched` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mirror {
    Accept,
    /// Silent drop (an old retained copy or a duplicate).
    Drop,
    /// Ignore and write `car-sched-version-conflict`.
    Conflict,
}

impl Mirror {
    pub fn as_str(self) -> &'static str {
        match self {
            Mirror::Accept => "accept",
            Mirror::Drop => "drop",
            Mirror::Conflict => "conflict",
        }
    }
}

/// S.4 "Accepting a `sched`". `same_content`: `shared`, `tz` and `items` equal
/// field for field to the stored mirror's.
pub fn mirror_decision(stored: bool, last_n: u64, last_ver: u64, n: u64, ver: u64, same_content: bool) -> Mirror {
    if stored {
        if n <= last_n {
            Mirror::Drop
        } else if ver > last_ver || (ver == last_ver && same_content) {
            Mirror::Accept
        } else {
            Mirror::Conflict
        }
    } else if n < last_n {
        Mirror::Drop
    } else if ver < last_ver {
        Mirror::Conflict
    } else {
        Mirror::Accept
    }
}

// ---------------------------------------------------------------- the Pi's store (piece 4)

use crate::encoding::ItemId;
use crate::payload::{ItemBody, SCHED_ITEMS_MAX};

/// S.2 list order of an id: `ch-`, `pc-` (numerically), `lc`, `ld`, `bh-`
/// (numerically), `wu`.
pub fn wire_rank(id: &ItemId) -> (u8, u64) {
    match *id {
        ItemId::Charge(n) => (0, n),
        ItemId::Precond(n) => (1, n),
        ItemId::LegacyCharge => (2, 0),
        ItemId::LegacyDeparture => (3, 0),
        ItemId::BatteryHeat(n) => (4, n),
        ItemId::Warmup => (5, 0),
    }
}

/// Whether two bodies are the same item content (S.2): `lat`/`lon` equal
/// within 20 micro-degrees ([`latlon_equal`]), every other field exactly.
pub fn body_equal(a: &ItemBody, b: &ItemBody) -> bool {
    match (a, b) {
        (
            ItemBody::Charge { name: n1, days: d1, start: s1, end: e1, one_time: o1, enabled: x1, lat: la1, lon: lo1 },
            ItemBody::Charge { name: n2, days: d2, start: s2, end: e2, one_time: o2, enabled: x2, lat: la2, lon: lo2 },
        ) => n1 == n2 && d1 == d2 && s1 == s2 && e1 == e2 && o1 == o2 && x1 == x2 && latlon_equal(*la1, *la2) && latlon_equal(*lo1, *lo2),
        (
            ItemBody::Precond { name: n1, days: d1, precondition_time: p1, one_time: o1, enabled: x1, lat: la1, lon: lo1 },
            ItemBody::Precond { name: n2, days: d2, precondition_time: p2, one_time: o2, enabled: x2, lat: la2, lon: lo2 },
        ) => n1 == n2 && d1 == d2 && p1 == p2 && o1 == o2 && x1 == x2 && latlon_equal(*la1, *la2) && latlon_equal(*lo1, *lo2),
        _ => a == b,
    }
}

/// The ids whose item was added, changed ([`body_equal`]) or removed between
/// `old` and `new`, in S.2 order (D.8 `items_changed`).
pub fn items_changed(old: &[(ItemId, ItemBody)], new: &[(ItemId, ItemBody)]) -> Vec<ItemId> {
    let find = |l: &[(ItemId, ItemBody)], id: &ItemId| l.iter().find(|(i, _)| i == id).map(|(_, b)| b.clone());
    let mut out: Vec<ItemId> = Vec::new();
    for (id, b) in new {
        match find(old, id) {
            Some(o) if body_equal(&o, b) => {}
            _ => out.push(*id),
        }
    }
    for (id, _) in old {
        if find(new, id).is_none() {
            out.push(*id);
        }
    }
    out.sort_by_key(wire_rank);
    out.dedup();
    out
}

/// B.1a: a new car schedule id: the Unix seconds now, +1 while it is in
/// either of the car's raw lists (hidden items included), never 0.
pub fn next_car_id(now_s: u64, raw: &[u64]) -> u64 {
    let mut id = now_s.max(1);
    while raw.contains(&id) {
        id = id.saturating_add(1);
    }
    id
}

/// B.1a: a new `bh-` id: max(now, the high-water mark + 1), +1 while in use,
/// never 0 (so an id is never reused after a delete, even across a clock step).
pub fn next_bh_id(now_s: u64, mark: u64, in_use: &[u64]) -> u64 {
    let mut id = now_s.max(mark.saturating_add(1)).max(1);
    while in_use.contains(&id) {
        id = id.saturating_add(1);
    }
    id
}

/// One car schedule as the car reported it (raw name, f32 degrees).
#[derive(Debug, Clone, PartialEq)]
pub enum RawCarItem {
    Charge {
        id: u64,
        name: String,
        days_of_week: i32,
        start_enabled: bool,
        start_time: i32,
        end_enabled: bool,
        end_time: i32,
        one_time: bool,
        enabled: bool,
        lat: f32,
        lon: f32,
    },
    Precond {
        id: u64,
        name: String,
        days_of_week: i32,
        precondition_time: i32,
        one_time: bool,
        enabled: bool,
        lat: f32,
        lon: f32,
    },
}

/// A car item that cannot be published (S.2 `unaddressable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unaddressable;

fn minute(m: i32) -> Option<u16> {
    u16::try_from(m).ok().filter(|m| *m <= 1439)
}

fn days(d: i32) -> Option<u8> {
    u8::try_from(d).ok().filter(|d| *d <= 127)
}

fn degrees(d: f32, max: i64) -> Option<i64> {
    let m = micro_degrees(d);
    (d.is_finite() && m.abs() <= max).then_some(m)
}

/// The S.2 normalisation of one car item: id 0, a value out of range, or an
/// item that still fails S.3 is [`Unaddressable`].
pub fn normalise_car_item(raw: &RawCarItem) -> Result<(ItemId, ItemBody), Unaddressable> {
    let (id, body) = match raw {
        RawCarItem::Charge {
            id, name, days_of_week, start_enabled, start_time, end_enabled, end_time, one_time, enabled, lat, lon,
        } => (
            ItemId::Charge(*id),
            ItemBody::Charge {
                name: car_name(name),
                days: days(*days_of_week).ok_or(Unaddressable)?,
                start: if *start_enabled { Some(minute(*start_time).ok_or(Unaddressable)?) } else { None },
                end: if *end_enabled { Some(minute(*end_time).ok_or(Unaddressable)?) } else { None },
                one_time: *one_time,
                enabled: *enabled,
                lat: degrees(*lat, 90_000_000).ok_or(Unaddressable)?,
                lon: degrees(*lon, 180_000_000).ok_or(Unaddressable)?,
            },
        ),
        RawCarItem::Precond { id, name, days_of_week, precondition_time, one_time, enabled, lat, lon } => (
            ItemId::Precond(*id),
            ItemBody::Precond {
                name: car_name(name),
                days: days(*days_of_week).ok_or(Unaddressable)?,
                precondition_time: minute(*precondition_time).ok_or(Unaddressable)?,
                one_time: *one_time,
                enabled: *enabled,
                lat: degrees(*lat, 90_000_000).ok_or(Unaddressable)?,
                lon: degrees(*lon, 180_000_000).ok_or(Unaddressable)?,
            },
        ),
    };
    if matches!(id, ItemId::Charge(0) | ItemId::Precond(0)) || body.validate().is_err() {
        return Err(Unaddressable);
    }
    Ok((id, body))
}

/// S.2 list cut: Pi items (`bh-`, `wu`) are never cut; car items fill up to
/// 64 minus the Pi items, in S.2 order. Returns the kept ids and whether car
/// items were cut (`car_read.truncated`).
pub fn truncate(ids: &[ItemId]) -> (Vec<ItemId>, bool) {
    let mut sorted: Vec<ItemId> = ids.to_vec();
    sorted.sort_by_key(wire_rank);
    sorted.dedup();
    let pi = sorted.iter().filter(|i| matches!(i, ItemId::BatteryHeat(_) | ItemId::Warmup)).count();
    let room = SCHED_ITEMS_MAX.saturating_sub(pi);
    let mut car = 0usize;
    let mut cut = false;
    let kept = sorted
        .into_iter()
        .filter(|i| {
            if matches!(i, ItemId::BatteryHeat(_) | ItemId::Warmup) {
                return true;
            }
            car += 1;
            if car > room {
                cut = true;
                false
            } else {
                true
            }
        })
        .collect();
    (kept, cut)
}

/// `round_half_away(x)` for a finite float.
fn round_half_away(x: f64) -> f64 {
    x.signum() * x.abs().round()
}

/// Deci-°C from a stored float °F (the migration of the Pi's old `_f`
/// settings, B.1a, Q6/Q10): `round_half_away((f − 32) × 50 / 9)`; `None` for
/// NaN, infinity or a value outside i32.
pub fn dc_from_f_float(f: f64) -> Option<i32> {
    if !f.is_finite() {
        return None;
    }
    let dc = round_half_away((f - 32.0) * 50.0 / 9.0);
    (dc >= f64::from(i32::MIN) && dc <= f64::from(i32::MAX)).then_some(dc as i32)
}

/// Deci-°C from a °C reading (the pack temperatures): `round_half_away(c × 10)`.
pub fn dc_from_c(c: f64) -> Option<i32> {
    if !c.is_finite() {
        return None;
    }
    let dc = round_half_away(c * 10.0);
    (dc >= f64::from(i32::MIN) && dc <= f64::from(i32::MAX)).then_some(dc as i32)
}

/// °F as a float from deci-°C (display only, never stored).
pub fn f_float_from_dc(dc: i32) -> f64 {
    f64::from(dc) * 9.0 / 50.0 + 32.0
}

/// S.3 "Name": the name an add or edit of a car item writes. When the edit's
/// name (absent included) equals the S.2 normalised form of the car's raw name
/// in the fresh read, the raw name is written back unchanged; otherwise the
/// edit's name, and an absent name as `""`.
pub fn write_name(edit: Option<&str>, fresh_raw: Option<&str>) -> String {
    match fresh_raw {
        Some(raw) if car_name(raw).as_deref() == edit => raw.to_string(),
        _ => edit.unwrap_or_default().to_string(),
    }
}

/// The raw item an S add or edit writes for car item `id` with `body` (S.3
/// step 2): `lat`/`lon` from micro-degrees to f32 degrees, the name by
/// [`write_name`]. `None` when `id` and `body` are not the same car type.
pub fn raw_for_write(id: ItemId, body: &ItemBody, fresh_raw_name: Option<&str>) -> Option<RawCarItem> {
    let deg = |m: i64| (m as f64 / 1e6) as f32;
    match (id, body) {
        (ItemId::Charge(id), ItemBody::Charge { name, days, start, end, one_time, enabled, lat, lon }) => Some(RawCarItem::Charge {
            id,
            name: write_name(name.as_deref(), fresh_raw_name),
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
        (ItemId::Precond(id), ItemBody::Precond { name, days, precondition_time, one_time, enabled, lat, lon }) => {
            Some(RawCarItem::Precond {
                id,
                name: write_name(name.as_deref(), fresh_raw_name),
                days_of_week: i32::from(*days),
                precondition_time: i32::from(*precondition_time),
                one_time: *one_time,
                enabled: *enabled,
                lat: deg(*lat),
                lon: deg(*lon),
            })
        }
        _ => None,
    }
}

impl RawCarItem {
    /// The item id this raw item has.
    pub fn item_id(&self) -> ItemId {
        match self {
            RawCarItem::Charge { id, .. } => ItemId::Charge(*id),
            RawCarItem::Precond { id, .. } => ItemId::Precond(*id),
        }
    }
    pub fn name(&self) -> &str {
        match self {
            RawCarItem::Charge { name, .. } | RawCarItem::Precond { name, .. } => name,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_raw_car_name_is_written_back_when_the_edit_kept_it() {
        // The car's raw name normalises to "Home"; the edit says "Home": raw back.
        assert_eq!(write_name(Some("Home"), Some("Home\u{200b}")), "Home\u{200b}");
        assert_eq!(write_name(Some("Work"), Some("Home")), "Work");
        // Absent in the edit, unnamed in the car (only spaces): raw back.
        assert_eq!(write_name(None, Some("   ")), "   ");
        assert_eq!(write_name(None, Some("Home")), "");
        assert_eq!(write_name(Some("New"), None), "New");
        let body = ItemBody::Precond { name: Some("Home".into()), days: 2, precondition_time: 420, one_time: false, enabled: true, lat: 52_370_216, lon: -4_000_001 };
        let raw = raw_for_write(ItemId::Precond(9), &body, Some("Home\u{200b}")).unwrap();
        assert_eq!(raw.name(), "Home\u{200b}");
        assert_eq!(raw.item_id(), ItemId::Precond(9));
        // The written values normalise back to the edit (lat/lon within tolerance).
        let (id, back) = normalise_car_item(&raw).unwrap();
        assert_eq!(id, ItemId::Precond(9));
        assert!(body_equal(&back, &body), "{back:?}");
        assert!(raw_for_write(ItemId::Charge(9), &body, None).is_none());
    }

    #[test]
    fn days_and_windows() {
        assert_eq!(days_to_protocol(62), Some(62));
        assert_eq!(days_to_protocol(0), None);
        assert_eq!(days_to_protocol(128), None);
        assert_eq!(days_from_protocol(64), Some(64));
        // 22:00–02:00 on Monday (bit 1): Monday 23:00 and Tuesday 01:00 are in.
        assert!(in_window(1320, 120, 2, 1, 1380));
        assert!(in_window(1320, 120, 2, 2, 60));
        assert!(!in_window(1320, 120, 2, 1, 60));
        assert!(!in_window(1320, 120, 2, 2, 1380));
        // Saturday night into Sunday.
        assert!(in_window(1320, 120, 64, 0, 0));
        assert!(in_window(240, 420, 127, 3, 240));
        assert!(!in_window(240, 420, 127, 3, 420));
    }

    #[test]
    fn latlon() {
        assert_eq!(micro_degrees(52.370216), 52_370_216);
        assert_eq!(micro_degrees(-33.86882), -33_868_820);
        assert!(latlon_equal(52_370_216, 52_370_236));
        assert!(!latlon_equal(52_370_216, 52_370_237));
    }

    #[test]
    fn mirror() {
        assert_eq!(mirror_decision(true, 5, 10, 5, 11, false), Mirror::Drop);
        assert_eq!(mirror_decision(true, 5, 10, 6, 11, false), Mirror::Accept);
        assert_eq!(mirror_decision(true, 5, 10, 6, 10, true), Mirror::Accept);
        assert_eq!(mirror_decision(true, 5, 10, 6, 10, false), Mirror::Conflict);
        assert_eq!(mirror_decision(true, 5, 10, 6, 9, true), Mirror::Conflict);
        assert_eq!(mirror_decision(false, 5, 10, 5, 10, true), Mirror::Accept);
        assert_eq!(mirror_decision(false, 5, 10, 4, 10, true), Mirror::Drop);
        assert_eq!(mirror_decision(false, 5, 10, 5, 9, true), Mirror::Conflict);
    }
    #[test]
    fn ranks_and_changes() {
        let ids = [ItemId::Warmup, ItemId::BatteryHeat(5), ItemId::Precond(2), ItemId::Charge(10), ItemId::Charge(9), ItemId::LegacyDeparture];
        let mut v = ids.to_vec();
        v.sort_by_key(wire_rank);
        assert_eq!(v, vec![ItemId::Charge(9), ItemId::Charge(10), ItemId::Precond(2), ItemId::LegacyDeparture, ItemId::BatteryHeat(5), ItemId::Warmup]);
        let ch = |lat| ItemBody::Charge { name: None, days: 1, start: Some(60), end: None, one_time: false, enabled: true, lat, lon: 1 };
        assert!(body_equal(&ch(1_000_000), &ch(1_000_020)));
        assert!(!body_equal(&ch(1_000_000), &ch(1_000_021)));
        let old = vec![(ItemId::Charge(1), ch(5)), (ItemId::Charge(2), ch(5))];
        let new = vec![(ItemId::Charge(2), ch(100)), (ItemId::Charge(3), ch(5)), (ItemId::Charge(1), ch(15))];
        assert_eq!(items_changed(&old, &new), vec![ItemId::Charge(2), ItemId::Charge(3)]);
        let new = vec![(ItemId::Charge(2), ch(5))];
        assert_eq!(items_changed(&old, &new), vec![ItemId::Charge(1)]);
    }

    #[test]
    fn new_ids() {
        assert_eq!(next_car_id(100, &[100, 101, 103]), 102);
        assert_eq!(next_car_id(0, &[]), 1);
        assert_eq!(next_bh_id(100, 0, &[]), 100);
        // A clock behind the mark never reuses an id.
        assert_eq!(next_bh_id(100, 500, &[501]), 502);
        assert_eq!(next_bh_id(0, 0, &[1]), 2);
    }

    #[test]
    fn car_items_normalise() {
        let raw = RawCarItem::Charge {
            id: 7, name: " Home\u{200B} ".into(), days_of_week: 62, start_enabled: true, start_time: 60, end_enabled: false,
            end_time: 999, one_time: false, enabled: true, lat: 52.370216, lon: 4.895168,
        };
        let (id, b) = normalise_car_item(&raw).unwrap();
        assert_eq!(id, ItemId::Charge(7));
        assert_eq!(b, ItemBody::Charge { name: Some(" Home ".into()), days: 62, start: Some(60), end: None, one_time: false, enabled: true, lat: 52_370_216, lon: 4_895_168 });
        let bad = |f: &dyn Fn(&mut RawCarItem)| {
            let mut r = raw.clone();
            f(&mut r);
            normalise_car_item(&r)
        };
        assert_eq!(bad(&|r| if let RawCarItem::Charge { id, .. } = r { *id = 0 }), Err(Unaddressable));
        assert_eq!(bad(&|r| if let RawCarItem::Charge { start_enabled, .. } = r { *start_enabled = false }), Err(Unaddressable));
        assert_eq!(bad(&|r| if let RawCarItem::Charge { days_of_week, .. } = r { *days_of_week = 0 }), Err(Unaddressable));
        assert_eq!(bad(&|r| if let RawCarItem::Charge { lat, .. } = r { *lat = f32::NAN }), Err(Unaddressable));
        let p = RawCarItem::Precond { id: 3, name: String::new(), days_of_week: 0, precondition_time: 450, one_time: true, enabled: true, lat: 1.0, lon: 2.0 };
        assert!(matches!(normalise_car_item(&p), Ok((ItemId::Precond(3), ItemBody::Precond { name: None, .. }))));
    }

    #[test]
    fn truncation_keeps_pi_items() {
        let mut ids: Vec<ItemId> = (1..=70).map(ItemId::Charge).collect();
        ids.extend([ItemId::BatteryHeat(1), ItemId::BatteryHeat(2), ItemId::Warmup]);
        let (kept, cut) = truncate(&ids);
        assert!(cut);
        assert_eq!(kept.len(), 64);
        assert_eq!(kept[60], ItemId::Charge(61));
        assert_eq!(&kept[61..], &[ItemId::BatteryHeat(1), ItemId::BatteryHeat(2), ItemId::Warmup]);
        let (kept, cut) = truncate(&[ItemId::Warmup, ItemId::Charge(1)]);
        assert!(!cut);
        assert_eq!(kept, vec![ItemId::Charge(1), ItemId::Warmup]);
    }

    #[test]
    fn temperatures() {
        // The old defaults: 40/70/60 °F.
        assert_eq!(dc_from_f_float(40.0), Some(44));
        assert_eq!(dc_from_f_float(70.0), Some(211));
        assert_eq!(dc_from_f_float(60.0), Some(156));
        assert_eq!(dc_from_f_float(-40.0), Some(-400));
        assert_eq!(dc_from_f_float(-20.0), Some(-289));
        assert_eq!(dc_from_f_float(80.0), Some(267));
        assert_eq!(dc_from_f_float(100.0), Some(378));
        assert_eq!(dc_from_f_float(32.0), Some(0));
        assert_eq!(dc_from_f_float(41.5), Some(53)); // 52.77…
        assert_eq!(dc_from_f_float(f64::NAN), None);
        for f in -40..=120 {
            assert_eq!(dc_from_f_float(f64::from(f)), Some(crate::encoding::dc_from_f(f)), "{f}");
        }
        assert_eq!(dc_from_c(-3.25), Some(-33));
        assert_eq!(dc_from_c(4.04), Some(40));
        assert_eq!(dc_from_c(f64::INFINITY), None);
        assert!((f_float_from_dc(44) - 39.92).abs() < 1e-9);
    }
}
