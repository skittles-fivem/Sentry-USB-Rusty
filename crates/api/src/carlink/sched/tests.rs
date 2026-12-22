//! The schedule store (P4.2..P4.6): counters, resets, sharing, reconcile,
//! car reads, read-backs and the `sched` build.

use super::*;
use sentryusb_carlink::payload::{CarReadState, ItemBody, Origin};
use std::sync::Mutex as StdMutex;

struct Log(StdMutex<Vec<(u64, Origin, Vec<ItemId>)>>);

impl Hooks for Arc<Log> {
    fn changed(&self, c: &Change) {
        self.0.lock().unwrap().push((c.ver, c.origin, c.items_changed.clone()));
    }
}

fn open(dir: &Path, src: &Arc<FakeSources>) -> (SchedStore, Arc<Log>) {
    let s = SchedStore::open(dir, 1_000, Arc::clone(src) as Arc<dyn PiSources>, Arc::new(StdMutex::new(SchedInfo::default())));
    let log = Arc::new(Log(StdMutex::new(Vec::new())));
    s.set_hooks(Box::new(Arc::clone(&log)));
    (s, log)
}

fn ident() -> Ident {
    Ident { car: "c1".into(), vin_h: "0123456789abcdef".into(), pi_kid: "fedcba9876543210".into() }
}

fn bh(start: u16) -> ItemBody {
    ItemBody::BatteryHeat { name: Some("Morning".into()), days: 62, start, max_minutes: Some(60), one_time: false, times: None, target_dc: Some(100), start_below_dc: None, enabled: true }
}

fn charge(id: u64, lat: f32) -> RawCarItem {
    RawCarItem::Charge {
        id,
        name: "Home".into(),
        days_of_week: 127,
        start_enabled: true,
        start_time: 120,
        end_enabled: false,
        end_time: 0,
        one_time: false,
        enabled: true,
        lat,
        lon: 4.9,
    }
}

#[test]
fn the_first_start_is_ver_1_with_every_item_at_1_and_n_0() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    assert_eq!(s.ver(), 1);
    assert_eq!(s.item_ver(&ItemId::Warmup), Some(1));
    let v = s.view();
    assert_eq!(v.n, 0);
    assert!(!v.shared);
    assert_eq!(v.items["wu"].origin, "pi");
}

#[test]
fn ver_and_n_survive_a_restart_and_never_go_back() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    s.set_sharing(true, Some("Europe/Amsterdam".into()), 2_000);
    let a = s.build(&ident(), 3_000).unwrap();
    let b = s.build(&ident(), 4_000).unwrap();
    assert_eq!((a.n, b.n), (1, 2));
    assert_eq!(a.ver, b.ver);
    drop(s);
    let (s, _) = open(d.path(), &src);
    let c = s.build(&ident(), 5_000).unwrap();
    assert_eq!(c.n, 3);
    assert_eq!(c.ver, b.ver);
}

#[test]
fn a_repair_sets_the_list_and_every_item_ver_to_1_and_keeps_the_bh_mark() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    src.items.lock().unwrap().push((ItemId::BatteryHeat(1_700_000_000), bh(360)));
    let (s, _) = open(d.path(), &src);
    s.set_sharing(true, Some("Europe/Amsterdam".into()), 2_000);
    src.items.lock().unwrap()[1].1 = bh(370);
    s.reconcile_pi(3_000);
    assert!(s.ver() >= 3);
    s.build(&ident(), 3_500).unwrap();
    s.reset_counters(4_000);
    assert_eq!(s.ver(), 1);
    assert_eq!(s.item_ver(&ItemId::BatteryHeat(1_700_000_000)), Some(1));
    assert_eq!(s.item_ver(&ItemId::Warmup), Some(1));
    let v = s.view();
    assert_eq!(v.n, 0);
    assert!(!v.shared, "the new pairing's settings decide sharing again");
    assert_eq!(lock(&s.st).file.bh_mark, 1_700_000_000);
    s.set_sharing(true, Some("Europe/Amsterdam".into()), 5_000);
    let m = s.build(&ident(), 6_000).unwrap();
    assert_eq!(m.n, 1);
    assert_eq!(m.ver, 2);
    // I.8: an edit with `base_version:1` after the re-pair succeeds.
    let edit = SchedArgs::Edit { base_version: 1, item: ItemId::BatteryHeat(1_700_000_000), body: bh(380) };
    assert!(s.sm_apply(&edit, 7_000).is_ok());
}

#[test]
fn sharing_off_on_and_a_zone_change_each_bump_ver() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, log) = open(d.path(), &src);
    assert_eq!(s.set_sharing(true, Some("Europe/Amsterdam".into()), 2_000), Some(2));
    assert_eq!(s.set_sharing(true, Some("Europe/Amsterdam".into()), 2_100), None);
    assert_eq!(s.set_sharing(false, Some("Europe/Amsterdam".into()), 2_200), Some(3));
    assert_eq!(s.set_sharing(true, Some("Europe/Amsterdam".into()), 2_300), Some(4));
    assert_eq!(s.item_ver(&ItemId::Warmup), Some(1));
    assert_eq!(s.set_sharing(true, Some("America/New_York".into()), 2_400), Some(5));
    assert_eq!(s.item_ver(&ItemId::Warmup), Some(5), "a zone change: every Pi item takes that ver");
    let l = log.0.lock().unwrap();
    assert_eq!(l.last().unwrap(), &(5, Origin::Pi, vec![ItemId::Warmup]));
}

#[test]
fn an_unnameable_zone_is_tz_unknown_and_keeps_the_last_zone() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    s.set_sharing(false, None, 2_000);
    assert!(lock(&s.info()).tz_unknown);
    let m = s.build(&ident(), 3_000).unwrap();
    assert!(!m.shared);
    assert!(m.items.is_empty());
    assert!(m.car_read.is_none());
    assert_eq!(m.tz, "Europe/Amsterdam");
}

#[test]
fn a_crash_between_the_data_write_and_the_counters_is_one_pi_change_at_start() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    assert_eq!(s.ver(), 1);
    drop(s);
    // The data file changed but sync.json was never written.
    src.items.lock().unwrap().push((ItemId::BatteryHeat(1_700_000_005), bh(360)));
    let (s, _) = open(d.path(), &src);
    assert_eq!(s.ver(), 2);
    assert_eq!(s.item_ver(&ItemId::BatteryHeat(1_700_000_005)), Some(2));
    assert_eq!(s.item_ver(&ItemId::Warmup), Some(1));
    assert_eq!(s.view().items["bh-1700000005"].origin, "pi");
    // A second open finds nothing new.
    drop(s);
    let (s, _) = open(d.path(), &src);
    assert_eq!(s.ver(), 2);
}

#[test]
fn pi_change_records_one_ver_with_its_origin_and_nothing_for_no_change() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, log) = open(d.path(), &src);
    let (_, v) = s
        .pi_change(Origin::Sm, 2_000, || {
            src.items.lock().unwrap().push((ItemId::BatteryHeat(1_700_000_010), bh(360)));
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(v, Some(2));
    assert_eq!(s.view().items["bh-1700000010"].origin, "sm");
    let (_, v) = s.pi_change(Origin::Pi, 3_000, || Ok::<(), ()>(())).unwrap();
    assert_eq!(v, None);
    // A deletion propagates: the id leaves the store at a new ver.
    let (_, v) = s
        .pi_change(Origin::Pi, 4_000, || {
            src.items.lock().unwrap().retain(|(i, _)| *i == ItemId::Warmup);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(v, Some(3));
    assert!(s.item_ver(&ItemId::BatteryHeat(1_700_000_010)).is_none());
    let l = log.0.lock().unwrap();
    assert_eq!(l[0], (2, Origin::Sm, vec![ItemId::BatteryHeat(1_700_000_010)]));
    assert_eq!(l[1], (3, Origin::Pi, vec![ItemId::BatteryHeat(1_700_000_010)]));
}

#[test]
fn car_reads_add_remove_and_ignore_float_noise() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, log) = open(d.path(), &src);
    assert_eq!(s.car_read(&[charge(5, 52.1)], 2_000), Some(2));
    assert_eq!(s.view().items["ch-5"].origin, "car");
    assert_eq!(s.view().car_read.state, "ok");
    // f32 noise well inside 20 µdeg: no new ver, but a new `n` is asked for.
    assert_eq!(s.car_read(&[charge(5, 52.100_005)], 3_000), None);
    assert_eq!(log.0.lock().unwrap().last().unwrap().0, 0);
    // A schedule removed in the car (or the Tesla app) leaves at a car ver.
    assert_eq!(s.car_read(&[], 4_000), Some(3));
    assert!(s.item_ver(&ItemId::Charge(5)).is_none());
    // Id 0 is unaddressable; its raw id is still kept for B.1a.
    assert_eq!(s.car_read(&[charge(0, 52.1)], 5_000), None);
    assert_eq!(s.view().car_read.unaddressable, 1);
    assert_eq!(s.car_raw_ids(), vec![0]);
}

#[test]
fn a_failed_or_asleep_read_keeps_the_car_copy() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    s.car_read(&[charge(5, 52.1)], 2_000);
    s.car_read_failed(CarReadState::Asleep);
    assert_eq!(s.view().car_read.state, "asleep");
    // The page can still show it, with the time it was read.
    let (at, items, left_out) = s.last_read().unwrap();
    assert_eq!((at, items.len(), left_out), (2_000, 1, 0));
    assert!(matches!(&items[0], RawCarItem::Charge { id: 5, start_time: 120, .. }), "{items:?}");
    assert_eq!(s.item_ver(&ItemId::Charge(5)), Some(2));
    assert_eq!(s.ver(), 2);
}

#[test]
fn a_read_back_records_other_car_changes_first_then_the_write_with_its_origin() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, log) = open(d.path(), &src);
    s.car_read(&[charge(5, 52.1)], 2_000);
    // The Pi page wrote ch-5 (start 120 -> 150); meanwhile ch-9 appeared.
    let mut edited = charge(5, 52.1);
    if let RawCarItem::Charge { start_time, .. } = &mut edited {
        *start_time = 150;
    }
    let v = s.car_write_read_back(&[edited, charge(9, 51.0)], ItemId::Charge(5), Origin::Pi, 3_000);
    assert_eq!(v, Some(4));
    let view = s.view();
    assert_eq!(view.items["ch-9"].origin, "car");
    assert_eq!(view.items["ch-9"].ver, 3);
    assert_eq!(view.items["ch-5"].origin, "pi");
    assert_eq!(view.items["ch-5"].ver, 4);
    let l = log.0.lock().unwrap();
    assert_eq!(l[l.len() - 2], (3, Origin::Car, vec![ItemId::Charge(9)]));
    assert_eq!(l[l.len() - 1], (4, Origin::Pi, vec![ItemId::Charge(5)]));
}

#[test]
fn build_orders_items_and_truncates_car_items_only() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    for i in 0..20u64 {
        src.items.lock().unwrap().push((ItemId::BatteryHeat(1_700_000_000 + i), bh(360)));
    }
    let (s, _) = open(d.path(), &src);
    s.set_sharing(true, Some("Europe/Amsterdam".into()), 2_000);
    let raw: Vec<RawCarItem> = (1..=50u64).map(|i| charge(i, 52.1)).collect();
    s.car_read(&raw, 3_000);
    let m = s.build(&ident(), 4_000).unwrap();
    assert_eq!(m.items.len(), 64);
    assert_eq!(m.items.iter().filter(|i| matches!(i.id, ItemId::BatteryHeat(_))).count(), 20);
    assert_eq!(m.items.last().unwrap().id, ItemId::Warmup);
    assert_eq!(m.items[0].id, ItemId::Charge(1));
    let cr = m.car_read.unwrap();
    assert!(cr.truncated);
    assert_eq!(cr.state, CarReadState::Ok);
    assert_eq!(lock(&s.info()).sched_ver, Some(m.ver));
}

#[test]
fn a_never_read_car_is_never_with_no_ok_ms() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    s.set_sharing(true, Some("Europe/Amsterdam".into()), 2_000);
    s.car_read_failed(CarReadState::Asleep);
    let cr = s.build(&ident(), 3_000).unwrap().car_read.unwrap();
    assert_eq!(cr.state, CarReadState::Never);
    assert_eq!(cr.ok_ms, None);
}

#[test]
fn a_corrupt_sync_file_starts_over() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join(DIR)).unwrap();
    std::fs::write(d.path().join(DIR).join(SYNC_FILE), b"{not json").unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    assert_eq!(s.ver(), 1);
}

/// S.2 v1.3 (Q108): `pi_invalid` is sent while shared (absent rather than 0,
/// absent while not shared), a change of the count alone is owed a publish
/// without a new `ver`, and hidden schedules count towards the limit of 20.
#[test]
fn pi_invalid_is_sent_while_shared_and_counts_towards_the_limit() {
    use std::sync::atomic::Ordering;
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    src.invalid.store(2, Ordering::SeqCst);
    let unshared = s.build(&ident(), 2_000).unwrap();
    assert_eq!(unshared.pi_invalid, 0, "absent while not shared");
    assert!(!s.pi_invalid_changed(), "not shared: nothing owed");
    s.set_sharing(true, Some("Europe/Amsterdam".into()), 3_000);
    let shared = s.build(&ident(), 4_000).unwrap();
    assert_eq!(shared.pi_invalid, 2);
    let ver = shared.ver;
    assert!(!s.pi_invalid_changed());
    src.invalid.store(1, Ordering::SeqCst);
    assert!(s.pi_invalid_changed());
    let again = s.build(&ident(), 5_000).unwrap();
    assert_eq!((again.pi_invalid, again.ver), (1, ver), "same ver, new n");
    assert!(again.n > shared.n);
    // 18 shown + 2 hidden = 20: one more is "Too many schedules".
    src.invalid.store(2, Ordering::SeqCst);
    for i in 0..18u16 {
        src.items.lock().unwrap().push((ItemId::BatteryHeat(1_765_000_000 + u64::from(i)), bh(300 + i)));
    }
    s.reconcile_pi(6_000);
    let add = SchedArgs::Add { base_version: s.ver(), body: bh(400) };
    assert_eq!(s.conflict(&add), Err(SmRefusal::Precondition(TOO_MANY)));
    assert_eq!(s.sm_apply(&add, 7_000), Err(SmRefusal::Precondition(TOO_MANY)));
    src.invalid.store(1, Ordering::SeqCst);
    assert_eq!(s.conflict(&add), Ok(()));
}

/// S.2 v1.3 (Q113, I.8): a Pi that never knew its zone publishes
/// `shared:false` with `tz` `Etc/UTC` (a placeholder SM ignores).
#[test]
fn a_pi_that_never_knew_its_zone_publishes_unshared_with_etc_utc() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    *src.tz.lock().unwrap() = None;
    let (s, _) = open(d.path(), &src);
    s.set_sharing(false, None, 2_000);
    let m = s.build(&ident(), 3_000).unwrap();
    assert!(!m.shared);
    assert_eq!(m.tz, "Etc/UTC");
    assert!(m.items.is_empty() && m.car_read.is_none());
}

/// Q106: the Pi page's conflict rule: an item newer than the page's `ver`
/// or gone is changed; a `ver` above the list's is changed (the page reloads);
/// another item from the same page passes; 64 items refuse an add while the
/// list is shared (the cap is the shared list's), not while it is not.
#[test]
fn the_page_conflict_rule() {
    let d = tempfile::tempdir().unwrap();
    let src = FakeSources::new();
    let (s, _) = open(d.path(), &src);
    s.car_read(&[charge(5, 52.0), charge(6, 52.0)], 2_000);
    let v = s.ver();
    s.car_read(&[charge(5, 53.0), charge(6, 52.0)], 3_000);
    let now = s.ver();
    assert!(now > v);
    assert_eq!(s.page_conflict(v, Some(ItemId::Charge(5))), Err(PageRefusal::Changed { ver: now }));
    assert_eq!(s.page_conflict(v, Some(ItemId::Charge(6))), Ok(()));
    assert_eq!(s.page_conflict(now, Some(ItemId::Charge(5))), Ok(()));
    assert_eq!(s.page_conflict(now, Some(ItemId::Charge(7))), Err(PageRefusal::Changed { ver: now }));
    assert_eq!(s.page_conflict(now + 1, None), Err(PageRefusal::Changed { ver: now }));
    assert_eq!(s.page_conflict(now, None), Ok(()));
    let many: Vec<RawCarItem> = (1..=63).map(|i| charge(i, 52.0)).collect();
    s.set_sharing(true, Some("Europe/Amsterdam".into()), 3_500);
    s.car_read(&many, 4_000);
    assert_eq!(s.page_conflict(s.ver(), None), Err(PageRefusal::TooMany));
    s.set_sharing(false, Some("Europe/Amsterdam".into()), 5_000);
    let more: Vec<RawCarItem> = (1..=64).map(|i| charge(i, 52.0)).collect();
    s.car_read(&more, 6_000);
    assert_eq!(s.page_conflict(s.ver(), None), Ok(()), "never paired: no list cap");
}
