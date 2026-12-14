//! The car's state in the status (`vehicle.state`): each key from its reading,
//! the ages, the telemetry daemon's file next to a command's own reads, the car
//! the values belong to, and the size of the largest status.

use std::sync::Arc;
use std::time::Duration;

use sentryusb_carlink::caps::{LIMIT_MAX, Limits};
use sentryusb_carlink::encoding::{Ulid, b64url_encode};
use sentryusb_carlink::envelope::Topic;
use sentryusb_carlink::json::Value;
use sentryusb_carlink::keys::{KeyRole, PublicKey, vin_h as hash_vin};
use sentryusb_carlink::payload::{BleState, Gear, ResStatus, StateItem, StateVal, Status, Vehicle, WarmupLive, WarmupState};
use sentryusb_tesla_ble::carlink::cmd::CopLevel;
use sentryusb_tesla_ble::carlink::read::{
    Bcs, ChargeSnap, ChargingState, ClimateSnap, ClosureState, Closures, ClosuresSnap, CopState, DefrostState, KeeperState,
    LatchState, LockState, MediaSnap, PreconStatus, SentryState, Sleep, Snap, SwStatus, SwUpdateSnap,
};
use sentryusb_tesla_ble::carlink::readings::{At, Readings};

use super::core::{STATUS_EVERY_MS, seal_status};
use super::env::{Env as _, FakeEnv};
use super::exec::Observed;
use super::sidefx::CarCache;
use super::sim::SimCar;
use super::tests::{T0, obj, open_res, open_status, pair_req, req, seal_req, sm_key, vin_h};
use super::ui::SettingsUpdate;
use super::verbs::CarFacts;
use super::{HostRef, Service, link::Host as _};

const OTHER_VIN: &str = "5YJ3E1EA4JF000002";
const CYBERTRUCK: CarFacts = CarFacts { model_x: false, cybertruck: true };
const NOW: u64 = 1_000_000;

fn bcs() -> Bcs {
    let c = ClosureState::Closed;
    Bcs {
        sleep: Sleep::Awake,
        user_present: Some(false),
        lock: LockState::Locked,
        closures: Closures {
            front_driver_door: c,
            front_passenger_door: c,
            rear_driver_door: c,
            rear_passenger_door: ClosureState::Open,
            trunk: c,
            frunk: ClosureState::Ajar,
            charge_port: c,
            tonneau: c,
        },
        tonneau_pct: None,
    }
}

fn charge() -> ChargeSnap {
    ChargeSnap {
        charging_state: Some(ChargingState::Charging),
        limit_soc: Some(80),
        current_request: Some(16),
        latch: Some(LatchState::Engaged),
        precon_status: Some(PreconStatus::Idle),
        plugged: Some(true),
        precon_supported: None,
        precon_allowed: None,
    }
}

fn climate() -> ClimateSnap {
    ClimateSnap {
        is_climate_on: Some(true),
        driver_temp_setting: Some(21.5),
        defrost: Some(DefrostState::Normal),
        seat_heater: Default::default(),
        seat_fan_fl: Some(2),
        seat_fan_fr: None,
        auto_seat_fl: Some(true),
        auto_seat_fr: None,
        steering_wheel_heater: Some(false),
        bioweapon: Some(false),
        keeper: Some(KeeperState::Party),
        cop: Some(CopState::FanOnly),
        cop_level: Some(CopLevel::Medium),
    }
}

fn closures() -> ClosuresSnap {
    ClosuresSnap {
        window_driver_front: Some(false),
        window_passenger_front: Some(false),
        window_driver_rear: Some(true),
        window_passenger_rear: None,
        sun_roof_percent_open: Some(40),
        sentry: Some(SentryState::Armed),
        valet_mode: Some(false),
        speed_limit_active: Some(true),
        speed_limit_mph: Some(75.0),
        remote_start: Some(false),
    }
}

/// Every kind, read at `at`.
fn all(vin_h: String, at: u64) -> Readings {
    let mut r = Readings::new(vin_h);
    r.bcs = Some(At { at_mono: at, s: bcs() });
    r.charge = Some(At { at_mono: at, s: charge() });
    r.climate = Some(At { at_mono: at, s: climate() });
    r.closures = Some(At { at_mono: at, s: closures() });
    r.media = Some(At { at_mono: at, s: MediaSnap { volume: Some(2.5) } });
    r.software_update = Some(At { at_mono: at, s: SwUpdateSnap { status: None } });
    r
}

fn cache(r: &Readings) -> CarCache {
    let mut c = CarCache::default();
    c.merge(r, NOW);
    c
}

fn get(v: &Vehicle, key: &str) -> Option<(StateVal, u64)> {
    v.state.iter().find(|i| i.key() == key).map(|i| (i.v(), i.age_ms))
}

fn state_of(c: &CarCache, car: &CarFacts) -> Vec<(&'static str, StateVal)> {
    c.state(car, NOW).iter().map(|i| (i.key(), i.v())).collect()
}

/// The keys one snap alone gives.
fn of_snap(s: Snap) -> Vec<(&'static str, StateVal)> {
    let mut c = CarCache::default();
    c.observe(&Observed::Snap { snap: &s, at_mono: NOW }, NOW);
    state_of(&c, &CarFacts::default())
}

// ------------------------------------------------------------------ the values

#[test]
fn every_key_comes_from_its_reading() {
    use StateVal::{Bool, Int, Word};
    let c = cache(&all(vin_h(), NOW));
    let want = [
        ("locked", Bool(true)),
        ("doors_open", Int(8)),
        ("frunk_open", Bool(true)),
        ("trunk_open", Bool(false)),
        ("charge_port_open", Bool(false)),
        ("tonneau_open", Bool(false)),
        ("cable_latched", Bool(true)),
        ("charging", Bool(true)),
        ("limit_pct", Int(80)),
        ("amps", Int(16)),
        ("precond_on", Bool(false)),
        ("hvac_on", Bool(true)),
        ("defrost_on", Bool(false)),
        ("wheel_heat", Bool(false)),
        ("bioweapon", Bool(false)),
        ("set_dc", Int(215)),
        ("keeper", Word("camp")),
        ("cop", Word("fan_only")),
        ("cop_level", Word("medium")),
        ("windows_open", Bool(true)),
        ("sunroof_pct", Int(40)),
        ("sentry_on", Bool(true)),
        ("valet_on", Bool(false)),
        ("limit_on", Bool(true)),
        ("limit_mph", Int(75)),
        ("drive_enabled", Bool(false)),
        ("volume", Int(25)),
        ("update_state", Word("none")),
    ];
    assert_eq!(state_of(&c, &CYBERTRUCK), want);
    // A car without a tonneau never gets the key; everything else is the same.
    let no_tonneau: Vec<_> = want.into_iter().filter(|(k, _)| *k != "tonneau_open").collect();
    assert_eq!(state_of(&c, &CarFacts::default()), no_tonneau);
}

#[test]
fn a_key_the_car_does_not_give_is_left_out() {
    let empty_charge = ChargeSnap {
        charging_state: None,
        limit_soc: None,
        current_request: None,
        latch: None,
        precon_status: None,
        plugged: None,
        precon_supported: None,
        precon_allowed: None,
    };
    let empty_climate = ClimateSnap {
        is_climate_on: None,
        driver_temp_setting: None,
        defrost: None,
        seat_heater: Default::default(),
        seat_fan_fl: None,
        seat_fan_fr: None,
        auto_seat_fl: None,
        auto_seat_fr: None,
        steering_wheel_heater: None,
        bioweapon: None,
        keeper: None,
        cop: None,
        cop_level: None,
    };
    let empty_closures = ClosuresSnap {
        window_driver_front: None,
        window_passenger_front: None,
        window_driver_rear: None,
        window_passenger_rear: None,
        sun_roof_percent_open: None,
        sentry: None,
        valet_mode: None,
        speed_limit_active: None,
        speed_limit_mph: None,
        remote_start: None,
    };
    for s in [
        Snap::Charge(empty_charge),
        Snap::Climate(empty_climate),
        Snap::Closures(empty_closures),
        Snap::Media(MediaSnap { volume: None }),
        // The car's own `Unknown` is not `none`.
        Snap::SwUpdate(SwUpdateSnap { status: Some(SwStatus::Unknown) }),
    ] {
        assert!(of_snap(s.clone()).is_empty(), "{s:?}");
    }
    // Never a negative number.
    let s = Snap::Charge(ChargeSnap { limit_soc: Some(-1), current_request: Some(-5), ..empty_charge });
    assert!(of_snap(s).is_empty());
    assert!(of_snap(Snap::Climate(ClimateSnap { driver_temp_setting: Some(-3.0), ..empty_climate })).is_empty());
    assert!(of_snap(Snap::Media(MediaSnap { volume: Some(-0.5) })).is_empty());
    // The software update words.
    for (st, word) in [
        (None, "none"),
        (Some(SwStatus::Available), "available"),
        (Some(SwStatus::Scheduled), "scheduled"),
        (Some(SwStatus::DownloadingWifiWait), "wifi_wait"),
        (Some(SwStatus::Downloading), "downloading"),
        (Some(SwStatus::Installing), "installing"),
    ] {
        assert_eq!(of_snap(Snap::SwUpdate(SwUpdateSnap { status: st })), [("update_state", StateVal::Word(word))]);
    }
}

#[test]
fn one_unknown_door_drops_doors_open_only() {
    let mut r = Readings::new(vin_h());
    let mut b = bcs();
    b.closures.front_driver_door = ClosureState::Unknown;
    r.bcs = Some(At { at_mono: NOW, s: b });
    let c = cache(&r);
    let keys: Vec<_> = state_of(&c, &CarFacts::default()).into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, ["locked", "frunk_open", "trunk_open", "charge_port_open"]);
    let v = c.vehicle(Vehicle::default(), NOW);
    assert_eq!((v.bcs, v.asleep, v.user_present), (None, Some(false), Some(false)), "bcs is all or nothing, as before");
}

// ------------------------------------------------------------------ newest wins

#[test]
fn an_older_reading_never_replaces_a_newer_one() {
    let snap = |limit, at| (Snap::Charge(ChargeSnap { limit_soc: Some(limit), ..charge() }), at);
    let file = |limit, at| {
        let mut r = Readings::new(vin_h());
        r.charge = Some(At { at_mono: at, s: ChargeSnap { limit_soc: Some(limit), ..charge() } });
        r
    };
    let limit = |c: &CarCache| {
        let i = c.state(&CarFacts::default(), NOW).into_iter().find(|i| i.key() == "limit_pct").unwrap();
        (i.v(), i.age_ms)
    };
    // A command's read, then an older one from the daemon's file.
    let mut c = CarCache::default();
    let (s, at) = snap(70, NOW - 1000);
    c.observe(&Observed::Snap { snap: &s, at_mono: at }, NOW);
    c.merge(&file(50, NOW - 2000), NOW);
    assert_eq!(limit(&c), (StateVal::Int(70), 1000));
    // A newer one from the file, then an older command's.
    c.merge(&file(60, NOW - 500), NOW);
    let (s, at) = snap(90, NOW - 700);
    c.observe(&Observed::Snap { snap: &s, at_mono: at }, NOW);
    assert_eq!(limit(&c), (StateVal::Int(60), 500));
    // A time later than now is ignored, from either side.
    c.merge(&file(10, NOW + 1), NOW);
    let (s, at) = snap(11, NOW + 1);
    c.observe(&Observed::Snap { snap: &s, at_mono: at }, NOW);
    assert_eq!(limit(&c), (StateVal::Int(60), 500));
    // The same for the body controller, which also fills `bcs`.
    let b = bcs();
    c.observe(&Observed::Bcs { bcs: &b, at_mono: NOW - 10 }, NOW);
    let mut r = Readings::new(vin_h());
    r.bcs = Some(At { at_mono: NOW - 20, s: Bcs { lock: LockState::Unlocked, ..b } });
    c.merge(&r, NOW);
    let v = c.vehicle(Vehicle::default(), NOW);
    assert_eq!(v.bcs.map(|b| (b.locked, b.age_ms)), Some((true, 10)));
}

// ------------------------------------------------------------------ the service

struct S {
    _dir: tempfile::TempDir,
    file: std::path::PathBuf,
    env: Arc<FakeEnv>,
    car: SimCar,
    svc: &'static Service,
    pi: PublicKey,
    n: u64,
}

/// A paired, connected service whose daemon writes `file`.
fn service() -> S {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("readings.json");
    let env = Arc::new(FakeEnv::new(T0));
    env.follow_tokio();
    // Old readings need a monotonic clock that has run for a while.
    env.mono.store(100_000_000, std::sync::atomic::Ordering::SeqCst);
    *env.readings.lock().unwrap() = Some(file.clone());
    let car = SimCar::new(env.clone());
    let svc = Service::for_tests_with(&dir.path().join("ctl"), env.clone(), Arc::new(car.clone()), Some(dir.path().join("flag")));
    let mut s = S { _dir: dir, file, env, car, svc, pi: sm_key().public(), n: 0 };
    s.pair();
    s
}

impl S {
    fn pair(&mut self) {
        let v = self.svc.pair(pair_req(&sm_key())).unwrap();
        self.pi = PublicKey::parse_text(&v.paired.unwrap().pi_key, KeyRole::Pi).unwrap();
        let groups = sentryusb_carlink::registry::Group::SWITCHABLE.iter().map(|g| (g.as_str().to_string(), true)).collect();
        self.svc.set_settings_now(SettingsUpdate { master_on: Some(true), groups: Some(groups), ..Default::default() }).unwrap();
        self.connect();
    }

    fn connect(&self) -> Status {
        let plan = HostRef(self.svc).begin_connection().unwrap();
        let b = HostRef(self.svc).subscribed(plan.epoch).unwrap().unwrap();
        open_status(&b, &self.pi)
    }

    fn mono(&self) -> u64 {
        self.env.mono_ms()
    }

    /// The status the service's own tick queues for the link, if any: it is
    /// `status_tick` that must read the daemon's file before each status.
    fn tick(&self) -> Option<Status> {
        let queued = || self.svc.outbox().snapshot().into_iter().filter(|m| m.t == Topic::Status).collect::<Vec<_>>();
        let before = queued().len();
        self.svc.status_tick();
        let mut new = queued().split_off(before);
        assert!(new.len() <= 1, "one status a tick");
        let m = new.pop()?;
        assert!(!m.bytes.windows(4).any(|w| w == b"null"));
        Some(open_status(&m.bytes, &self.pi))
    }

    /// The next status that is due whatever happens.
    fn next(&self) -> Vehicle {
        self.env.advance(STATUS_EVERY_MS);
        self.tick().expect("every 30 s").vehicle
    }

    async fn run(&mut self, verb: &'static str, args: &str) -> ResStatus {
        self.n += 1;
        let sentryusb_carlink::registry::Lookup::Row(row) = sentryusb_carlink::registry::lookup(verb) else { panic!("{verb}") };
        let tier = u64::from(row.tier);
        let r = req(self.n, self.n, verb, obj(args), tier);
        HostRef(self.svc).handle_req(seal_req(&r, &sm_key(), self.env.now_ms())).unwrap();
        for _ in 0..2000 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let sent = self.svc.outbox().snapshot();
            let mut res = sent.iter().filter(|m| m.t == Topic::Res).map(|m| open_res(&m.bytes, &self.pi));
            let fin = res.find(|x| x.id == r.id && x.fin.is_some());
            if let Some(f) = fin.filter(|_| !self.svc.is_running()) {
                return f.status;
            }
        }
        panic!("{verb} did not finish");
    }
}

#[tokio::test(start_paused = true)]
async fn a_bad_or_missing_file_gives_no_state_and_the_status_still_goes_out() {
    let s = service();
    assert!(s.next().state.is_empty(), "no file");
    all(vin_h(), s.mono()).store(&s.file).unwrap();
    let whole = std::fs::read(&s.file).unwrap();
    std::fs::write(&s.file, &whole[..whole.len() / 2]).unwrap();
    assert!(s.next().state.is_empty(), "half a file");
    std::fs::write(&s.file, b"\xff\x00 not json").unwrap();
    assert!(s.next().state.is_empty(), "damaged");
    std::fs::write(&s.file, b"").unwrap();
    assert!(s.next().state.is_empty(), "empty");
    all(vin_h(), s.mono() + 10 * 60_000).store(&s.file).unwrap();
    assert!(s.next().state.is_empty(), "from the future");
    all(hash_vin(OTHER_VIN).unwrap(), s.mono()).store(&s.file).unwrap();
    let v = s.next();
    assert!(v.state.is_empty() && v.bcs.is_none(), "another car's");
    // A sound one, and on the first status of a connection too.
    all(vin_h(), s.mono()).store(&s.file).unwrap();
    let first = s.connect().vehicle;
    assert_eq!(get(&first, "limit_pct"), Some((StateVal::Int(80), 0)));
    assert_eq!(first.state.len(), 27, "every key but the tonneau");
    // A file that goes away later takes nothing back.
    std::fs::remove_file(&s.file).unwrap();
    assert_eq!(get(&s.next(), "limit_pct"), Some((StateVal::Int(80), STATUS_EVERY_MS)));
}

#[tokio::test(start_paused = true)]
async fn state_keeps_its_age_while_the_rest_is_gone_after_ten_minutes() {
    let s = service();
    let h6 = 6 * 3_600_000;
    all(vin_h(), s.mono()).store(&s.file).unwrap();
    let v = s.next();
    assert_eq!((v.asleep, v.user_present, v.bcs.is_some()), (Some(false), Some(false), true));
    s.env.advance(10 * 60_000 - 2 * STATUS_EVERY_MS);
    assert!(s.next().bcs.is_some(), "10 minutes old");
    let v = s.next();
    assert_eq!((v.asleep, v.user_present, v.bcs.is_none()), (None, None, true));
    assert_eq!(get(&v, "locked"), Some((StateVal::Bool(true), 10 * 60_000 + STATUS_EVERY_MS)));
    s.env.advance(h6 - 10 * 60_000 - 2 * STATUS_EVERY_MS);
    assert_eq!(get(&s.next(), "limit_pct"), Some((StateVal::Int(80), h6)));
    // The wall clock steps either way: no age moves.
    for to in [T0 - 3_600_000, T0 + 400 * 86_400_000] {
        s.env.step_wall(to);
        let v = s.connect().vehicle;
        assert!(!v.state.is_empty() && v.state.iter().all(|i| i.age_ms == h6), "{:?}", v.state);
    }
}

#[tokio::test(start_paused = true)]
async fn ages_alone_make_no_status_and_a_changed_value_makes_one() {
    let s = service();
    all(vin_h(), s.mono()).store(&s.file).unwrap();
    s.next();
    let mut sent = 0;
    for _ in 0..60 {
        s.env.advance(1000);
        // The daemon reads the same values again every few seconds.
        all(vin_h(), s.mono()).store(&s.file).unwrap();
        sent += usize::from(s.tick().is_some());
    }
    assert_eq!(sent, 2, "one per 30 s");
    let mut r = all(vin_h(), s.mono());
    r.charge = Some(At { at_mono: s.mono(), s: ChargeSnap { limit_soc: Some(90), ..charge() } });
    r.store(&s.file).unwrap();
    s.env.advance(1999);
    assert!(s.tick().is_none(), "2 s after the last one at the earliest");
    s.env.advance(1);
    assert_eq!(get(&s.tick().unwrap().vehicle, "limit_pct"), Some((StateVal::Int(90), 2000)));
    s.env.advance(5000);
    assert!(s.tick().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_commands_own_reads_fill_the_state() {
    let mut s = service();
    s.run("climate-on", "{}").await;
    let v = s.next();
    assert_eq!(get(&v, "hvac_on").map(|x| x.0), Some(StateVal::Bool(true)));
    assert_eq!(get(&v, "set_dc").map(|x| x.0), Some(StateVal::Int(210)));
    assert_eq!(get(&v, "locked").map(|x| x.0), Some(StateVal::Bool(true)));
    assert_eq!(get(&v, "limit_pct"), None, "not read");
    // An older reading in the daemon's file changes nothing.
    let mut r = Readings::new(vin_h());
    let off = ClimateSnap { is_climate_on: Some(false), ..climate() };
    r.climate = Some(At { at_mono: 1, s: off });
    r.store(&s.file).unwrap();
    assert_eq!(get(&s.next(), "hvac_on").map(|x| x.0), Some(StateVal::Bool(true)));
    // A newer one does.
    r.climate = Some(At { at_mono: s.mono(), s: off });
    r.store(&s.file).unwrap();
    assert_eq!(get(&s.next(), "hvac_on"), Some((StateVal::Bool(false), STATUS_EVERY_MS)));
    // A command that fails to read changes nothing.
    s.car.set(|c| c.read_fail = 9);
    s.run("climate-on", "{}").await;
    assert_eq!(get(&s.next(), "hvac_on").map(|x| x.0), Some(StateVal::Bool(false)));
}

#[tokio::test(start_paused = true)]
async fn the_keys_without_a_read_are_never_sent() {
    let mut s = service();
    for (verb, args) in [
        ("guest-mode", r#"{"on":true}"#),
        ("keep-accessory", r#"{"on":true}"#),
        ("low-power-mode", r#"{"on":true}"#),
        ("pin-to-drive", r#"{"on":true,"pin":"1234"}"#),
    ] {
        assert_eq!(s.run(verb, args).await, ResStatus::Done, "{verb}");
    }
    for k in ["guest_on", "keep_acc", "low_power", "p2d_on", "seat_level", "seat_cool", "auto_seat"] {
        assert_eq!(StateItem::new(k, &Value::Bool(true), 0), None, "{k}");
    }
    let v = s.next();
    let keys: Vec<_> = v.state.iter().map(|i| i.key()).collect();
    assert_eq!(keys, ["locked", "doors_open", "frunk_open", "trunk_open", "charge_port_open"], "the body controller's only");
}

#[tokio::test(start_paused = true)]
async fn no_state_of_another_car() {
    let mut s = service();
    all(vin_h(), s.mono()).store(&s.file).unwrap();
    assert!(!s.next().state.is_empty());
    // No VIN for now: no state, but nothing is lost.
    let vin = s.env.vin.lock().unwrap().take();
    assert!(s.next().state.is_empty());
    std::fs::remove_file(&s.file).unwrap();
    *s.env.vin.lock().unwrap() = vin.clone();
    assert!(!s.next().state.is_empty());
    // The key's VIN is another car's: the readings are gone, also after it is
    // set back, and a read of the old command still out cannot bring them back.
    let old = super::ServiceFx(s.svc, s.svc.cache());
    *s.env.vin.lock().unwrap() = Some(OTHER_VIN.into());
    all(hash_vin(OTHER_VIN).unwrap(), s.mono()).store(&s.file).unwrap();
    let v = s.next();
    assert!(v.state.is_empty() && v.bcs.is_none());
    super::exec::SideFx::observed(&old, &Observed::Bcs { bcs: &bcs(), at_mono: s.mono() });
    std::fs::remove_file(&s.file).unwrap();
    *s.env.vin.lock().unwrap() = vin;
    let v = s.next();
    assert!(v.state.is_empty() && v.bcs.is_none());
    // Unpair: the same.
    all(vin_h(), s.mono()).store(&s.file).unwrap();
    assert!(!s.next().state.is_empty());
    std::fs::remove_file(&s.file).unwrap();
    let old = super::ServiceFx(s.svc, s.svc.cache());
    s.svc.unpair().unwrap();
    s.pair();
    super::exec::SideFx::observed(&old, &Observed::Bcs { bcs: &bcs(), at_mono: s.mono() });
    let v = s.next();
    assert!(v.state.is_empty() && v.bcs.is_none());
    // A repeat pairing over the old one, too.
    all(vin_h(), s.mono()).store(&s.file).unwrap();
    assert!(!s.next().state.is_empty());
    std::fs::remove_file(&s.file).unwrap();
    let mut again = pair_req(&sm_key());
    again.replace_confirm = true;
    again.replace_fingerprint = Some(sm_key().public().fingerprint());
    s.svc.pair(again).unwrap();
    assert!(s.connect().vehicle.state.is_empty());
}

// ------------------------------------------------------------------ the size

/// Every field at its longest, with every key of the table.
fn largest(verbs: Vec<String>) -> Status {
    // Over 1000 days since the read.
    let age = 99_999_999_999;
    let mut r = all(vin_h(), 1);
    let c = r.closures.as_mut().unwrap();
    c.s.sun_roof_percent_open = Some(100);
    c.s.speed_limit_mph = Some(200.0);
    c.s.remote_start = Some(false);
    let c = r.charge.as_mut().unwrap();
    c.s.limit_soc = Some(i32::MAX);
    c.s.current_request = Some(i32::MAX);
    c.s.charging_state = Some(ChargingState::Stopped);
    c.s.latch = Some(LatchState::Disengaged);
    r.media.as_mut().unwrap().s.volume = Some(20.0);
    r.software_update.as_mut().unwrap().s.status = Some(SwStatus::Downloading);
    let b = r.bcs.as_mut().unwrap();
    b.s.lock = LockState::Unlocked;
    b.s.closures.front_driver_door = ClosureState::Open;
    b.s.closures.front_passenger_door = ClosureState::Open;
    b.s.closures.frunk = ClosureState::Closed;
    let mut c = CarCache::default();
    c.merge(&r, age + 1);
    let state = c.state(&CYBERTRUCK, age + 1);
    assert_eq!(state.len(), 28);
    let hex = "0123456789abcdef".to_string();
    let max = (1u64 << 53) - 1;
    Status {
        car: "c9999999999".into(),
        vin_h: vin_h(),
        pi_kid: hex.clone(),
        sm_kid: hex,
        conn: b64url_encode(&[1; 12]),
        prev_conn: Some(b64url_encode(&[2; 12])),
        n: max,
        pi_ms: 99_999_999_999_999,
        clock_synced: false,
        control_on: false,
        // Schedules left out with its reason, and an error with its longest one:
        // both are longer than the status without them.
        allow: sentryusb_carlink::registry::Group::SWITCHABLE.iter().map(|g| g.as_str().to_string()).filter(|g| g != "schedules").collect(),
        ble: BleState::Error,
        ble_why: Some(sentryusb_carlink::payload::BleWhy::RepairRequired),
        sched_off: Some(sentryusb_carlink::payload::SchedOff::TzUnknown),
        rssi: Some(-127),
        session_vcsec: false,
        session_infotainment: false,
        vehicle: Vehicle {
            asleep: Some(false),
            user_present: Some(false),
            gear: Some(Gear::Sna),
            gear_age_ms: Some(age),
            bcs: Some(sentryusb_carlink::payload::Bcs {
                locked: false,
                doors_open: 15,
                frunk_open: false,
                trunk_open: false,
                charge_port_open: false,
                age_ms: 10 * 60_000,
            }),
            state,
        },
        busy: Some(sentryusb_carlink::payload::Busy { id: Ulid::new(T0, [1; 10]), verb: "charge-cable-unlatch".into() }),
        last_seq: max,
        access_used_hour: 9999,
        car_code_slots: 16,
        car_code_required: false,
        verbs,
        // `error` and its text is longer than heating and its method.
        warmup: Some(WarmupLive {
            state: WarmupState::Error,
            test: false,
            how: None,
            msg: Some("\u{1F697}".repeat(200)),
            pack_min_dc: Some(-400),
            pack_max_dc: Some(-400),
            in_window: false,
            plugged_in: Some(false),
            held: true,
            since_ms: 99_999_999_999_999,
            age_ms: Some(age),
        }),
        sched_ver: Some(max),
        version: "\u{1F697}".repeat(32),
        log_n: max,
        relock_s: Some(300),
        // The largest the owner can set.
        limits: Some((&Limits { opening_per_h: Some(LIMIT_MAX), risky_per_h: Some(LIMIT_MAX), all_per_min: Some(LIMIT_MAX) }).into()),
    }
}

#[test]
fn the_largest_status_fits_and_one_too_large_goes_out_without_state() {
    let key = sm_key();
    let verbs = super::core::supported_verbs(&CarFacts { model_x: true, cybertruck: true });
    let mut s = largest(verbs.clone());
    let payload = s.to_bytes().unwrap().len();
    let want = s.clone();
    let (b, cut) = seal_status(&key, &mut s).unwrap();
    println!("largest status: payload {payload}, envelope {}", b.len());
    assert!(!cut && b.len() <= 6144, "{}", b.len());
    assert_eq!(open_status(&b, &key.public()), want);
    // Too large: the same status without `state`, and nothing else cut.
    let mut more = verbs;
    while more.len() < 400 && largest(more.clone()).to_bytes().unwrap().len() < 4600 {
        more.push("a-verb-of-a-later-build".into());
    }
    let mut s = largest(more);
    let mut want = s.clone();
    want.vehicle.state.clear();
    let (b, cut) = seal_status(&key, &mut s).unwrap();
    assert!(cut && b.len() <= 6144);
    assert_eq!(open_status(&b, &key.public()), want);
    // Too large even so: an error, as before.
    let mut s = largest(vec!["a-verb-of-a-later-build".into(); 300]);
    assert!(seal_status(&key, &mut s).is_err());
}
