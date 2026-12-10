//! Winter precondition: keep a plugged-in car's battery warm.
//!
//! When the coldest battery cell drops to the low mark, the Pi starts
//! Tesla's manual battery preconditioning (or cabin climate, or Max
//! preconditioning) over BLE and stops it again at the high mark, so the car
//! is ready when the owner gets in. It only ever acts while the car is
//! plugged in, and only starts heating inside the owner's time window.
//!
//! The battery temperature comes from Sentry Mate, the CAN bridge app on the
//! car's Screenmate One, through the owner's MQTT broker
//! (`sentry_mate_mqtt`). Sentry Mate publishes a signal only when it
//! changes, so a reading is trusted while its status messages show CAN
//! frames still arriving ("CAN live"), however old the reading is, as long
//! as it came over the current broker connection: a gap in the connection
//! may have hidden changes, so it drops what was known. The Screenmate's
//! clock is never used: every time here is the Pi's own.
//!
//! The Pi never wakes the car to read the temperature. With no current
//! reading it waits for Sentry Mate, and an old reading never starts
//! heating. Only the heating commands themselves wake a sleeping car, so a
//! start or stop always reaches it.
//!
//! It never switches climate off because the car was unplugged or put in
//! gear: the owner is about to drive, and the climate is theirs from then.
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Settings {
    enabled: bool,
    low_f: f64,
    high_f: f64,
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
            low_f: 40.0,
            high_f: 70.0,
            method: Method::Manual,
            window_start: 5 * 60,
            window_end: 8 * 60,
            window_days: EVERY_DAY,
            mqtt_url: String::new(),
            mqtt_user: String::new(),
            mqtt_pass: String::new(),
            mqtt_prefix: "screenmate".into(),
            mqtt_pin: String::new(),
            mqtt_allow_plain: false,
        }
    }
}

const K_ENABLED: &str = "WINTER_PRECONDITION_ENABLED";
const K_LOW: &str = "WINTER_PRECONDITION_LOW_F";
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
            low_f: number(K_LOW, d.low_f),
            high_f: number(K_HIGH, d.high_f),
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
        put(K_LOW, format_number(self.low_f));
        put(K_HIGH, format_number(self.high_f));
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
            topics: vec![
                format!("{}/json/{SIGNAL_MIN}", self.mqtt_prefix),
                format!("{}/json/{SIGNAL_MAX}", self.mqtt_prefix),
                format!("{}/status", self.mqtt_prefix),
            ],
        })
    }

    fn in_window(&self, t: LocalTime) -> bool {
        in_window(self.window_start, self.window_end, self.window_days, t)
    }

    fn configured(&self) -> bool {
        self.mqtt_config().is_some()
    }

    /// The API view. The password itself never leaves the Pi.
    fn body(&self) -> serde_json::Value {
        json!({
            "enabled": self.enabled,
            "lowF": self.low_f,
            "highF": self.high_f,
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

/// The Pi's local time: day of the week (Sunday = 0) and minutes after
/// midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalTime {
    weekday: u8,
    minute: u16,
}

fn local_now() -> LocalTime {
    use chrono::{Datelike, Timelike};
    let now = chrono::Local::now();
    LocalTime { weekday: now.weekday().num_days_from_sunday() as u8, minute: (now.hour() * 60 + now.minute()) as u16 }
}

/// Whether `t` is inside the window from `start` (included) to `end` (not
/// included). A window whose start is after its end runs past midnight into
/// the next day, and `days` names the day it starts on: a Monday-only
/// 22:00–06:00 window covers Monday night and early Tuesday.
pub(crate) fn in_window(start: u16, end: u16, days: u8, t: LocalTime) -> bool {
    let day_on = |d: u8| days & (1 << (d % 7)) != 0;
    if start < end {
        day_on(t.weekday) && (start..end).contains(&t.minute)
    } else {
        (t.minute >= start && day_on(t.weekday)) || (t.minute < end && day_on((t.weekday + 6) % 7))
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
    low_f: Option<f64>,
    high_f: Option<f64>,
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

fn load_settings() -> Settings {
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
        self.forget_temps();
    }

    fn forget_temps(&mut self) {
        self.min_c = None;
        self.max_c = None;
        self.temp_at = None;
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
                                self.forget_temps();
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
            _ => false,
        }
    }
}

fn c_to_f(c: f64) -> f64 {
    c * 9.0 / 5.0 + 32.0
}

// ---- Decisions -------------------------------------------------------------

/// What the telemetry daemon's gate file says about the charge cable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plug {
    /// A recent reading says plugged in.
    Yes,
    /// The newest reading is older than allowed, but it said plugged in.
    /// The daemon stops reading while the car sleeps, and unplugging wakes
    /// the car, so heating already running is held as it is. Never enough
    /// to start heating.
    LastKnown,
    /// Unplugged, driving, or no reading.
    No,
}

/// The last charging reading in the gate file said connected (any age) and
/// no current driving gear is reported.
fn gate_last_said_plugged_in(gate: &str, now: i64) -> bool {
    // Reuse the update gate's parser with no age limit; it still refuses a
    // driving gear and a reading the daemon itself marked as unread.
    let without_stale: String = gate.lines().filter(|l| l.trim() != "charging_state_stale=true").map(|l| format!("{l}\n")).collect();
    crate::auto_update::gate_says_plugged_in_within(&without_stale, now, i64::MAX)
}

fn plug_from_gate(gate: Option<&str>, now_unix: i64) -> Plug {
    match gate {
        Some(g) if crate::auto_update::gate_says_plugged_in_within(g, now_unix, PLUGGED_IN_MAX_AGE_SECS) => Plug::Yes,
        Some(g) if gate_last_said_plugged_in(g, now_unix) => Plug::LastKnown,
        _ => Plug::No,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Off,
    NotConfigured,
    NoData,
    Unplugged,
    OutsideWindow,
    Waiting,
    Heating,
    Cooldown,
    Error,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Off => "off",
            State::NotConfigured => "not-configured",
            State::NoData => "no-data",
            State::Unplugged => "unplugged",
            State::OutsideWindow => "outside-window",
            State::Waiting => "waiting",
            State::Heating => "heating",
            State::Cooldown => "cooldown",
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
    /// The car refused a start with this method: no start with it before
    /// this time. Stops still go out, and another method may start.
    start_refused: Option<(Method, u64)>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Start, or repeat the start of, heating.
    Start(Method),
    /// Stop heating with the method that started it.
    Stop { method: Method, cooldown: bool },
    /// Stop treating the climate as ours, without sending anything. Used
    /// when the car is unplugged or in gear: the owner is about to drive.
    Release,
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Action::Start(m) => m.start_verb(),
            Action::Stop { method, .. } => method.stop_verb(),
            // Never sent; tick() handles it without a command.
            Action::Release => "release",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Inputs {
    enabled: bool,
    configured: bool,
    method: Method,
    low_f: f64,
    high_f: f64,
    /// Inside the owner's time window.
    in_window: bool,
    /// Coldest cell, °C.
    min_c: Option<f64>,
    can_live: bool,
    plug: Plug,
    now: u64,
}

/// One pass of the rules. Pure, so every rule is tested below.
pub(crate) fn decide(i: &Inputs, c: &Control) -> (State, Option<Action>) {
    let (state, action) = decide_unheld(i, c);
    // A release sends nothing, so a failed command doesn't delay it.
    let held = c.hold_until.is_some_and(|t| i.now < t) && action != Some(Action::Release);
    let refused = match (action, c.start_refused) {
        (Some(Action::Start(m)), Some((r, until))) => m == r && i.now < until,
        _ => false,
    };
    let held = held || refused;
    (state, if held { None } else { action })
}

fn decide_unheld(i: &Inputs, c: &Control) -> (State, Option<Action>) {
    // A reading only counts while CAN frames are still flowing.
    let temp_f = i.min_c.filter(|_| i.can_live).map(c_to_f);

    if let Some(h) = c.heating {
        if i.plug == Plug::No {
            // Unplugged or in gear: the owner is about to drive or driving.
            // Switching climate off now could fog the windshield, so leave
            // it to the car and the owner.
            return (State::Unplugged, Some(Action::Release));
        }
        let stop = |cooldown| Some(Action::Stop { method: h.method, cooldown });
        if !i.in_window {
            // The window is over: heating that is ours ends with it, with
            // the method that started it. Even on an old plug reading,
            // since unplugging or driving would have given a new one.
            return (State::OutsideWindow, stop(false));
        }
        if i.plug == Plug::LastKnown {
            // The plug reading is only old (the daemon reads it less often
            // at times). Hold: no stop and no resend until a fresh reading
            // says which, so heating doesn't flap with the reading's age.
            let state = if !i.enabled {
                State::Off
            } else if !i.configured {
                State::NotConfigured
            } else {
                State::Heating
            };
            return (state, None);
        }
        if !i.enabled {
            return (State::Off, stop(false));
        }
        if !i.configured {
            return (State::NotConfigured, stop(false));
        }
        if h.method != i.method {
            // Stop the old method first; the next pass may start the new one.
            return (State::Heating, stop(false));
        }
        if i.now.saturating_sub(h.since) >= MAX_HEAT_SECS {
            return (State::Cooldown, stop(true));
        }
        if temp_f.is_some_and(|f| f >= i.high_f - AT_MARK_F) {
            return (State::Waiting, stop(false));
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
    if !i.in_window {
        return (State::OutsideWindow, None);
    }
    if i.plug == Plug::No {
        return (State::Unplugged, None);
    }
    if c.cooldown_until.is_some_and(|t| i.now < t) {
        return (State::Cooldown, None);
    }
    let Some(temp_f) = temp_f else {
        // No current reading: wait for Sentry Mate. The car is never woken
        // just to read it, and an old reading never starts heating.
        return (State::NoData, None);
    };
    if i.plug != Plug::Yes {
        // The car is awake but its plug reading is old: wait for a new one.
        return (State::NoData, None);
    }
    if temp_f <= i.low_f + AT_MARK_F {
        return (State::Heating, Some(Action::Start(i.method)));
    }
    (State::Waiting, None)
}

/// Record what happened to a command. A failure holds further commands for
/// RETRY_SECS, so nothing is retried in a tight loop. A start the car
/// refused isn't sent again with that method for REFUSED_RETRY_SECS. A stop
/// the car refused (it already ended heating, or can't) counts as done: the
/// heating is no longer ours, and asking again would only wake the car.
pub(crate) fn after_action(c: &mut Control, action: Action, outcome: Outcome, now: u64) {
    match (outcome, action) {
        (Outcome::Ok, _) | (Outcome::Refused, Action::Stop { .. } | Action::Release) => {}
        (Outcome::Failed, _) => {
            c.hold_until = Some(now + RETRY_SECS);
            return;
        }
        (Outcome::Refused, Action::Start(method)) => {
            c.hold_until = None;
            c.start_refused = Some((method, now + REFUSED_RETRY_SECS));
            return;
        }
    }
    c.hold_until = None;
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
        Action::Stop { cooldown, .. } => {
            if cooldown {
                c.cooldown_until = Some(now + COOLDOWN_SECS);
                c.last_run = None;
            } else {
                c.last_run = c.heating.map(|h| (h.since, now));
            }
            c.heating = None;
        }
        Action::Release => {
            c.last_run = c.heating.map(|h| (h.since, now)).or(c.last_run);
            c.heating = None;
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
fn mono_now() -> u64 {
    const BASE: u64 = 10 * 365 * 24 * 3600;
    static START: OnceLock<Instant> = OnceLock::new();
    BASE + START.get_or_init(Instant::now).elapsed().as_secs()
}

fn unix_now() -> i64 {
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
    Control { heating, cooldown_until, last_run, ..Control::default() }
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
async fn run_command(verb: &str) -> Result<String, (Outcome, String)> {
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
    let plug = plug_from_gate(gate.as_deref(), now_unix);
    let now = mono_now();
    let (state, action) = {
        let mut rt = lock(runtime());
        let inputs = Inputs {
            enabled: settings.enabled,
            configured: settings.configured(),
            method: settings.method,
            low_f: settings.low_f,
            high_f: settings.high_f,
            in_window: settings.in_window(local_now()),
            min_c: rt.readings.min_c,
            can_live: rt.readings.can_live(now),
            plug,
            now,
        };
        let (state, action) = decide(&inputs, &rt.control);
        rt.plugged_in = match plug {
            Plug::Yes => Some(true),
            Plug::LastKnown => None,
            Plug::No if gate.is_some() => Some(false),
            Plug::No => None,
        };
        rt.state = Some(state);
        (state, action)
    };
    let Some(action) = action else { return };

    if action == Action::Release {
        tracing::info!("[winter-precondition] unplugged or in gear; leaving climate to the car");
        let saved = {
            let mut rt = lock(runtime());
            after_action(&mut rt.control, action, Outcome::Ok, now);
            rt.heating_since_unix = None;
            save_control(&rt.control, now, unix_now())
        };
        write_saved(&saved);
        return;
    }

    tracing::info!("[winter-precondition] {} ({})", action.verb(), state.as_str());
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
    after_action(&mut rt.control, action, outcome, now);
    rt.last_action = Some(action.verb().to_string());
    rt.last_action_at = Some(unix_now());
    match &rt.control.heating {
        Some(_) if !was_heating => rt.heating_since_unix = Some(unix_now()),
        None => rt.heating_since_unix = None,
        _ => {}
    }
    let saved = save_control(&rt.control, now, unix_now());
    match result {
        Ok(_) => {
            rt.failed_at = None;
            rt.state = Some(match action {
                Action::Start(_) => State::Heating,
                Action::Stop { cooldown: true, .. } => State::Cooldown,
                _ => state,
            });
            drop(rt);
            if matches!(action, Action::Start(_) | Action::Stop { .. }) {
                write_saved(&saved);
            }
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
                rt.state = Some(if matches!(action, Action::Stop { cooldown: true, .. }) { State::Cooldown } else { state });
                drop(rt);
                write_saved(&saved);
                shared.wake.notify_one();
            }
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
    let in_window = settings.in_window(local);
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
        "pluggedIn": rt.plugged_in,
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
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true, "verb": verb, "message": format!("{verb} sent; the car accepted it") }))),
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
            "enabled": false, "lowF": 40.0, "highF": 70.0, "method": "manual",
            "windowStart": 300, "windowEnd": 480, "windowDays": 127,
            "mqttUrl": "", "mqttUser": "", "mqttPassSet": false, "mqttPrefix": "screenmate",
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
        assert_eq!(topics, vec!["car/sm/json/BMSminPackTemperature", "car/sm/json/BMSmaxPackTemperature", "car/sm/status"]);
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
        assert!(ok(json!({"mqttPrefix": "my-car/screen_mate"})));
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

    const P: &str = "screenmate";

    fn status(r: &mut Readings, frames: u64, now: u64) -> bool {
        r.on_message(P, "screenmate/status", json!({"source": "mcu", "totalFrames": frames}).to_string().as_bytes(), now)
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
        r.on_message(P, "screenmate/status", b"offline", 1071);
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
        assert!(r.on_message(P, "screenmate/json/BMSminPackTemperature", msg(json!(3.5)).as_bytes(), 50));
        assert!(r.on_message(P, "screenmate/json/BMSmaxPackTemperature", msg(json!(6)).as_bytes(), 51));
        assert_eq!((r.min_c, r.max_c, r.temp_at), (Some(3.5), Some(6.0), Some(51)));
        // Other prefixes, topics, junk and impossible values are ignored.
        assert!(!r.on_message(P, "other/json/BMSminPackTemperature", msg(json!(1)).as_bytes(), 52));
        assert!(!r.on_message(P, "screenmate/json/VehicleSpeed", msg(json!(1)).as_bytes(), 52));
        assert!(!r.on_message(P, "screenmate/json/BMSminPackTemperature", b"not json", 52));
        assert!(!r.on_message(P, "screenmate/json/BMSminPackTemperature", msg(json!(400)).as_bytes(), 52));
        assert_eq!(r.min_c, Some(3.5));
        // null: the signal is gone.
        assert!(r.on_message(P, "screenmate/json/BMSminPackTemperature", msg(json!(null)).as_bytes(), 53));
        assert_eq!(r.min_c, None);
    }

    #[test]
    fn a_gap_in_the_connection_forgets_the_temperatures() {
        let temp = |r: &mut Readings, c: f64, now| {
            r.on_message(P, "screenmate/json/BMSminPackTemperature", json!({"value": c}).to_string().as_bytes(), now)
        };
        let mut r = Readings::default();
        temp(&mut r, 3.0, 10);
        r.connection_lost();
        assert_eq!((r.min_c, r.temp_at), (None, None));
        // Sentry Mate going offline, or back online after its own gap.
        for payload in [&b"offline"[..], br#"{"online":true}"#] {
            temp(&mut r, 3.0, 10);
            r.on_message(P, "screenmate/status", payload, 20);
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
        assert_eq!(plug_from_gate(Some(&gate("Disconnected", "")), 1010), Plug::No);
        assert_eq!(plug_from_gate(Some(&gate("Charging", "shift_state=D\n")), 1010), Plug::No);
        assert_eq!(plug_from_gate(Some("garbage"), 1010), Plug::No);
        assert_eq!(plug_from_gate(None, 1010), Plug::No);
    }

    // ---- decisions

    const C40F: f64 = 4.444_444_444_444_445; // 40 °F
    const C70F: f64 = 21.111_111_111_111_11; // 70 °F

    fn inputs(now: u64) -> Inputs {
        Inputs {
            enabled: true,
            configured: true,
            method: Method::Climate,
            low_f: 40.0,
            high_f: 70.0,
            in_window: true,
            min_c: Some(10.0),
            can_live: true,
            plug: Plug::Yes,
            now,
        }
    }

    fn heating(method: Method, since: u64, last_sent: u64) -> Control {
        Control { heating: Some(Heating { method, since, last_sent }), ..Control::default() }
    }

    const START: Option<Action> = Some(Action::Start(Method::Climate));
    const STOP: Option<Action> = Some(Action::Stop { method: Method::Climate, cooldown: false });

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
        assert_eq!(a, Some(Action::Stop { method: Method::Manual, cooldown: false }));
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
        let stop_manual = Some(Action::Stop { method: Method::Manual, cooldown: false });
        assert_eq!(decide(&now_climate, &restored).1, stop_manual);
        // Turned off, at the window's end, or at the high mark: the same.
        assert_eq!(decide(&Inputs { enabled: false, ..now_climate }, &restored).1, stop_manual);
        assert_eq!(decide(&Inputs { in_window: false, ..now_climate }, &restored).1, stop_manual);
        let warm = Inputs { method: Method::Manual, min_c: Some(30.0), ..inputs(5000) };
        assert_eq!(decide(&warm, &restored).1, stop_manual);
    }

    #[test]
    fn unplugged_never_starts_heating() {
        for plug in [Plug::No, Plug::LastKnown] {
            let i = Inputs { plug, min_c: Some(-10.0), ..inputs(1000) };
            let (state, action) = decide(&i, &Control::default());
            assert_eq!(action, None, "{plug:?}");
            assert!(matches!(state, State::Unplugged | State::NoData));
        }
        // Not even a wake when unplugged.
        let i = Inputs { plug: Plug::No, can_live: false, ..inputs(1000) };
        assert_eq!(decide(&i, &Control::default()), (State::Unplugged, None));
    }

    #[test]
    fn unplugging_or_driving_never_switches_climate_off() {
        let release = Some(Action::Release);
        let mut c = heating(Method::Climate, 900, 900);
        // Whatever else is true, a car off the plug or in gear is left alone.
        for i in [
            Inputs { plug: Plug::No, ..inputs(1000) },
            Inputs { plug: Plug::No, min_c: Some(30.0), ..inputs(1000) },
            Inputs { plug: Plug::No, enabled: false, ..inputs(1000) },
            Inputs { plug: Plug::No, ..inputs(900 + MAX_HEAT_SECS) },
        ] {
            assert_eq!(decide(&i, &c), (State::Unplugged, release));
        }
        // Not even held back by a failed command.
        c.hold_until = Some(2000);
        assert_eq!(decide(&Inputs { plug: Plug::No, ..inputs(1000) }, &c).1, release);
        after_action(&mut c, Action::Release, Outcome::Ok, 1000);
        assert_eq!(c.heating, None);
        assert_eq!(decide(&Inputs { plug: Plug::No, ..inputs(1001) }, &c), (State::Unplugged, None));
    }

    #[test]
    fn an_old_plug_reading_holds_heating_as_it_is() {
        let h = heating(Method::Climate, 1000, 1000);
        let old = |now, min_c| Inputs { plug: Plug::LastKnown, min_c: Some(min_c), ..inputs(now) };
        // No stop at the high mark or the cap, and no resend, until a fresh reading.
        assert_eq!(decide(&old(1100, 30.0), &h), (State::Heating, None));
        assert_eq!(decide(&old(1000 + MAX_HEAT_SECS, 0.0), &h), (State::Heating, None));
        assert_eq!(decide(&old(1000 + RESEND_SECS, 0.0), &h), (State::Heating, None));
        assert_eq!(decide(&Inputs { enabled: false, ..old(1100, 0.0) }, &h), (State::Off, None));
        // Fresh again: the cap counts from the original start.
        let capped = Some(Action::Stop { method: Method::Climate, cooldown: true });
        assert_eq!(decide(&Inputs { min_c: Some(0.0), ..inputs(1000 + MAX_HEAT_SECS) }, &h).1, capped);
    }

    #[test]
    fn an_interrupted_run_keeps_counting_toward_the_cap() {
        let cold = |now| Inputs { min_c: Some(0.0), ..inputs(now) };
        let mut c = heating(Method::Climate, 1000, 1000);
        // Unplugged briefly at 100 min, plugged in again 5 min later.
        after_action(&mut c, Action::Release, Outcome::Ok, 1000 + 100 * 60);
        let back = 1000 + 105 * 60;
        assert_eq!(decide(&cold(back), &c), (State::Heating, START));
        after_action(&mut c, Action::Start(Method::Climate), Outcome::Ok, back);
        assert_eq!(c.heating.unwrap().since, 1000);
        let capped = Action::Stop { method: Method::Climate, cooldown: true };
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
            start_refused: Some((Method::Manual, 1900)),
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
        assert_eq!((r.hold_until, r.start_refused), (None, None));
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
        LocalTime { weekday, minute: hh * 60 + mm }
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
        assert_eq!(decide(&ended, &c), (State::OutsideWindow, STOP));
        // Also on an old plug reading.
        assert_eq!(decide(&Inputs { plug: Plug::LastKnown, ..ended }, &c), (State::OutsideWindow, STOP));
        // Unplugged or driving is still left to the owner.
        assert_eq!(decide(&Inputs { plug: Plug::No, ..ended }, &c), (State::Unplugged, Some(Action::Release)));
        // A failed stop is retried after the hold.
        after_action(&mut c, STOP.unwrap(), Outcome::Failed, 1100);
        assert_eq!(decide(&Inputs { now: 1159, ..ended }, &c), (State::OutsideWindow, None));
        assert_eq!(decide(&Inputs { now: 1160, ..ended }, &c), (State::OutsideWindow, STOP));
        after_action(&mut c, STOP.unwrap(), Outcome::Ok, 1160);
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
        let capped = Action::Stop { method: Method::Climate, cooldown: true };
        assert_eq!(decide(&cold(1000 + 120 * 60), &c), (State::Cooldown, Some(capped)));
        let stopped_at = 1000 + 120 * 60;
        after_action(&mut c, capped, Outcome::Ok, stopped_at);
        assert_eq!(c.heating, None);
        assert_eq!(decide(&cold(stopped_at + 29 * 60), &c), (State::Cooldown, None));
        assert_eq!(decide(&cold(stopped_at + 30 * 60), &c), (State::Heating, START));
        // Unplugging during the cooldown shows as unplugged.
        assert_eq!(decide(&Inputs { plug: Plug::No, ..cold(stopped_at + 60) }, &c).0, State::Unplugged);
    }

    #[test]
    fn disabling_or_unconfiguring_stops_heating() {
        let h = heating(Method::Max, 1000, 1000);
        let stop_max = Some(Action::Stop { method: Method::Max, cooldown: false });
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
        assert_eq!(decide(&i, &c), (State::Heating, STOP));
        after_action(&mut c, STOP.unwrap(), Outcome::Ok, 1100);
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
        rt.readings.on_message(P, "screenmate/json/BMSminPackTemperature", br#"{"value":2.5}"#, 100);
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
        let stop = Action::Stop { method: Method::Manual, cooldown: false };
        let ended = Inputs { method: Method::Manual, in_window: false, min_c: Some(0.0), ..inputs(1100) };
        assert_eq!(decide(&ended, &c), (State::OutsideWindow, Some(stop)));
        after_action(&mut c, stop, Outcome::Refused, 1100);
        assert_eq!(c.heating, None);
        for now in [1101, 1160, 1100 + RETRY_SECS * 10] {
            assert_eq!(decide(&Inputs { now, ..ended }, &c), (State::OutsideWindow, None));
        }
        // A refused cap stop still cools down.
        let mut c = heating(Method::Manual, 1000, 1000);
        let capped = Action::Stop { method: Method::Manual, cooldown: true };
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
        assert_eq!(decide(&warm, &h).1, Some(Action::Stop { method: Method::Manual, cooldown: false }));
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
}
