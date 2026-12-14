//! What the car-control service reads from the Pi (design P2.3): the clock
//! and whether NTP has synced it, the VIN the car key is paired with, the
//! status inputs (BLE, gear) and the build version.

use std::sync::Mutex;

use sentryusb_carlink::payload::{BleState, BleWhy, Gear, Vehicle};
use sentryusb_tesla_ble::carlink::readings::{READINGS_PATH, Readings};

/// The status inputs the Pi already knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CarView {
    pub ble: BleState,
    /// Why `ble` is `Error`, from the same check, when known.
    pub ble_why: Option<BleWhy>,
    pub rssi: Option<i64>,
    pub vehicle: Vehicle,
}

impl Default for CarView {
    fn default() -> Self {
        CarView { ble: BleState::NoKey, ble_why: None, rssi: None, vehicle: Vehicle::default() }
    }
}

pub(crate) trait Env: Send + Sync + 'static {
    /// Epoch ms.
    fn now_ms(&self) -> u64;
    /// A clock that never steps (ms since some fixed point): deadlines that
    /// must not move with the wall clock, such as an enrolment's 10 minutes.
    fn mono_ms(&self) -> u64;
    /// D.4: the kernel's NTP state says synced, now (SPEC-Q53).
    fn clock_synced(&self) -> bool;
    /// The VIN the Pi's BLE key is paired with (SPEC-Q43), canonical.
    fn vin(&self) -> Option<String>;
    fn car(&self, now_ms: u64) -> CarView;
    /// The telemetry daemon's newest readings (a small file in RAM), when
    /// there is a sound one. The caller checks the car and the times.
    fn readings(&self) -> Option<Readings>;
    /// ≤ 32 characters.
    fn version(&self) -> String;
    /// A car verb ended `done`: the Pi's other pages read the car again
    /// (as `integration/control.rs` does after a command).
    fn after_car_done(&self) {}
}

/// D.4 from one `adjtimex(modes = 0)` result, by the rule systemd uses for
/// `timedatectl show -p NTPSynchronized` (systemd 239 and later): the call
/// worked and the kernel's maximum error is below 16 s. `STA_UNSYNC` is not
/// read (systemd ignores it; some NTP daemons keep it set while synced). Any
/// step of the clock (`settimeofday`) sets the maximum error to 16 s, so the
/// clock counts as not synced until the NTP daemon next disciplines it.
// SPEC-Q53, SPEC-Q61: read for every envelope and every status, never cached.
pub(crate) fn ntp_synced(ret: i32, maxerror_us: i64) -> bool {
    const NTP_PHASE_LIMIT_US: i64 = 16_000_000;
    ret >= 0 && maxerror_us < NTP_PHASE_LIMIT_US
}

/// D.4 now, from the kernel (also the warm-up's clock rule, Q116).
#[cfg(target_os = "linux")]
pub(crate) fn kernel_clock_synced() -> bool {
    // SAFETY: a zeroed `timex` with `modes = 0` only reads the kernel state.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    tx.modes = 0;
    let ret = unsafe { libc::adjtimex(&mut tx) };
    ntp_synced(ret, tx.maxerror as i64)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn kernel_clock_synced() -> bool {
    false
}

/// Cut to at most 32 characters (D.7 `version`).
pub(crate) fn short_version(v: &str) -> String {
    let v: String = v.trim().chars().filter(|c| !c.is_control()).take(32).collect();
    if v.is_empty() { "unknown".into() } else { v }
}

type BleAndWhy = (BleState, Option<BleWhy>);

/// The real Pi.
pub(crate) struct RealEnv {
    /// The BLE health check reads the telemetry database; once per 15 s is plenty.
    ble: Mutex<Option<(u64, BleAndWhy)>>,
}

const BLE_CACHE_MS: u64 = 15_000;
const BLE_KEY: &str = "/root/.ble/key_private.pem";

/// `ble` and its reason from one answer of the health gate.
fn ble_of_gate(gate: crate::ble::WakeGate) -> BleAndWhy {
    match gate {
        Ok(()) => (BleState::Connected, None),
        Err(why) => (BleState::Error, why),
    }
}

impl RealEnv {
    pub(crate) fn new() -> Self {
        RealEnv { ble: Mutex::new(None) }
    }

    fn ble_state(&self, now_ms: u64) -> BleAndWhy {
        let mut cache = self.ble.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, s)) = *cache {
            if now_ms >= at && now_ms - at < BLE_CACHE_MS {
                return s;
            }
        }
        // SPEC-Q49, SPEC-Q85: `connected` means the BLE health gate of the Pi's
        // wake-capable controls (climate, charge limit) passes: it accepts a
        // parked car polled every few minutes and a sleeping car ("delayed",
        // "idle"), and still blocks faults, re-pair and radio pauses. The strict
        // green-only gate would refuse every command to a sleeping car.
        let s = if !sentryusb_tesla_ble::keys::key_is_usable(std::path::Path::new(BLE_KEY)) {
            (BleState::NoKey, None)
        } else {
            ble_of_gate(crate::ble::wake_controls_gate_blocking((now_ms / 1000) as i64))
        };
        *cache = Some((now_ms, s));
        s
    }
}

impl Env for RealEnv {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
    }

    /// `CLOCK_MONOTONIC`: the clock the BLE lease's `t0`/`t1` use (P3.4).
    fn mono_ms(&self) -> u64 {
        sentryusb_tesla_ble::carlink::lease::mono_ms()
    }

    fn clock_synced(&self) -> bool {
        kernel_clock_synced()
    }

    fn vin(&self) -> Option<String> {
        let (active, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path()).ok()?;
        let v = active.get("TESLA_BLE_VIN")?;
        sentryusb_carlink::encoding::canonical_vin(v).ok()
    }

    fn car(&self, now_ms: u64) -> CarView {
        let mut vehicle = Vehicle::default();
        // SPEC-Q49: only gear (from the telemetry gate file); the rest comes
        // from the status cache (`CarCache`).
        if let Some((g, age_s)) = crate::ble::gate_gear((now_ms / 1000) as i64) {
            vehicle.gear = Gear::parse(&g);
            vehicle.gear_age_ms = vehicle.gear.map(|_| (age_s as u64).saturating_mul(1000));
        }
        let (ble, ble_why) = self.ble_state(now_ms);
        CarView { ble, ble_why, rssi: None, vehicle }
    }

    fn readings(&self) -> Option<Readings> {
        Readings::load(std::path::Path::new(READINGS_PATH))
    }

    fn version(&self) -> String {
        short_version(&crate::support::installed_version_raw().unwrap_or_default())
    }

    fn after_car_done(&self) {
        crate::ble::invalidate_latest_sample();
        crate::charging::invalidate_latest_charge();
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async {
                let _ = sentryusb_shell::run("systemctl", &["kill", "-s", "SIGUSR1", "sentryusb-telemetry"]).await;
            });
        }
    }
}

/// A settable environment for tests.
#[cfg(test)]
pub(crate) struct FakeEnv {
    pub now: std::sync::atomic::AtomicU64,
    pub synced: std::sync::atomic::AtomicBool,
    /// The monotonic clock; [`FakeEnv::advance`] moves it with `now`.
    pub mono: std::sync::atomic::AtomicU64,
    pub vin: Mutex<Option<String>>,
    pub car: Mutex<CarView>,
    /// When set, both clocks also move with tokio's (paused) clock from this
    /// instant on (the simulated-car tests).
    pub tokio_base: Mutex<Option<tokio::time::Instant>>,
    /// When set, the gate file's gear was read at this wall time (its age
    /// grows with the clock, as the real file's does).
    pub gear_read_wall: Mutex<Option<u64>>,
    /// The daemon's readings file (None: the daemon is not running).
    pub readings: Mutex<Option<std::path::PathBuf>>,
}

#[cfg(test)]
impl FakeEnv {
    /// Both clocks follow tokio's clock from now on.
    pub(crate) fn follow_tokio(&self) {
        *self.tokio_base.lock().unwrap() = Some(tokio::time::Instant::now());
    }

    fn tokio_ms(&self) -> u64 {
        self.tokio_base.lock().unwrap().map_or(0, |b| b.elapsed().as_millis() as u64)
    }

    pub(crate) fn new(now_ms: u64) -> Self {
        FakeEnv {
            now: now_ms.into(),
            synced: true.into(),
            mono: 1_000_000.into(),
            vin: Mutex::new(Some("5YJ3E1EA4JF000001".into())),
            car: Mutex::new(CarView::default()),
            tokio_base: Mutex::new(None),
            gear_read_wall: Mutex::new(None),
            readings: Mutex::new(None),
        }
    }

    pub(crate) fn advance(&self, ms: u64) {
        self.now.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
        self.mono.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
    }

    /// The wall clock steps (NTP, the car's clock); the monotonic one does not.
    pub(crate) fn step_wall(&self, to_ms: u64) {
        self.now.store(to_ms, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn set_synced(&self, on: bool) {
        self.synced.store(on, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
impl Env for FakeEnv {
    fn now_ms(&self) -> u64 {
        self.now.load(std::sync::atomic::Ordering::SeqCst) + self.tokio_ms()
    }
    fn mono_ms(&self) -> u64 {
        self.mono.load(std::sync::atomic::Ordering::SeqCst) + self.tokio_ms()
    }
    fn clock_synced(&self) -> bool {
        self.synced.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn vin(&self) -> Option<String> {
        self.vin.lock().unwrap().clone()
    }
    fn car(&self, now_ms: u64) -> CarView {
        let mut c = self.car.lock().unwrap().clone();
        if let Some(at) = *self.gear_read_wall.lock().unwrap()
            && c.vehicle.gear.is_some()
        {
            c.vehicle.gear_age_ms = Some(now_ms.saturating_sub(at));
        }
        c
    }
    fn readings(&self) -> Option<Readings> {
        Readings::load(self.readings.lock().unwrap().as_deref()?)
    }
    fn version(&self) -> String {
        "test-1.0".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjtimex_decoding_follows_ntpsynchronized() {
        // Disciplined: a small maximum error, whatever the clock state.
        for st in [0, 1, 2, 3, 4, 5] {
            assert!(ntp_synced(st, 250_000), "{st}");
        }
        assert!(ntp_synced(0, 15_999_999));
        // Never synced, or just stepped: the kernel's 16 s maximum error.
        assert!(!ntp_synced(0, 16_000_000));
        assert!(!ntp_synced(5, 16_000_000));
        // The call failed.
        assert!(!ntp_synced(-1, 0));
    }

    #[test]
    fn the_gate_gives_the_state_and_its_reason_together() {
        assert_eq!(ble_of_gate(Ok(())), (BleState::Connected, None));
        assert_eq!(ble_of_gate(Err(None)), (BleState::Error, None));
        for w in BleWhy::ALL {
            assert_eq!(ble_of_gate(Err(Some(w))), (BleState::Error, Some(w)));
        }
    }

    #[test]
    fn versions_are_cut_to_32() {
        assert_eq!(short_version(" 1.2.3\n"), "1.2.3");
        assert_eq!(short_version(&"x".repeat(40)).chars().count(), 32);
        assert_eq!(short_version(""), "unknown");
    }
}
