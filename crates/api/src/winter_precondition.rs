//! Winter precondition: warm a plugged-in car's battery.
//!
//! Two modes. "Keep in range": when the coldest battery cell drops to the
//! low mark, the Pi starts Tesla's manual battery preconditioning (or cabin
//! climate, or Max preconditioning) over BLE and stops it again at the high
//! mark. "Warm once": when the time window starts, it heats until the
//! coldest cell reaches the target, then leaves the car alone until the next
//! window. It only ever starts heating while the car is plugged in and in
//! Park, and only inside the owner's time window.
//!
//! The battery temperature comes from Sentry Mate, the CAN bridge app in the
//! car, through the owner's MQTT broker (`sentry_mate_mqtt`). Sentry Mate
//! publishes a signal only when it changes, so a reading is trusted while
//! its status messages show CAN frames still arriving ("CAN live"), however
//! old the reading is, as long as it came over the current broker
//! connection: a gap in the connection may have hidden changes, so it drops
//! what was known. The car's own clock is never used: every time here is
//! the Pi's own.
//!
//! The plug and gear come from Sentry Mate too when it sends them (charge
//! cable and gear signals, trusted on the same liveness rule), and
//! otherwise from the BLE telemetry gate file, which can lag minutes.
//!
//! The Pi never wakes the car to read the temperature. With no current
//! reading it waits for Sentry Mate, and an old reading never starts
//! heating. Only the heating commands themselves wake a sleeping car, so a
//! start or stop always reaches it.
//!
//! Hard safeguard: whenever heating the Pi started is running and the car
//! is unplugged or out of Park, the Pi stops it at once with the method that
//! started it, whatever the mode, window or temperature (manual battery
//! preconditioning would otherwise go on while driving and drain the
//! battery). A failed stop is retried every minute.
//!
//! Battery heat schedules (`battery_heat`) use the same manual battery
//! preconditioning. The two share it by the rule documented there: neither
//! sends a second start while the other holds it, and an ordinary stop is
//! only sent by the last one holding it (safety stops always go out).
//!
//! GET /api/winter-precondition   settings and live status
//! PUT /api/winter-precondition   change some settings

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Notify, watch};

use crate::sentry_mate_mqtt::{self as mqtt, MqttConfig, MqttEvent};

const BLE_ACTION: &str = "/root/bin/sentryusb-ble-action";
/// Long enough for the helper to wake a sleeping car before sending.
const BLE_TIMEOUT: Duration = Duration::from_secs(45);
/// The manual start also reads the car's "supported / allowed" flags first
/// and its status after: give it more than the helper's own 60 s limit, so
/// the helper's timeout (or the car's answer) decides, never a kill here
/// while the daemon goes on to send the start anyway.
const BLE_TIMEOUT_MANUAL_START: Duration = Duration::from_secs(70);
/// The control loop's regular pace; new MQTT data also starts a pass.
const TICK: Duration = Duration::from_secs(30);
/// The plug reading may be this old. The telemetry daemon only rewrites it
/// while the car is awake, and climate keeps the car awake while heating.
const PLUGGED_IN_MAX_AGE_SECS: i64 = 15 * 60;
/// Two status messages this close together, with the frame count rising,
/// mean CAN frames are flowing right now.
const LIVE_WINDOW_SECS: u64 = 60;
/// Tesla can turn remote climate off by itself, so the start command is
/// repeated this often while heating.
const RESEND_SECS: u64 = 20 * 60;
/// Never heat longer than this in one go, then rest for COOLDOWN_SECS.
const MAX_HEAT_SECS: u64 = 120 * 60;
const COOLDOWN_SECS: u64 = 30 * 60;
/// After a failed command, wait this long before sending another.
const RETRY_SECS: u64 = 60;
/// After the car refuses a start (old software, low battery, DC charger,
/// ...), don't ask again with that method for this long: every start wakes
/// the car, and the answer is likely the same.
const REFUSED_RETRY_SECS: u64 = 10 * 60;
/// °C to °F conversion isn't exact in floating point; a reading that is the
/// mark to within this counts as at the mark.
const AT_MARK_F: f64 = 1e-6;
/// A failed command shows as the "error" state for this long.
const ERROR_SHOWN_SECS: u64 = 15 * 60;

/// Where the heating state survives a restart, so climate the old process
/// turned on still gets turned off at the high mark or the cap.
const STATE_PATH: &str = "/mutable/sentryusb-winter-precondition.json";

const SIGNAL_MIN: &str = "BMSminPackTemperature";
const SIGNAL_MAX: &str = "BMSmaxPackTemperature";
/// 0 = CABLE_NOT_PRESENT, 1 = CABLE_PRESENT.
const SIGNAL_CABLE_PRESENT: &str = "CP_chargeCablePresent";
/// 2 = CHARGE_CABLE_CONNECTED, 1 = CHARGE_CABLE_NOT_CONNECTED,
/// 0 = CHARGE_CABLE_UNKNOWN_SNA.
const SIGNAL_CABLE_STATE: &str = "CP_chargeCableState";
/// 1 = DI_GEAR_P, 2 = R, 3 = N, 4 = D; 0 = INVALID and 7 = SNA.
const SIGNAL_GEAR: &str = "DI_gear";

// ---- Settings --------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    /// Tesla's manual battery preconditioning (car software 2026.44 and
    /// newer): the car heats only the battery.
    Manual,
    /// Cabin climate. While plugged in, the car also warms the pack.
    Climate,
    /// Max preconditioning ("Defrost").
    Max,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Manual => "manual",
            Method::Climate => "climate",
            Method::Max => "max",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "manual" => Some(Method::Manual),
            "climate" => Some(Method::Climate),
            "max" => Some(Method::Max),
            _ => None,
        }
    }

    fn start_verb(self) -> &'static str {
        match self {
            Method::Manual => "manual-precondition-start",
            Method::Climate => "climate-on",
            Method::Max => "precondition-max-on",
        }
    }

    fn stop_verb(self) -> &'static str {
        match self {
            Method::Manual => "manual-precondition-stop",
            Method::Climate => "climate-off",
            Method::Max => "precondition-max-off",
        }
    }
}

/// How the warm-up decides when to heat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Start at the low mark, stop at the high mark, as often as needed
    /// inside the window.
    Range,
    /// From the window's start, heat until the target, then not again until
    /// the window's next occurrence.
    Once,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Range => "range",
            Mode::Once => "once",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "range" => Some(Mode::Range),
            "once" => Some(Mode::Once),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Settings {
    enabled: bool,
    mode: Mode,
    low_f: f64,
    high_f: f64,
    /// Warm once: heat until the coldest cell is at least this.
    target_f: f64,
    method: Method,
    /// The time window heating may start in: minutes after local midnight
    /// on the Pi. A start after the end crosses midnight.
    window_start: u16,
    window_end: u16,
    /// Days the window starts on: Sunday = 1 … Saturday = 64, as in the
    /// car's schedules.
    window_days: u8,
    mqtt_url: String,
    mqtt_user: String,
    mqtt_pass: String,
    mqtt_prefix: String,
    mqtt_pin: String,
    mqtt_allow_plain: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: Mode::Range,
            low_f: 40.0,
            high_f: 70.0,
            target_f: 60.0,
            method: Method::Manual,
            window_start: 5 * 60,
            window_end: 8 * 60,
            window_days: EVERY_DAY,
            mqtt_url: String::new(),
            mqtt_user: String::new(),
            mqtt_pass: String::new(),
            // Sentry Mate publishes each car under sentrymate/<car name>.
            mqtt_prefix: "sentrymate".into(),
            mqtt_pin: String::new(),
            mqtt_allow_plain: false,
        }
    }
}

const K_ENABLED: &str = "WINTER_PRECONDITION_ENABLED";
const K_MODE: &str = "WINTER_PRECONDITION_MODE";
const K_LOW: &str = "WINTER_PRECONDITION_LOW_F";
const K_TARGET: &str = "WINTER_PRECONDITION_TARGET_F";
const K_HIGH: &str = "WINTER_PRECONDITION_HIGH_F";
const K_METHOD: &str = "WINTER_PRECONDITION_METHOD";
const K_WINDOW_START: &str = "WINTER_PRECONDITION_WINDOW_START";
const K_WINDOW_END: &str = "WINTER_PRECONDITION_WINDOW_END";
const K_WINDOW_DAYS: &str = "WINTER_PRECONDITION_WINDOW_DAYS";
/// How often the Pi used to wake the car to read the temperature. No longer
/// a setting: old config files may still have it, and it is ignored there
/// and dropped on the next save.
const K_OLD_CHECK: &str = "WINTER_PRECONDITION_CHECK_MINUTES";
const K_URL: &str = "SENTRY_MATE_MQTT_URL";
const K_USER: &str = "SENTRY_MATE_MQTT_USER";
const K_PASS: &str = "SENTRY_MATE_MQTT_PASS";
const K_PREFIX: &str = "SENTRY_MATE_MQTT_PREFIX";
const K_PIN: &str = "SENTRY_MATE_MQTT_PIN";
const K_PLAIN: &str = "SENTRY_MATE_MQTT_ALLOW_PLAIN";

const EVERY_DAY: u8 = 127;

fn is_true(v: Option<&String>) -> bool {
    v.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1" | "on"))
}

impl Settings {
    /// Read from sentryusb.conf. A value someone hand-edited into something
    /// invalid falls back to its default, and an invalid combination turns
    /// the feature off, rather than acting on it.
    fn from_config(c: &sentryusb_config::SetupConfig) -> Self {
        let d = Self::default();
        let text = |k: &str, default: &str| c.get(k).map(|v| v.trim().to_string()).unwrap_or_else(|| default.to_string());
        let number = |k: &str, default: f64| c.get(k).and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite()).unwrap_or(default);
        let prefix = text(K_PREFIX, &d.mqtt_prefix);
        let mut s = Self {
            enabled: is_true(c.get(K_ENABLED)),
            mode: c.get(K_MODE).and_then(|m| Mode::parse(m.trim())).unwrap_or(d.mode),
            low_f: number(K_LOW, d.low_f),
            high_f: number(K_HIGH, d.high_f),
            target_f: number(K_TARGET, d.target_f),
            method: c.get(K_METHOD).and_then(|m| Method::parse(m.trim())).unwrap_or(d.method),
            window_start: c.get(K_WINDOW_START).and_then(|v| v.trim().parse().ok()).unwrap_or(d.window_start),
            window_end: c.get(K_WINDOW_END).and_then(|v| v.trim().parse().ok()).unwrap_or(d.window_end),
            window_days: c.get(K_WINDOW_DAYS).and_then(|v| v.trim().parse().ok()).unwrap_or(d.window_days),
            mqtt_url: text(K_URL, ""),
            mqtt_user: c.get(K_USER).cloned().unwrap_or_default(),
            mqtt_pass: c.get(K_PASS).cloned().unwrap_or_default(),
            mqtt_prefix: if prefix.is_empty() { d.mqtt_prefix } else { prefix },
            mqtt_pin: mqtt::normalize_pin(&text(K_PIN, "")).unwrap_or_default(),
            mqtt_allow_plain: is_true(c.get(K_PLAIN)),
        };
        if s.validate().is_err() {
            s.enabled = false;
        }
        s
    }

    fn write_to(&self, c: &mut sentryusb_config::SetupConfig) {
        let mut put = |k: &str, v: String| {
            c.insert(k.to_string(), v);
        };
        put(K_ENABLED, self.enabled.to_string());
        put(K_MODE, self.mode.as_str().into());
        put(K_LOW, format_number(self.low_f));
        put(K_HIGH, format_number(self.high_f));
        put(K_TARGET, format_number(self.target_f));
        put(K_METHOD, self.method.as_str().into());
        put(K_WINDOW_START, self.window_start.to_string());
        put(K_WINDOW_END, self.window_end.to_string());
        put(K_WINDOW_DAYS, self.window_days.to_string());
        put(K_URL, self.mqtt_url.clone());
        put(K_USER, self.mqtt_user.clone());
        // Written even when empty: a removed key would be commented out with
        // the old password still in it.
        put(K_PASS, self.mqtt_pass.clone());
        put(K_PREFIX, self.mqtt_prefix.clone());
        put(K_PIN, self.mqtt_pin.clone());
        put(K_PLAIN, self.mqtt_allow_plain.to_string());
        c.remove(K_OLD_CHECK);
    }

    fn validate(&self) -> Result<(), String> {
        if !self.low_f.is_finite() || !(-20.0..=80.0).contains(&self.low_f) {
            return Err("Start heating at must be from -20 to 80 °F".into());
        }
        if !self.high_f.is_finite() || self.high_f < self.low_f + 5.0 || self.high_f > 100.0 {
            return Err("Stop heating at must be at least 5 °F above the start, and at most 100 °F".into());
        }
        if !self.target_f.is_finite() || !(32.0..=100.0).contains(&self.target_f) {
            return Err("Warm once's target must be from 32 to 100 °F".into());
        }
        if self.window_start > 1439 || self.window_end > 1439 {
            return Err("The time window's start and end must be times of day (00:00 to 23:59)".into());
        }
        if self.window_start == self.window_end {
            return Err("The time window's start and end must differ".into());
        }
        if !(1..=EVERY_DAY).contains(&self.window_days) {
            return Err("Pick at least one day for the time window".into());
        }
        if !self.mqtt_url.is_empty() {
            mqtt::parse_broker_url(&self.mqtt_url, self.mqtt_allow_plain)?;
        }
        let prefix_ok = (1..=64).contains(&self.mqtt_prefix.len())
            && self.mqtt_prefix.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b'-'))
            && !self.mqtt_prefix.starts_with('/')
            && !self.mqtt_prefix.ends_with('/');
        if !prefix_ok {
            return Err("The topic prefix must be 1 to 64 letters, digits, _ - or /, not starting or ending with /".into());
        }
        mqtt::normalize_pin(&self.mqtt_pin)?;
        for (what, v) in [("user name", &self.mqtt_user), ("password", &self.mqtt_pass)] {
            if v.len() > 256 || v.chars().any(char::is_control) {
                return Err(format!("The MQTT {what} must be under 256 characters with no line breaks"));
            }
        }
        if self.enabled && self.mqtt_url.is_empty() {
            return Err("Add your MQTT broker before turning this on".into());
        }
        Ok(())
    }

    /// The broker connection these settings ask for, if any.
    fn mqtt_config(&self) -> Option<MqttConfig> {
        let broker = mqtt::parse_broker_url(&self.mqtt_url, self.mqtt_allow_plain).ok()?;
        Some(MqttConfig {
            broker,
            user: self.mqtt_user.clone(),
            pass: self.mqtt_pass.clone(),
            pin: mqtt::pin_bytes(&self.mqtt_pin),
            topics: [SIGNAL_MIN, SIGNAL_MAX, SIGNAL_CABLE_PRESENT, SIGNAL_CABLE_STATE, SIGNAL_GEAR]
                .iter()
                .map(|signal| format!("{}/json/{signal}", self.mqtt_prefix))
                .chain([format!("{}/status", self.mqtt_prefix)])
                .collect(),
        })
    }

    #[cfg(test)]
    fn in_window(&self, t: LocalTime) -> bool {
        self.occurrence(t).is_some()
    }

    /// The window occurrence `t` is in, named by the local day it started.
    fn occurrence(&self, t: LocalTime) -> Option<i32> {
        window_occurrence(self.window_start, self.window_end, self.window_days, t)
    }

    pub(crate) fn configured(&self) -> bool {
        self.mqtt_config().is_some()
    }

    /// The API view. The password itself never leaves the Pi.
    fn body(&self) -> serde_json::Value {
        json!({
            "enabled": self.enabled,
            "mode": self.mode.as_str(),
            "lowF": self.low_f,
            "highF": self.high_f,
            "targetF": self.target_f,
            "method": self.method.as_str(),
            "windowStart": self.window_start,
            "windowEnd": self.window_end,
            "windowDays": self.window_days,
            "mqttUrl": self.mqtt_url,
            "mqttUser": self.mqtt_user,
            "mqttPassSet": !self.mqtt_pass.is_empty(),
            "mqttPrefix": self.mqtt_prefix,
            "mqttPin": self.mqtt_pin,
            "mqttAllowPlain": self.mqtt_allow_plain,
        })
    }
}

/// The Pi's local time: the local date (days since 0001-01-01), day of the
/// week (Sunday = 0) and minutes after midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalTime {
    pub(crate) day: i32,
    pub(crate) weekday: u8,
    pub(crate) minute: u16,
}

pub(crate) fn local_now() -> LocalTime {
    use chrono::{Datelike, Timelike};
    let now = chrono::Local::now();
    LocalTime {
        day: now.date_naive().num_days_from_ce(),
        weekday: now.weekday().num_days_from_sunday() as u8,
        minute: (now.hour() * 60 + now.minute()) as u16,
    }
}

/// Whether `t` is inside the window from `start` (included) to `end` (not
/// included). A window whose start is after its end runs past midnight into
/// the next day, and `days` names the day it starts on: a Monday-only
/// 22:00–06:00 window covers Monday night and early Tuesday.
#[cfg(test)]
pub(crate) fn in_window(start: u16, end: u16, days: u8, t: LocalTime) -> bool {
    window_occurrence(start, end, days, t).is_some()
}

/// `in_window`, naming the occurrence by the local day it started on (so a
/// window past midnight is one occurrence on both sides of it), or None
/// outside the window.
pub(crate) fn window_occurrence(start: u16, end: u16, days: u8, t: LocalTime) -> Option<i32> {
    let day_on = |d: u8| days & (1 << (d % 7)) != 0;
    if start < end {
        (day_on(t.weekday) && (start..end).contains(&t.minute)).then_some(t.day)
    } else if t.minute >= start && day_on(t.weekday) {
        Some(t.day)
    } else if t.minute < end && day_on((t.weekday + 6) % 7) {
        Some(t.day - 1)
    } else {
        None
    }
}

/// 40 rather than 40.0 in the config file.
fn format_number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e9 { format!("{}", v as i64) } else { v.to_string() }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SettingsUpdate {
    enabled: Option<bool>,
    mode: Option<String>,
    low_f: Option<f64>,
    high_f: Option<f64>,
    target_f: Option<f64>,
    method: Option<String>,
    window_start: Option<u16>,
    window_end: Option<u16>,
    window_days: Option<u8>,
    mqtt_url: Option<String>,
    mqtt_user: Option<String>,
    /// A new password, or "" to clear it. Left out keeps the current one.
    mqtt_pass: Option<String>,
    mqtt_prefix: Option<String>,
    mqtt_pin: Option<String>,
    mqtt_allow_plain: Option<bool>,
}

/// Parse a PUT body. Unknown fields are refused, as before; the old
/// check interval gets a plain reason.
fn parse_update(body: serde_json::Value) -> Result<SettingsUpdate, String> {
    if body.get("checkMinutes").is_some() {
        return Err("checkMinutes is no longer a setting: the Pi never wakes the car to read the temperature".into());
    }
    serde_json::from_value(body).map_err(|e| format!("Invalid settings: {e}"))
}

fn apply_update(mut s: Settings, u: SettingsUpdate) -> Result<Settings, String> {
    if let Some(v) = u.enabled {
        s.enabled = v;
    }
    if let Some(v) = u.low_f {
        s.low_f = v;
    }
    if let Some(v) = u.high_f {
        s.high_f = v;
    }
    if let Some(v) = u.mode {
        s.mode = Mode::parse(&v).ok_or("Mode must be range or once")?;
    }
    if let Some(v) = u.target_f {
        s.target_f = v;
    }
    if let Some(v) = u.method {
        s.method = Method::parse(&v).ok_or("Method must be manual, climate or max")?;
    }
    if let Some(v) = u.window_start {
        s.window_start = v;
    }
    if let Some(v) = u.window_end {
        s.window_end = v;
    }
    if let Some(v) = u.window_days {
        s.window_days = v;
    }
    if let Some(v) = u.mqtt_url {
        s.mqtt_url = v.trim().to_string();
    }
    if let Some(v) = u.mqtt_user {
        s.mqtt_user = v;
    }
    if let Some(v) = u.mqtt_pass {
        s.mqtt_pass = v;
    }
    if let Some(v) = u.mqtt_prefix {
        s.mqtt_prefix = v.trim().to_string();
    }
    if let Some(v) = u.mqtt_pin {
        s.mqtt_pin = mqtt::normalize_pin(&v)?;
    }
    if let Some(v) = u.mqtt_allow_plain {
        s.mqtt_allow_plain = v;
    }
    s.validate()?;
    Ok(s)
}

pub(crate) fn load_settings() -> Settings {
    let path = sentryusb_config::find_config_path();
    match sentryusb_config::parse_file(path) {
        Ok((active, _)) => Settings::from_config(&active),
        Err(_) => Settings::default(),
    }
}

// ---- Readings from Sentry Mate --------------------------------------------

/// What MQTT has told us, timed by the Pi's monotonic clock (seconds).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Readings {
    min_c: Option<f64>,
    max_c: Option<f64>,
    /// When the last temperature message arrived.
    temp_at: Option<u64>,
    /// The last status message: when it arrived and its frame count.
    last_status: Option<(u64, u64)>,
    /// When the earlier of the latest two status messages arrived, if the
    /// frame count rose between them and they were close together.
    live_from: Option<u64>,
    /// CP_chargeCablePresent: true = CABLE_PRESENT.
    cable_present: Option<bool>,
    /// CP_chargeCableState: true = CHARGE_CABLE_CONNECTED.
    cable_connected: Option<bool>,
    /// DI_gear.
    gear: Option<Gear>,
}

/// The car's gear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gear {
    Park,
    Reverse,
    Neutral,
    Drive,
}

impl Gear {
    fn as_str(self) -> &'static str {
        match self {
            Gear::Park => "P",
            Gear::Reverse => "R",
            Gear::Neutral => "N",
            Gear::Drive => "D",
        }
    }
}

/// Where a plug or gear reading came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// Sentry Mate's CAN signals, while CAN is live.
    SentryMate,
    /// The BLE telemetry gate file.
    Bluetooth,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::SentryMate => "sentry-mate",
            Source::Bluetooth => "bluetooth",
        }
    }
}

/// One of Sentry Mate's enum signals: its number and its label (upper case).
type EnumReading = (Option<i64>, Option<String>);

/// What one of Sentry Mate's enum signals says: its number, or failing that
/// its label. `Err` when the message has neither (or is not JSON); `Ok(None)`
/// for `"value": null` (the signal is gone).
fn sm_enum(payload: &[u8]) -> Result<Option<EnumReading>, ()> {
    let v = serde_json::from_slice::<serde_json::Value>(payload).map_err(|_| ())?;
    let value = v.get("value").ok_or(())?;
    if value.is_null() {
        return Ok(None);
    }
    let number = value.as_f64().filter(|n| n.is_finite() && n.fract() == 0.0).map(|n| n as i64);
    let label = value.as_str().or_else(|| v.get("label").and_then(|l| l.as_str())).map(|l| l.trim().to_ascii_uppercase());
    if number.is_none() && label.is_none() {
        return Err(());
    }
    Ok(Some((number, label)))
}

/// CP_chargeCablePresent: 0 = CABLE_NOT_PRESENT, 1 = CABLE_PRESENT.
pub(crate) fn parse_cable_present(number: Option<i64>, label: Option<&str>) -> Option<bool> {
    match (number, label) {
        (Some(1), _) => Some(true),
        (Some(0), _) => Some(false),
        (Some(_), _) => None,
        (None, Some("CABLE_PRESENT")) => Some(true),
        (None, Some("CABLE_NOT_PRESENT")) => Some(false),
        _ => None,
    }
}

/// CP_chargeCableState: 2 = CONNECTED, 1 = NOT_CONNECTED, 0 = UNKNOWN_SNA
/// (no reading).
pub(crate) fn parse_cable_state(number: Option<i64>, label: Option<&str>) -> Option<bool> {
    match (number, label) {
        (Some(2), _) => Some(true),
        (Some(1), _) => Some(false),
        (Some(_), _) => None,
        (None, Some("CHARGE_CABLE_CONNECTED")) => Some(true),
        (None, Some("CHARGE_CABLE_NOT_CONNECTED")) => Some(false),
        _ => None,
    }
}

/// DI_gear: 1 = P, 2 = R, 3 = N, 4 = D; 0 (INVALID), 7 (SNA) and anything
/// else are no reading.
pub(crate) fn parse_gear(number: Option<i64>, label: Option<&str>) -> Option<Gear> {
    let from_label = |l: &str| match l.strip_prefix("DI_GEAR_").unwrap_or(l) {
        "P" => Some(Gear::Park),
        "R" => Some(Gear::Reverse),
        "N" => Some(Gear::Neutral),
        "D" => Some(Gear::Drive),
        _ => None,
    };
    match number {
        Some(1) => Some(Gear::Park),
        Some(2) => Some(Gear::Reverse),
        Some(3) => Some(Gear::Neutral),
        Some(4) => Some(Gear::Drive),
        Some(_) => None,
        None => label.and_then(from_label),
    }
}

impl Readings {
    fn can_live(&self, now: u64) -> bool {
        self.live_from.is_some_and(|t| now.saturating_sub(t) <= LIVE_WINDOW_SECS)
    }

    /// A gap in the broker connection (ours or Sentry Mate's) may have
    /// hidden temperature changes, since they are sent once and not kept by
    /// the broker. So the readings go too, not just the liveness; otherwise a
    /// pack that warmed during the gap would still look cold.
    fn connection_lost(&mut self) {
        self.last_status = None;
        self.live_from = None;
        self.forget_signals();
    }

    /// Everything Sentry Mate sent: temperatures, plug and gear.
    fn forget_signals(&mut self) {
        self.min_c = None;
        self.max_c = None;
        self.temp_at = None;
        self.cable_present = None;
        self.cable_connected = None;
        self.gear = None;
    }

    /// What Sentry Mate's cable signals say, if anything.
    /// CP_chargeCableState decides whenever it has a reading: on a Model Y,
    /// CP_chargeCablePresent has been seen saying NOT_PRESENT while the
    /// cable was connected and the car charging (Sentry Mate saw the same,
    /// docs/parity/ui-parity.md), so it is only the fallback while the
    /// state has no reading (SNA or not yet received).
    fn cable(&self) -> Option<bool> {
        self.cable_connected.or(self.cable_present)
    }

    /// Take one MQTT message. Returns true when it is worth deciding again.
    fn on_message(&mut self, prefix: &str, topic: &str, payload: &[u8], now: u64) -> bool {
        let Some(rest) = topic.strip_prefix(prefix).and_then(|r| r.strip_prefix('/')) else { return false };
        match rest {
            "status" => {
                let was_live = self.can_live(now);
                let frames = serde_json::from_slice::<serde_json::Value>(payload)
                    .ok()
                    .and_then(|v| v.get("totalFrames").and_then(|n| n.as_f64()))
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .map(|n| n as u64);
                match frames {
                    Some(frames) => {
                        if let Some((at, before)) = self.last_status {
                            if frames < before {
                                // Sentry Mate restarted and counts from zero
                                // again; what it sent before may be out of date.
                                self.forget_signals();
                            }
                            if frames > before && now.saturating_sub(at) <= LIVE_WINDOW_SECS {
                                self.live_from = Some(at);
                            }
                        }
                        self.last_status = Some((now, frames));
                    }
                    // "offline" (Sentry Mate's last will), its "online" on
                    // reconnecting, or anything else.
                    None => self.connection_lost(),
                }
                was_live != self.can_live(now)
            }
            r if r == format!("json/{SIGNAL_MIN}") || r == format!("json/{SIGNAL_MAX}") => {
                let value = serde_json::from_slice::<serde_json::Value>(payload).ok();
                let Some(value) = value.as_ref().and_then(|v| v.get("value")) else { return false };
                // null means Sentry Mate lost the signal; a value a battery
                // can't have is a decoding problem, not a reading.
                let celsius = value.as_f64().filter(|c| c.is_finite() && (-60.0..=100.0).contains(c));
                if !value.is_null() && celsius.is_none() {
                    return false;
                }
                if r.ends_with(SIGNAL_MIN) {
                    self.min_c = celsius;
                } else {
                    self.max_c = celsius;
                }
                self.temp_at = Some(now);
                true
            }
            r if r.strip_prefix("json/").is_some_and(|s| [SIGNAL_CABLE_PRESENT, SIGNAL_CABLE_STATE, SIGNAL_GEAR].contains(&s)) => {
                let Ok(reading) = sm_enum(payload) else { return false };
                let (number, label) = reading.unwrap_or((None, None));
                let label = label.as_deref();
                // An "ignore" value (SNA, INVALID) or null is no reading:
                // the other source (the gate file) decides then.
                match &r[5..] {
                    SIGNAL_CABLE_PRESENT => self.cable_present = parse_cable_present(number, label),
                    SIGNAL_CABLE_STATE => self.cable_connected = parse_cable_state(number, label),
                    _ => self.gear = parse_gear(number, label),
                }
                // Always decide again: unplugging or a gear change must stop
                // heating within this pass.
                true
            }
            _ => false,
        }
    }
}

pub(crate) fn c_to_f(c: f64) -> f64 {
    c * 9.0 / 5.0 + 32.0
}

// ---- Decisions -------------------------------------------------------------

/// What the plug readings say about the charge cable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plug {
    /// A current reading says plugged in.
    Yes,
    /// The newest gate reading is older than allowed, but it said plugged
    /// in. The daemon stops reading while the car sleeps, and unplugging
    /// wakes the car, so heating already running is held as it is. Never
    /// enough to start heating.
    LastKnown,
    /// A current reading says unplugged: Sentry Mate's live cable signal,
    /// or a fresh `Disconnected` in the gate file. The only plug reading
    /// that sends the safety stop.
    Unplugged,
    /// No usable reading: no gate file, an empty or partial one (it is
    /// read while being rewritten), `charging_state=unknown` (the daemon
    /// just restarted), an old `Disconnected`, or Sentry Mate's cable
    /// signals forgotten after a broker reconnect. Never enough to start
    /// heating, and never a reason to stop it (nor to end a warm-once
    /// morning): heating already running is held, as for `LastKnown`.
    Unknown,
}

/// The last charging reading in the gate file said connected (any age) and
/// no current driving gear is reported.
fn gate_last_said_plugged_in(gate: &str, now: i64) -> bool {
    // Reuse the update gate's parser with no age limit; it still refuses a
    // driving gear and a reading the daemon itself marked as unread.
    let without_stale: String = gate.lines().filter(|l| l.trim() != "charging_state_stale=true").map(|l| format!("{l}\n")).collect();
    crate::auto_update::gate_says_plugged_in_within(&without_stale, now, i64::MAX)
}

/// The gate file's charging reading is `Disconnected`, current (not marked
/// stale, at most PLUGGED_IN_MAX_AGE_SECS old) and complete.
fn gate_says_unplugged(gate: &str, now: i64) -> bool {
    let value = |key: &str| gate.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='));
    let number = |key: &str| value(key).and_then(|v| v.parse::<i64>().ok());
    let age = number("updated")
        .and_then(|updated| now.checked_sub(updated))
        .zip(number("charging_state_age_s"))
        .and_then(|(file_age, reading_age)| file_age.checked_add(reading_age));
    value("charging_state") == Some("Disconnected")
        && value("charging_state_stale") != Some("true")
        && age.is_some_and(|seconds| (0..=PLUGGED_IN_MAX_AGE_SECS).contains(&seconds))
}

fn plug_from_gate(gate: Option<&str>, now_unix: i64) -> Plug {
    match gate {
        Some(g) if crate::auto_update::gate_says_plugged_in_within(g, now_unix, PLUGGED_IN_MAX_AGE_SECS) => Plug::Yes,
        Some(g) if gate_last_said_plugged_in(g, now_unix) => Plug::LastKnown,
        Some(g) if gate_says_unplugged(g, now_unix) => Plug::Unplugged,
        _ => Plug::Unknown,
    }
}

/// The gear in the gate file, unless the daemon marked it as unread.
fn gate_gear(gate: &str) -> Option<Gear> {
    if gate.lines().any(|l| l.trim() == "shift_state_stale=true") {
        return None;
    }
    match gate.lines().find_map(|l| l.trim().strip_prefix("shift_state="))? {
        "P" | "Park" => Some(Gear::Park),
        "R" | "Reverse" => Some(Gear::Reverse),
        "N" | "Neutral" => Some(Gear::Neutral),
        "D" | "Drive" => Some(Gear::Drive),
        _ => None,
    }
}

/// The plug and gear the rules act on, and where each came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CarState {
    plug: Plug,
    plug_source: Option<Source>,
    gear: Option<(Gear, Source)>,
}

impl CarState {
    fn out_of_park(&self) -> bool {
        self.gear.is_some_and(|(g, _)| g != Gear::Park)
    }
}

/// Sentry Mate first, while CAN is live: its cable and gear signals are
/// current, where the gate file can lag minutes. So Sentry Mate saying
/// unplugged (or out of Park) wins over a gate file that still says plugged
/// in, and Sentry Mate saying plugged in is enough to start. With no live
/// Sentry Mate reading, the gate file decides, as before.
pub(crate) fn car_state(r: &Readings, can_live: bool, gate: Option<&str>, now_unix: i64) -> CarState {
    let gear = match r.gear.filter(|_| can_live) {
        Some(g) => Some((g, Source::SentryMate)),
        None => gate.and_then(gate_gear).map(|g| (g, Source::Bluetooth)),
    };
    let (plug, plug_source) = match r.cable().filter(|_| can_live) {
        Some(true) => (Plug::Yes, Some(Source::SentryMate)),
        Some(false) => (Plug::Unplugged, Some(Source::SentryMate)),
        None => {
            // The gear is judged on its own above (maybe from Sentry Mate),
            // so the gate's gear lines don't count against the plug here.
            let without_gear = gate.map(|g| {
                g.lines().filter(|l| !l.trim().starts_with("shift_state")).map(|l| format!("{l}\n")).collect::<String>()
            });
            (plug_from_gate(without_gear.as_deref(), now_unix), gate.map(|_| Source::Bluetooth))
        }
    };
    CarState { plug, plug_source, gear }
}

/// What battery heat reads from here: the plug and gear the rules act on,
/// and the coldest cell while CAN is live. Nothing here ever wakes the car.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LiveCar {
    pub(crate) plug: Plug,
    /// A current reading says R, N or D.
    pub(crate) out_of_park: bool,
    /// The coldest cell in °F, only while CAN frames are flowing.
    pub(crate) coldest_f: Option<f64>,
    /// A Sentry Mate broker is set up (in Winter battery warm-up).
    pub(crate) sentry_mate: bool,
}

/// The live car as the warm-up sees it now. `gate` is the BLE gate file.
pub(crate) fn live_car(gate: Option<&str>, now_unix: i64) -> LiveCar {
    let now = mono_now();
    let sentry_mate = SHARED.get().is_some_and(|s| lock(&s.settings).configured());
    let rt = lock(runtime());
    let can_live = rt.readings.can_live(now);
    let car = car_state(&rt.readings, can_live, gate, now_unix);
    LiveCar {
        plug: car.plug,
        out_of_park: car.out_of_park(),
        coldest_f: rt.readings.min_c.filter(|_| can_live).map(c_to_f),
        sentry_mate,
    }
}

/// Whether the saved settings have a Sentry Mate broker. Reads the config.
pub(crate) fn sentry_mate_configured() -> bool {
    load_settings().configured()
}

/// Tell battery heat whether the warm-up holds manual battery
/// preconditioning now (see the sharing rule in `battery_heat`).
fn publish_manual_hold(c: &Control) {
    crate::battery_heat::set_winter_holds_manual(c.heating.is_some_and(|h| h.method == Method::Manual));
}

/// The manual preconditioning command an action is, if any, for the
/// sharing rule with battery heat.
fn manual_command(action: Action) -> Option<crate::battery_heat::ManualCommand> {
    use crate::battery_heat::ManualCommand;
    match action {
        Action::Start(Method::Manual) => Some(ManualCommand::Start),
        Action::Stop { method: Method::Manual, why } => Some(ManualCommand::Stop { safety: why.is_safety() }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Off,
    NotConfigured,
    NoData,
    Unplugged,
    NotInPark,
    OutsideWindow,
    Waiting,
    Heating,
    Cooldown,
    /// Warm once: done for this window occurrence.
    Done,
    Error,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Off => "off",
            State::NotConfigured => "not-configured",
            State::NoData => "no-data",
            State::Unplugged => "unplugged",
            State::NotInPark => "not-in-park",
            State::OutsideWindow => "outside-window",
            State::Waiting => "waiting",
            State::Heating => "heating",
            State::Cooldown => "cooldown",
            State::Done => "done",
            State::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Heating {
    method: Method,
    since: u64,
    last_sent: u64,
}

/// What the controller remembers between passes (monotonic seconds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Control {
    heating: Option<Heating>,
    cooldown_until: Option<u64>,
    /// The last heating run that ended without reaching the cap: when it
    /// started and when it ended. A run that starts again soon after keeps
    /// counting from the old start, so interruptions can't dodge the cap.
    last_run: Option<(u64, u64)>,
    /// No command before this, after one failed.
    hold_until: Option<u64>,
    /// No safety stop before this, after one failed. Safety stops ignore
    /// `hold_until`, so a failure of some other command never delays them.
    safety_hold_until: Option<u64>,
    /// The car refused a start with this method: no start with it before
    /// this time. Stops still go out, and another method may start.
    start_refused: Option<(Method, u64)>,
    /// Warm once: the window occurrence (the local day it started) that is
    /// done. Saved, so a restart doesn't heat again that morning.
    once_done: Option<i32>,
}

/// What happened to a command that was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    /// No answer or a BLE error: worth another try soon.
    Failed,
    /// The car answered no. Retrying soon would only wake it again.
    Refused,
}

/// Why heating is being stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopWhy {
    /// The high mark (keep in range) or the target (warm once).
    Target,
    /// The time window ended.
    Window,
    /// Turned off or no longer set up.
    Off,
    /// The owner picked another method; the next pass may start it.
    MethodChange,
    /// The 2-hour cap: a cooldown follows.
    Cap,
    /// Safeguard: the car was unplugged.
    Unplugged,
    /// Safeguard: the car left Park.
    NotInPark,
}

impl StopWhy {
    fn is_safety(self) -> bool {
        matches!(self, StopWhy::Unplugged | StopWhy::NotInPark)
    }

    /// In warm-once mode, whether this ends heating for the occurrence.
    fn ends_occurrence(self) -> bool {
        matches!(self, StopWhy::Target | StopWhy::Cap | StopWhy::Unplugged | StopWhy::NotInPark)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Start, or repeat the start of, heating.
    Start(Method),
    /// Stop heating with the method that started it.
    Stop { method: Method, why: StopWhy },
    /// Warm once: the battery is already at the target, so this window
    /// occurrence is done. Nothing is sent.
    MarkDone(i32),
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Action::Start(m) => m.start_verb(),
            Action::Stop { method, .. } => method.stop_verb(),
            // Never sent; tick() handles it without a command.
            Action::MarkDone(_) => "mark-done",
        }
    }

    fn is_safety_stop(self) -> bool {
        matches!(self, Action::Stop { why, .. } if why.is_safety())
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Inputs {
    enabled: bool,
    configured: bool,
    method: Method,
    mode: Mode,
    low_f: f64,
    high_f: f64,
    target_f: f64,
    /// Inside the owner's time window.
    in_window: bool,
    /// The window occurrence now (the local day it started), when inside.
    occurrence: Option<i32>,
    /// Coldest cell, °C.
    min_c: Option<f64>,
    can_live: bool,
    plug: Plug,
    /// A current reading says R, N or D.
    out_of_park: bool,
    now: u64,
}

/// One pass of the rules. Pure, so every rule is tested below.
pub(crate) fn decide(i: &Inputs, c: &Control) -> (State, Option<Action>) {
    let (state, action) = decide_unheld(i, c);
    let held = match action {
        // Nothing is sent.
        None | Some(Action::MarkDone(_)) => false,
        // Only a failed safety stop delays the next one.
        Some(a) if a.is_safety_stop() => c.safety_hold_until.is_some_and(|t| i.now < t),
        Some(_) => c.hold_until.is_some_and(|t| i.now < t),
    };
    let refused = match (action, c.start_refused) {
        (Some(Action::Start(m)), Some((r, until))) => m == r && i.now < until,
        _ => false,
    };
    (state, if held || refused { None } else { action })
}

fn decide_unheld(i: &Inputs, c: &Control) -> (State, Option<Action>) {
    // A reading only counts while CAN frames are still flowing.
    let temp_f = i.min_c.filter(|_| i.can_live).map(c_to_f);
    let once = i.mode == Mode::Once;

    if let Some(h) = c.heating {
        let stop = |why| Some(Action::Stop { method: h.method, why });
        // The hard safeguard comes before everything else: heating we
        // started never goes on off the plug or out of Park, whatever the
        // mode, window, settings or temperature. Manual battery
        // preconditioning would otherwise carry on while driving.
        if i.out_of_park {
            return (State::NotInPark, stop(StopWhy::NotInPark));
        }
        if i.plug == Plug::Unplugged {
            return (State::Unplugged, stop(StopWhy::Unplugged));
        }
        if !i.in_window {
            // The window is over: heating that is ours ends with it, with
            // the method that started it. Even on an old plug reading,
            // since unplugging or driving would have given a new one.
            return (State::OutsideWindow, stop(StopWhy::Window));
        }
        // From here on the rules apply whatever the plug reading says:
        // a stop is always safe. Only the resend waits for a current
        // "plugged in" (see below).
        if !i.enabled {
            return (State::Off, stop(StopWhy::Off));
        }
        if !i.configured {
            return (State::NotConfigured, stop(StopWhy::Off));
        }
        if h.method != i.method {
            // Stop the old method first; the next pass may start the new one.
            return (State::Heating, stop(StopWhy::MethodChange));
        }
        if i.now.saturating_sub(h.since) >= MAX_HEAT_SECS {
            return (State::Cooldown, stop(StopWhy::Cap));
        }
        let mark = if once { i.target_f } else { i.high_f };
        if temp_f.is_some_and(|f| f >= mark - AT_MARK_F) {
            return (if once { State::Done } else { State::Waiting }, stop(StopWhy::Target));
        }
        if i.plug != Plug::Yes {
            // The plug reading is only old, or missing for now (the daemon
            // reads it less often at times, the gate file is rewritten,
            // the broker reconnected). Hold: no safety stop and no resend
            // until a current reading says which, so heating doesn't flap
            // with the reading. The cap still bounds it.
            return (State::Heating, None);
        }
        if i.now.saturating_sub(h.last_sent) >= RESEND_SECS {
            return (State::Heating, Some(Action::Start(h.method)));
        }
        return (State::Heating, None);
    }

    if !i.enabled {
        return (State::Off, None);
    }
    if !i.configured {
        return (State::NotConfigured, None);
    }
    let occurrence = match i.occurrence {
        Some(o) if i.in_window => o,
        _ => return (State::OutsideWindow, None),
    };
    if i.out_of_park {
        return (State::NotInPark, None);
    }
    if i.plug == Plug::Unplugged {
        return (State::Unplugged, None);
    }
    if once && c.once_done == Some(occurrence) {
        return (State::Done, None);
    }
    if c.cooldown_until.is_some_and(|t| i.now < t) {
        return (State::Cooldown, None);
    }
    let Some(temp_f) = temp_f else {
        // No current reading: wait for Sentry Mate. The car is never woken
        // just to read it, and an old reading never starts heating (nor, in
        // warm-once mode, ends the morning).
        return (State::NoData, None);
    };
    if once && temp_f >= i.target_f - AT_MARK_F {
        // Already warm: nothing to do until the next window.
        return (State::Done, Some(Action::MarkDone(occurrence)));
    }
    if i.plug != Plug::Yes {
        // The car is awake but its plug reading is old or missing: wait
        // for a current one.
        return (State::NoData, None);
    }
    if once || temp_f <= i.low_f + AT_MARK_F {
        return (State::Heating, Some(Action::Start(i.method)));
    }
    (State::Waiting, None)
}

/// Record what happened to a command. A failure holds further commands for
/// RETRY_SECS, so nothing is retried in a tight loop (a failed safety stop
/// holds only further safety stops, for the same minute). A start the car
/// refused isn't sent again with that method for REFUSED_RETRY_SECS. A stop
/// the car refused (it already ended heating, or can't) counts as done: the
/// heating is no longer ours, and asking again would only wake the car.
pub(crate) fn after_action(c: &mut Control, action: Action, outcome: Outcome, now: u64) {
    if let Action::MarkDone(occurrence) = action {
        c.once_done = Some(occurrence);
        return;
    }
    match (outcome, action) {
        (Outcome::Ok, _) | (Outcome::Refused, Action::Stop { .. } | Action::MarkDone(_)) => {}
        (Outcome::Failed, _) => {
            if action.is_safety_stop() {
                c.safety_hold_until = Some(now + RETRY_SECS);
            } else {
                c.hold_until = Some(now + RETRY_SECS);
            }
            return;
        }
        (Outcome::Refused, Action::Start(method)) => {
            c.hold_until = None;
            c.start_refused = Some((method, now + REFUSED_RETRY_SECS));
            return;
        }
    }
    c.hold_until = None;
    c.safety_hold_until = None;
    match action {
        Action::Start(method) => {
            c.heating = Some(match c.heating {
                Some(h) if h.method == method => Heating { last_sent: now, ..h },
                _ => {
                    // Soon after an interrupted run, this is the same run.
                    let since = match c.last_run {
                        Some((since, ended)) if now.saturating_sub(ended) < COOLDOWN_SECS => since,
                        _ => now,
                    };
                    Heating { method, since, last_sent: now }
                }
            });
            c.last_run = None;
            c.start_refused = None;
        }
        Action::Stop { why: StopWhy::Cap, .. } => {
            c.cooldown_until = Some(now + COOLDOWN_SECS);
            c.last_run = None;
            c.heating = None;
        }
        Action::Stop { .. } => {
            c.last_run = c.heating.map(|h| (h.since, now)).or(c.last_run);
            c.heating = None;
        }
        Action::MarkDone(_) => {}
    }
}

/// `after_action`, plus warm-once bookkeeping: `once_occurrence` is the
/// window occurrence now when the mode is warm once. Heating that ended at
/// the target, the cap, or by the safeguard (unplugged, out of Park) ends
/// that occurrence: no new start until the next one.
pub(crate) fn record(c: &mut Control, action: Action, outcome: Outcome, now: u64, once_occurrence: Option<i32>) {
    let was_heating = c.heating.is_some();
    after_action(c, action, outcome, now);
    if let (Action::Stop { why, .. }, Some(occurrence)) = (action, once_occurrence) {
        if was_heating && c.heating.is_none() && why.ends_occurrence() {
            c.once_done = Some(occurrence);
        }
    }
}

// ---- Runtime ---------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MqttState {
    #[default]
    Off,
    Connecting,
    Connected,
    Error,
}

#[derive(Default)]
struct Runtime {
    mqtt: MqttState,
    mqtt_detail: Option<String>,
    readings: Readings,
    control: Control,
    state: Option<State>,
    plugged_in: Option<bool>,
    plugged_in_source: Option<Source>,
    gear: Option<(Gear, Source)>,
    heating_since_unix: Option<i64>,
    last_action: Option<String>,
    last_action_at: Option<i64>,
    last_error: Option<String>,
    /// When the last command failed (monotonic), if the last command failed.
    failed_at: Option<u64>,
    /// The car's manual battery preconditioning status (`Idle`, `Heating`,
    /// `KeepHot`) as read right AFTER the car accepted the last manual
    /// start, and when. Cleared when that read didn't come back, so an old
    /// value is never shown for a newer start.
    manual_precon_status: Option<String>,
    manual_precon_status_at: Option<i64>,
}

struct Shared {
    settings: Mutex<Settings>,
    wake: Notify,
    mqtt: watch::Sender<Option<MqttConfig>>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

fn runtime() -> &'static Mutex<Runtime> {
    static RUNTIME: OnceLock<Mutex<Runtime>> = OnceLock::new();
    RUNTIME.get_or_init(Mutex::default)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Seconds on the Pi's monotonic clock. Wall time can jump when NTP first
/// syncs after boot; the heating timers must not. It starts well above zero
/// so heating state restored from before this process started still fits.
pub(crate) fn mono_now() -> u64 {
    const BASE: u64 = 10 * 365 * 24 * 3600;
    static START: OnceLock<Instant> = OnceLock::new();
    BASE + START.get_or_init(Instant::now).elapsed().as_secs()
}

pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

// ---- Saved state -----------------------------------------------------------

/// The part of `Control` that must survive a restart, in wall-clock seconds
/// (the monotonic clock starts over with the process).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedControl {
    heating_method: Option<String>,
    heating_since: Option<i64>,
    heating_last_sent: Option<i64>,
    cooldown_until: Option<i64>,
    last_run_since: Option<i64>,
    last_run_ended: Option<i64>,
    /// Warm once: the window occurrence that is done, as days since
    /// 0001-01-01 of the local day it started (a date, so no clock shift).
    once_done: Option<i32>,
}

fn save_control(c: &Control, now_mono: u64, now_unix: i64) -> SavedControl {
    let unix = |t: u64| now_unix - (now_mono as i64 - t as i64);
    SavedControl {
        heating_method: c.heating.map(|h| h.method.as_str().to_string()),
        heating_since: c.heating.map(|h| unix(h.since)),
        heating_last_sent: c.heating.map(|h| unix(h.last_sent)),
        cooldown_until: c.cooldown_until.map(unix),
        last_run_since: c.last_run.map(|(s, _)| unix(s)),
        last_run_ended: c.last_run.map(|(_, e)| unix(e)),
        once_done: c.once_done,
    }
}

/// Times the wall clock puts in the future (it can be behind right after
/// boot) count as now, and a cooldown never runs longer than it can.
fn restore_control(s: &SavedControl, now_mono: u64, now_unix: i64) -> Control {
    let past = |t: i64| now_mono.saturating_sub(now_unix.saturating_sub(t).max(0) as u64);
    let heating = match (s.heating_method.as_deref().and_then(Method::parse), s.heating_since) {
        (Some(method), Some(since)) => {
            let since = past(since);
            let last_sent = s.heating_last_sent.map(past).unwrap_or(since).max(since);
            Some(Heating { method, since, last_sent })
        }
        _ => None,
    };
    let cooldown_until = s
        .cooldown_until
        .map(|t| now_mono + (t.saturating_sub(now_unix).max(0) as u64).min(COOLDOWN_SECS))
        .filter(|t| *t > now_mono);
    let last_run = s.last_run_since.zip(s.last_run_ended).map(|(a, b)| (past(a), past(b)));
    Control { heating, cooldown_until, last_run, once_done: s.once_done, ..Control::default() }
}

fn write_saved(saved: &SavedControl) {
    let result = serde_json::to_vec(saved).map_err(std::io::Error::other).and_then(|bytes| {
        let tmp = format!("{STATE_PATH}.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, STATE_PATH)
    });
    if let Err(e) = result {
        tracing::warn!("[winter-precondition] could not save the heating state: {e}");
    }
}

fn read_saved() -> Option<SavedControl> {
    serde_json::from_slice(&std::fs::read(STATE_PATH).ok()?).ok()
}

fn on_mqtt_event(event: MqttEvent) {
    let Some(shared) = SHARED.get() else { return };
    let prefix = lock(&shared.settings).mqtt_prefix.clone();
    let mut rt = lock(runtime());
    let decide_again = match event {
        MqttEvent::Off => {
            rt.mqtt = MqttState::Off;
            rt.mqtt_detail = None;
            rt.readings.connection_lost();
            true
        }
        MqttEvent::Connecting => {
            rt.mqtt = MqttState::Connecting;
            rt.readings.connection_lost();
            false
        }
        MqttEvent::Connected(to) => {
            rt.mqtt = MqttState::Connected;
            rt.mqtt_detail = Some(format!("Connected to {to}"));
            true
        }
        MqttEvent::Error(why) => {
            tracing::warn!("[winter-precondition] MQTT: {why}");
            rt.mqtt = MqttState::Error;
            rt.mqtt_detail = Some(why);
            rt.readings.connection_lost();
            true
        }
        MqttEvent::Message { topic, payload } => rt.readings.on_message(&prefix, &topic, &payload, mono_now()),
    };
    drop(rt);
    if decide_again {
        shared.wake.notify_one();
    }
}

/// Apply new settings to the running controller.
fn reconfigure(settings: Settings) {
    let Some(shared) = SHARED.get() else { return };
    let new_mqtt = settings.mqtt_config();
    *lock(&shared.settings) = settings;
    let changed = shared.mqtt.send_if_modified(|current| {
        if *current == new_mqtt {
            return false;
        }
        *current = new_mqtt.clone();
        true
    });
    if changed {
        // Another broker or prefix: what the old one said no longer applies.
        lock(runtime()).readings = Readings::default();
    }
    shared.wake.notify_one();
}

/// Run one helper verb. `Ok` carries the helper's stdout (the manual start
/// prints `manual_precon_status=<token>`). The helper checks the car's reply
/// to every command, and for `manual-precondition-start` first checks the
/// car's own "supported" / "allowed" flags: either way a "no" comes back as
/// `car refused the command: <reason>`, which `command_error` maps to
/// `Outcome::Refused` (so the 10-minute refused-start backoff applies).
pub(crate) async fn run_command(verb: &str) -> Result<String, (Outcome, String)> {
    let timeout = if verb == Action::Start(Method::Manual).verb() {
        BLE_TIMEOUT_MANUAL_START
    } else {
        BLE_TIMEOUT
    };
    match sentryusb_shell::run_with_timeout(timeout, BLE_ACTION, &[verb]).await {
        Ok(stdout) => {
            // Ask the telemetry daemon for a fresh reading (and gate file),
            // as the climate controls do.
            crate::ble::invalidate_latest_sample();
            let _ = sentryusb_shell::run("systemctl", &["kill", "-s", "SIGUSR1", "sentryusb-telemetry"]).await;
            Ok(stdout)
        }
        Err(e) => Err(command_error(verb, &format!("{e:#}"))),
    }
}

/// The `manual_precon_status=<token>` line the manual start prints, when the
/// car reported one. Only the known tokens are accepted.
fn manual_precon_status(stdout: &str) -> Option<&'static str> {
    stdout.lines().find_map(|l| match l.trim().strip_prefix("manual_precon_status=")? {
        "Idle" => Some("Idle"),
        "Heating" => Some("Heating"),
        "KeepHot" => Some("KeepHot"),
        _ => None,
    })
}

/// The error to show for a failed command: the car's own reason when it
/// refused (low battery, DC charger connected, navigating to a
/// Supercharger, not supported, ...), else what the helper said. Also
/// whether it was a refusal or a failure to get an answer.
fn command_error(verb: &str, helper_error: &str) -> (Outcome, String) {
    const REFUSED: &str = "car refused the command: ";
    match helper_error.find(REFUSED) {
        Some(at) => {
            let reason = helper_error[at + REFUSED.len()..].lines().next().unwrap_or_default().trim();
            (Outcome::Refused, format!("The car refused {verb}: {reason}"))
        }
        None => (Outcome::Failed, format!("{verb} failed: {helper_error}")),
    }
}

/// One pass: read the inputs, decide, send at most one command.
async fn tick(shared: &Shared) {
    let settings = lock(&shared.settings).clone();
    let now_unix = unix_now();
    let gate = tokio::fs::read_to_string(crate::auto_update::GATE_PATH).await.ok();
    let now = mono_now();
    let local = local_now();
    let occurrence = settings.occurrence(local);
    // Warm once's bookkeeping only applies in that mode.
    let once_occurrence = occurrence.filter(|_| settings.mode == Mode::Once);
    let (state, action) = {
        let mut rt = lock(runtime());
        let can_live = rt.readings.can_live(now);
        let car = car_state(&rt.readings, can_live, gate.as_deref(), now_unix);
        let inputs = Inputs {
            enabled: settings.enabled,
            configured: settings.configured(),
            method: settings.method,
            mode: settings.mode,
            low_f: settings.low_f,
            high_f: settings.high_f,
            target_f: settings.target_f,
            in_window: occurrence.is_some(),
            occurrence,
            min_c: rt.readings.min_c,
            can_live,
            plug: car.plug,
            out_of_park: car.out_of_park(),
            now,
        };
        let (state, action) = decide(&inputs, &rt.control);
        rt.plugged_in = match car.plug {
            Plug::Yes => Some(true),
            Plug::Unplugged => Some(false),
            Plug::LastKnown | Plug::Unknown => None,
        };
        rt.plugged_in_source = car.plug_source.filter(|_| rt.plugged_in.is_some());
        rt.gear = car.gear;
        rt.state = Some(state);
        (state, action)
    };
    let Some(action) = action else { return };

    if let Action::MarkDone(_) = action {
        tracing::info!("[winter-precondition] the battery is already warm; done until the next window");
        let saved = {
            let mut rt = lock(runtime());
            after_action(&mut rt.control, action, Outcome::Ok, now);
            save_control(&rt.control, now, unix_now())
        };
        write_saved(&saved);
        return;
    }

    // Battery heat holds manual battery preconditioning too: a start would
    // be a second one, and an ordinary stop would end its heating. Count
    // the command as done without sending it (the sharing rule in
    // `battery_heat`); safety stops always go out. The shared turn is held
    // from this check until our own hold is published below (after the
    // command), so the two features never both let go, or decide while the
    // other's command is still on its way.
    let _turn = match manual_command(action) {
        Some(_) => Some(crate::battery_heat::manual_turn().await),
        None => None,
    };
    if let Some(cmd) = manual_command(action) {
        if !crate::battery_heat::manual_command_needed(cmd, crate::battery_heat::battery_heat_holds_manual()) {
            tracing::info!("[winter-precondition] {} not sent: a battery heat schedule holds manual battery preconditioning", action.verb());
            let mut rt = lock(runtime());
            let was_heating = rt.control.heating.is_some();
            record(&mut rt.control, action, Outcome::Ok, now, once_occurrence);
            publish_manual_hold(&rt.control);
            match &rt.control.heating {
                Some(_) if !was_heating => rt.heating_since_unix = Some(unix_now()),
                None => rt.heating_since_unix = None,
                _ => {}
            }
            rt.state = Some(match action {
                Action::Start(_) => State::Heating,
                _ => state,
            });
            let saved = save_control(&rt.control, now, unix_now());
            drop(rt);
            write_saved(&saved);
            if matches!(action, Action::Stop { .. }) {
                shared.wake.notify_one();
            }
            return;
        }
    }

    if action.is_safety_stop() {
        tracing::warn!("[winter-precondition] {} while heating: sending {}", state.as_str(), action.verb());
    } else {
        tracing::info!("[winter-precondition] {} ({})", action.verb(), state.as_str());
    }
    let result = run_command(action.verb()).await;
    let now = mono_now();
    let mut rt = lock(runtime());
    let was_heating = rt.control.heating.is_some();
    let outcome = match &result {
        Ok(_) => Outcome::Ok,
        Err((outcome, _)) => *outcome,
    };
    if let (Action::Start(Method::Manual), Ok(stdout)) = (action, &result) {
        rt.manual_precon_status = manual_precon_status(stdout).map(str::to_string);
        rt.manual_precon_status_at = rt.manual_precon_status.as_ref().map(|_| unix_now());
    }
    record(&mut rt.control, action, outcome, now, once_occurrence);
    publish_manual_hold(&rt.control);
    rt.last_action = Some(action.verb().to_string());
    rt.last_action_at = Some(unix_now());
    match &rt.control.heating {
        Some(_) if !was_heating => rt.heating_since_unix = Some(unix_now()),
        None => rt.heating_since_unix = None,
        _ => {}
    }
    let saved = save_control(&rt.control, now, unix_now());
    let cooldown = matches!(action, Action::Stop { why: StopWhy::Cap, .. });
    match result {
        Ok(_) => {
            rt.failed_at = None;
            rt.state = Some(match action {
                Action::Start(_) => State::Heating,
                _ if cooldown => State::Cooldown,
                _ => state,
            });
            drop(rt);
            write_saved(&saved);
            // After a stop the rules may want something else right away
            // (the new method after a method change).
            if matches!(action, Action::Stop { .. }) {
                shared.wake.notify_one();
            }
        }
        Err((outcome, e)) => {
            tracing::warn!("[winter-precondition] {e}");
            rt.last_error = Some(e);
            rt.failed_at = Some(now);
            if outcome == Outcome::Refused && matches!(action, Action::Stop { .. }) {
                // Counted as stopped: save that, and let the rules go on.
                rt.state = Some(if cooldown { State::Cooldown } else { state });
                drop(rt);
                write_saved(&saved);
                shared.wake.notify_one();
            }
            // A failed stop (a safety stop included) stays on record and is
            // retried by a pass after RETRY_SECS; the 30 s tick guarantees one.
        }
    }
}

/// Start the MQTT client and the control loop. Not used in --dev.
pub fn spawn() {
    let settings = load_settings();
    let (tx, rx) = watch::channel(settings.mqtt_config());
    if SHARED.set(Shared { settings: Mutex::new(settings), wake: Notify::new(), mqtt: tx }).is_err() {
        return;
    }
    if let Some(saved) = read_saved() {
        // Heating the last process started is still ours to stop.
        let mut rt = lock(runtime());
        rt.control = restore_control(&saved, mono_now(), unix_now());
        publish_manual_hold(&rt.control);
        rt.heating_since_unix = saved.heating_since.filter(|_| rt.control.heating.is_some());
    }
    tokio::spawn(mqtt::run(rx, on_mqtt_event));
    tokio::spawn(async {
        let Some(shared) = SHARED.get() else { return };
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

/// `local` is the Pi's local time now: the window shown is the one in
/// `settings`, which a PUT may have just changed before the loop's next pass.
fn status_body(settings: &Settings, rt: &Runtime, now: u64, local: LocalTime) -> serde_json::Value {
    let occurrence = settings.occurrence(local);
    let in_window = occurrence.is_some();
    let done_for_today = settings.mode == Mode::Once && occurrence.is_some() && rt.control.once_done == occurrence;
    let state = if !settings.enabled {
        State::Off
    } else if !settings.configured() {
        State::NotConfigured
    } else {
        let base = match rt.state.unwrap_or(State::NoData) {
            // Outside the window nothing starts; heating still on record
            // is being stopped, which the last pass already shows.
            _ if !in_window && rt.control.heating.is_none() => State::OutsideWindow,
            // The window was just widened: the next pass says what now.
            State::OutsideWindow if in_window => State::NoData,
            // A new occurrence (or a mode change) since the last pass.
            State::Done if !done_for_today && rt.control.heating.is_none() => State::NoData,
            s => s,
        };
        let failed_recently = rt.failed_at.is_some_and(|t| now.saturating_sub(t) < ERROR_SHOWN_SECS);
        if base != State::Heating && (failed_recently || rt.mqtt == MqttState::Error) { State::Error } else { base }
    };
    let mqtt = match rt.mqtt {
        MqttState::Off => "off",
        MqttState::Connecting => "connecting",
        MqttState::Connected => "connected",
        MqttState::Error => "error",
    };
    json!({
        "state": state.as_str(),
        "mqtt": mqtt,
        "mqttDetail": rt.mqtt_detail,
        "packTempMinC": rt.readings.min_c,
        "packTempMaxC": rt.readings.max_c,
        "tempAgeSecs": rt.readings.temp_at.map(|t| now.saturating_sub(t)),
        "canLive": rt.readings.can_live(now),
        "inWindow": in_window,
        "mode": settings.mode.as_str(),
        "doneForToday": done_for_today,
        "pluggedIn": rt.plugged_in,
        // "sentry-mate" (live CAN) or "bluetooth" (the gate file).
        "pluggedInSource": rt.plugged_in_source.map(Source::as_str),
        "gear": rt.gear.map(|(g, _)| g.as_str()),
        "gearSource": rt.gear.map(|(_, s)| s.as_str()),
        "heating": rt.control.heating.is_some(),
        "heatingMethod": rt.control.heating.map(|h| h.method.as_str()),
        "heatingSince": rt.heating_since_unix,
        "lastAction": rt.last_action,
        "lastActionAt": rt.last_action_at,
        "lastError": rt.last_error,
        // Car-reported manual battery preconditioning status (Idle /
        // Heating / KeepHot), read before the last manual start.
        "manualPreconStatus": rt.manual_precon_status,
        "manualPreconStatusAt": rt.manual_precon_status_at,
    })
}

fn full_body(settings: &Settings) -> serde_json::Value {
    let rt = lock(runtime());
    json!({ "settings": settings.body(), "status": status_body(settings, &rt, mono_now(), local_now()) })
}

/// GET /api/winter-precondition
pub async fn get() -> (StatusCode, Json<serde_json::Value>) {
    match tokio::task::spawn_blocking(load_settings).await {
        Ok(settings) => (StatusCode::OK, Json(full_body(&settings))),
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("config task failed: {e}")),
    }
}

/// PUT /api/winter-precondition with some of the settings.
/// POST /api/winter-precondition/test: send one start or stop right now,
/// for trying a heat method by hand. Ignores the time window, the
/// temperatures and the enable switch, and doesn't change what the
/// automatic loop thinks it started. Body: `{"action":"start"|"stop",
/// "method":"manual"|"climate"|"max"}` (method defaults to the saved one).
pub async fn test(
    axum::extract::State(state): axum::extract::State<crate::router::AppState>,
    Json(body): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    let (start, method) = match parse_test(&body) {
        Ok(v) => v,
        Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &e),
    };
    if let Err(e) = crate::schedules::ble_ready(&state).await {
        return e;
    }
    let method = match method {
        Some(m) => m,
        None => match tokio::task::spawn_blocking(load_settings).await {
            Ok(s) => s.method,
            Err(e) => return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("config task failed: {e}")),
        },
    };
    let verb = if start { method.start_verb() } else { method.stop_verb() };
    match run_command(verb).await {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "ok": true, "verb": verb, "message": format!("{verb} sent; the car accepted it") }))),
        Err((outcome, msg)) => {
            let code = if outcome == Outcome::Refused { StatusCode::CONFLICT } else { StatusCode::BAD_GATEWAY };
            crate::json_error(code, &msg)
        }
    }
}

fn parse_test(body: &serde_json::Value) -> Result<(bool, Option<Method>), String> {
    let start = match body.get("action").and_then(|v| v.as_str()) {
        Some("start") => true,
        Some("stop") => false,
        _ => return Err("action must be \"start\" or \"stop\"".into()),
    };
    let method = match body.get("method") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(v.as_str().and_then(Method::parse).ok_or("method must be manual, climate or max")?),
    };
    Ok((start, method))
}

pub async fn put(Json(body): Json<serde_json::Value>) -> (StatusCode, Json<serde_json::Value>) {
    let update = match parse_update(body) {
        Ok(u) => u,
        Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &e),
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Settings, (StatusCode, String)> {
        let path = sentryusb_config::find_config_path();
        let (mut active, _) = sentryusb_config::parse_file(path)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
        let settings = apply_update(Settings::from_config(&active), update).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        settings.write_to(&mut active);
        let _ = std::process::Command::new("bash").args(["-c", "/root/bin/remountfs_rw"]).status();
        sentryusb_config::write_file(path, &active).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
        Ok(settings)
    })
    .await;
    match result {
        Ok(Ok(settings)) => {
            reconfigure(settings.clone());
            (StatusCode::OK, Json(full_body(&settings)))
        }
        Ok(Err((status, e))) => crate::json_error(status, &e),
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("config task failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- settings

    fn conf(pairs: &[(&str, &str)]) -> sentryusb_config::SetupConfig {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn update(v: serde_json::Value) -> Result<Settings, String> {
        let u: SettingsUpdate = serde_json::from_value(v).map_err(|e| e.to_string())?;
        apply_update(Settings::default(), u)
    }

    #[test]
    fn defaults_and_body() {
        let s = Settings::from_config(&conf(&[]));
        assert_eq!(s, Settings::default());
        assert_eq!(s.body(), json!({
            "enabled": false, "mode": "range", "lowF": 40.0, "highF": 70.0, "targetF": 60.0, "method": "manual",
            "windowStart": 300, "windowEnd": 480, "windowDays": 127,
            "mqttUrl": "", "mqttUser": "", "mqttPassSet": false, "mqttPrefix": "sentrymate",
            "mqttPin": "", "mqttAllowPlain": false,
        }));
        assert!(!s.configured());
    }

    #[test]
    fn settings_round_trip_through_the_config_and_hide_the_password() {
        let s = update(json!({
            "enabled": true, "lowF": 35, "highF": 65.5, "method": "max",
            "windowStart": 1380, "windowEnd": 360, "windowDays": 62,
            "mqttUrl": " mqtts://broker.lan ", "mqttUser": "pi", "mqttPass": "hunter2",
            "mqttPrefix": "car/sm", "mqttPin": "ab".repeat(32), "mqttAllowPlain": false,
        }))
        .unwrap();
        let mut c = conf(&[]);
        s.write_to(&mut c);
        assert_eq!(c[K_LOW], "35");
        assert_eq!(c[K_HIGH], "65.5");
        assert_eq!(c[K_PIN], vec!["AB"; 32].join(":"));
        assert_eq!((c[K_WINDOW_START].as_str(), c[K_WINDOW_END].as_str(), c[K_WINDOW_DAYS].as_str()), ("1380", "360", "62"));
        assert_eq!(Settings::from_config(&c), s);
        let body = s.body();
        assert_eq!(body["mqttPassSet"], true);
        assert!(!body.to_string().contains("hunter2"));
        assert_eq!(body["mqttUrl"], "mqtts://broker.lan");
        let topics = s.mqtt_config().unwrap().topics;
        assert_eq!(topics, vec![
            "car/sm/json/BMSminPackTemperature", "car/sm/json/BMSmaxPackTemperature",
            "car/sm/json/CP_chargeCablePresent", "car/sm/json/CP_chargeCableState", "car/sm/json/DI_gear",
            "car/sm/status",
        ]);
    }

    #[test]
    fn the_password_is_kept_changed_or_cleared() {
        let with = Settings { mqtt_pass: "old".into(), ..Settings::default() };
        let apply = |v: serde_json::Value| apply_update(with.clone(), serde_json::from_value(v).unwrap()).unwrap().mqtt_pass;
        assert_eq!(apply(json!({"lowF": 30})), "old");
        assert_eq!(apply(json!({"mqttPass": "new"})), "new");
        assert_eq!(apply(json!({"mqttPass": ""})), "");
        // The read-only flag is not a setting.
        assert!(update(json!({"mqttPassSet": true})).is_err());
    }

    #[test]
    fn validation() {
        let ok = |v: serde_json::Value| update(v).is_ok();
        assert!(ok(json!({"lowF": -20, "highF": -15})));
        assert!(ok(json!({"lowF": 80, "highF": 100})));
        assert!(!ok(json!({"lowF": -21})));
        assert!(!ok(json!({"lowF": 81, "highF": 100})));
        assert!(!ok(json!({"lowF": 40, "highF": 44.9})));
        assert!(ok(json!({"lowF": 40, "highF": 45})));
        assert!(!ok(json!({"highF": 101})));
        assert!(ok(json!({"windowStart": 0, "windowEnd": 1439})));
        assert!(ok(json!({"windowStart": 1320, "windowEnd": 360})));
        assert!(!ok(json!({"windowStart": 480, "windowEnd": 480})));
        assert!(!ok(json!({"windowStart": 1440})) && !ok(json!({"windowEnd": 1440})));
        assert!(!ok(json!({"windowStart": -1})) && !ok(json!({"windowStart": 300.5})));
        assert!(ok(json!({"windowDays": 1})) && ok(json!({"windowDays": 127})));
        assert!(!ok(json!({"windowDays": 0})) && !ok(json!({"windowDays": 128})));
        assert!(!ok(json!({"method": "seat"})));
        for m in ["manual", "climate", "max"] {
            assert!(ok(json!({"method": m})), "{m}");
        }
        assert!(!ok(json!({"mqttUrl": "mqtt://broker"})));
        assert!(ok(json!({"mqttUrl": "mqtt://broker", "mqttAllowPlain": true})));
        assert!(!ok(json!({"mqttUrl": "https://broker"})));
        for bad in ["", "/a", "a/", "a b", "a+", "#", &"x".repeat(65)] {
            assert!(!ok(json!({"mqttPrefix": bad})), "{bad}");
        }
        assert!(ok(json!({"mqttPrefix": "my-car/sentry_mate"})));
        assert!(ok(json!({"mqttPrefix": "sentrymate/bingbong"})));
        assert!(!ok(json!({"mqttPin": "abc"})));
        assert!(!ok(json!({"mqttPass": "a\nb"})));
        // Turning it on needs a broker.
        assert!(!ok(json!({"enabled": true})));
        assert!(ok(json!({"enabled": true, "mqttUrl": "mqtts://b"})));
    }

    #[test]
    fn the_old_check_interval_is_ignored_in_the_config_and_refused_in_a_put() {
        // An old config file still has it: read as if it weren't there,
        // and dropped (commented out) on the next save.
        let mut c = conf(&[(K_OLD_CHECK, "45"), (K_ENABLED, "true"), (K_URL, "mqtts://b")]);
        let s = Settings::from_config(&c);
        assert_eq!(s, Settings { enabled: true, mqtt_url: "mqtts://b".into(), ..Settings::default() });
        assert!(!s.body().to_string().contains("checkMinutes"));
        s.write_to(&mut c);
        assert!(!c.contains_key(K_OLD_CHECK));
        // A PUT with it is refused, like any field that isn't a setting.
        let err = parse_update(json!({"checkMinutes": 30, "lowF": 35})).err().unwrap();
        assert!(err.contains("no longer a setting"), "{err}");
        assert!(parse_update(json!({"lowF": 35})).is_ok());
        assert!(parse_update(json!({"bogus": 1})).err().unwrap().starts_with("Invalid settings"));
    }

    #[test]
    fn a_hand_edited_config_falls_back_safely() {
        let s = Settings::from_config(&conf(&[
            (K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_LOW, "warm"), (K_METHOD, "seat"), (K_WINDOW_DAYS, "x"),
        ]));
        assert!(s.enabled);
        assert_eq!((s.low_f, s.method, s.window_days), (40.0, Method::Manual, 127));
        // A window that can't be (same start and end) turns it off.
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_WINDOW_START, "300"), (K_WINDOW_END, "300")]));
        assert!(!s.enabled);
        // An impossible combination turns the feature off instead of acting on it.
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_LOW, "60"), (K_HIGH, "62")]));
        assert!(!s.enabled);
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true")]));
        assert!(!s.enabled);
    }

    // ---- readings

    const P: &str = "sentrymate";

    fn status(r: &mut Readings, frames: u64, now: u64) -> bool {
        r.on_message(P, "sentrymate/status", json!({"source": "mcu", "totalFrames": frames}).to_string().as_bytes(), now)
    }

    #[test]
    fn can_is_live_after_two_close_status_messages_with_rising_frames() {
        let mut r = Readings::default();
        assert!(!status(&mut r, 100, 1000));
        assert!(!r.can_live(1000));
        // Same count: frames are not flowing.
        status(&mut r, 100, 1010);
        assert!(!r.can_live(1010));
        assert!(status(&mut r, 500, 1020));
        assert!(r.can_live(1020));
        // Live until the older message of the pair is over 60 s old.
        assert!(r.can_live(1070));
        assert!(!r.can_live(1071));
        // Too far apart to prove anything.
        let mut r = Readings::default();
        status(&mut r, 100, 1000);
        status(&mut r, 200, 1061);
        assert!(!r.can_live(1061));
        status(&mut r, 300, 1070);
        assert!(r.can_live(1070));
        // Sentry Mate's last will ends it at once.
        r.on_message(P, "sentrymate/status", b"offline", 1071);
        assert!(!r.can_live(1071));
        // A restarted Sentry Mate counts from zero again: not a rise.
        status(&mut r, 5, 1080);
        status(&mut r, 3, 1090);
        assert!(!r.can_live(1090));
    }

    #[test]
    fn temperatures_are_read_from_their_topics() {
        let mut r = Readings::default();
        let msg = |v: serde_json::Value| json!({"name": "x", "value": v, "unit": "C", "ts": 1}).to_string();
        assert!(r.on_message(P, "sentrymate/json/BMSminPackTemperature", msg(json!(3.5)).as_bytes(), 50));
        assert!(r.on_message(P, "sentrymate/json/BMSmaxPackTemperature", msg(json!(6)).as_bytes(), 51));
        assert_eq!((r.min_c, r.max_c, r.temp_at), (Some(3.5), Some(6.0), Some(51)));
        // Other prefixes, topics, junk and impossible values are ignored.
        assert!(!r.on_message(P, "other/json/BMSminPackTemperature", msg(json!(1)).as_bytes(), 52));
        assert!(!r.on_message(P, "sentrymate/json/VehicleSpeed", msg(json!(1)).as_bytes(), 52));
        assert!(!r.on_message(P, "sentrymate/json/BMSminPackTemperature", b"not json", 52));
        assert!(!r.on_message(P, "sentrymate/json/BMSminPackTemperature", msg(json!(400)).as_bytes(), 52));
        assert_eq!(r.min_c, Some(3.5));
        // null: the signal is gone.
        assert!(r.on_message(P, "sentrymate/json/BMSminPackTemperature", msg(json!(null)).as_bytes(), 53));
        assert_eq!(r.min_c, None);
    }

    #[test]
    fn a_gap_in_the_connection_forgets_the_temperatures() {
        let temp = |r: &mut Readings, c: f64, now| {
            r.on_message(P, "sentrymate/json/BMSminPackTemperature", json!({"value": c}).to_string().as_bytes(), now)
        };
        let mut r = Readings::default();
        temp(&mut r, 3.0, 10);
        r.connection_lost();
        assert_eq!((r.min_c, r.temp_at), (None, None));
        // Sentry Mate going offline, or back online after its own gap.
        for payload in [&b"offline"[..], br#"{"online":true}"#] {
            temp(&mut r, 3.0, 10);
            r.on_message(P, "sentrymate/status", payload, 20);
            assert_eq!(r.min_c, None);
        }
        // Sentry Mate restarted: its frame count went down.
        status(&mut r, 1000, 30);
        temp(&mut r, 3.0, 31);
        status(&mut r, 2000, 40);
        assert_eq!(r.min_c, Some(3.0));
        status(&mut r, 10, 50);
        assert_eq!(r.min_c, None);
    }

    // ---- gate

    #[test]
    fn plug_state_from_the_gate_file() {
        let gate = |state: &str, extra: &str| format!("charging_state={state}\ncharging_state_age_s=10\n{extra}shift_state=absent\nupdated=1000\n");
        assert_eq!(plug_from_gate(Some(&gate("Charging", "")), 1000 + 15 * 60 - 10), Plug::Yes);
        assert_eq!(plug_from_gate(Some(&gate("Complete", "")), 1000 + 15 * 60 - 9), Plug::LastKnown);
        assert_eq!(plug_from_gate(Some(&gate("Stopped", "charging_state_stale=true\n")), 90_000), Plug::LastKnown);
        // Only a current Disconnected is an unplug.
        assert_eq!(plug_from_gate(Some(&gate("Disconnected", "")), 1010), Plug::Unplugged);
        assert_eq!(plug_from_gate(Some(&gate("Disconnected", "")), 1000 + 15 * 60 - 9), Plug::Unknown);
        assert_eq!(plug_from_gate(Some(&gate("Disconnected", "charging_state_stale=true\n")), 1010), Plug::Unknown);
        // A driving gear is judged on its own (see `car_state`).
        assert_eq!(plug_from_gate(Some(&gate("Charging", "shift_state=D\n")), 1010), Plug::Unknown);
        // No reading at all: missing, empty, half-written, junk, or the
        // daemon's "unknown" (nothing read since it started).
        assert_eq!(plug_from_gate(Some(&gate("unknown", "")), 1010), Plug::Unknown);
        assert_eq!(plug_from_gate(Some(&gate("Unknown", "")), 1010), Plug::Unknown);
        assert_eq!(plug_from_gate(Some(""), 1010), Plug::Unknown);
        assert_eq!(plug_from_gate(Some("charging_state=Disconn"), 1010), Plug::Unknown);
        assert_eq!(plug_from_gate(Some("charging_state=Disconnected\n"), 1010), Plug::Unknown);
        assert_eq!(plug_from_gate(Some("garbage"), 1010), Plug::Unknown);
        assert_eq!(plug_from_gate(None, 1010), Plug::Unknown);
    }

    // ---- decisions

    const C40F: f64 = 4.444_444_444_444_445; // 40 °F
    const C70F: f64 = 21.111_111_111_111_11; // 70 °F

    fn inputs(now: u64) -> Inputs {
        Inputs {
            enabled: true,
            configured: true,
            method: Method::Climate,
            mode: Mode::Range,
            low_f: 40.0,
            high_f: 70.0,
            target_f: 60.0,
            in_window: true,
            occurrence: Some(OCC),
            min_c: Some(10.0),
            can_live: true,
            plug: Plug::Yes,
            out_of_park: false,
            now,
        }
    }

    fn heating(method: Method, since: u64, last_sent: u64) -> Control {
        Control { heating: Some(Heating { method, since, last_sent }), ..Control::default() }
    }

    /// A window occurrence (a local day).
    const OCC: i32 = 740_000;

    const START: Option<Action> = Some(Action::Start(Method::Climate));
    const STOP: Option<Action> = Some(Action::Stop { method: Method::Climate, why: StopWhy::Target });
    const STOP_WINDOW: Option<Action> = Some(Action::Stop { method: Method::Climate, why: StopWhy::Window });

    fn stop(method: Method, why: StopWhy) -> Option<Action> {
        Some(Action::Stop { method, why })
    }

    #[test]
    fn starts_at_or_below_low_and_stops_at_or_above_high() {
        let idle = Control::default();
        let at = |c: f64| Inputs { min_c: Some(c), ..inputs(1000) };
        assert_eq!(decide(&at(C40F), &idle), (State::Heating, START));
        assert_eq!(decide(&at(-5.0), &idle), (State::Heating, START));
        assert_eq!(decide(&at(C40F + 0.1), &idle), (State::Waiting, None));
        let h = heating(Method::Climate, 900, 900);
        assert_eq!(decide(&at(C70F), &h), (State::Waiting, STOP));
        assert_eq!(decide(&at(30.0), &h), (State::Waiting, STOP));
        // Between the marks nothing changes either way.
        assert_eq!(decide(&at(10.0), &idle), (State::Waiting, None));
        assert_eq!(decide(&at(10.0), &h), (State::Heating, None));
        assert_eq!(decide(&at(C70F - 0.1), &h), (State::Heating, None));
    }

    #[test]
    fn max_method_uses_its_own_commands() {
        let i = Inputs { method: Method::Max, min_c: Some(0.0), ..inputs(1000) };
        let (_, a) = decide(&i, &Control::default());
        assert_eq!(a, Some(Action::Start(Method::Max)));
        assert_eq!(a.unwrap().verb(), "precondition-max-on");
        let h = heating(Method::Max, 900, 900);
        let (_, a) = decide(&Inputs { min_c: Some(30.0), ..i }, &h);
        assert_eq!(a.unwrap().verb(), "precondition-max-off");
        assert_eq!(Action::Start(Method::Climate).verb(), "climate-on");
        assert_eq!(STOP.unwrap().verb(), "climate-off");
    }

    #[test]
    fn manual_method_uses_manual_preconditioning_and_is_the_default() {
        assert_eq!(Settings::default().method, Method::Manual);
        let i = Inputs { method: Method::Manual, min_c: Some(0.0), ..inputs(1000) };
        let (state, a) = decide(&i, &Control::default());
        assert_eq!((state, a), (State::Heating, Some(Action::Start(Method::Manual))));
        assert_eq!(a.unwrap().verb(), "manual-precondition-start");
        let mut c = Control::default();
        after_action(&mut c, a.unwrap(), Outcome::Ok, 1000);
        assert_eq!(c.heating.unwrap().method, Method::Manual);
        let (_, a) = decide(&Inputs { min_c: Some(30.0), ..i }, &c);
        assert_eq!(a, stop(Method::Manual, StopWhy::Target));
        assert_eq!(a.unwrap().verb(), "manual-precondition-stop");
        // Both verbs exist in the BLE helper and reach a sleeping car.
        for verb in ["manual-precondition-start", "manual-precondition-stop"] {
            assert!(sentryusb_tesla_ble::actions::parse_verb(verb).is_ok(), "{verb}");
            assert!(sentryusb_tesla_ble::actions::wakes_car_first(verb), "{verb}");
        }
    }

    #[test]
    fn the_method_that_started_heating_is_recorded_and_stopped() {
        // Started with manual preconditioning, then the owner picks
        // Climate: the saved state still says manual, so after a restart
        // the stop is manual-precondition-stop, not climate-off.
        let mut c = Control::default();
        after_action(&mut c, Action::Start(Method::Manual), Outcome::Ok, 1000);
        let saved = save_control(&c, 1000, 1_700_000_000);
        assert_eq!(saved.heating_method.as_deref(), Some("manual"));
        let text = serde_json::to_string(&saved).unwrap();
        assert!(text.contains(r#""heatingMethod":"manual""#), "{text}");
        let restored = restore_control(&serde_json::from_str(&text).unwrap(), 5000, 1_700_000_100);
        let now_climate = Inputs { method: Method::Climate, min_c: Some(0.0), ..inputs(5000) };
        let stop_manual = |why| stop(Method::Manual, why);
        assert_eq!(decide(&now_climate, &restored).1, stop_manual(StopWhy::MethodChange));
        // Turned off, at the window's end, or at the high mark: the same.
        assert_eq!(decide(&Inputs { enabled: false, ..now_climate }, &restored).1, stop_manual(StopWhy::Off));
        assert_eq!(decide(&Inputs { in_window: false, ..now_climate }, &restored).1, stop_manual(StopWhy::Window));
        let warm = Inputs { method: Method::Manual, min_c: Some(30.0), ..inputs(5000) };
        assert_eq!(decide(&warm, &restored).1, stop_manual(StopWhy::Target));
    }

    #[test]
    fn unplugged_never_starts_heating() {
        for plug in [Plug::Unplugged, Plug::LastKnown, Plug::Unknown] {
            let i = Inputs { plug, min_c: Some(-10.0), ..inputs(1000) };
            let (state, action) = decide(&i, &Control::default());
            assert_eq!(action, None, "{plug:?}");
            assert!(matches!(state, State::Unplugged | State::NoData));
        }
        // Not even a wake when unplugged.
        let i = Inputs { plug: Plug::Unplugged, can_live: false, ..inputs(1000) };
        assert_eq!(decide(&i, &Control::default()), (State::Unplugged, None));
    }

    #[test]
    fn unplugging_or_leaving_park_stops_our_heating_with_its_own_method() {
        for method in [Method::Manual, Method::Climate, Method::Max] {
            // Whatever else is true (another method picked now, turned off,
            // outside the window, warm, at the cap, warm-once done), the
            // stop goes out at once with the method that started heating.
            let c = heating(method, 900, 900);
            for (unplugged, out_of_park, state, why) in [
                (true, false, State::Unplugged, StopWhy::Unplugged),
                (false, true, State::NotInPark, StopWhy::NotInPark),
                (true, true, State::NotInPark, StopWhy::NotInPark),
            ] {
                let plug = if unplugged { Plug::Unplugged } else { Plug::Yes };
                let base = Inputs { plug, out_of_park, method: Method::Climate, ..inputs(1000) };
                for i in [
                    base,
                    Inputs { min_c: Some(30.0), ..base },
                    Inputs { enabled: false, ..base },
                    Inputs { configured: false, ..base },
                    Inputs { in_window: false, occurrence: None, ..base },
                    Inputs { can_live: false, ..base },
                    Inputs { mode: Mode::Once, min_c: Some(-10.0), ..base },
                    Inputs { now: 900 + MAX_HEAT_SECS, ..base },
                ] {
                    assert_eq!(decide(&i, &c), (state, stop(method, why)), "{method:?} {i:?}");
                }
                assert_eq!(stop(method, why).unwrap().verb(), method.stop_verb());
            }
        }
        // Not idle: nothing is sent when we aren't heating.
        for i in [Inputs { plug: Plug::Unplugged, ..inputs(1000) }, Inputs { out_of_park: true, min_c: Some(-10.0), ..inputs(1000) }] {
            assert_eq!(decide(&i, &Control::default()).1, None);
        }
    }

    #[test]
    fn the_safety_stop_uses_the_saved_method_after_a_restart() {
        let mut c = Control::default();
        after_action(&mut c, Action::Start(Method::Manual), Outcome::Ok, 1000);
        let text = serde_json::to_string(&save_control(&c, 1000, 1_700_000_000)).unwrap();
        let restored = restore_control(&serde_json::from_str(&text).unwrap(), 5000, 1_700_000_060);
        // The owner switched to Max since; driving off still stops manual.
        let driving = Inputs { method: Method::Max, out_of_park: true, ..inputs(5000) };
        let (_, a) = decide(&driving, &restored);
        assert_eq!(a, stop(Method::Manual, StopWhy::NotInPark));
        assert_eq!(a.unwrap().verb(), "manual-precondition-stop");
    }

    #[test]
    fn a_failed_safety_stop_is_retried_every_minute_and_a_refused_one_is_done() {
        let unplugged = |now| Inputs { plug: Plug::Unplugged, ..inputs(now) };
        let safety = stop(Method::Climate, StopWhy::Unplugged);
        let mut c = heating(Method::Climate, 900, 900);
        // A failure of some other command doesn't delay it.
        c.hold_until = Some(5000);
        assert_eq!(decide(&unplugged(1000), &c).1, safety);
        after_action(&mut c, safety.unwrap(), Outcome::Failed, 1000);
        assert!(c.heating.is_some());
        assert_eq!(decide(&unplugged(1000 + RETRY_SECS - 1), &c).1, None);
        assert_eq!(decide(&unplugged(1000 + RETRY_SECS), &c).1, safety);
        after_action(&mut c, safety.unwrap(), Outcome::Failed, 1000 + RETRY_SECS);
        assert_eq!(decide(&unplugged(1000 + 2 * RETRY_SECS), &c).1, safety);
        // Refused: the car isn't heating any more; nothing more is sent.
        after_action(&mut c, safety.unwrap(), Outcome::Refused, 1000 + 2 * RETRY_SECS);
        assert_eq!(c.heating, None);
        assert_eq!(decide(&unplugged(1000 + 3 * RETRY_SECS), &c), (State::Unplugged, None));
        // Accepted: the same.
        let mut c = heating(Method::Max, 900, 900);
        let gear = stop(Method::Max, StopWhy::NotInPark);
        assert_eq!(decide(&Inputs { out_of_park: true, ..inputs(1000) }, &c).1, gear);
        after_action(&mut c, gear.unwrap(), Outcome::Ok, 1000);
        assert_eq!((c.heating, c.safety_hold_until, c.hold_until), (None, None, None));
    }

    #[test]
    fn an_old_or_missing_plug_reading_holds_heating_but_the_rules_still_stop_it() {
        let h = heating(Method::Climate, 1000, 1000);
        for plug in [Plug::LastKnown, Plug::Unknown] {
            let old = |now, min_c| Inputs { plug, min_c: Some(min_c), ..inputs(now) };
            // No safety stop and no resend until a current reading.
            assert_eq!(decide(&old(1100, 0.0), &h), (State::Heating, None), "{plug:?}");
            assert_eq!(decide(&old(1000 + RESEND_SECS, 0.0), &h), (State::Heating, None), "{plug:?}");
            // But a stop is always safe: the cap, the high mark, turned
            // off, not set up and a method change still stop it.
            let s = |why| stop(Method::Climate, why);
            assert_eq!(decide(&old(1000 + MAX_HEAT_SECS, 0.0), &h), (State::Cooldown, s(StopWhy::Cap)), "{plug:?}");
            assert_eq!(decide(&old(1100, 30.0), &h), (State::Waiting, s(StopWhy::Target)), "{plug:?}");
            assert_eq!(decide(&Inputs { enabled: false, ..old(1100, 0.0) }, &h), (State::Off, s(StopWhy::Off)));
            assert_eq!(decide(&Inputs { configured: false, ..old(1100, 0.0) }, &h), (State::NotConfigured, s(StopWhy::Off)));
            assert_eq!(decide(&Inputs { method: Method::Max, ..old(1100, 0.0) }, &h).1, s(StopWhy::MethodChange));
            // A stale temperature never counts as at the mark.
            assert_eq!(decide(&Inputs { can_live: false, ..old(1100, 30.0) }, &h), (State::Heating, None));
        }
        // Fresh again: the cap counts from the original start.
        let capped = stop(Method::Climate, StopWhy::Cap);
        assert_eq!(decide(&Inputs { min_c: Some(0.0), ..inputs(1000 + MAX_HEAT_SECS) }, &h).1, capped);
    }

    #[test]
    fn warm_once_on_an_old_plug_reading_stops_at_the_target_and_is_done() {
        for plug in [Plug::LastKnown, Plug::Unknown] {
            let mut c = heating(Method::Manual, 1000, 1000);
            let i = Inputs { plug, ..once(1100, C60F) };
            let target = stop(Method::Manual, StopWhy::Target);
            assert_eq!(decide(&i, &c), (State::Done, target), "{plug:?}");
            record(&mut c, target.unwrap(), Outcome::Ok, 1100, Some(OCC));
            assert_eq!((c.heating, c.once_done), (None, Some(OCC)), "{plug:?}");
            // And the cap.
            let mut c = heating(Method::Manual, 1000, 1000);
            let cap = stop(Method::Manual, StopWhy::Cap);
            assert_eq!(decide(&Inputs { plug, ..once(1000 + MAX_HEAT_SECS, 0.0) }, &c).1, cap);
            record(&mut c, cap.unwrap(), Outcome::Ok, 1000 + MAX_HEAT_SECS, Some(OCC));
            assert_eq!(c.once_done, Some(OCC));
        }
    }

    /// Heating in warm-once mode, then the plug reading goes missing in one
    /// of the ways that happen in normal use. Nothing is sent and the
    /// morning is not ended; the heating carries on.
    #[test]
    fn warm_once_a_missing_plug_reading_neither_stops_nor_ends_the_morning() {
        let gate = |state: &str| format!("charging_state={state}\ncharging_state_age_s=10\nshift_state=P\nupdated=1000\n");
        // A live temperature below the target.
        let mut r = live_readings();
        assert!(r.on_message(P, "sentrymate/json/BMSminPackTemperature", br#"{"value": 0.0}"#, 1011));
        let no_cable = r.clone();
        // Sentry Mate said plugged in, then the broker reconnected: its
        // cable reading is forgotten and it only republishes on change.
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 1}), 1011);
        let mut reconnected = r.clone();
        reconnected.connection_lost();
        let empty_gate = String::new();
        let unknown_gate = gate("unknown");
        let half_gate = "charging_state=Char".to_string();
        let cases: [(&str, &Readings, Option<&str>); 4] = [
            ("empty gate", &no_cable, Some(&empty_gate)),
            ("charging_state=unknown", &no_cable, Some(&unknown_gate)),
            ("half-written gate", &no_cable, Some(&half_gate)),
            ("MQTT reconnect, no gate", &reconnected, None),
        ];
        for (name, readings, gate) in cases {
            let live = readings.can_live(1012);
            let car = car_state(readings, live, gate, 1012);
            assert_eq!(car.plug, Plug::Unknown, "{name}");
            let c = heating(Method::Manual, 1000, 1000);
            let i = Inputs { plug: car.plug, out_of_park: car.out_of_park(), can_live: live, min_c: readings.min_c, ..once(1012, 0.0) };
            assert_eq!(decide(&i, &c), (State::Heating, None), "{name}");
            // Not even a resend, and still nothing at the resend time.
            assert_eq!(decide(&Inputs { now: 1000 + RESEND_SECS, ..i }, &c), (State::Heating, None), "{name}");
            // No action, so nothing is recorded and the morning goes on.
            assert!(c.heating.is_some() && c.once_done.is_none(), "{name}");
        }
    }

    #[test]
    fn an_interrupted_run_keeps_counting_toward_the_cap() {
        let cold = |now| Inputs { min_c: Some(0.0), ..inputs(now) };
        let mut c = heating(Method::Climate, 1000, 1000);
        // Unplugged briefly at 100 min, plugged in again 5 min later.
        after_action(&mut c, stop(Method::Climate, StopWhy::Unplugged).unwrap(), Outcome::Ok, 1000 + 100 * 60);
        let back = 1000 + 105 * 60;
        assert_eq!(decide(&cold(back), &c), (State::Heating, START));
        after_action(&mut c, Action::Start(Method::Climate), Outcome::Ok, back);
        assert_eq!(c.heating.unwrap().since, 1000);
        let capped = Action::Stop { method: Method::Climate, why: StopWhy::Cap };
        assert_eq!(decide(&cold(1000 + MAX_HEAT_SECS), &c).1, Some(capped));
        after_action(&mut c, capped, Outcome::Ok, 1000 + MAX_HEAT_SECS);
        assert_eq!((c.last_run, c.cooldown_until), (None, Some(1000 + MAX_HEAT_SECS + COOLDOWN_SECS)));
        // A gap of a full cooldown is a new run.
        let mut c = heating(Method::Climate, 1000, 1000);
        after_action(&mut c, STOP.unwrap(), Outcome::Ok, 2000);
        assert_eq!(c.last_run, Some((1000, 2000)));
        after_action(&mut c, Action::Start(Method::Climate), Outcome::Ok, 2000 + COOLDOWN_SECS);
        assert_eq!(c.heating.unwrap().since, 2000 + COOLDOWN_SECS);
    }

    #[test]
    fn heating_state_survives_a_restart() {
        let c = Control {
            heating: Some(Heating { method: Method::Max, since: 1000, last_sent: 1600 }),
            cooldown_until: Some(3000),
            last_run: Some((100, 200)),
            hold_until: Some(1800),
            safety_hold_until: Some(1800),
            start_refused: Some((Method::Manual, 1900)),
            once_done: Some(OCC),
        };
        let saved = save_control(&c, 2000, 1_700_000_000);
        assert_eq!(saved.heating_since, Some(1_700_000_000 - 1000));
        let text = serde_json::to_string(&saved).unwrap();
        let back: SavedControl = serde_json::from_str(&text).unwrap();
        // Ten minutes later in a new process whose clock reads 50.
        let r = restore_control(&back, 50, 1_700_000_600);
        assert_eq!(r.heating, Some(Heating { method: Method::Max, since: 0, last_sent: 0 }));
        // With room on the clock the times line up exactly.
        let r = restore_control(&back, 1_000_000, 1_700_000_600);
        let shift = 1_000_000 - 2600;
        assert_eq!(r.heating, Some(Heating { method: Method::Max, since: 1000 + shift, last_sent: 1600 + shift }));
        assert_eq!(r.cooldown_until, Some(3000 + shift));
        assert_eq!(r.last_run, Some((100 + shift, 200 + shift)));
        assert_eq!((r.hold_until, r.safety_hold_until, r.start_refused), (None, None, None));
        assert_eq!(r.once_done, Some(OCC));
        // A wall clock behind the saved times counts them as now, and a
        // cooldown never runs longer than a cooldown.
        let r = restore_control(&back, 1_000_000, 1_600_000_000);
        assert_eq!(r.heating.unwrap().since, 1_000_000);
        assert_eq!(r.cooldown_until, Some(1_000_000 + COOLDOWN_SECS));
        // Nothing saved, nothing restored.
        assert_eq!(restore_control(&SavedControl::default(), 1_000_000, 1_700_000_000), Control::default());
        assert_eq!(serde_json::from_str::<SavedControl>("{}").unwrap(), SavedControl::default());
    }

    #[test]
    fn stale_data_never_heats_and_never_wakes() {
        // The car asleep (CAN not live): whatever the last reading said, no
        // command at all, however long it stays that way.
        let asleep = |now| Inputs { can_live: false, ..inputs(now) };
        let idle = Control::default();
        for now in [1000, 1000 + 30 * 60, 1000 + 24 * 3600] {
            assert_eq!(decide(&asleep(now), &idle), (State::NoData, None));
        }
        let cold_but_stale = Inputs { min_c: Some(-20.0), ..asleep(5000) };
        assert_eq!(decide(&cold_but_stale, &idle), (State::NoData, None));
        // An old plug reading doesn't change that either.
        let i = Inputs { plug: Plug::LastKnown, ..cold_but_stale };
        assert_eq!(decide(&i, &idle), (State::NoData, None));
        // No reading yet: wait for Sentry Mate.
        let i = Inputs { min_c: None, ..inputs(5000) };
        assert_eq!(decide(&i, &idle), (State::NoData, None));
        // A live reading but an old plug reading: still no start.
        let i = Inputs { plug: Plug::LastKnown, min_c: Some(-20.0), ..inputs(5000) };
        assert_eq!(decide(&i, &idle), (State::NoData, None));
    }

    // ---- time window

    fn at(weekday: u8, hh: u16, mm: u16) -> LocalTime {
        LocalTime { day: OCC + weekday as i32, weekday, minute: hh * 60 + mm }
    }

    #[test]
    fn window_inside_and_outside() {
        let w = |t| in_window(5 * 60, 8 * 60, EVERY_DAY, t);
        assert!(!w(at(1, 4, 59)));
        assert!(w(at(1, 5, 0)));
        assert!(w(at(1, 7, 59)));
        assert!(!w(at(1, 8, 0)));
        assert!(!w(at(1, 23, 0)));
    }

    #[test]
    fn window_crossing_midnight_belongs_to_the_day_it_starts() {
        // 22:00–06:00, Mondays only (bit 1).
        let w = |t| in_window(22 * 60, 6 * 60, 0b10, t);
        assert!(!w(at(0, 23, 0))); // Sunday night
        assert!(!w(at(1, 5, 0))); // Monday early: Sunday's night
        assert!(!w(at(1, 21, 59)));
        assert!(w(at(1, 22, 0))); // Monday night
        assert!(w(at(1, 23, 59)));
        assert!(w(at(2, 0, 0))); // Tuesday early: Monday's night
        assert!(w(at(2, 5, 59)));
        assert!(!w(at(2, 6, 0)));
        assert!(!w(at(2, 22, 0))); // Tuesday night
        // Saturday's night runs into Sunday.
        let sat = |t| in_window(22 * 60, 6 * 60, 64, t);
        assert!(sat(at(0, 1, 0)) && !sat(at(6, 1, 0)));
    }

    #[test]
    fn window_days_mask() {
        let weekdays = |t| in_window(5 * 60, 8 * 60, 62, t);
        assert!(!weekdays(at(0, 6, 0)) && !weekdays(at(6, 6, 0)));
        for day in 1..=5 {
            assert!(weekdays(at(day, 6, 0)), "{day}");
        }
        let settings = Settings { window_days: 65, ..Settings::default() };
        assert!(settings.in_window(at(0, 6, 0)) && settings.in_window(at(6, 6, 0)) && !settings.in_window(at(3, 6, 0)));
    }

    #[test]
    fn outside_the_window_never_starts_heating() {
        let i = Inputs { in_window: false, min_c: Some(-20.0), ..inputs(1000) };
        assert_eq!(decide(&i, &Control::default()), (State::OutsideWindow, None));
        // Off and not set up still say so.
        assert_eq!(decide(&Inputs { enabled: false, ..i }, &Control::default()).0, State::Off);
    }

    #[test]
    fn the_window_ending_stops_our_heating() {
        let mut c = heating(Method::Climate, 1000, 1000);
        let ended = Inputs { in_window: false, min_c: Some(0.0), ..inputs(1100) };
        assert_eq!(decide(&ended, &c), (State::OutsideWindow, STOP_WINDOW));
        // Also on an old plug reading.
        assert_eq!(decide(&Inputs { plug: Plug::LastKnown, ..ended }, &c), (State::OutsideWindow, STOP_WINDOW));
        // Unplugged or driving: the safeguard's stop.
        assert_eq!(decide(&Inputs { plug: Plug::Unplugged, ..ended }, &c), (State::Unplugged, stop(Method::Climate, StopWhy::Unplugged)));
        // A failed stop is retried after the hold.
        after_action(&mut c, STOP_WINDOW.unwrap(), Outcome::Failed, 1100);
        assert_eq!(decide(&Inputs { now: 1159, ..ended }, &c), (State::OutsideWindow, None));
        assert_eq!(decide(&Inputs { now: 1160, ..ended }, &c), (State::OutsideWindow, STOP_WINDOW));
        after_action(&mut c, STOP_WINDOW.unwrap(), Outcome::Ok, 1160);
        assert_eq!(c.heating, None);
        assert_eq!(decide(&Inputs { now: 1161, ..ended }, &c), (State::OutsideWindow, None));
    }

    #[test]
    fn heating_resends_every_20_minutes() {
        let h = heating(Method::Climate, 1000, 1000);
        let cold = |now| Inputs { min_c: Some(0.0), ..inputs(now) };
        assert_eq!(decide(&cold(1000 + 20 * 60 - 1), &h), (State::Heating, None));
        assert_eq!(decide(&cold(1000 + 20 * 60), &h), (State::Heating, START));
        let mut c = h;
        after_action(&mut c, Action::Start(Method::Climate), Outcome::Ok, 2200);
        assert_eq!(c.heating, Some(Heating { method: Method::Climate, since: 1000, last_sent: 2200 }));
        // Stale data while heating keeps going (the cap still applies).
        let stale = Inputs { can_live: false, ..cold(2300) };
        assert_eq!(decide(&stale, &c), (State::Heating, None));
    }

    #[test]
    fn heating_is_capped_at_two_hours_then_cools_down_half_an_hour() {
        let mut c = heating(Method::Climate, 1000, 1000 + 100 * 60);
        let cold = |now| Inputs { min_c: Some(0.0), ..inputs(now) };
        assert_eq!(decide(&cold(1000 + 119 * 60), &c).1, None);
        let capped = Action::Stop { method: Method::Climate, why: StopWhy::Cap };
        assert_eq!(decide(&cold(1000 + 120 * 60), &c), (State::Cooldown, Some(capped)));
        let stopped_at = 1000 + 120 * 60;
        after_action(&mut c, capped, Outcome::Ok, stopped_at);
        assert_eq!(c.heating, None);
        assert_eq!(decide(&cold(stopped_at + 29 * 60), &c), (State::Cooldown, None));
        assert_eq!(decide(&cold(stopped_at + 30 * 60), &c), (State::Heating, START));
        // Unplugging during the cooldown shows as unplugged.
        assert_eq!(decide(&Inputs { plug: Plug::Unplugged, ..cold(stopped_at + 60) }, &c).0, State::Unplugged);
    }

    #[test]
    fn disabling_or_unconfiguring_stops_heating() {
        let h = heating(Method::Max, 1000, 1000);
        let stop_max = stop(Method::Max, StopWhy::Off);
        let i = Inputs { method: Method::Max, min_c: Some(0.0), ..inputs(1100) };
        assert_eq!(decide(&Inputs { enabled: false, ..i }, &h), (State::Off, stop_max));
        assert_eq!(decide(&Inputs { configured: false, ..i }, &h), (State::NotConfigured, stop_max));
        // Off and idle: nothing at all, even when cold, asleep, plugged in.
        let off = Inputs { enabled: false, can_live: false, min_c: Some(-30.0), ..inputs(1100) };
        assert_eq!(decide(&off, &Control::default()), (State::Off, None));
        let unconfigured = Inputs { configured: false, ..off };
        assert_eq!(decide(&Inputs { enabled: true, ..unconfigured }, &Control::default()), (State::NotConfigured, None));
    }

    #[test]
    fn a_method_change_stops_the_old_method_first() {
        let mut c = heating(Method::Climate, 1000, 1000);
        let i = Inputs { method: Method::Max, min_c: Some(0.0), ..inputs(1100) };
        let change = stop(Method::Climate, StopWhy::MethodChange);
        assert_eq!(decide(&i, &c), (State::Heating, change));
        after_action(&mut c, change.unwrap(), Outcome::Ok, 1100);
        assert_eq!(decide(&i, &c), (State::Heating, Some(Action::Start(Method::Max))));
        after_action(&mut c, Action::Start(Method::Max), Outcome::Ok, 1101);
        // Switching method continues the same run for the cap.
        assert_eq!(c.heating, Some(Heating { method: Method::Max, since: 1000, last_sent: 1101 }));
    }

    #[test]
    fn a_failed_command_holds_for_a_minute_and_then_retries() {
        let cold = |now| Inputs { min_c: Some(0.0), ..inputs(now) };
        let mut c = Control::default();
        after_action(&mut c, Action::Start(Method::Climate), Outcome::Failed, 1000);
        assert_eq!(c.heating, None);
        assert_eq!(decide(&cold(1059), &c), (State::Heating, None));
        assert_eq!(decide(&cold(1060), &c), (State::Heating, START));
        after_action(&mut c, Action::Start(Method::Climate), Outcome::Ok, 1060);
        assert_eq!(c.hold_until, None);
        // A failed stop keeps heating on record so it is tried again.
        after_action(&mut c, STOP.unwrap(), Outcome::Failed, 1100);
        assert!(c.heating.is_some());
        let warm = Inputs { min_c: Some(30.0), ..inputs(1160) };
        assert_eq!(decide(&warm, &c).1, STOP);
    }

    #[test]
    fn status_reports_errors_and_readings() {
        let settings = Settings { enabled: true, mqtt_url: "mqtts://b".into(), ..Settings::default() };
        let mut rt = Runtime { state: Some(State::Waiting), mqtt: MqttState::Connected, ..Runtime::default() };
        rt.readings.on_message(P, "sentrymate/json/BMSminPackTemperature", br#"{"value":2.5}"#, 100);
        let body = status_body(&settings, &rt, 130, at(1, 6, 0));
        assert_eq!(body["state"], "waiting");
        assert_eq!(body["packTempMinC"], 2.5);
        assert_eq!(body["packTempMaxC"], serde_json::Value::Null);
        assert_eq!(body["tempAgeSecs"], 30);
        assert_eq!(body["canLive"], false);
        assert_eq!(body["mqtt"], "connected");
        assert_eq!(body["heatingMethod"], serde_json::Value::Null);
        assert_eq!(body["inWindow"], true);
        // The window shown is the one in the settings, worked out now, not
        // what the loop's last pass saw (a PUT may have just changed it).
        let evening = at(1, 21, 0);
        assert_eq!(status_body(&settings, &rt, 130, evening)["state"], "outside-window");
        assert_eq!(status_body(&settings, &rt, 130, evening)["inWindow"], false);
        rt.state = Some(State::OutsideWindow);
        let late = Settings { window_start: 20 * 60, window_end: 23 * 60, ..settings.clone() };
        assert_eq!(status_body(&late, &rt, 130, evening)["inWindow"], true);
        assert_eq!(status_body(&late, &rt, 130, evening)["state"], "no-data");
        rt.state = Some(State::Waiting);
        rt.failed_at = Some(120);
        assert_eq!(status_body(&settings, &rt, 130, at(1, 6, 0))["state"], "error");
        assert_eq!(status_body(&settings, &rt, 120 + ERROR_SHOWN_SECS, at(1, 6, 0))["state"], "waiting");
        rt.mqtt = MqttState::Error;
        assert_eq!(status_body(&settings, &rt, 2000, at(1, 6, 0))["state"], "error");
        assert_eq!(status_body(&Settings::default(), &rt, 2000, at(1, 6, 0))["state"], "off");
        let no_broker = Settings { enabled: true, ..Settings::default() };
        assert_eq!(status_body(&no_broker, &rt, 2000, at(1, 6, 0))["state"], "not-configured");
    }

    #[test]
    fn a_refusal_shows_the_cars_reason() {
        let helper = "command failed (exit 3): ERROR daemon refused action: car refused the command: low battery\nmore";
        assert_eq!(
            command_error("manual-precondition-start", helper),
            (Outcome::Refused, "The car refused manual-precondition-start: low battery".to_string())
        );
        assert_eq!(command_error("climate-on", "timed out"), (Outcome::Failed, "climate-on failed: timed out".to_string()));
    }

    #[test]
    fn an_unsupported_or_not_allowed_manual_start_backs_off_as_a_refusal() {
        // The helper's capability check refuses before sending; the text is
        // the same "car refused the command:" the reply check uses.
        for why in [
            "car does not support manual battery preconditioning",
            "car does not allow manual battery preconditioning right now",
        ] {
            let helper = format!("command failed (exit 3): ERROR car refused the command: {why}");
            let (outcome, msg) = command_error("manual-precondition-start", &helper);
            assert_eq!(outcome, Outcome::Refused);
            assert!(msg.ends_with(why), "{msg}");
            let mut c = Control::default();
            after_action(&mut c, Action::Start(Method::Manual), outcome, 1000);
            assert_eq!(c.start_refused, Some((Method::Manual, 1000 + REFUSED_RETRY_SECS)));
            assert_eq!(c.heating, None);
        }
    }

    #[test]
    fn the_manual_precon_status_line_is_parsed_and_shown() {
        assert_eq!(manual_precon_status("manual_precon_status=Heating\n"), Some("Heating"));
        assert_eq!(manual_precon_status("noise\nmanual_precon_status=KeepHot"), Some("KeepHot"));
        assert_eq!(manual_precon_status("manual_precon_status=Idle"), Some("Idle"));
        assert_eq!(manual_precon_status("manual_precon_status=<b>"), None);
        assert_eq!(manual_precon_status(""), None);
        let rt = Runtime {
            manual_precon_status: Some("Heating".into()),
            manual_precon_status_at: Some(1234),
            ..Runtime::default()
        };
        let body = status_body(&Settings::default(), &rt, 0, at(1, 6, 0));
        assert_eq!(body["manualPreconStatus"], "Heating");
        assert_eq!(body["manualPreconStatusAt"], 1234);
        let body = status_body(&Settings::default(), &Runtime::default(), 0, at(1, 6, 0));
        assert_eq!(body["manualPreconStatus"], serde_json::Value::Null);
    }

    #[test]
    fn a_refused_stop_ends_our_heating_without_another_stop() {
        let mut c = heating(Method::Manual, 1000, 1000);
        let window = Action::Stop { method: Method::Manual, why: StopWhy::Window };
        let ended = Inputs { method: Method::Manual, in_window: false, min_c: Some(0.0), ..inputs(1100) };
        assert_eq!(decide(&ended, &c), (State::OutsideWindow, Some(window)));
        after_action(&mut c, window, Outcome::Refused, 1100);
        assert_eq!(c.heating, None);
        for now in [1101, 1160, 1100 + RETRY_SECS * 10] {
            assert_eq!(decide(&Inputs { now, ..ended }, &c), (State::OutsideWindow, None));
        }
        // A refused cap stop still cools down.
        let mut c = heating(Method::Manual, 1000, 1000);
        let capped = Action::Stop { method: Method::Manual, why: StopWhy::Cap };
        after_action(&mut c, capped, Outcome::Refused, 1000 + MAX_HEAT_SECS);
        assert_eq!((c.heating, c.cooldown_until), (None, Some(1000 + MAX_HEAT_SECS + COOLDOWN_SECS)));
    }

    #[test]
    fn a_refused_start_is_not_resent_soon() {
        let start = Action::Start(Method::Manual);
        let cold = |now| Inputs { method: Method::Manual, min_c: Some(0.0), ..inputs(now) };
        let mut c = Control::default();
        assert_eq!(decide(&cold(1000), &c), (State::Heating, Some(start)));
        after_action(&mut c, start, Outcome::Refused, 1000);
        assert_eq!(c.heating, None);
        for now in [1000 + RETRY_SECS, 1000 + REFUSED_RETRY_SECS - 1] {
            assert_eq!(decide(&cold(now), &c).1, None);
        }
        assert_eq!(decide(&cold(1000 + REFUSED_RETRY_SECS), &c).1, Some(start));
        // Switching to another method may start at once.
        let climate = Inputs { method: Method::Climate, ..cold(1100) };
        assert_eq!(decide(&climate, &c).1, START);
        // A refused resend while heating: stops still go out.
        let mut h = heating(Method::Manual, 1000, 1000);
        after_action(&mut h, start, Outcome::Refused, 1000 + RESEND_SECS);
        assert!(h.heating.is_some());
        assert_eq!(decide(&cold(1000 + RESEND_SECS + 60), &h).1, None);
        let warm = Inputs { min_c: Some(30.0), ..cold(1000 + RESEND_SECS + 60) };
        assert_eq!(decide(&warm, &h).1, stop(Method::Manual, StopWhy::Target));
    }

    #[test]
    fn test_body_parses() {
        assert_eq!(parse_test(&json!({"action": "start"})), Ok((true, None)));
        assert_eq!(parse_test(&json!({"action": "stop", "method": "climate"})), Ok((false, Some(Method::Climate))));
        assert_eq!(parse_test(&json!({"action": "start", "method": null})), Ok((true, None)));
        assert!(parse_test(&json!({"action": "go"})).is_err());
        assert!(parse_test(&json!({})).is_err());
        assert!(parse_test(&json!({"action": "start", "method": "fan"})).is_err());
    }

    // ---- defaults, mode and target

    #[test]
    fn the_default_prefix_is_sentrymate_and_saved_prefixes_are_kept() {
        assert_eq!(Settings::default().mqtt_prefix, "sentrymate");
        assert!(!Settings::default().body().to_string().contains("screenmate"));
        // A config saved with another prefix keeps it.
        let s = Settings::from_config(&conf(&[(K_PREFIX, "screenmate")]));
        assert_eq!(s.mqtt_prefix, "screenmate");
        let s = Settings::from_config(&conf(&[(K_PREFIX, "sentrymate/bingbong")]));
        assert_eq!(s.mqtt_prefix, "sentrymate/bingbong");
        // An empty one falls back to the default.
        assert_eq!(Settings::from_config(&conf(&[(K_PREFIX, " ")])).mqtt_prefix, "sentrymate");
    }

    #[test]
    fn a_broker_on_a_custom_port_is_kept_and_used() {
        let s = update(json!({"mqttUrl": "mqtts://192.168.1.3:10101", "mqttPrefix": "sentrymate/bingbong"})).unwrap();
        let mut c = conf(&[]);
        s.write_to(&mut c);
        assert_eq!(c[K_URL], "mqtts://192.168.1.3:10101");
        let back = Settings::from_config(&c);
        let broker = back.mqtt_config().unwrap().broker;
        assert_eq!((broker.tls, broker.host.as_str(), broker.port), (true, "192.168.1.3", 10101));
        assert_eq!(back.mqtt_config().unwrap().topics[0], "sentrymate/bingbong/json/BMSminPackTemperature");
        assert!(update(json!({"mqttUrl": "mqtt://192.168.1.3:10101", "mqttAllowPlain": true})).is_ok());
    }

    #[test]
    fn mode_and_target_are_settings_and_validated() {
        let s = update(json!({"mode": "once", "targetF": 65})).unwrap();
        assert_eq!((s.mode, s.target_f), (Mode::Once, 65.0));
        let mut c = conf(&[]);
        s.write_to(&mut c);
        assert_eq!((c[K_MODE].as_str(), c[K_TARGET].as_str()), ("once", "65"));
        assert_eq!(Settings::from_config(&c), s);
        assert_eq!(s.body()["mode"], "once");
        assert_eq!(s.body()["targetF"], 65.0);
        let ok = |v: serde_json::Value| update(v).is_ok();
        assert!(ok(json!({"targetF": 32})) && ok(json!({"targetF": 100})) && ok(json!({"targetF": 59.5})));
        assert!(!ok(json!({"targetF": 31.9})) && !ok(json!({"targetF": 100.1})) && !ok(json!({"targetF": "warm"})));
        assert!(ok(json!({"mode": "range"})) && ok(json!({"mode": "once"})));
        assert!(!ok(json!({"mode": "twice"})) && !ok(json!({"mode": 1})));
        // Hand-edited nonsense falls back, or turns the feature off.
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_MODE, "x"), (K_TARGET, "hot")]));
        assert!(s.enabled);
        assert_eq!((s.mode, s.target_f), (Mode::Range, 60.0));
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_TARGET, "120")]));
        assert!(!s.enabled);
    }

    #[test]
    fn window_occurrences_are_named_by_the_day_they_start() {
        let t = |day, weekday, minute| LocalTime { day, weekday, minute };
        assert_eq!(window_occurrence(300, 480, EVERY_DAY, t(10, 1, 360)), Some(10));
        assert_eq!(window_occurrence(300, 480, EVERY_DAY, t(10, 1, 480)), None);
        // Past midnight: the same occurrence on both sides.
        assert_eq!(window_occurrence(1320, 360, EVERY_DAY, t(10, 1, 1380)), Some(10));
        assert_eq!(window_occurrence(1320, 360, EVERY_DAY, t(11, 2, 60)), Some(10));
        assert_eq!(window_occurrence(1320, 360, 0b10, t(11, 2, 60)), Some(10));
        assert_eq!(window_occurrence(1320, 360, 0b100, t(11, 2, 60)), None);
    }

    // ---- Sentry Mate's plug and gear

    fn sm(r: &mut Readings, signal: &str, payload: serde_json::Value, now: u64) -> bool {
        r.on_message(P, &format!("sentrymate/json/{signal}"), payload.to_string().as_bytes(), now)
    }

    fn live_readings() -> Readings {
        let mut r = Readings::default();
        status(&mut r, 100, 1000);
        status(&mut r, 200, 1010);
        assert!(r.can_live(1010));
        r
    }

    #[test]
    fn sentry_mate_cable_and_gear_values_and_labels() {
        assert_eq!(parse_cable_present(Some(0), None), Some(false));
        assert_eq!(parse_cable_present(Some(1), Some("whatever")), Some(true));
        assert_eq!(parse_cable_present(Some(5), None), None);
        assert_eq!(parse_cable_present(None, Some("CABLE_PRESENT")), Some(true));
        assert_eq!(parse_cable_present(None, Some("CABLE_NOT_PRESENT")), Some(false));
        assert_eq!(parse_cable_state(Some(2), None), Some(true));
        assert_eq!(parse_cable_state(Some(1), None), Some(false));
        assert_eq!(parse_cable_state(Some(0), None), None);
        assert_eq!(parse_cable_state(None, Some("CHARGE_CABLE_CONNECTED")), Some(true));
        assert_eq!(parse_cable_state(None, Some("CHARGE_CABLE_NOT_CONNECTED")), Some(false));
        assert_eq!(parse_cable_state(None, Some("CHARGE_CABLE_UNKNOWN_SNA")), None);
        for (n, g) in [(1, Gear::Park), (2, Gear::Reverse), (3, Gear::Neutral), (4, Gear::Drive)] {
            assert_eq!(parse_gear(Some(n), None), Some(g));
        }
        assert_eq!(parse_gear(Some(0), None), None);
        assert_eq!(parse_gear(Some(7), None), None);
        assert_eq!(parse_gear(None, Some("DI_GEAR_P")), Some(Gear::Park));
        assert_eq!(parse_gear(None, Some("DI_GEAR_D")), Some(Gear::Drive));
        assert_eq!(parse_gear(None, Some("DI_GEAR_SNA")), None);
        assert_eq!(parse_gear(None, Some("DI_GEAR_INVALID")), None);

        // Through MQTT: numbers, labels (in "label" or as the value), and
        // case doesn't matter in labels.
        let mut r = Readings::default();
        assert!(sm(&mut r, "CP_chargeCablePresent", json!({"value": 1, "label": "CABLE_PRESENT", "ts": 1}), 5));
        assert_eq!(r.cable_present, Some(true));
        assert!(sm(&mut r, "CP_chargeCablePresent", json!({"value": "cable_not_present"}), 5));
        assert_eq!(r.cable_present, Some(false));
        assert!(sm(&mut r, "CP_chargeCableState", json!({"value": null, "label": "CHARGE_CABLE_CONNECTED"}), 5));
        assert_eq!(r.cable_connected, None);
        assert!(sm(&mut r, "CP_chargeCableState", json!({"label": "CHARGE_CABLE_CONNECTED", "value": 2.0}), 5));
        assert_eq!(r.cable_connected, Some(true));
        assert!(sm(&mut r, "DI_gear", json!({"value": 4, "label": "DI_GEAR_D"}), 5));
        assert_eq!(r.gear, Some(Gear::Drive));
        // Ignore values are no reading (the gate file decides then).
        assert!(sm(&mut r, "DI_gear", json!({"value": 7, "label": "DI_GEAR_SNA"}), 5));
        assert_eq!(r.gear, None);
        assert!(sm(&mut r, "CP_chargeCableState", json!({"value": 0}), 5));
        assert_eq!(r.cable_connected, None);
        // Junk is ignored and keeps what was known.
        assert!(sm(&mut r, "DI_gear", json!({"value": 1}), 5));
        assert!(!r.on_message(P, "sentrymate/json/DI_gear", b"nope", 6));
        assert!(!sm(&mut r, "DI_gear", json!({"ts": 1}), 6));
        assert!(!sm(&mut r, "DI_gear", json!({"value": true}), 6));
        assert_eq!(r.gear, Some(Gear::Park));
        // A gap in the connection forgets them, like the temperatures.
        r.connection_lost();
        assert_eq!((r.cable_present, r.cable_connected, r.gear), (None, None, None));
    }

    const GATE_PLUGGED: &str = "charging_state=Charging\ncharging_state_age_s=10\nshift_state=P\nupdated=1000\n";

    #[test]
    fn sentry_mate_unplugged_or_out_of_park_wins_over_the_gate_file() {
        let mut r = live_readings();
        // The gate file still says plugged in and Park (it lags).
        assert_eq!(car_state(&r, true, Some(GATE_PLUGGED), 1010).plug, Plug::Yes);
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 0, "label": "CABLE_NOT_PRESENT"}), 1011);
        let car = car_state(&r, true, Some(GATE_PLUGGED), 1011);
        assert_eq!((car.plug, car.plug_source), (Plug::Unplugged, Some(Source::SentryMate)));
        // The cable state saying not connected is enough.
        let mut r = live_readings();
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 1}), 1011);
        sm(&mut r, "CP_chargeCableState", json!({"value": 1}), 1011);
        assert_eq!(car_state(&r, true, Some(GATE_PLUGGED), 1011).plug, Plug::Unplugged);
        // A Model Y can report CABLE_NOT_PRESENT while the cable state says
        // connected and it charges: the cable state wins.
        let mut r = live_readings();
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 0, "label": "CABLE_NOT_PRESENT"}), 1011);
        sm(&mut r, "CP_chargeCableState", json!({"value": 2, "label": "CHARGE_CABLE_CONNECTED"}), 1011);
        let car = car_state(&r, true, None, 1011);
        assert_eq!((car.plug, car.plug_source), (Plug::Yes, Some(Source::SentryMate)));
        // With the cable state unknown (SNA), the cable-present signal is the fallback.
        sm(&mut r, "CP_chargeCableState", json!({"value": 0, "label": "CHARGE_CABLE_UNKNOWN_SNA"}), 1012);
        assert_eq!(car_state(&r, true, Some(GATE_PLUGGED), 1012).plug, Plug::Unplugged);
        // Out of Park.
        let mut r = live_readings();
        sm(&mut r, "DI_gear", json!({"value": 2}), 1011);
        let car = car_state(&r, true, Some(GATE_PLUGGED), 1011);
        assert!(car.out_of_park());
        assert_eq!(car.gear, Some((Gear::Reverse, Source::SentryMate)));
        // And it stops our heating within the pass.
        let c = heating(Method::Manual, 900, 900);
        let i = Inputs { method: Method::Manual, plug: car.plug, out_of_park: car.out_of_park(), ..inputs(1011) };
        assert_eq!(decide(&i, &c), (State::NotInPark, stop(Method::Manual, StopWhy::NotInPark)));
        // Sentry Mate's Park also beats a lagging "D" in the gate file.
        let mut r = live_readings();
        sm(&mut r, "DI_gear", json!({"value": 1}), 1011);
        let gate_d = GATE_PLUGGED.replace("shift_state=P", "shift_state=D");
        let car = car_state(&r, true, Some(&gate_d), 1011);
        assert!(!car.out_of_park());
        assert_eq!(car.plug, Plug::Yes);
    }

    #[test]
    fn sentry_mate_plugged_in_is_enough_to_start_and_the_gate_is_the_fallback() {
        let mut r = live_readings();
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 1}), 1011);
        sm(&mut r, "CP_chargeCableState", json!({"value": 2}), 1011);
        // No gate file at all.
        let car = car_state(&r, true, None, 1011);
        assert_eq!((car.plug, car.plug_source, car.gear), (Plug::Yes, Some(Source::SentryMate), None));
        // No Sentry Mate cable reading: the gate file, as before.
        let r = live_readings();
        let car = car_state(&r, true, Some(GATE_PLUGGED), 1010);
        assert_eq!((car.plug, car.plug_source), (Plug::Yes, Some(Source::Bluetooth)));
        assert_eq!(car.gear, Some((Gear::Park, Source::Bluetooth)));
        let gate_d = GATE_PLUGGED.replace("shift_state=P", "shift_state=D");
        assert!(car_state(&r, true, Some(&gate_d), 1010).out_of_park());
        let stale_d = format!("{gate_d}shift_state_stale=true\n");
        assert!(!car_state(&r, true, Some(&stale_d), 1010).out_of_park());
        assert_eq!(car_state(&r, true, None, 1010), CarState { plug: Plug::Unknown, plug_source: None, gear: None });
    }

    #[test]
    fn sentry_mate_plug_and_gear_count_only_while_can_is_live() {
        let mut r = live_readings();
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 0}), 1011);
        sm(&mut r, "DI_gear", json!({"value": 4}), 1011);
        // Not live (e.g. the frames stopped): the gate file decides.
        let car = car_state(&r, false, Some(GATE_PLUGGED), 1011);
        assert_eq!((car.plug, car.plug_source), (Plug::Yes, Some(Source::Bluetooth)));
        assert_eq!(car.gear, Some((Gear::Park, Source::Bluetooth)));
        // Nor does a "plugged in" from Sentry Mate start anything then.
        let mut r = live_readings();
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 1}), 1011);
        let car = car_state(&r, false, None, 1011);
        assert_eq!(car.plug, Plug::Unknown);
        // The rules see the liveness through `car_state`; the gate saying
        // unplugged with Sentry Mate silent is an unplug too.
        let gate_off = GATE_PLUGGED.replace("Charging", "Disconnected");
        let car = car_state(&Readings::default(), true, Some(&gate_off), 1011);
        assert_eq!((car.plug, car.plug_source), (Plug::Unplugged, Some(Source::Bluetooth)));
    }

    #[test]
    fn status_shows_mode_plug_source_gear_and_done() {
        let settings = Settings { enabled: true, mqtt_url: "mqtts://b".into(), mode: Mode::Once, ..Settings::default() };
        let mut rt = Runtime {
            state: Some(State::Done),
            plugged_in: Some(true),
            plugged_in_source: Some(Source::SentryMate),
            gear: Some((Gear::Park, Source::Bluetooth)),
            ..Runtime::default()
        };
        rt.control.once_done = Some(OCC + 1);
        let morning = at(1, 6, 0); // day OCC + 1
        let body = status_body(&settings, &rt, 100, morning);
        assert_eq!(body["mode"], "once");
        assert_eq!(body["doneForToday"], true);
        assert_eq!(body["state"], "done");
        assert_eq!(body["pluggedInSource"], "sentry-mate");
        assert_eq!(body["gear"], "P");
        assert_eq!(body["gearSource"], "bluetooth");
        // The next day is a new occurrence.
        let body = status_body(&settings, &rt, 100, at(2, 6, 0));
        assert_eq!(body["doneForToday"], false);
        assert_eq!(body["state"], "no-data");
        let range = Settings { mode: Mode::Range, ..settings };
        assert_eq!(status_body(&range, &rt, 100, morning)["doneForToday"], false);
        let body = status_body(&range, &Runtime::default(), 100, morning);
        assert_eq!((body["pluggedInSource"].is_null(), body["gear"].is_null()), (true, true));
    }

    // ---- warm once

    const C60F: f64 = 15.555_555_555_555_557; // 60 °F

    fn once(now: u64, min_c: f64) -> Inputs {
        Inputs { mode: Mode::Once, method: Method::Manual, min_c: Some(min_c), ..inputs(now) }
    }

    #[test]
    fn warm_once_heats_from_the_window_start_until_the_target() {
        let start = Action::Start(Method::Manual);
        let mut c = Control::default();
        // Below the target (well above the range mode's low mark): start.
        assert_eq!(decide(&once(1000, 10.0), &c), (State::Heating, Some(start)));
        record(&mut c, start, Outcome::Ok, 1000, Some(OCC));
        assert_eq!(decide(&once(1100, 12.0), &c), (State::Heating, None));
        // At the target: stop, and the occurrence is done.
        let target = stop(Method::Manual, StopWhy::Target);
        assert_eq!(decide(&once(1200, C60F), &c), (State::Done, target));
        record(&mut c, target.unwrap(), Outcome::Ok, 1200, Some(OCC));
        assert_eq!((c.heating, c.once_done), (None, Some(OCC)));
        // Cooling below the target again the same morning: no restart.
        for now in [1300, 1200 + COOLDOWN_SECS * 4] {
            assert_eq!(decide(&once(now, 0.0), &c), (State::Done, None));
        }
        // The next occurrence starts again.
        let tomorrow = Inputs { occurrence: Some(OCC + 1), ..once(90_000, 0.0) };
        assert_eq!(decide(&tomorrow, &c), (State::Heating, Some(start)));
    }

    #[test]
    fn warm_once_needs_a_live_reading_plug_and_park() {
        let c = Control::default();
        // Stale data neither starts nor marks done.
        assert_eq!(decide(&Inputs { can_live: false, ..once(1000, 0.0) }, &c), (State::NoData, None));
        assert_eq!(decide(&Inputs { can_live: false, ..once(1000, 30.0) }, &c), (State::NoData, None));
        assert_eq!(decide(&Inputs { min_c: None, ..once(1000, 0.0) }, &c), (State::NoData, None));
        assert_eq!(decide(&Inputs { plug: Plug::Unplugged, ..once(1000, 0.0) }, &c), (State::Unplugged, None));
        assert_eq!(decide(&Inputs { out_of_park: true, ..once(1000, 0.0) }, &c), (State::NotInPark, None));
        assert_eq!(decide(&Inputs { plug: Plug::LastKnown, ..once(1000, 0.0) }, &c), (State::NoData, None));
        assert_eq!(decide(&Inputs { in_window: false, occurrence: None, ..once(1000, 0.0) }, &c), (State::OutsideWindow, None));
    }

    #[test]
    fn warm_once_already_warm_is_done_without_heating() {
        let mut c = Control::default();
        let (state, action) = decide(&once(1000, C60F), &c);
        assert_eq!((state, action), (State::Done, Some(Action::MarkDone(OCC))));
        after_action(&mut c, action.unwrap(), Outcome::Ok, 1000);
        assert_eq!((c.heating, c.once_done), (None, Some(OCC)));
        assert_eq!(decide(&once(1100, 0.0), &c), (State::Done, None));
        // A failed command's hold doesn't keep it from being recorded.
        let held = Control { hold_until: Some(5000), ..Control::default() };
        assert_eq!(decide(&once(1000, 20.0), &held).1, Some(Action::MarkDone(OCC)));
    }

    #[test]
    fn warm_once_ends_for_the_morning_on_unplug_gear_or_cap() {
        for (inputs, why) in [
            (Inputs { plug: Plug::Unplugged, ..once(1100, 0.0) }, StopWhy::Unplugged),
            (Inputs { out_of_park: true, ..once(1100, 0.0) }, StopWhy::NotInPark),
            (once(1000 + MAX_HEAT_SECS, 0.0), StopWhy::Cap),
        ] {
            let mut c = heating(Method::Manual, 1000, 1000);
            let a = stop(Method::Manual, why);
            assert_eq!(decide(&inputs, &c).1, a, "{why:?}");
            // A failed stop doesn't end the morning: it is retried.
            record(&mut c, a.unwrap(), Outcome::Failed, 1100, Some(OCC));
            assert_eq!(c.once_done, None);
            record(&mut c, a.unwrap(), Outcome::Ok, 1200, Some(OCC));
            assert_eq!(c.once_done, Some(OCC), "{why:?}");
            // Plugged in and in Park again, still cold: no restart.
            assert_eq!(decide(&once(1000 + MAX_HEAT_SECS + COOLDOWN_SECS, 0.0), &c), (State::Done, None));
        }
        // A refused stop counts too.
        let mut c = heating(Method::Manual, 1000, 1000);
        record(&mut c, stop(Method::Manual, StopWhy::Unplugged).unwrap(), Outcome::Refused, 1100, Some(OCC));
        assert_eq!(c.once_done, Some(OCC));
        // A method change does not end it: the new method starts next.
        let mut c = heating(Method::Climate, 1000, 1000);
        let change = stop(Method::Climate, StopWhy::MethodChange);
        assert_eq!(decide(&once(1100, 0.0), &c).1, change);
        record(&mut c, change.unwrap(), Outcome::Ok, 1100, Some(OCC));
        assert_eq!(c.once_done, None);
        assert_eq!(decide(&once(1101, 0.0), &c).1, Some(Action::Start(Method::Manual)));
        // In range mode nothing is marked.
        let mut c = heating(Method::Manual, 1000, 1000);
        record(&mut c, stop(Method::Manual, StopWhy::Target).unwrap(), Outcome::Ok, 1100, None);
        assert_eq!(c.once_done, None);
    }

    #[test]
    fn warm_once_done_survives_a_restart() {
        let mut c = Control::default();
        after_action(&mut c, Action::MarkDone(OCC), Outcome::Ok, 1000);
        let text = serde_json::to_string(&save_control(&c, 1000, 1_700_000_000)).unwrap();
        assert!(text.contains(&format!(r#""onceDone":{OCC}"#)), "{text}");
        let restored = restore_control(&serde_json::from_str(&text).unwrap(), 50, 1_700_000_900);
        assert_eq!(restored.once_done, Some(OCC));
        assert_eq!(decide(&once(50, 0.0), &restored), (State::Done, None));
        // An older state file without it is fine.
        let old: SavedControl = serde_json::from_str(r#"{"heatingMethod":null}"#).unwrap();
        assert_eq!(restore_control(&old, 50, 1_700_000_900).once_done, None);
    }

    #[test]
    fn only_manual_commands_fall_under_the_sharing_rule_with_battery_heat() {
        use crate::battery_heat::ManualCommand;
        assert_eq!(manual_command(Action::Start(Method::Manual)), Some(ManualCommand::Start));
        assert_eq!(manual_command(Action::Start(Method::Climate)), None);
        assert_eq!(manual_command(Action::Start(Method::Max)), None);
        assert_eq!(manual_command(Action::Stop { method: Method::Manual, why: StopWhy::Target }), Some(ManualCommand::Stop { safety: false }));
        assert_eq!(manual_command(Action::Stop { method: Method::Manual, why: StopWhy::Window }), Some(ManualCommand::Stop { safety: false }));
        assert_eq!(manual_command(Action::Stop { method: Method::Manual, why: StopWhy::Unplugged }), Some(ManualCommand::Stop { safety: true }));
        assert_eq!(manual_command(Action::Stop { method: Method::Manual, why: StopWhy::NotInPark }), Some(ManualCommand::Stop { safety: true }));
        assert_eq!(manual_command(Action::Stop { method: Method::Climate, why: StopWhy::Target }), None);
        assert_eq!(manual_command(Action::MarkDone(OCC)), None);
        // With a battery heat run heating, Winter's start and ordinary stop
        // aren't sent; its safety stop is.
        let needed = |a| crate::battery_heat::manual_command_needed(manual_command(a).unwrap(), true);
        assert!(!needed(Action::Start(Method::Manual)));
        assert!(!needed(Action::Stop { method: Method::Manual, why: StopWhy::Target }));
        assert!(needed(Action::Stop { method: Method::Manual, why: StopWhy::Unplugged }));
        // A skipped start still records Winter as heating (shared), so its
        // own target stop comes later; a skipped stop ends its heating.
        let mut c = Control::default();
        record(&mut c, Action::Start(Method::Manual), Outcome::Ok, 100, None);
        assert!(c.heating.is_some_and(|h| h.method == Method::Manual));
        record(&mut c, Action::Stop { method: Method::Manual, why: StopWhy::Target }, Outcome::Ok, 200, None);
        assert!(c.heating.is_none());
    }

    #[test]
    fn range_mode_ignores_the_target_and_done() {
        let c = Control { once_done: Some(OCC), ..Control::default() };
        // 50 °F: between the marks, and below the (unused) target.
        let i = Inputs { min_c: Some(10.0), ..inputs(1000) };
        assert_eq!(decide(&i, &c), (State::Waiting, None));
        assert_eq!(decide(&Inputs { min_c: Some(0.0), ..i }, &c), (State::Heating, START));
    }
}
