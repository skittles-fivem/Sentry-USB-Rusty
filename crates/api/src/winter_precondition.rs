//! Winter precondition: keep a plugged-in car's battery warm.
//!
//! When the coldest battery cell drops to the low mark, the Pi turns on
//! cabin climate (or Max preconditioning) over BLE and turns it off again at
//! the high mark, so the car is ready when the owner gets in. It only ever
//! acts while the car is plugged in.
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
/// The control loop's regular pace; new MQTT data also starts a pass.
const TICK: Duration = Duration::from_secs(60);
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
    /// Cabin climate. While plugged in, the car also warms the pack.
    Climate,
    /// Max preconditioning ("Defrost").
    Max,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Climate => "climate",
            Method::Max => "max",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "climate" => Some(Method::Climate),
            "max" => Some(Method::Max),
            _ => None,
        }
    }

    fn start_verb(self) -> &'static str {
        match self {
            Method::Climate => "climate-on",
            Method::Max => "precondition-max-on",
        }
    }

    fn stop_verb(self) -> &'static str {
        match self {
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
    check_minutes: u32,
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
            method: Method::Climate,
            check_minutes: 30,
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
const K_CHECK: &str = "WINTER_PRECONDITION_CHECK_MINUTES";
const K_URL: &str = "SENTRY_MATE_MQTT_URL";
const K_USER: &str = "SENTRY_MATE_MQTT_USER";
const K_PASS: &str = "SENTRY_MATE_MQTT_PASS";
const K_PREFIX: &str = "SENTRY_MATE_MQTT_PREFIX";
const K_PIN: &str = "SENTRY_MATE_MQTT_PIN";
const K_PLAIN: &str = "SENTRY_MATE_MQTT_ALLOW_PLAIN";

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
            check_minutes: c.get(K_CHECK).and_then(|v| v.trim().parse().ok()).unwrap_or(d.check_minutes),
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
        put(K_CHECK, self.check_minutes.to_string());
        put(K_URL, self.mqtt_url.clone());
        put(K_USER, self.mqtt_user.clone());
        // Written even when empty: a removed key would be commented out with
        // the old password still in it.
        put(K_PASS, self.mqtt_pass.clone());
        put(K_PREFIX, self.mqtt_prefix.clone());
        put(K_PIN, self.mqtt_pin.clone());
        put(K_PLAIN, self.mqtt_allow_plain.to_string());
    }

    fn validate(&self) -> Result<(), String> {
        if !self.low_f.is_finite() || !(-20.0..=80.0).contains(&self.low_f) {
            return Err("Start heating at must be from -20 to 80 °F".into());
        }
        if !self.high_f.is_finite() || self.high_f < self.low_f + 5.0 || self.high_f > 100.0 {
            return Err("Stop heating at must be at least 5 °F above the start, and at most 100 °F".into());
        }
        if !(10..=240).contains(&self.check_minutes) {
            return Err("Check every must be from 10 to 240 minutes".into());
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
            "checkMinutes": self.check_minutes,
            "mqttUrl": self.mqtt_url,
            "mqttUser": self.mqtt_user,
            "mqttPassSet": !self.mqtt_pass.is_empty(),
            "mqttPrefix": self.mqtt_prefix,
            "mqttPin": self.mqtt_pin,
            "mqttAllowPlain": self.mqtt_allow_plain,
        })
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
    check_minutes: Option<u32>,
    mqtt_url: Option<String>,
    mqtt_user: Option<String>,
    /// A new password, or "" to clear it. Left out keeps the current one.
    mqtt_pass: Option<String>,
    mqtt_prefix: Option<String>,
    mqtt_pin: Option<String>,
    mqtt_allow_plain: Option<bool>,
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
        s.method = Method::parse(&v).ok_or("Method must be climate or max")?;
    }
    if let Some(v) = u.check_minutes {
        s.check_minutes = v;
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
    /// the car, so this is good enough to wake it and look. Never enough to
    /// start heating.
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
    last_wake: Option<u64>,
    /// No command before this, after one failed.
    hold_until: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Start, or repeat the start of, heating.
    Start(Method),
    Stop { method: Method, cooldown: bool },
    Wake,
    /// Stop treating the climate as ours, without sending anything. Used
    /// when the car is unplugged or in gear: the owner is about to drive.
    Release,
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Action::Start(m) => m.start_verb(),
            Action::Stop { method, .. } => method.stop_verb(),
            Action::Wake => "wake",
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
    check_secs: u64,
    mqtt_connected: bool,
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
        let stop = |cooldown| Some(Action::Stop { method: h.method, cooldown });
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
    if i.plug == Plug::No {
        return (State::Unplugged, None);
    }
    if c.cooldown_until.is_some_and(|t| i.now < t) {
        return (State::Cooldown, None);
    }
    let Some(temp_f) = temp_f else {
        // Waking only helps when the car is asleep (CAN not live) and the
        // broker is there to carry the fresh data.
        let wake_due = !i.can_live
            && i.mqtt_connected
            && c.last_wake.is_none_or(|t| i.now.saturating_sub(t) >= i.check_secs);
        return (State::NoData, wake_due.then_some(Action::Wake));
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
/// RETRY_SECS, so nothing is retried in a tight loop.
pub(crate) fn after_action(c: &mut Control, action: Action, ok: bool, now: u64) {
    if action == Action::Wake {
        c.last_wake = Some(now);
    }
    if !ok {
        c.hold_until = Some(now + RETRY_SECS);
        return;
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
        Action::Wake => {}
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

async fn run_command(verb: &str) -> Result<(), String> {
    match sentryusb_shell::run_with_timeout(BLE_TIMEOUT, BLE_ACTION, &[verb]).await {
        Ok(_) => {
            // Ask the telemetry daemon for a fresh reading (and gate file),
            // as the climate controls do.
            crate::ble::invalidate_latest_sample();
            let _ = sentryusb_shell::run("systemctl", &["kill", "-s", "SIGUSR1", "sentryusb-telemetry"]).await;
            Ok(())
        }
        Err(e) => Err(format!("{verb} failed: {e}")),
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
            check_secs: u64::from(settings.check_minutes) * 60,
            mqtt_connected: rt.mqtt == MqttState::Connected,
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
            after_action(&mut rt.control, action, true, now);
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
    after_action(&mut rt.control, action, result.is_ok(), now);
    rt.last_action = Some(action.verb().to_string());
    rt.last_action_at = Some(unix_now());
    match &rt.control.heating {
        Some(_) if !was_heating => rt.heating_since_unix = Some(unix_now()),
        None => rt.heating_since_unix = None,
        _ => {}
    }
    let saved = save_control(&rt.control, now, unix_now());
    match result {
        Ok(()) => {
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
        Err(e) => {
            tracing::warn!("[winter-precondition] {e}");
            rt.last_error = Some(e);
            rt.failed_at = Some(now);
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

fn status_body(settings: &Settings, rt: &Runtime, now: u64) -> serde_json::Value {
    let state = if !settings.enabled {
        State::Off
    } else if !settings.configured() {
        State::NotConfigured
    } else {
        let base = rt.state.unwrap_or(State::NoData);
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
        "pluggedIn": rt.plugged_in,
        "heating": rt.control.heating.is_some(),
        "heatingSince": rt.heating_since_unix,
        "lastAction": rt.last_action,
        "lastActionAt": rt.last_action_at,
        "lastError": rt.last_error,
    })
}

fn full_body(settings: &Settings) -> serde_json::Value {
    let rt = lock(runtime());
    json!({ "settings": settings.body(), "status": status_body(settings, &rt, mono_now()) })
}

/// GET /api/winter-precondition
pub async fn get() -> (StatusCode, Json<serde_json::Value>) {
    match tokio::task::spawn_blocking(load_settings).await {
        Ok(settings) => (StatusCode::OK, Json(full_body(&settings))),
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("config task failed: {e}")),
    }
}

/// PUT /api/winter-precondition with some of the settings.
pub async fn put(Json(body): Json<serde_json::Value>) -> (StatusCode, Json<serde_json::Value>) {
    let update: SettingsUpdate = match serde_json::from_value(body) {
        Ok(u) => u,
        Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &format!("Invalid settings: {e}")),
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
            "enabled": false, "lowF": 40.0, "highF": 70.0, "method": "climate", "checkMinutes": 30,
            "mqttUrl": "", "mqttUser": "", "mqttPassSet": false, "mqttPrefix": "screenmate",
            "mqttPin": "", "mqttAllowPlain": false,
        }));
        assert!(!s.configured());
    }

    #[test]
    fn settings_round_trip_through_the_config_and_hide_the_password() {
        let s = update(json!({
            "enabled": true, "lowF": 35, "highF": 65.5, "method": "max", "checkMinutes": 45,
            "mqttUrl": " mqtts://broker.lan ", "mqttUser": "pi", "mqttPass": "hunter2",
            "mqttPrefix": "car/sm", "mqttPin": "ab".repeat(32), "mqttAllowPlain": false,
        }))
        .unwrap();
        let mut c = conf(&[]);
        s.write_to(&mut c);
        assert_eq!(c[K_LOW], "35");
        assert_eq!(c[K_HIGH], "65.5");
        assert_eq!(c[K_PIN], vec!["AB"; 32].join(":"));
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
        assert!(ok(json!({"checkMinutes": 10})) && ok(json!({"checkMinutes": 240})));
        assert!(!ok(json!({"checkMinutes": 9})) && !ok(json!({"checkMinutes": 241})));
        assert!(!ok(json!({"checkMinutes": 30.5})));
        assert!(!ok(json!({"method": "seat"})));
        assert!(ok(json!({"method": "max"})));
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
    fn a_hand_edited_config_falls_back_safely() {
        let s = Settings::from_config(&conf(&[
            (K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_LOW, "warm"), (K_METHOD, "seat"), (K_CHECK, "x"),
        ]));
        assert!(s.enabled);
        assert_eq!((s.low_f, s.method, s.check_minutes), (40.0, Method::Climate, 30));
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
            check_secs: 30 * 60,
            mqtt_connected: true,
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
        assert_eq!(Action::Wake.verb(), "wake");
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
        after_action(&mut c, Action::Release, true, 1000);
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
        after_action(&mut c, Action::Release, true, 1000 + 100 * 60);
        let back = 1000 + 105 * 60;
        assert_eq!(decide(&cold(back), &c), (State::Heating, START));
        after_action(&mut c, Action::Start(Method::Climate), true, back);
        assert_eq!(c.heating.unwrap().since, 1000);
        let capped = Action::Stop { method: Method::Climate, cooldown: true };
        assert_eq!(decide(&cold(1000 + MAX_HEAT_SECS), &c).1, Some(capped));
        after_action(&mut c, capped, true, 1000 + MAX_HEAT_SECS);
        assert_eq!((c.last_run, c.cooldown_until), (None, Some(1000 + MAX_HEAT_SECS + COOLDOWN_SECS)));
        // A gap of a full cooldown is a new run.
        let mut c = heating(Method::Climate, 1000, 1000);
        after_action(&mut c, STOP.unwrap(), true, 2000);
        assert_eq!(c.last_run, Some((1000, 2000)));
        after_action(&mut c, Action::Start(Method::Climate), true, 2000 + COOLDOWN_SECS);
        assert_eq!(c.heating.unwrap().since, 2000 + COOLDOWN_SECS);
    }

    #[test]
    fn heating_state_survives_a_restart() {
        let c = Control {
            heating: Some(Heating { method: Method::Max, since: 1000, last_sent: 1600 }),
            cooldown_until: Some(3000),
            last_run: Some((100, 200)),
            last_wake: Some(1700),
            hold_until: Some(1800),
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
        assert_eq!((r.last_wake, r.hold_until), (None, None));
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
    fn stale_data_wakes_at_most_once_per_check_interval() {
        let asleep = |now| Inputs { can_live: false, ..inputs(now) };
        let mut c = Control::default();
        assert_eq!(decide(&asleep(1000), &c), (State::NoData, Some(Action::Wake)));
        after_action(&mut c, Action::Wake, true, 1000);
        assert_eq!(decide(&asleep(1000 + 29 * 60), &c), (State::NoData, None));
        assert_eq!(decide(&asleep(1000 + 30 * 60), &c), (State::NoData, Some(Action::Wake)));
        // A failed wake counts too: no retrying it every minute.
        let mut c = Control::default();
        after_action(&mut c, Action::Wake, false, 1000);
        assert_eq!(decide(&asleep(1000 + 120), &c).1, None);
        // A stale reading is not used, however cold it says it is.
        let cold_but_stale = Inputs { min_c: Some(-20.0), ..asleep(5000) };
        assert_eq!(decide(&cold_but_stale, &Control::default()), (State::NoData, Some(Action::Wake)));
        // The last plug reading from before the car slept is enough to look.
        let i = Inputs { plug: Plug::LastKnown, ..asleep(5000) };
        assert_eq!(decide(&i, &Control::default()), (State::NoData, Some(Action::Wake)));
        // With no broker connection, waking can't bring data.
        let i = Inputs { mqtt_connected: false, ..asleep(5000) };
        assert_eq!(decide(&i, &Control::default()), (State::NoData, None));
        // CAN live but no temperature yet: the car is awake, nothing to wake.
        let i = Inputs { min_c: None, ..inputs(5000) };
        assert_eq!(decide(&i, &Control::default()), (State::NoData, None));
    }

    #[test]
    fn heating_resends_every_20_minutes() {
        let h = heating(Method::Climate, 1000, 1000);
        let cold = |now| Inputs { min_c: Some(0.0), ..inputs(now) };
        assert_eq!(decide(&cold(1000 + 20 * 60 - 1), &h), (State::Heating, None));
        assert_eq!(decide(&cold(1000 + 20 * 60), &h), (State::Heating, START));
        let mut c = h;
        after_action(&mut c, Action::Start(Method::Climate), true, 2200);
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
        after_action(&mut c, capped, true, stopped_at);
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
        after_action(&mut c, STOP.unwrap(), true, 1100);
        assert_eq!(decide(&i, &c), (State::Heating, Some(Action::Start(Method::Max))));
        after_action(&mut c, Action::Start(Method::Max), true, 1101);
        // Switching method continues the same run for the cap.
        assert_eq!(c.heating, Some(Heating { method: Method::Max, since: 1000, last_sent: 1101 }));
    }

    #[test]
    fn a_failed_command_holds_for_a_minute_and_then_retries() {
        let cold = |now| Inputs { min_c: Some(0.0), ..inputs(now) };
        let mut c = Control::default();
        after_action(&mut c, Action::Start(Method::Climate), false, 1000);
        assert_eq!(c.heating, None);
        assert_eq!(decide(&cold(1059), &c), (State::Heating, None));
        assert_eq!(decide(&cold(1060), &c), (State::Heating, START));
        after_action(&mut c, Action::Start(Method::Climate), true, 1060);
        assert_eq!(c.hold_until, None);
        // A failed stop keeps heating on record so it is tried again.
        after_action(&mut c, STOP.unwrap(), false, 1100);
        assert!(c.heating.is_some());
        let warm = Inputs { min_c: Some(30.0), ..inputs(1160) };
        assert_eq!(decide(&warm, &c).1, STOP);
    }

    #[test]
    fn status_reports_errors_and_readings() {
        let settings = Settings { enabled: true, mqtt_url: "mqtts://b".into(), ..Settings::default() };
        let mut rt = Runtime { state: Some(State::Waiting), mqtt: MqttState::Connected, ..Runtime::default() };
        rt.readings.on_message(P, "screenmate/json/BMSminPackTemperature", br#"{"value":2.5}"#, 100);
        let body = status_body(&settings, &rt, 130);
        assert_eq!(body["state"], "waiting");
        assert_eq!(body["packTempMinC"], 2.5);
        assert_eq!(body["packTempMaxC"], serde_json::Value::Null);
        assert_eq!(body["tempAgeSecs"], 30);
        assert_eq!(body["canLive"], false);
        assert_eq!(body["mqtt"], "connected");
        rt.failed_at = Some(120);
        assert_eq!(status_body(&settings, &rt, 130)["state"], "error");
        assert_eq!(status_body(&settings, &rt, 120 + ERROR_SHOWN_SECS)["state"], "waiting");
        rt.mqtt = MqttState::Error;
        assert_eq!(status_body(&settings, &rt, 2000)["state"], "error");
        assert_eq!(status_body(&Settings::default(), &rt, 2000)["state"], "off");
        let no_broker = Settings { enabled: true, ..Settings::default() };
        assert_eq!(status_body(&no_broker, &rt, 2000)["state"], "not-configured");
    }
}
