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
use sentryusb_carlink::payload::How;
use tokio::sync::{Notify, watch};

use crate::carlink::heat::{Ask, Ready};
use crate::sentry_mate_mqtt::{self as mqtt, MqttConfig, MqttEvent};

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
/// Past the cap, a stop gives up once the gear could not be read for this long
/// (with RETRY_SECS between the tries: on the third).
const GIVE_UP_AFTER_SECS: u64 = 2 * RETRY_SECS;
/// Failed tries further apart than this are not one series.
const UNREAD_GAP_SECS: u64 = 5 * 60;
/// After the car refuses a start (old software, low battery, DC charger,
/// ...), don't ask again with that method for this long: every start wakes
/// the car, and the answer is likely the same.
const REFUSED_RETRY_SECS: u64 = 10 * 60;
/// A failed command shows as the "error" state for this long.
const ERROR_SHOWN_SECS: u64 = 15 * 60;

/// Heating read from the file at a start of the service is not given up before
/// this long after that start, however old its times look (the clock may have
/// jumped since): its off is tried for that long first.
const LOADED_TRY_SECS: u64 = 30 * 60;
/// How many offs heating read from the file gets in all, over every restart. A
/// try a minute for 3 h: more than one start of the service can need.
pub(crate) const LOADED_OFFS_MAX: u32 = 180;

/// Heating on record that a start of the service read from the file, here and
/// in `battery_heat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Loaded {
    /// When it was read (monotonic).
    pub at: u64,
    /// The offs tried since the first restart. Saved before each one goes out,
    /// so restarts (or a clock that starts over at each of them) never keep the
    /// offs going for ever.
    pub offs: u32,
}

impl Loaded {
    /// Not given up yet, whatever its age.
    pub(crate) fn waits(self, now: u64) -> bool {
        !self.worn_out() && now < self.at + LOADED_TRY_SECS
    }

    /// It had every off it gets.
    pub(crate) fn worn_out(self) -> bool {
        self.offs >= LOADED_OFFS_MAX
    }
}

/// How long a state file that was written counts as writable without another
/// try ([`savable`]).
const SAVE_TRUSTED_SECS: u64 = 5 * 60;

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
    /// Every method, in the order of [`Control::maybe`].
    const ALL: [Method; 3] = [Method::Manual, Method::Climate, Method::Max];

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

    /// The method of an S.3 `how`.
    pub(crate) fn from_how(how: How) -> Self {
        match how {
            How::Manual => Method::Manual,
            How::Climate => Method::Climate,
            How::Max => Method::Max,
        }
    }

    /// The S.3 `how` of this method.
    pub(crate) fn how(self) -> How {
        match self {
            Method::Manual => How::Manual,
            Method::Climate => How::Climate,
            Method::Max => How::Max,
        }
    }

    /// The start or stop in the words an owner reads (never a helper verb).
    fn ask(self, on: bool) -> Ask {
        Ask { how: self.how(), on }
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
    /// Temperatures in deci-°C (S.3 `low_dc`/`high_dc`/`target_dc`, B.1a):
    /// the stored truth since piece 4; the old `_F` floats migrate at load.
    low_dc: i32,
    high_dc: i32,
    /// Warm once: heat until the coldest cell is at least this.
    target_dc: i32,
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
            // 40 / 70 / 60 °F.
            low_dc: 44,
            high_dc: 211,
            target_dc: 156,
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
/// The temperatures in deci-°C (piece 4). When any of these is present they
/// win, and the old `_F` keys are ignored.
const K_LOW_DC: &str = "WINTER_PRECONDITION_LOW_DC";
const K_TARGET_DC: &str = "WINTER_PRECONDITION_TARGET_DC";
const K_HIGH_DC: &str = "WINTER_PRECONDITION_HIGH_DC";
/// The old float °F keys: still written (for an older build), read to
/// migrate, and read when an older build changed them.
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
        // B.1a/Q6/Q10: the `_DC` keys win; only `_F` keys are converted. (The
        // `_F` keys are still written, for an older build; they are ignored
        // here whenever a `_DC` key is present.)
        let dc_keys = [K_LOW_DC, K_HIGH_DC, K_TARGET_DC].iter().any(|k| c.contains_key(*k));
        let number = |k_dc: &str, k_f: &str, default: i32| -> i32 {
            if dc_keys {
                c.get(k_dc).and_then(|v| v.trim().parse::<i32>().ok()).unwrap_or(default)
            } else {
                c.get(k_f)
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .and_then(sentryusb_carlink::sched::dc_from_f_float)
                    .unwrap_or(default)
            }
        };
        let prefix = text(K_PREFIX, &d.mqtt_prefix);
        let mut s = Self {
            enabled: is_true(c.get(K_ENABLED)),
            mode: c.get(K_MODE).and_then(|m| Mode::parse(m.trim())).unwrap_or(d.mode),
            low_dc: number(K_LOW_DC, K_LOW, d.low_dc),
            high_dc: number(K_HIGH_DC, K_HIGH, d.high_dc),
            target_dc: number(K_TARGET_DC, K_TARGET, d.target_dc),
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
        // An impossible value or combination turns the feature off instead of
        // acting on it; the values out of their own range then take their
        // defaults, so the `wu` item stays valid (S.3). A broker that is not
        // usable keeps the switch as saved: it shows as `not_configured` and
        // never heats (`configured()` is false).
        if s.validate_wu().is_err() {
            s.enabled = false;
            if !(LOW_MIN_DC..=LOW_MAX_DC).contains(&s.low_dc) {
                s.low_dc = d.low_dc;
            }
            if !(HIGH_MIN_DC..=HIGH_MAX_DC).contains(&s.high_dc) {
                s.high_dc = d.high_dc;
            }
            if !(TARGET_MIN_DC..=TARGET_MAX_DC).contains(&s.target_dc) {
                s.target_dc = d.target_dc;
            }
            if s.window_start > 1439 || s.window_end > 1439 {
                s.window_start = d.window_start;
                s.window_end = d.window_end;
            }
            if !(1..=EVERY_DAY).contains(&s.window_days) {
                s.window_days = d.window_days;
            }
            if s.high_dc < s.low_dc + GAP_DC {
                s.low_dc = d.low_dc;
                s.high_dc = d.high_dc;
            }
            if s.window_start == s.window_end {
                s.window_start = d.window_start;
                s.window_end = d.window_end;
            }
        }
        s
    }

    /// The config has only the old float °F keys (or the old check interval):
    /// the next save writes the deci-°C keys (P4.4), and keeps the °F ones.
    pub(crate) fn needs_migration(c: &sentryusb_config::SetupConfig) -> bool {
        let dc_keys = [K_LOW_DC, K_HIGH_DC, K_TARGET_DC].iter().any(|k| c.contains_key(*k));
        let f_keys = [K_LOW, K_HIGH, K_TARGET].iter().any(|k| c.contains_key(*k));
        c.contains_key(K_OLD_CHECK) || (f_keys && !dc_keys)
    }

    fn write_to(&self, c: &mut sentryusb_config::SetupConfig) {
        let mut put = |k: &str, v: String| {
            c.insert(k.to_string(), v);
        };
        put(K_ENABLED, self.enabled.to_string());
        put(K_MODE, self.mode.as_str().into());
        put(K_LOW_DC, self.low_dc.to_string());
        put(K_HIGH_DC, self.high_dc.to_string());
        put(K_TARGET_DC, self.target_dc.to_string());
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
        // The same temperatures as float °F, which convert back to exactly
        // these deci-°C: a build from before piece 4 (a downgrade or a
        // channel switch) still reads the owner's settings.
        for (k, dc) in [(K_LOW, self.low_dc), (K_HIGH, self.high_dc), (K_TARGET, self.target_dc)] {
            c.insert(k.to_string(), format!("{}", sentryusb_carlink::sched::f_float_from_dc(dc)));
        }
    }

    fn validate(&self) -> Result<(), String> {
        self.validate_wu()?;
        self.validate_broker()
    }

    /// The nine `wu` fields only (S.3), all `warmup-set` checks: the broker
    /// settings are Pi-local and never refuse a `warmup-set` (`on:false` is
    /// always accepted; an unusable broker shows as `not_configured`).
    fn validate_wu(&self) -> Result<(), String> {
        // S.3 in deci-°C (Q10), so the page never refuses what `warmup-set` takes.
        if !(LOW_MIN_DC..=LOW_MAX_DC).contains(&self.low_dc) {
            return Err("Start heating at must be from -20 to 80 °F".into());
        }
        if self.high_dc < self.low_dc + GAP_DC || self.high_dc > HIGH_MAX_DC {
            return Err("Stop heating at must be at least 5 °F (2.7 °C) above the start, and at most 100 °F".into());
        }
        if !(TARGET_MIN_DC..=TARGET_MAX_DC).contains(&self.target_dc) {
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
        Ok(())
    }

    /// The Pi-local broker settings (the page's save).
    fn validate_broker(&self) -> Result<(), String> {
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
            // Whole °F for display (and for a page that still sends °F);
            // the deci-°C values are the stored ones.
            "lowF": f_from_dc(self.low_dc),
            "highF": f_from_dc(self.high_dc),
            "targetF": f_from_dc(self.target_dc),
            "lowDc": self.low_dc,
            "highDc": self.high_dc,
            "targetDc": self.target_dc,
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

/// The S.3 `wu` item of the saved settings (P4.3). The broker settings are
/// never part of it.
#[cfg_attr(test, allow(dead_code))] // ProdSources; the tests use FakeSources
pub(crate) fn wire_item() -> sentryusb_carlink::payload::ItemBody {
    let settings = match SHARED.get() {
        Some(sh) => lock(&sh.settings).clone(),
        None => load_settings(),
    };
    settings.wire_body()
}

impl Settings {
    #[cfg_attr(test, allow(dead_code))] // ProdSources; the tests use FakeSources
    pub(crate) fn wire_body(&self) -> sentryusb_carlink::payload::ItemBody {
        use sentryusb_carlink::payload::{ItemBody, WarmupMode};
        let b = |s: &Settings| ItemBody::Warmup {
            on: s.enabled,
            mode: match s.mode {
                Mode::Range => WarmupMode::Range,
                Mode::Once => WarmupMode::Once,
            },
            low_dc: s.low_dc,
            high_dc: s.high_dc,
            target_dc: s.target_dc,
            how: s.method.how(),
            start: s.window_start,
            end: s.window_end,
            days: s.window_days,
        };
        let body = b(self);
        // `from_config` keeps every value in range; a body that still fails
        // S.3 (never expected) is published as the defaults, switched off.
        if body.validate().is_ok() { body } else { b(&Settings { enabled: false, ..Settings::default() }) }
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

/// S.3 `wu` ranges in deci-°C (−20..=80 °F, ≤ 100 °F, 32..=100 °F) and the
/// smallest gap between the marks (Q10: 27 dc, about 5 °F).
const LOW_MIN_DC: i32 = -289;
const LOW_MAX_DC: i32 = 267;
const HIGH_MIN_DC: i32 = -262;
const HIGH_MAX_DC: i32 = 378;
const TARGET_MIN_DC: i32 = 0;
const TARGET_MAX_DC: i32 = 378;
const GAP_DC: i32 = 27;

fn f_from_dc(dc: i32) -> i32 {
    sentryusb_carlink::encoding::f_from_dc(dc)
}

/// A temperature from a PUT: `…Dc` wins; a `…F` (an older page) is converted,
/// except that the °F the GET showed for the current value keeps it as it is
/// (an untouched field never drifts).
fn put_dc(dc: Option<i32>, f: Option<f64>, current: i32) -> Result<i32, String> {
    match (dc, f) {
        (Some(dc), _) => Ok(dc),
        (None, Some(f)) if f == f64::from(f_from_dc(current)) => Ok(current),
        (None, Some(f)) => sentryusb_carlink::sched::dc_from_f_float(f).ok_or_else(|| "Temperatures must be numbers".to_string()),
        (None, None) => Ok(current),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SettingsUpdate {
    enabled: Option<bool>,
    mode: Option<String>,
    low_f: Option<f64>,
    high_f: Option<f64>,
    target_f: Option<f64>,
    low_dc: Option<i32>,
    high_dc: Option<i32>,
    target_dc: Option<i32>,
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
    s.low_dc = put_dc(u.low_dc, u.low_f, s.low_dc)?;
    s.high_dc = put_dc(u.high_dc, u.high_f, s.high_dc)?;
    if let Some(v) = u.mode {
        s.mode = Mode::parse(&v).ok_or("Mode must be range or once")?;
    }
    s.target_dc = put_dc(u.target_dc, u.target_f, s.target_dc)?;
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
    /// For the same reason the fallback only counts when it says "present":
    /// "not present" alone is no reading, so the gate file (or nothing)
    /// decides, and heating is never stopped for it on a car that is plugged
    /// in.
    fn cable(&self) -> Option<bool> {
        self.cable_connected.or(self.cable_present.filter(|present| *present))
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
    /// The coldest cell in °F, only while CAN frames are flowing (display).
    pub(crate) coldest_f: Option<f64>,
    /// The same reading in deci-°C (what the rules compare, S.3).
    pub(crate) coldest_dc: Option<i32>,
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
        coldest_dc: rt.readings.min_c.filter(|_| can_live).and_then(sentryusb_carlink::sched::dc_from_c),
        sentry_mate,
    }
}

/// Whether the saved settings have a Sentry Mate broker. Reads the config.
pub(crate) fn sentry_mate_configured() -> bool {
    load_settings().configured()
}

/// S.3's precondition for `warmup-set on:true` and a battery-heat
/// `start_below_dc`: a broker URL is saved (usable or not; an unusable one
/// shows as `not_configured`).
pub(crate) fn broker_url_saved() -> bool {
    !load_settings().mqtt_url.is_empty()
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

/// "May be heating": a start with this method was written and the car's answer
/// never came, so the heating is neither on record nor ruled out. Saved right
/// before the frame goes out ([`start_wanted`]), so a power cut in that moment
/// leaves it too. Never shown as heating. It ends with an off the car accepted, a
/// release, the car asleep, or a later start with the same method the car
/// accepted (that is heating on record), or past the 2 h cap when the gear still
/// can't be read after several tries ([`StopWhy::GaveUp`]). A refused off does not say that the car
/// is not heating: the runner sends the next one after REFUSED_RETRY_SECS, and
/// only its first refused one past the 2 h cap ends the mark. The automation's
/// own retry may resolve it; in every other case the runner sends the off
/// ([`decide_maybe`]), so nothing heats without an end rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Maybe {
    /// When the heating may have begun: its 2 h cap counts from here.
    since: u64,
    /// The last start with no usable answer (not saved: a restart counts as
    /// now). How long "no data" may go on before the off is sent.
    tried: u64,
    /// The start was a test run's, and whose.
    test: Option<TestFrom>,
    /// The car refused the off: the runner sends no other before this (not
    /// saved). Kept here, so it holds back no start, and no Stop of the owner.
    off_after: Option<u64>,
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
    /// No start before this: the last one was not sent because the Pi could not
    /// save its state. Kept apart from `hold_until`, so it delays no stop.
    unsaved_until: Option<u64>,
    /// What is on record was read from the file ([`Loaded`]).
    loaded: Option<Loaded>,
    /// No safety stop before this, after one failed. Safety stops ignore
    /// `hold_until`, so a failure of some other command never delays them.
    safety_hold_until: Option<u64>,
    /// The car refused a start with this method: no start with it before
    /// this time. Stops still go out, and another method may start.
    start_refused: Option<(Method, u64)>,
    /// Warm once: the window occurrence (the local day it started) that is
    /// done. Saved, so a restart doesn't heat again that morning.
    once_done: Option<i32>,
    /// The tracked test run (S.3 `warmup-test-start`, the page's Test now;
    /// design P4.10): the heating on record is the test's.
    test: Option<TestRun>,
    /// S.3/S.5 v1.3 (Q111): the window occurrence in which "Stop heating"
    /// was taken (or a cancel or kill switch ended a test run): no new
    /// automatic start and no re-send until the window's next occurrence.
    /// Saved with the run state, so a restart keeps it.
    stopped_occurrence: Option<i32>,
    /// Q116 (answered in v1.3.2, S.3): the hold was
    /// taken while the Pi's clock was not synced, so its occurrence may name
    /// the wrong day. Until the clock syncs it blocks every automatic start
    /// whatever the occurrence; at the first synced pass it moves to the
    /// window occurrence containing the synced time, or ends ([`resync`]).
    stopped_unsynced: bool,
    /// Q116: `once_done` was saved while the clock was not synced: the same
    /// treatment (warm once blocked until the sync, then moved or dropped).
    once_unsynced: bool,
    /// "May be heating", per method ([`Method::ALL`]'s order).
    maybe: [Option<Maybe>; 3],
    /// Per method: the first and the last of the stops in a row that could not
    /// read the gear (E.2 `retry`). Not saved: after a restart they are counted
    /// again before the Pi gives up.
    unread: [Option<(u64, u64)>; 3],
}

impl Control {
    fn maybe(&self, m: Method) -> Option<Maybe> {
        self.maybe[m as usize]
    }

    fn maybe_mut(&mut self, m: Method) -> &mut Option<Maybe> {
        &mut self.maybe[m as usize]
    }

    /// The methods that may be heating, with their marks.
    fn maybes(&self) -> impl Iterator<Item = (Method, Maybe)> + '_ {
        Method::ALL.into_iter().filter_map(|m| self.maybe(m).map(|k| (m, k)))
    }

    /// Heating on record, or a start with no usable answer: something a Stop
    /// has to end.
    fn on_record(&self) -> bool {
        self.heating.is_some() || self.maybes().next().is_some()
    }

    /// A stop of `m` on record could not read the gear.
    fn note_unread(&mut self, m: Method, now: u64) {
        if self.heating.is_none_or(|h| h.method != m) && self.maybe(m).is_none() {
            return;
        }
        let first = self.unread_since(m, now).unwrap_or(now);
        self.unread[m as usize] = Some((first, now));
    }

    /// Since when every stop of `m` failed to read the gear. An old one that
    /// nothing followed (a Stop of the owner that failed) does not count.
    fn unread_since(&self, m: Method, now: u64) -> Option<u64> {
        self.unread[m as usize].filter(|(_, last)| now.saturating_sub(*last) < UNREAD_GAP_SECS).map(|(first, _)| first)
    }

    /// Whether a Climate or Max stop gives up if it can't read the gear either
    /// (E.2, `park::heat_stop`): past the cap, and not at the first trouble.
    /// Each try is a new connection, so a short Bluetooth failure at the cap
    /// never leaves the heating on. Heating read from the file is tried for
    /// longer ([`Loaded`]).
    fn last_try(&self, m: Method, now: u64) -> bool {
        self.worn_out()
            || (self.past_cap(m, now)
                && !self.loaded_waits(now)
                && self.unread_since(m, now).is_some_and(|t| now.saturating_sub(t) >= GIVE_UP_AFTER_SECS))
    }

    fn loaded_waits(&self, now: u64) -> bool {
        self.loaded.is_some_and(|l| l.waits(now))
    }

    fn worn_out(&self) -> bool {
        self.loaded.is_some_and(Loaded::worn_out)
    }

    /// Whether heating with `m` (on record, or a start with no usable answer) is
    /// past the 2 h cap, counted from its real start.
    fn past_cap(&self, m: Method, now: u64) -> bool {
        let on_record = self.heating.filter(|h| h.method == m).map(|h| h.since);
        let since = on_record.into_iter().chain(self.maybe(m).map(|k| k.since)).min();
        since.is_some_and(|s| now.saturating_sub(s) >= MAX_HEAT_SECS)
    }

    /// When a run that begins now counts from: soon after an interrupted run
    /// it is the same run, so interruptions can't dodge the cap.
    fn run_since(&self, now: u64) -> u64 {
        match self.last_run {
            Some((since, ended)) if now.saturating_sub(ended) < COOLDOWN_SECS => since,
            _ => now,
        }
    }
}

/// A tracked test run (P4.10), on the monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TestRun {
    since: u64,
    /// Who started it. Saved with the run: after a restart a cancel, master
    /// off or unpair still ends Sentry Mate's test.
    from: TestFrom,
    /// Ended from outside (master off, unpair, a cancel, the stop flag): the
    /// next pass stops it.
    ending: bool,
    /// A Stop's hold was taken while this test was on record (Q111): it gets
    /// no more re-sends. Q115 (answered in v1.3.2): the hold does not apply
    /// to a test started after it was taken, which re-sends as usual; nor to
    /// automatic heating that a later "Start heating" made the test's (Q117),
    /// nor to a held-back test that a later "Start heating" started over
    /// (Q119). A start that was being sent when the hold was taken counts as
    /// on record (v1.3.2): the test it records is held back too.
    held_back: bool,
}

/// A test run ends after this long at the latest (S.3).
const TEST_SECS: u64 = 30 * 60;

/// What happened to a command that was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    /// Certainly not run (not written, or the car said so): worth another try
    /// soon.
    Failed,
    /// It may have run: the frame was written, or may have been, and no usable
    /// answer came. A start leaves "may be heating" ([`Maybe`]); a stop counts
    /// as failed (the heating stays on record and the stop is sent again).
    Unknown,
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
    /// A test run ended (its stop temperature, 30 min, or ended from outside).
    TestEnd,
    /// "Stop heating" (the page's Stop or `warmup-test-stop`).
    Requested,
    /// A start with no usable answer that the automation will not repeat now:
    /// it may be heating, so the Pi sends the off itself ([`decide_maybe`]).
    NoAnswer,
    /// A BCS reading said ASLEEP: a sleeping car is not heating, so the
    /// heating on record has ended with nothing sent (E.2 v1.3, Q105, Q110).
    Asleep,
    /// A Climate or Max stop that still can't read the gear past the 2 h cap
    /// (E.2 v1.3.4): the heating is no longer ours, with nothing sent, and that
    /// is an error. The cap's cooldown follows.
    GaveUp,
}

impl StopWhy {
    fn is_safety(self) -> bool {
        matches!(self, StopWhy::Unplugged | StopWhy::NotInPark)
    }

    /// In warm-once mode, whether this ends heating for the occurrence.
    fn ends_occurrence(self) -> bool {
        matches!(self, StopWhy::Target | StopWhy::Cap | StopWhy::GaveUp | StopWhy::Unplugged | StopWhy::NotInPark)
    }

    /// The 30 min rest after the 2 h cap follows.
    fn is_capped(self) -> bool {
        matches!(self, StopWhy::Cap | StopWhy::GaveUp)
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
    low_dc: i32,
    high_dc: i32,
    target_dc: i32,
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
    /// D.3: no heating start is sent now (a car-control storage failure).
    starts_blocked: bool,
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
        Some(Action::Start(_)) if c.unsaved_until.is_some_and(|t| i.now < t) => true,
        Some(_) => c.hold_until.is_some_and(|t| i.now < t),
    };
    let refused = match (action, c.start_refused) {
        (Some(Action::Start(m)), Some((r, until))) => m == r && i.now < until,
        _ => false,
    };
    // S.3 v1.3 (Q111): while a Stop holds, no automatic start and no re-send.
    // A test goes by its own `held_back` alone (it was on record when the Stop
    // was taken), inside the window and after it ended: only Q119 lifts that.
    // A test started after the Stop is not held back (Q115). It never changes
    // the state: heating on record stays `heating` with its end rules.
    let stop_hold = matches!(action, Some(Action::Start(_)))
        && match c.test {
            Some(t) => t.held_back,
            None => stop_holds(c, i.occurrence.filter(|_| i.in_window)),
        };
    // What the rules would send once a short retry hold is over.
    let wanted = if refused || stop_hold { None } else { action };
    let now_action = wanted.filter(|_| !held);
    decide_maybe(i, c, state, wanted, now_action).unwrap_or((state, now_action))
}

/// How long "may be heating" waits for a reading ("no data") before the off is
/// sent: the automation's retry usually comes sooner.
const MAYBE_NO_DATA_SECS: u64 = 5 * 60;

/// The rules of a start with no usable answer ([`Maybe`]). `wanted`: what the
/// automation would do once a short retry hold is over; `now_action`: what it
/// does in this pass. While it starts the same method again (now, or after
/// that hold), that start resolves it; in every other case the off is sent,
/// with the normal pacing of a stop. `None`: nothing to add.
fn decide_maybe(i: &Inputs, c: &Control, state: State, wanted: Option<Action>, now_action: Option<Action>) -> Option<(State, Option<Action>)> {
    // Heating on record goes first: its own command, and for its method its
    // own end rules (whatever ends it ends the mark too).
    if c.heating.is_some() && now_action.is_some() {
        return None;
    }
    let mut past_cap = None;
    for (method, k) in c.maybes() {
        if c.heating.is_some_and(|h| h.method == method) {
            continue;
        }
        let why = if i.out_of_park {
            StopWhy::NotInPark
        } else if i.plug == Plug::Unplugged {
            StopWhy::Unplugged
        } else if i.now.saturating_sub(k.since) >= MAX_HEAT_SECS {
            StopWhy::Cap
        } else if k.test.is_some() {
            StopWhy::TestEnd
        } else {
            // Nor is it resolved by a start the Pi can't save.
            let unsaved = c.unsaved_until.is_some_and(|t| i.now < t);
            let retried = wanted == Some(Action::Start(method)) && !i.starts_blocked && !unsaved;
            let no_data = state == State::NoData && !i.starts_blocked && i.method == method && i.now.saturating_sub(k.tried) < MAYBE_NO_DATA_SECS;
            if c.heating.is_none() && (retried || no_data) {
                continue;
            }
            StopWhy::NoAnswer
        };
        // The car refused the last off: until the next one is due the mark
        // keeps nothing else back, except a start past the cap.
        if k.off_after.is_some_and(|t| i.now < t) {
            if why == StopWhy::Cap && c.heating.is_none() {
                past_cap = Some((State::Cooldown, None));
            }
            continue;
        }
        let hold = if why.is_safety() { c.safety_hold_until } else { c.hold_until };
        let stop = hold.is_none_or(|t| i.now >= t).then_some(Action::Stop { method, why });
        // Never shown as heating (unless another method's heating is on record).
        let state = match why {
            _ if c.heating.is_some() => state,
            StopWhy::Cap => State::Cooldown,
            _ if state == State::Heating => State::Waiting,
            _ => state,
        };
        return Some((state, stop));
    }
    past_cap
}

/// The hold of a Stop (Q111) is on for the window occurrence `occurrence`.
/// Q116 (answered in v1.3.2, S.3): a hold taken while
/// the clock was not synced is on whatever the occurrence until the clock
/// syncs ([`resync`] then moves or ends it).
fn stop_holds(c: &Control, occurrence: Option<i32>) -> bool {
    c.stopped_unsynced || (occurrence.is_some() && c.stopped_occurrence == occurrence)
}

/// Take the hold of a Stop (Q111): only with the warm-up's heating on record
/// (a start with no usable answer counts), and inside the window (outside it there is no occurrence to hold). Q116:
/// while the clock is not synced the window cannot be trusted, so the hold is
/// taken with heating on record wherever the clock puts it, marked unsynced.
/// A sync ends or moves that one ([`resync`]), and so does switching the
/// warm-up off and then on (Q120, answered in v1.3.2: [`lift_unsynced`]); a
/// plain save does not.
///
/// `starting` says a start is being sent now (v1.3.2, S.3 `warmup-test-stop`):
/// such a start counts as heating on record, an automatic one too, so the hold
/// is taken even before it is recorded.
fn take_hold_starting(c: &mut Control, occurrence: Option<i32>, clock_synced: bool, starting: bool) -> bool {
    if (!c.on_record() && !starting) || (clock_synced && occurrence.is_none()) {
        return false;
    }
    c.stopped_occurrence = occurrence;
    c.stopped_unsynced = !clock_synced;
    if let Some(t) = c.test.as_mut() {
        t.held_back = true;
    }
    true
}

/// Q116 (answered in v1.3.2, S.3): at the first pass
/// with a synced clock, a hold or a `once_done` saved while the clock was not
/// synced moves to the window occurrence containing the synced time
/// (`occurrence`, the occurrence now), or ends when that time is in no
/// window. Returns whether anything changed (then the run state is saved).
/// `once_done` moves to the occurrence now whatever the mode is now
/// (deliberately: it is only read in warm once mode, and "move it" is the
/// answer's rule).
fn resync(c: &mut Control, occurrence: Option<i32>) -> bool {
    let mut changed = false;
    if c.stopped_unsynced {
        c.stopped_unsynced = false;
        c.stopped_occurrence = occurrence;
        changed = true;
    }
    if c.once_unsynced {
        c.once_unsynced = false;
        c.once_done = occurrence;
        changed = true;
    }
    changed
}

/// Q120 (answered in v1.3.2, S.3 "A hold taken while the Pi's clock is not
/// synced"): switching the warm-up off and then on ends a hold taken while
/// the clock was not synced and drops a `once_done` saved while it was not,
/// so an owner without internet in the car is not held back for days. A hold
/// or mark saved on a synced clock is kept. Returns whether anything changed.
fn lift_unsynced(c: &mut Control) -> bool {
    let mut changed = false;
    if c.stopped_unsynced {
        c.stopped_unsynced = false;
        c.stopped_occurrence = None;
        changed = true;
    }
    if c.once_unsynced {
        c.once_unsynced = false;
        c.once_done = None;
        changed = true;
    }
    changed
}

/// Q120: a save that switches the warm-up on (it was off: the second half of
/// "off and then on"). A plain save, still on (or still off), is not one: it
/// could undo a Stop by accident. Any off-to-on save counts, also when the
/// warm-up was already off as the hold was taken (Q122, accepted as built).
fn switched_on(was_on: bool, now_on: bool) -> bool {
    !was_on && now_on
}

/// Q120: the warm-up was switched on (the Pi page's save or `warmup-set`):
/// what was saved on an unsynced clock ends ([`lift_unsynced`]), saved at
/// once. The car's own time never counts as synced (D.4 is the one rule), so
/// nothing here reads a clock. Returns whether a hold ended, so heating may
/// start now (Q122: the page says so).
pub(crate) fn warmup_switched_on() -> bool {
    let now = mono_now();
    let (saved, held) = {
        let mut rt = lock(runtime());
        let held = rt.control.stopped_unsynced;
        if !lift_unsynced(&mut rt.control) {
            return false;
        }
        (to_save(&rt.control, now), held)
    };
    tracing::info!("[winter-precondition] the warm-up was switched on: a hold or warm-once day saved before the clock was set is cleared");
    write_saved(saved);
    wake_tick();
    held
}

/// Q116: after a command was recorded, a `once_done` it set while the clock
/// was not synced is marked so ([`resync`] moves or drops it at the sync);
/// one set on a synced clock is not.
fn note_once_clock(c: &mut Control, once_before: Option<i32>, clock_synced: bool) {
    if c.once_done.is_some() && c.once_done != once_before {
        c.once_unsynced = !clock_synced;
    }
}

/// Q117 (answered in v1.3.2, S.3 `warmup-test-start`): "Start heating"
/// (the page's Test now, `warmup-test-start`) while the warm-up's automatic
/// heating is on record under a Stop's hold makes that heating the test
/// run's: nothing is sent now, its 30-min end starts now, and its re-sends
/// are allowed (each through the normal fresh gate and plug checks). The hold
/// stays for automatic heating. Returns whether it did.
fn adopt_held_heating(c: &mut Control, occurrence: Option<i32>, now: u64, from: TestFrom) -> bool {
    if c.heating.is_none() || c.test.is_some() || !stop_holds(c, occurrence) {
        return false;
    }
    // Q118, answered in v1.3.2 (accepted as built): the takeover starts the
    // 20-min re-send timer again, so the first re-send goes 20 min after it,
    // never inside the command. Its start time is kept: the 2 h cap still
    // counts from the heating's real start.
    if let Some(h) = c.heating.as_mut() {
        h.last_sent = now;
    }
    c.test = Some(TestRun { since: now, from, ending: false, held_back: false });
    true
}

/// Q119 (answered in v1.3.2, S.3 `warmup-test-start`): "Start heating" while
/// a held-back test is on record (it was on record when a Stop's hold was
/// taken, so it gets no re-send) makes it a test started now: nothing is
/// sent, its 30-min end starts now and its re-sends are allowed (each through
/// the normal fresh gate and plug checks). The re-send timer and the 2 h cap
/// are Q118's: the first re-send 20 min after this, the cap from the
/// heating's real start. Not for a test already ending because of a `cancel`
/// or an off switch (`ending`). Returns whether it did; the caller makes the
/// test the new command's.
fn restart_held_test(c: &mut Control, now: u64, from: TestFrom) -> bool {
    match (c.heating.as_mut(), c.test.as_mut()) {
        (Some(h), Some(t)) if t.held_back && !t.ending => {
            h.last_sent = now;
            *t = TestRun { since: now, from, ending: false, held_back: false };
            true
        }
        _ => false,
    }
}

/// When a test run ends at the latest by time: 30 min after it started, or
/// the heating run's 2 h cap if that comes first.
fn test_ends_at(h: Heating, t: TestRun) -> u64 {
    (t.since + TEST_SECS).min(h.since + MAX_HEAT_SECS)
}

/// Q116: the first synced pass moves (or ends) what was saved on an unsynced
/// clock ([`resync`]); the snapshot to save when anything changed. `synced`
/// must be read before the time `occurrence` comes from, so a clock set
/// between the two reads is never taken for a synced one.
fn resync_pass(c: &mut Control, synced: bool, occurrence: Option<i32>, now: u64) -> Option<ToSave> {
    (synced && resync(c, occurrence)).then(|| to_save(c, now))
}

fn decide_unheld(i: &Inputs, c: &Control) -> (State, Option<Action>) {
    // A reading only counts while CAN frames are still flowing.
    // In deci-°C: "at the mark" is an exact integer comparison (S.3).
    let temp = i.min_c.filter(|_| i.can_live).and_then(sentryusb_carlink::sched::dc_from_c);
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
        // A test run (S.3): whatever the window, mode or the on switch, it
        // ends at the saved mode's stop temperature on a live reading, after
        // 30 min, or when ended from outside.
        if let Some(t) = c.test {
            // The 2 h cap bounds one heating run whoever runs it: a test
            // that took over a running heating (Q117) or an interrupted run
            // (the cooldown's same-run rule) keeps that run's start, so the
            // cap can come before the test's own 30 min.
            if i.now.saturating_sub(h.since) >= MAX_HEAT_SECS {
                return (State::Cooldown, stop(StopWhy::Cap));
            }
            let mark = if once { i.target_dc } else { i.high_dc };
            if t.ending || i.now.saturating_sub(t.since) >= TEST_SECS || temp.is_some_and(|x| x >= mark) {
                return (State::Waiting, stop(StopWhy::TestEnd));
            }
            if i.plug == Plug::Yes && i.now.saturating_sub(h.last_sent) >= RESEND_SECS {
                return (State::Heating, Some(Action::Start(h.method)));
            }
            return (State::Heating, None);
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
        let mark = if once { i.target_dc } else { i.high_dc };
        if temp.is_some_and(|t| t >= mark) {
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
    // Q116: a `once_done` saved on an unsynced clock holds until the sync.
    if once && (c.once_unsynced || c.once_done == Some(occurrence)) {
        return (State::Done, None);
    }
    // S.3 v1.3 (Q111): a Stop holds the automation until the next occurrence
    // (Q116: one taken on an unsynced clock, until the clock syncs).
    if stop_holds(c, Some(occurrence)) {
        return (State::Waiting, None);
    }
    if c.cooldown_until.is_some_and(|t| i.now < t) {
        return (State::Cooldown, None);
    }
    let Some(temp) = temp else {
        // No current reading: wait for Sentry Mate. The car is never woken
        // just to read it, and an old reading never starts heating (nor, in
        // warm-once mode, ends the morning).
        return (State::NoData, None);
    };
    if once && temp >= i.target_dc {
        // Already warm: nothing to do until the next window.
        return (State::Done, Some(Action::MarkDone(occurrence)));
    }
    if i.plug != Plug::Yes {
        // The car is awake but its plug reading is old or missing: wait
        // for a current one.
        return (State::NoData, None);
    }
    if once || temp <= i.low_dc {
        return (State::Heating, Some(Action::Start(i.method)));
    }
    (State::Waiting, None)
}

/// Record what happened to a command. A failure holds further commands for
/// RETRY_SECS, so nothing is retried in a tight loop (a failed safety stop
/// holds only further safety stops, for the same minute). A start the car
/// refused isn't sent again with that method for REFUSED_RETRY_SECS. A stop
/// the car refused (it already ended heating, or can't) counts as done: the
/// heating is no longer ours, and asking again would only wake the car. Not so
/// for "may be heating" ([`Maybe`]): it stays, and the runner asks again after
/// REFUSED_RETRY_SECS, until the 2 h cap (and [`Loaded`]). A start with no usable answer is a
/// failure here; its "may be heating" was set before it went out
/// ([`start_wanted`]) and stays. A refused off past the cap that ends the mark
/// brings the cap's rest whatever its reason.
pub(crate) fn after_action(c: &mut Control, action: Action, outcome: Outcome, now: u64) {
    if let Action::MarkDone(occurrence) = action {
        c.once_done = Some(occurrence);
        return;
    }
    let mut capped = matches!(action, Action::Stop { why, .. } if why.is_capped());
    if let (Outcome::Refused, Action::Stop { method, why }) = (outcome, action) {
        let confirmed = c.heating.is_some_and(|h| h.method == method);
        let (worn_out, loaded_waits) = (c.worn_out(), c.loaded_waits(now));
        if let Some(k) = c.maybe_mut(method).as_mut().filter(|_| !confirmed) {
            let old = now.saturating_sub(k.since) >= MAX_HEAT_SECS;
            let last = why != StopWhy::Requested && (worn_out || (old && !loaded_waits));
            if !last {
                k.off_after = Some(now + REFUSED_RETRY_SECS);
                c.hold_until = None;
                c.safety_hold_until = None;
                return;
            }
            capped = true;
        }
    }
    match (outcome, action) {
        (Outcome::Ok, _) | (Outcome::Refused, Action::Stop { .. } | Action::MarkDone(_)) => {}
        (Outcome::Failed | Outcome::Unknown, _) => {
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
    if let Action::Start(m) | Action::Stop { method: m, .. } = action {
        c.unread[m as usize] = None;
    }
    match action {
        Action::Start(method) => {
            // "May be heating" is now heating on record, counted from when it
            // may have begun.
            let maybe = c.maybe_mut(method).take();
            // Heating on record with another method was not stopped by this
            // start (two starts crossed): it stays as "may be heating", so the
            // runner sends its off too. A test run on record was that one's.
            if let Some(old) = c.heating.filter(|h| h.method != method) {
                let since = c.maybe(old.method).map_or(old.since, |k| k.since.min(old.since));
                let test = c.test.take().map(|t| t.from);
                *c.maybe_mut(old.method) = Some(Maybe { since, tried: now, test, off_after: None });
            }
            c.heating = Some(match c.heating {
                Some(h) if h.method == method => Heating { last_sent: now, ..h },
                _ => {
                    let since = c.run_since(now).min(maybe.map_or(now, |k| k.since));
                    Heating { method, since, last_sent: now }
                }
            });
            c.last_run = None;
            c.start_refused = None;
        }
        Action::Stop { method, .. } => {
            // The off ends what that method is: the heating on record, or a
            // start with no usable answer. Another method's heating goes on.
            let maybe = c.maybe_mut(method).take();
            let ours = c.heating.filter(|h| h.method == method);
            if ours.is_some() {
                c.heating = None;
            }
            if capped {
                c.cooldown_until = Some(now + COOLDOWN_SECS);
                c.last_run = None;
            } else if c.heating.is_none() {
                c.last_run = ours.map(|h| h.since).or(maybe.map(|k| k.since)).map(|since| (since, now)).or(c.last_run);
            }
        }
        Action::MarkDone(_) => {}
    }
    // A test run is the heating on record: it ends with it.
    if c.heating.is_none() {
        c.test = None;
    }
    if !c.on_record() {
        c.loaded = None;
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
    /// When (unix s) the car last accepted a manual start
    /// (`note_heat_start`); None once a Climate or Max start was accepted.
    manual_start_at: Option<i64>,
    /// The car's manual battery preconditioning status (`Idle`, `Heating`,
    /// `KeepHot`) from the first telemetry read made after that start, and
    /// later ones, and when it was read. Cleared by every accepted start, so
    /// an old value is never shown for a newer start.
    manual_precon_status: Option<String>,
    manual_precon_status_at: Option<i64>,
    /// A start in this window occurrence was refused by the E.2 gate: the
    /// status shows `not_in_park` until a start passes or the occurrence ends.
    gate_refused: Option<i32>,
    /// The last command that failed and how, for the status's words.
    last_failed: Option<(Action, Outcome)>,
    /// Every heating start and off on its way to the car ([`InFlight`]). A
    /// start (the warm-up's automatic ones and re-sends, the page's Test now,
    /// `warmup-test-start`) counts as heating on record for a Stop (v1.3.2,
    /// S.3 `warmup-test-stop`), which takes the hold and waits for it; an off
    /// makes a later "Start heating" wait, so the off never ends the new test.
    in_flight: Vec<InFlight>,
    /// The number of the next one.
    next_seq: u64,
    /// How many Stops, cancels of a test, master offs and the like were taken:
    /// an automatic start or re-send decided before one is not sent after it.
    stops: u64,
}

/// One heating start or off on its way: from the lock that decided it (or the
/// click) until its outcome is recorded.
#[derive(Clone, Copy, Debug, PartialEq)]
struct InFlight {
    seq: u64,
    /// An off, not a start.
    off: bool,
    /// Whose test run this start is; None: the warm-up's own command.
    owner: Option<TestFrom>,
    /// A Stop's hold was taken while this start was out: the test it records
    /// was on record when the hold was taken (Q115), so it is held back. A
    /// start that began after the Stop is not marked.
    held: bool,
    /// A cancel, master off, unpair or the stop flag came while this test
    /// start was out: the test it records ends at once.
    ended: bool,
    /// The runner's own command: what was on record when it was decided.
    decided: Option<Decided>,
    /// This start saved "may be heating" for a method: the mark before it, put
    /// back when the start certainly did not run.
    marked: Option<(Method, Option<Maybe>)>,
}

/// What was on record when the runner decided a command.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Decided {
    stops: u64,
    heating: Option<(Method, u64)>,
    test: Option<(u64, TestFrom)>,
    maybe: [Option<Maybe>; 3],
}

impl Decided {
    fn now(rt: &Runtime) -> Self {
        Decided {
            stops: rt.stops,
            heating: rt.control.heating.map(|h| (h.method, h.since)),
            test: rt.control.test.map(|t| (t.since, t.from)),
            maybe: rt.control.maybe,
        }
    }

    /// What is on record for `m`: the heating and the mark, by when they began.
    fn began(&self, m: Method) -> (Option<u64>, Option<u64>) {
        (self.heating.filter(|h| h.0 == m).map(|h| h.1), self.maybe[m as usize].map(|k| k.since))
    }
}

/// A heating start or off being sent ([`InFlight`]). Dropped when it has
/// returned and been recorded, or on a path that sends nothing; never drop it
/// with the runtime lock held. Holds its number.
#[must_use]
pub(crate) struct Sending(u64);

impl Sending {
    pub(crate) fn seq(&self) -> u64 {
        self.0
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        let ended = end_sending(&mut lock(runtime()), self.0);
        returned().notify_waiters();
        // A test start with no answer left its mark, and an off kept automatic
        // starts back: the runner looks again. After its own commands it does
        // that itself.
        if ended.is_some_and(|e| e.decided.is_none()) {
            wake_tick();
        }
    }
}

/// Mark `from`'s test start as being sent (v1.3.2).
pub(crate) fn start_in_flight(from: TestFrom) -> Sending {
    Sending(begin_start(&mut lock(runtime()), Some(from)))
}

/// "Stop heating" was taken (the page's click, or `warmup-test-stop` right
/// after `accepted`): its off counts as on its way from here, and the hold is
/// taken ([`hold_automatic`]). Also says whether a hold was taken.
pub(crate) fn stop_in_flight() -> (Sending, bool) {
    let off = Sending(begin_off(&mut lock(runtime()), false));
    let held = hold_automatic(off.seq());
    (off, held)
}

/// Count a start as being sent on a locked runtime: its number. `owner`: whose
/// test run; None: the runner's own start.
fn begin_start(rt: &mut Runtime, owner: Option<TestFrom>) -> u64 {
    let decided = owner.is_none().then(|| Decided::now(rt));
    begin_sending(rt, false, owner, decided)
}

/// Count an off as being sent on a locked runtime: its number.
fn begin_off(rt: &mut Runtime, runner: bool) -> u64 {
    let decided = runner.then(|| Decided::now(rt));
    begin_sending(rt, true, None, decided)
}

fn begin_sending(rt: &mut Runtime, off: bool, owner: Option<TestFrom>, decided: Option<Decided>) -> u64 {
    let seq = rt.next_seq;
    rt.next_seq += 1;
    rt.in_flight.push(InFlight { seq, off, owner, held: false, ended: false, decided, marked: None });
    seq
}

fn end_sending(rt: &mut Runtime, seq: u64) -> Option<InFlight> {
    let i = rt.in_flight.iter().position(|e| e.seq == seq)?;
    Some(rt.in_flight.remove(i))
}

fn sending(rt: &Runtime, seq: u64) -> Option<InFlight> {
    rt.in_flight.iter().find(|e| e.seq == seq).copied()
}

/// Whether `seq` has to wait for something on its way: an off for every start
/// that began before it; a test start for every off that was taken before it,
/// and for the runner's own offs, which never wait for a start. So a start and
/// an off never wait for each other.
fn in_the_way(rt: &Runtime, seq: u64) -> bool {
    let off = sending(rt, seq).is_some_and(|e| e.off);
    rt.in_flight.iter().any(|e| match (off, e.off) {
        (true, false) => e.seq < seq,
        (false, true) => e.seq < seq || e.decided.is_some(),
        _ => false,
    })
}

fn returned() -> &'static Notify {
    static N: OnceLock<Notify> = OnceLock::new();
    N.get_or_init(Notify::new)
}

/// Whether the start or off `seq` has to wait now ([`in_the_way`]).
pub(crate) fn must_wait(seq: u64) -> bool {
    in_the_way(&lock(runtime()), seq)
}

/// Wait at most `limit` until `seq` need not wait any more. True when so.
pub(crate) async fn wait_clear(seq: u64, limit: Duration) -> bool {
    wait_until_clear(returned(), || must_wait(seq), limit).await
}

/// [`wait_clear`] on anything: `returned` is notified whenever a command
/// returns, `must_wait` says whether one is still in the way.
async fn wait_until_clear(returned: &Notify, must_wait: impl Fn() -> bool, limit: Duration) -> bool {
    let until = tokio::time::Instant::now() + limit;
    loop {
        let notified = returned.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !must_wait() {
            return true;
        }
        if tokio::time::timeout_at(until, notified).await.is_err() {
            return !must_wait();
        }
    }
}

/// Whether what `seq` was decided for still holds: for the runner's commands
/// the same run is on record, and for its starts no Stop came since; for a test
/// start, no cancel or off switch came since, and nothing was heating when it
/// was planned ([`TestPlan::Start`]), so nothing may be now: an automatic start
/// or another test recorded meanwhile would lose its record to this one.
fn still_wanted(rt: &Runtime, seq: u64) -> bool {
    let Some(e) = sending(rt, seq) else { return false };
    let Some(d) = e.decided else { return !e.ended && rt.control.heating.is_none() };
    let now = Decided::now(rt);
    if e.off {
        (d.heating, d.test, d.maybe) == (now.heating, now.test, now.maybe)
    } else {
        (d.stops, d.heating, d.test) == (now.stops, now.heating, now.test) && rt.control.test.is_none_or(|t| !t.ending && !t.held_back)
    }
}

/// Whether the heating (or the mark) of `m` that the runner's off `seq` was
/// decided for is still the one on record. It is not when the owner's own Stop
/// ended it while this off waited for the Bluetooth or read the car.
fn still_on_record(rt: &Runtime, seq: u64, m: Method) -> bool {
    sending(rt, seq).and_then(|e| e.decided).is_some_and(|d| d.began(m) == Decided::now(rt).began(m))
}

/// The last word before a start's frame goes out (`carlink::heat`'s hook, the
/// executor's "before the first send"): whether it is still wanted, and if so
/// "may be heating" is saved first ([`Maybe`]). When it cannot be saved it is
/// taken back and nothing may be sent. Asked again before another write of the
/// same start, with no further effect.
pub(crate) fn start_wanted(seq: u64, method: Method) -> Ready {
    let now = mono_now();
    let (wanted, saved) = start_wanted_in(&mut lock(runtime()), seq, method, now);
    if !wanted {
        return Ready::NotWanted;
    }
    if saved.is_none_or(write_saved) {
        return Ready::Go;
    }
    start_not_run_in(&mut lock(runtime()), seq, now);
    Ready::NotSaved
}

fn start_wanted_in(rt: &mut Runtime, seq: u64, method: Method, now: u64) -> (bool, Option<ToSave>) {
    if !still_wanted(rt, seq) {
        return (false, None);
    }
    let before = rt.control.maybe(method);
    let same_run = rt.control.heating.filter(|h| h.method == method).map(|h| h.since);
    let since = same_run.or(before.map(|k| k.since)).unwrap_or_else(|| rt.control.run_since(now));
    let on_record = rt.control.test.map(|t| t.from);
    let Some(e) = rt.in_flight.iter_mut().find(|e| e.seq == seq) else { return (false, None) };
    if e.marked.is_some() {
        return (true, None);
    }
    e.marked = Some((method, before));
    let test = e.owner.or(on_record);
    *rt.control.maybe_mut(method) = Some(Maybe { since, tried: now, test, off_after: None });
    (true, Some(to_save(&rt.control, now)))
}

/// The start `seq` certainly did not run (not sent, refused, not executed): its
/// "may be heating" is taken back, unless an earlier start left one.
pub(crate) fn start_not_run(seq: u64) {
    let saved = start_not_run_in(&mut lock(runtime()), seq, mono_now());
    if let Some(saved) = saved {
        write_saved(saved);
    }
}

fn start_not_run_in(rt: &mut Runtime, seq: u64, now: u64) -> Option<ToSave> {
    let (method, before) = rt.in_flight.iter_mut().find(|e| e.seq == seq)?.marked.take()?;
    *rt.control.maybe_mut(method) = before;
    Some(to_save(&rt.control, now))
}

/// Who started a test run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, allow(dead_code))]
pub(crate) enum TestFrom {
    PiPage,
    /// Sentry Mate's, with the id of its command.
    Sm(sentryusb_carlink::encoding::Ulid),
    /// A test an older version saved without its owner: taken for Sentry
    /// Mate's, so `cancel all`, master off, unpair and the stop flag end it.
    SmUnknown,
}

impl TestFrom {
    /// Whether a kill of `ids` (None: every one) ends this test.
    fn ended_by(self, ids: Option<&[sentryusb_carlink::encoding::Ulid]>) -> bool {
        match self {
            TestFrom::PiPage => false,
            TestFrom::Sm(id) => ids.is_none_or(|ids| ids.contains(&id)),
            TestFrom::SmUnknown => ids.is_none(),
        }
    }

    /// The saved form: the owner, and the id of Sentry Mate's command.
    fn saved(self) -> (String, Option<String>) {
        match self {
            TestFrom::PiPage => ("pi".into(), None),
            TestFrom::Sm(id) => ("sentry-mate".into(), Some(id.as_str().to_string())),
            TestFrom::SmUnknown => ("sentry-mate".into(), None),
        }
    }

    fn restore(from: Option<&str>, id: Option<&str>) -> Self {
        match (from, id.and_then(|id| sentryusb_carlink::encoding::Ulid::parse(id).ok())) {
            (Some("pi"), _) => TestFrom::PiPage,
            (_, Some(id)) => TestFrom::Sm(id),
            (_, None) => TestFrom::SmUnknown,
        }
    }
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

/// Whether the Pi's clock is synced now, by the D.4 rule (`carlink::env`:
/// adjtimex maximum error below 16 s). Read each time, never cached. The
/// rules themselves take it as an argument, so the tests set it.
fn clock_synced() -> bool {
    crate::carlink::env::kernel_clock_synced()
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
    /// A test run's start (P4.10), so a restart keeps its 30-min end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_since: Option<i64>,
    /// Q111: the occurrence a Stop holds (no automatic start until the next).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stopped_occurrence: Option<i32>,
    /// Q111: the test run on record was on record when that hold was taken,
    /// so it gets no re-sends. A test started after the hold re-sends as
    /// usual (Q115), after a restart too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    test_held_back: bool,
    /// The test run on record is ending (a `cancel` of its id, master off,
    /// unpair, the D.3 stop flag): a restart still stops it at the next pass,
    /// and Q119 still leaves it alone (it is not started over).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    test_ending: bool,
    /// Q116: the hold was taken while the clock was not synced (it blocks
    /// every automatic start until the sync, after a restart too).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stopped_unsynced: bool,
    /// Q116: `once_done` was saved while the clock was not synced.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    once_unsynced: bool,
    /// Who started the test run on record ("pi", "sentry-mate") and the id of
    /// Sentry Mate's command. A file from an older version has neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_id: Option<String>,
    /// Starts with no usable answer ([`Maybe`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    maybe: Vec<SavedMaybe>,
    /// The offs tried after a restart ([`Loaded::offs`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    loaded_offs: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedMaybe {
    method: String,
    since: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    test: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_id: Option<String>,
}

fn save_control(c: &Control, now_mono: u64, now_unix: i64) -> SavedControl {
    let unix = |t: u64| now_unix - (now_mono as i64 - t as i64);
    let test = c.test.filter(|_| c.heating.is_some());
    let (test_from, test_id) = test.map(|t| t.from.saved()).unzip();
    SavedControl {
        heating_method: c.heating.map(|h| h.method.as_str().to_string()),
        heating_since: c.heating.map(|h| unix(h.since)),
        heating_last_sent: c.heating.map(|h| unix(h.last_sent)),
        cooldown_until: c.cooldown_until.map(unix),
        last_run_since: c.last_run.map(|(s, _)| unix(s)),
        last_run_ended: c.last_run.map(|(_, e)| unix(e)),
        once_done: c.once_done,
        test_since: test.map(|t| unix(t.since)),
        stopped_occurrence: c.stopped_occurrence,
        test_held_back: test.is_some_and(|t| t.held_back),
        test_ending: test.is_some_and(|t| t.ending),
        stopped_unsynced: c.stopped_unsynced,
        once_unsynced: c.once_unsynced,
        test_from,
        test_id: test_id.flatten(),
        maybe: c
            .maybes()
            .map(|(m, k)| {
                let (test_from, test_id) = k.test.map(TestFrom::saved).unzip();
                SavedMaybe { method: m.as_str().to_string(), since: unix(k.since), test: k.test.is_some(), test_from, test_id: test_id.flatten() }
            })
            .collect(),
        loaded_offs: c.loaded.map(|l| l.offs).filter(|n| *n > 0),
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
    // A restored test keeps whether a Stop's hold was taken while it ran,
    // and whether it was ending (Q119 depends on it too).
    let test = s
        .test_since
        .filter(|_| heating.is_some())
        .map(|t| TestRun {
            since: past(t),
            from: TestFrom::restore(s.test_from.as_deref(), s.test_id.as_deref()),
            ending: s.test_ending,
            held_back: s.test_held_back,
        });
    let mut maybe = [None; 3];
    for k in &s.maybe {
        if let Some(m) = Method::parse(&k.method) {
            let test = k.test.then(|| TestFrom::restore(k.test_from.as_deref(), k.test_id.as_deref()));
            maybe[m as usize] = Some(Maybe { since: past(k.since), tried: now_mono, test, off_after: None });
        }
    }
    let on_record = heating.is_some() || maybe.iter().any(Option::is_some);
    Control {
        heating,
        loaded: on_record.then(|| Loaded { at: now_mono, offs: s.loaded_offs.unwrap_or(0) }),
        cooldown_until,
        last_run,
        once_done: s.once_done,
        test,
        stopped_occurrence: s.stopped_occurrence,
        stopped_unsynced: s.stopped_unsynced,
        once_unsynced: s.once_unsynced,
        maybe,
        ..Control::default()
    }
}

/// A snapshot to save, numbered while the runtime lock is held, so the
/// numbers follow the order of the changes.
struct ToSave {
    generation: u64,
    saved: SavedControl,
}

static SAVE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Take the snapshot to save. Call it with the runtime lock held.
fn to_save(c: &Control, now_mono: u64) -> ToSave {
    let generation = SAVE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    ToSave { generation, saved: save_control(c, now_mono, unix_now()) }
}

/// Write a snapshot (fsync'd: I.9, the hold of a Stop must survive a power
/// cut). Saves are one at a time, and a snapshot older than the last one
/// written is skipped, so a slow writer never puts back a state without a
/// newer change (the hold of a Stop included). On a multi-thread runtime the
/// write runs in `block_in_place`, so a slow SD card does not stall a worker
/// that other tasks wait on; the caller still waits for it (the hold is on
/// disk before the Stop goes on). Returns whether the change is on disk, with
/// this snapshot or a newer one.
fn write_saved(s: ToSave) -> bool {
    static WRITTEN: Mutex<u64> = Mutex::new(0);
    let write = || write_newer(&mut lock(&WRITTEN), s.generation, || write_file(&s.saved));
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(write),
        _ => write(),
    }
}

/// `write` snapshot `generation`, unless the one written last (`written`; a
/// failed write does not count) is newer. Whether it or the newer one is on disk.
fn write_newer(written: &mut u64, generation: u64, write: impl FnOnce() -> bool) -> bool {
    if generation <= *written {
        return true;
    }
    let ok = write();
    if ok {
        *written = generation;
    }
    ok
}

/// Whether it is on disk.
fn write_file(saved: &SavedControl) -> bool {
    let result = serde_json::to_vec(saved).map_err(std::io::Error::other).and_then(|bytes| write_state(STATE_PATH, &bytes));
    if let Err(e) = &result {
        tracing::warn!("[winter-precondition] could not save the heating state: {e}");
    }
    result.is_ok()
}

/// When each state file was last written, as long as that worked (monotonic).
static WRITTEN_AT: Mutex<std::collections::BTreeMap<&'static str, u64>> = Mutex::new(std::collections::BTreeMap::new());

/// Write a state file (this one or battery heat's) atomically, with fsync.
pub(crate) fn write_state(path: &'static str, bytes: &[u8]) -> std::io::Result<()> {
    let mut at = lock(&WRITTEN_AT);
    let result = write_state_file(path, bytes);
    if result.is_ok() {
        at.insert(path, mono_now());
    } else {
        at.remove(path);
    }
    result
}

/// Whether the state file `path` can be written, asked before a heating start
/// touches the car. `write` writes what the file should hold now. Not at every
/// start while all is well: a write that worked lately is enough. After one that
/// failed every start tries again, so starts come back with the storage.
pub(crate) fn savable(path: &'static str, write: impl FnOnce() -> bool) -> bool {
    let written = lock(&WRITTEN_AT).get(path).copied();
    written.is_some_and(|t| mono_now().saturating_sub(t) < SAVE_TRUSTED_SECS) || write()
}

/// [`savable`] for the warm-up's own file.
pub(crate) fn can_save() -> bool {
    savable(STATE_PATH, || {
        let saved = to_save(&lock(runtime()).control, mono_now());
        write_saved(saved)
    })
}

/// An off of the runner goes out next: for heating read from the file it is
/// counted on disk first ([`Loaded::offs`]). The off goes out in any case.
fn count_off() {
    let saved = {
        let mut rt = lock(runtime());
        let Some(l) = rt.control.loaded.as_mut().filter(|l| !l.worn_out()) else { return };
        l.offs += 1;
        to_save(&rt.control, mono_now())
    };
    write_saved(saved);
}

#[cfg(not(test))]
fn write_state_file(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    let path = std::path::Path::new(path);
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Err(std::io::Error::other("bad state path"));
    };
    sentryusb_carlink::fsutil::write_atomic(dir, name, bytes, 0o644)
}

#[cfg(test)]
static TEST_DISK_FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// From here on every save of the two state files fails (or works again). Only
/// with [`test_runtime`]'s guard, which starts with a working disk.
#[cfg(test)]
pub(crate) fn test_disk_full(full: bool) {
    let mut at = lock(&WRITTEN_AT);
    TEST_DISK_FULL.store(full, std::sync::atomic::Ordering::SeqCst);
    at.clear();
}

/// The disk fills up just after a save that worked.
#[cfg(test)]
pub(crate) fn test_disk_fills_up() {
    TEST_DISK_FULL.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The tests write no file.
#[cfg(test)]
fn write_state_file(_: &str, _: &[u8]) -> std::io::Result<()> {
    if TEST_DISK_FULL.load(std::sync::atomic::Ordering::SeqCst) { Err(std::io::Error::other("no space left on device")) } else { Ok(()) }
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

/// After a heating start the car accepted (the warm-up's, its Test now,
/// Sentry Mate's `warmup-test-start` or a battery heat schedule's). A manual
/// start makes the page show the car's preconditioning status from the next
/// telemetry read; any other start hides it. No read is made for it here.
pub(crate) fn note_heat_start(manual: bool) {
    set_heat_start(&mut lock(runtime()), manual, unix_now());
}

fn set_heat_start(rt: &mut Runtime, manual: bool, now_unix: i64) {
    rt.manual_start_at = manual.then_some(now_unix);
    rt.manual_precon_status = None;
    rt.manual_precon_status_at = None;
}

/// A reading of the status from the telemetry daemon's gate file (reads it
/// makes anyway, only while the car is awake). Shown only after a manual
/// start, when read at or after that start and newer than the one shown.
fn refresh_manual_precon_status(rt: &mut Runtime, gate: &str) {
    let Some(start) = rt.manual_start_at else { return };
    let value = |key: &str| gate.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='));
    let status = match value("manual_precon_status") {
        Some("Idle") => "Idle",
        Some("Heating") => "Heating",
        Some("KeepHot") => "KeepHot",
        _ => return,
    };
    let (Some(updated), Some(age)) = (
        value("updated").and_then(|v| v.parse::<i64>().ok()),
        value("manual_precon_status_age_s").and_then(|v| v.parse::<i64>().ok()),
    ) else {
        return;
    };
    let read_at = updated.saturating_sub(age);
    if read_at >= start && rt.manual_precon_status_at.is_none_or(|at| read_at > at) {
        rt.manual_precon_status = Some(status.to_string());
        rt.manual_precon_status_at = Some(read_at);
    }
}

/// Why a start was not sent (`carlink::heat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NotSentWhy {
    NotInPark,
    GearUnknown,
    NoWake,
    Busy,
    /// The start's own GVD.Charge read said unplugged.
    Unplugged,
    /// A car-control storage failure (D.3): no heating start of any kind.
    Blocked,
}

impl NotSentWhy {
    fn as_str(self) -> &'static str {
        match self {
            NotSentWhy::NotInPark => "not in Park",
            NotSentWhy::GearUnknown => "the gear could not be read",
            NotSentWhy::NoWake => "the car is asleep and was woken for this lately",
            NotSentWhy::Busy => "Bluetooth is busy",
            NotSentWhy::Unplugged => "the car is not plugged in",
            NotSentWhy::Blocked => "car control stopped because the Pi could not save its state",
        }
    }
}

/// What became of an action sent through `carlink::heat`.
pub(crate) enum Sent {
    /// Sent: the car's answer, as `run_command` gave it before.
    Done(Result<String, (Outcome, String)>),
    /// A Climate or Max stop: nothing sent (a good read says not in Park).
    Released,
    /// A Climate or Max stop: the gear could not be read. Nothing sent, and the
    /// heating stays on record. The text says so; the caller adds what is next.
    Retry(String),
    /// The same on the last try past the 2 h cap: nothing sent, the heating ends
    /// as an error.
    GaveUp(String),
    /// A stop (or a re-send) that found the car asleep: nothing sent, nothing
    /// to stop or to repeat (E.2 v1.3, Q105).
    Asleep,
    /// No longer wanted when its turn came (a Stop came, or another run is on
    /// record): nothing sent, not an error.
    NotWanted,
    /// A start that was not sent.
    Held(NotSentWhy),
}

fn answered(o: Outcome, m: Option<String>, ask: Ask) -> Sent {
    Sent::Done(match o {
        Outcome::Ok => Ok(String::new()),
        o => Err((o, m.unwrap_or_else(|| ask.outcome(o)))),
    })
}

/// Send one start through the heating gate (P4.11): it passes the E.2 gate on
/// fresh reads (unknown gear never starts). `before_send`: `heat::StartReq`.
async fn send_start(
    m: Method,
    key: crate::carlink::heat::HeatKey,
    kind: crate::carlink::heat::StartKind,
    before_send: &(dyn Fn() -> Ready + Send + Sync),
) -> Sent {
    use crate::carlink::heat::{self, StartOutcome};
    match heat::start(m.how(), key, kind, &can_save, before_send).await {
        StartOutcome::Sent(o, msg) => answered(o, msg, m.ask(true)),
        StartOutcome::NotWanted => Sent::NotWanted,
        StartOutcome::Asleep => Sent::Asleep,
        StartOutcome::Blocked => Sent::Held(NotSentWhy::Blocked),
        StartOutcome::NotInPark => Sent::Held(NotSentWhy::NotInPark),
        StartOutcome::GearUnknown => Sent::Held(NotSentWhy::GearUnknown),
        StartOutcome::NoWake => Sent::Held(NotSentWhy::NoWake),
        StartOutcome::Busy => Sent::Held(NotSentWhy::Busy),
        StartOutcome::Unplugged => Sent::Held(NotSentWhy::Unplugged),
    }
}

/// Send one off: it follows `park::heat_stop` and never wakes the car.
/// `wanted` is asked right before each write. The 2 h cap counts for every
/// caller: the runner's own offs, the page's Stop and a test's end.
async fn send_stop(m: Method, wanted: &(dyn Fn() -> bool + Send + Sync)) -> Sent {
    use crate::carlink::heat::{self, StopOutcome};
    let last_try = lock(runtime()).control.last_try(m, mono_now());
    match heat::stop(m.how(), heat::HeatOwner::Warmup, last_try, wanted).await {
        StopOutcome::Sent(o, msg) => {
            if o != Outcome::Failed {
                // The off was written, so the gear was read.
                lock(runtime()).control.unread[m as usize] = None;
            }
            answered(o, msg, m.ask(false))
        }
        StopOutcome::Released => Sent::Released,
        StopOutcome::Retry(e) => {
            lock(runtime()).control.note_unread(m, mono_now());
            Sent::Retry(e)
        }
        StopOutcome::GaveUp(e) => Sent::GaveUp(e),
        // E.2 v1.3 (Q105): a sleeping car is not heating; the stop
        // counts as done with nothing sent.
        StopOutcome::NothingToStop => Sent::Asleep,
        StopOutcome::NotWanted => Sent::NotWanted,
    }
}

// ---- The tracked test run (P4.10) -----------------------------------------

/// What a test start does (S.3 `warmup-test-start`, the page's Test now).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestPlan {
    /// The warm-up's automatic heating runs: `already`, it stays automatic.
    AlreadyAuto,
    /// Q117: automatic heating was on record under a Stop's hold: it is now
    /// the test run's (`already`, nothing sent; its 30-min end starts now).
    AdoptedHeld,
    /// Q119: a held-back test was on record: it is now a test started now,
    /// the new command's (`already`, nothing sent; its 30-min end starts now).
    RestartedHeld,
    /// A test runs: `already`, it keeps its 30-min end.
    AlreadyTest,
    /// A battery-heat run holds manual battery preconditioning and the method
    /// is `manual`: the test joins it, nothing is sent.
    Join,
    /// Send the start with this method (the E.2 gate first).
    Start(Method),
    /// An off is on its way: wait for it ([`wait_clear`]), then plan again.
    Wait,
    /// The command was cancelled (or an off switch came) meanwhile: nothing
    /// changed, nothing is sent.
    Cancelled,
}

/// What "Stop heating" does (S.3 `warmup-test-stop`, the page's Stop).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopPlan {
    /// The warm-up is not heating (a battery-heat run may be): `already`.
    NotHeating,
    /// A battery-heat run still holds the same method: release the claim,
    /// nothing sent.
    Shared(Method),
    /// Send the off for this method.
    Stop(Method),
}

fn current_settings() -> Settings {
    match SHARED.get() {
        Some(sh) => lock(&sh.settings).clone(),
        None => load_settings(),
    }
}

fn wake_tick() {
    if let Some(sh) = SHARED.get() {
        sh.wake.notify_one();
    }
}

/// The test start plan; `method`: the page's choice (Sentry Mate uses the
/// saved `how`). `from`: who asks. Q117 (answered in v1.3.2): automatic heating on record under a Stop's hold becomes
/// `from`'s test run here, under the same lock that decided it, with nothing
/// sent ([`TestPlan::AdoptedHeld`], answered "already"). Q119 (v1.3.2): a
/// held-back test on record becomes `from`'s test started now
/// ([`TestPlan::RestartedHeld`], answered "already"). `seq`: the start being
/// sent ([`start_in_flight`]); `cancelled` is asked under the same lock, so a
/// cancel during the reads before it never makes a test.
pub(crate) fn plan_test_start(method: Option<Method>, from: TestFrom, seq: u64, cancelled: &dyn Fn() -> bool) -> TestPlan {
    let settings = current_settings();
    let method = method.unwrap_or(settings.method);
    let occurrence = settings.occurrence(local_now());
    let now = mono_now();
    let mut rt = lock(runtime());
    let (plan, saved) = plan_test_start_in(&mut rt, method, from, occurrence, now, seq, cancelled, crate::battery_heat::battery_heat_holds_manual);
    drop(rt);
    if let Some(saved) = saved {
        write_saved(saved);
        // The next pass applies the test's rules (its end and the safety
        // stops; its first re-send is 20 min away, Q118).
        wake_tick();
    }
    plan
}

/// [`plan_test_start`] on a locked runtime: the plan, and the snapshot to
/// save when the automatic heating was adopted (Q117). `join_holds`: whether
/// a battery-heat run holds manual battery preconditioning.
#[allow(clippy::too_many_arguments)]
fn plan_test_start_in(
    rt: &mut Runtime,
    method: Method,
    from: TestFrom,
    occurrence: Option<i32>,
    now: u64,
    seq: u64,
    cancelled: &dyn Fn() -> bool,
    join_holds: impl FnOnce() -> bool,
) -> (TestPlan, Option<ToSave>) {
    if cancelled() || sending(rt, seq).is_some_and(|e| e.ended) {
        return (TestPlan::Cancelled, None);
    }
    if in_the_way(rt, seq) {
        return (TestPlan::Wait, None);
    }
    if adopt_held_heating(&mut rt.control, occurrence, now, from) {
        rt.last_action = Some("test-adopted".to_string());
        rt.last_action_at = Some(unix_now());
        return (TestPlan::AdoptedHeld, Some(to_save(&rt.control, now)));
    }
    // Q119: a held-back test (on record when the hold was taken, so no
    // re-send, Q115) becomes a test started now, for `from`, saved at once.
    if restart_held_test(&mut rt.control, now, from) {
        rt.last_action = Some("test-restarted".to_string());
        rt.last_action_at = Some(unix_now());
        return (TestPlan::RestartedHeld, Some(to_save(&rt.control, now)));
    }
    let plan = match (rt.control.heating, rt.control.test) {
        // A test runs (one ending because of a cancel or an off switch
        // included: Q119 does not start that one over).
        (Some(_), Some(_)) => TestPlan::AlreadyTest,
        (Some(_), None) => TestPlan::AlreadyAuto,
        (None, _) if method == Method::Manual && join_holds() => TestPlan::Join,
        (None, _) => TestPlan::Start(method),
    };
    (plan, None)
}

/// A test run started (its start was sent, or it joined a battery-heat run):
/// the heating is on record as the test's, ended by the test's own rules.
/// `by`: the number of the start being sent ([`Sending::seq`]).
pub(crate) fn test_started(from: TestFrom, method: Method, joined: bool, by: Option<u64>) {
    let now = mono_now();
    let saved = test_started_in(&mut lock(runtime()), from, method, joined, now, by);
    write_saved(saved);
    wake_tick();
}

/// [`test_started`] on a locked runtime: the snapshot to save.
fn test_started_in(rt: &mut Runtime, from: TestFrom, method: Method, joined: bool, now: u64, by: Option<u64>) -> ToSave {
    let was_heating = rt.control.heating.is_some();
    after_action(&mut rt.control, Action::Start(method), Outcome::Ok, now);
    let sent = by.and_then(|seq| sending(rt, seq));
    // A cancel, master off, unpair or the stop flag came while this start was
    // out: the test is ending from the start, so the next pass stops it.
    let ending = sent.is_some_and(|e| e.ended);
    match rt.control.test.as_mut() {
        // v1.3.2: a Stop taken while this start was being sent counts it
        // as on record when the hold was taken: no re-send (Q115). A start
        // that began after the hold is not held back.
        None => rt.control.test = Some(TestRun { since: now, from, ending, held_back: ending || sent.is_some_and(|e| e.held) }),
        Some(t) => {
            t.from = from;
            t.ending |= ending;
        }
    }
    if !was_heating {
        rt.heating_since_unix = Some(unix_now());
    }
    rt.gate_refused = None;
    settle_error(rt, Some(method));
    rt.state = Some(State::Heating);
    rt.last_action = Some(if joined { "test-joined".to_string() } else { method.start_verb().to_string() });
    rt.last_action_at = Some(unix_now());
    publish_manual_hold(&rt.control);
    to_save(&rt.control, now)
}

/// The stop plan now. A start with no usable answer is stopped like heating on
/// record; what is on record goes first, the runner ends the rest.
pub(crate) fn plan_test_stop() -> StopPlan {
    plan_test_stop_in(&lock(runtime()), crate::battery_heat::battery_heat_holds_manual())
}

fn plan_test_stop_in(rt: &Runtime, battery_heat_holds: bool) -> StopPlan {
    match rt.control.heating.map(|h| h.method).or(rt.control.maybes().next().map(|(m, _)| m)) {
        None => StopPlan::NotHeating,
        Some(Method::Manual) if battery_heat_holds => StopPlan::Shared(Method::Manual),
        Some(m) => StopPlan::Stop(m),
    }
}

/// Whether the warm-up has heating on record (automatic or a test run), or a
/// start with no usable answer. A start still being sent is not in it: a Stop
/// waits for that one first ([`must_wait`]).
#[cfg_attr(test, allow(dead_code))] // ProdWarm; the service tests use FakeWarm
pub(crate) fn warmup_heating_on_record() -> bool {
    lock(runtime()).control.on_record()
}

/// A BCS reading said ASLEEP (E.2 v1.3, Q105, Q110): a sleeping car is not
/// heating, so the warm-up's heating on record, a test run included, has
/// ended. Nothing is sent and the car is not woken. Returns whether there
/// was heating on record.
pub(crate) fn heating_ended_asleep() -> bool {
    let now = mono_now();
    let saved = {
        let mut rt = lock(runtime());
        if !rt.control.on_record() {
            return false;
        }
        ended_asleep(&mut rt.control, now);
        settle_error(&mut rt, None);
        if rt.state == Some(State::Heating) {
            rt.state = Some(State::Waiting);
        }
        rt.heating_since_unix = None;
        rt.last_action = Some("asleep".to_string());
        rt.last_action_at = Some(unix_now());
        publish_manual_hold(&rt.control);
        to_save(&rt.control, now)
    };
    write_saved(saved);
    wake_tick();
    true
}

/// The car is asleep: the heating on record and every "may be heating" ended.
fn ended_asleep(c: &mut Control, now: u64) {
    ended_asleep_but(c, None, now);
}

/// [`ended_asleep`] for every method but `own`, whose own stop is recorded by
/// the caller.
fn ended_asleep_but(c: &mut Control, own: Option<Method>, now: u64) {
    let methods: Vec<Method> = c.heating.map(|h| h.method).into_iter().chain(c.maybes().map(|(m, _)| m)).collect();
    for method in methods.into_iter().filter(|m| Some(*m) != own) {
        record(c, Action::Stop { method, why: StopWhy::Asleep }, Outcome::Ok, now, None);
    }
}

/// S.3 v1.3 (Q111): "Stop heating" was taken (the page's click, or
/// `warmup-test-stop` right after `accepted`), before anything is checked,
/// read or sent: automatic heating is held back until the window's next
/// occurrence, whatever the Stop's final. Only with the warm-up's heating on
/// record (a start being sent counts, v1.3.2) and inside the window. `seq`:
/// the Stop's off ([`stop_in_flight`]); a start that began after it is not
/// held. Saved (fsync) at once; if that fails it is still kept in memory.
/// Returns whether a hold was taken.
fn hold_automatic(seq: u64) -> bool {
    // "Synced" is read before the time (as in `tick`).
    let synced = clock_synced();
    let occurrence = current_settings().occurrence(local_now());
    let now = mono_now();
    let saved = {
        let mut rt = lock(runtime());
        if !hold_in(&mut rt, seq, occurrence, synced) {
            return false;
        }
        to_save(&rt.control, now)
    };
    write_saved(saved);
    true
}

/// [`hold_automatic`] on a locked runtime. v1.3.2: a start being sent counts
/// as heating on record; the test it records is then held back.
fn hold_in(rt: &mut Runtime, seq: u64, occurrence: Option<i32>, synced: bool) -> bool {
    // Whatever becomes of the hold, an automatic start or re-send decided
    // before this Stop is not sent after it.
    rt.stops += 1;
    let starting = rt.in_flight.iter().any(|e| !e.off && e.seq < seq);
    if !take_hold_starting(&mut rt.control, occurrence, synced, starting) {
        return false;
    }
    for e in &mut rt.in_flight {
        e.held |= !e.off && e.seq < seq;
    }
    true
}

/// The car refused the off of a Stop. Nothing on record ends: heating on record
/// has its own end rules, and for a start with no usable answer the runner sends
/// the next off after REFUSED_RETRY_SECS (another Stop sends one at once).
pub(crate) fn stop_refused(method: Method) {
    let mut rt = lock(runtime());
    if rt.control.heating.is_none_or(|h| h.method != method) {
        after_action(&mut rt.control, Action::Stop { method, why: StopWhy::Requested }, Outcome::Refused, mono_now());
    }
}

/// "Stop heating" ended the warm-up's heating (the off was sent, released, or
/// a battery-heat run keeps heating). The hold was taken when the Stop was
/// ([`hold_automatic`]).
pub(crate) fn stopped_by_request(method: Method) {
    ended_by_request(method, None);
}

/// [`stopped_by_request`]; `gave_up`: the 2 h cap is over and the gear still
/// can't be read, so nothing was sent and the owner is told to check the car.
fn ended_by_request(method: Method, gave_up: Option<String>) {
    let now = mono_now();
    let saved = {
        let mut rt = lock(runtime());
        if !rt.control.on_record() {
            return;
        }
        rt.stops += 1;
        let why = if gave_up.is_some() { StopWhy::GaveUp } else { StopWhy::Requested };
        let action = Action::Stop { method, why };
        record(&mut rt.control, action, Outcome::Ok, now, None);
        if rt.state == Some(State::Heating) {
            rt.state = Some(State::Waiting);
        }
        rt.heating_since_unix = None;
        rt.last_action = Some(if gave_up.is_some() { GAVE_UP } else { method.stop_verb() }.to_string());
        rt.last_action_at = Some(unix_now());
        settle_error(&mut rt, Some(method));
        if let Some(e) = gave_up {
            note_failed(&mut rt, action, Outcome::Failed, e, now);
        }
        publish_manual_hold(&rt.control);
        to_save(&rt.control, now)
    };
    write_saved(saved);
    wake_tick();
}

/// The last action of a stop that gave up ([`StopWhy::GaveUp`]).
const GAVE_UP: &str = "gave-up";
/// What comes after the runner's stop that could not read the gear.
const RUNNER_TRIES_AGAIN: &str = ". Nothing was sent. The Pi tries again every minute.";
/// The same for the owner's own Stop, which is not repeated by itself (S.3): the
/// heating keeps its end rules.
const PRESS_AGAIN: &str = ". Nothing was sent. Press Stop heating again in a moment.";

/// A heating command failed: what the page and the status say.
fn note_failed(rt: &mut Runtime, action: Action, outcome: Outcome, e: String, now: u64) {
    tracing::warn!("[winter-precondition] {e}");
    // Given up once, so told once.
    if matches!(action, Action::Stop { why: StopWhy::GaveUp, .. }) {
        crate::battery_heat::push_notice("The winter battery warm-up may still be heating. Check the car.".into());
    }
    rt.last_error = Some(e);
    rt.last_failed = Some((action, outcome));
    rt.failed_at = Some(now);
}

/// A heating command went through: the last error is over. The text of a failed
/// stop of `method` (None: of any method, the car is asleep) goes too: it says
/// what is still being tried, or that the heating may still be on. One that
/// gave up on another method stays: that is still for the owner to check.
fn settle_error(rt: &mut Runtime, method: Option<Method>) {
    match rt.last_failed {
        Some((Action::Stop { method: m, .. }, o)) if method.is_none_or(|x| x == m) => {
            if o != Outcome::Refused {
                rt.last_error = None;
            }
        }
        Some((Action::Stop { why: StopWhy::GaveUp, .. }, _)) => return,
        _ => {}
    }
    rt.failed_at = None;
}

/// The error of a stop that gave up, while it is shown: it goes before every
/// state but `heating` (`off` too), as nothing else tells the owner to check
/// the car (E.2 `give_up`).
fn gave_up_error(rt: &Runtime, now: u64) -> Option<&str> {
    let recent = rt.failed_at.is_some_and(|t| now.saturating_sub(t) < ERROR_SHOWN_SECS);
    match rt.last_failed {
        Some((Action::Stop { why: StopWhy::GaveUp, .. }, _)) if recent => rt.last_error.as_deref(),
        _ => None,
    }
}

/// Master off, unpair, a `cancel` naming its id (or `all`), the D.3 stop
/// flag: a test Sentry Mate started ends (S.3); the next pass stops its
/// heating once under the E.2 stop rule. `ids` None: any SM test. A test start
/// still on its way ends too: the test it records is ending from the start (if
/// it has not gone out yet, it does not). So does a test start with no usable
/// answer, which the runner stops anyway.
#[cfg_attr(test, allow(dead_code))] // ProdWarm / ProdSources; the tests use fakes
pub(crate) fn end_sm_tests(ids: Option<&[sentryusb_carlink::encoding::Ulid]>) {
    // S.3 v1.3 (Q111): ending the test this way also holds the automation
    // back for this window occurrence, so it does not start again at once.
    let synced = clock_synced();
    let occurrence = current_settings().occurrence(local_now());
    let now = mono_now();
    let saved = {
        let mut rt = lock(runtime());
        if !end_sm_tests_in(&mut rt, ids, occurrence, synced) {
            return;
        }
        to_save(&rt.control, now)
    };
    write_saved(saved);
    wake_tick();
}

/// [`end_sm_tests`] on a locked runtime. Returns whether any was ended.
fn end_sm_tests_in(rt: &mut Runtime, ids: Option<&[sentryusb_carlink::encoding::Ulid]>, occurrence: Option<i32>, synced: bool) -> bool {
    let Runtime { control, in_flight, stops, .. } = rt;
    let named = |from: TestFrom| from.ended_by(ids);
    let mut recorded = false;
    if let Some(t) = control.test.as_mut().filter(|t| named(t.from)) {
        t.ending = true;
        recorded = true;
    }
    let mut starting = false;
    for e in in_flight.iter_mut().filter(|e| !e.off && e.owner.is_some_and(named)) {
        e.ended = true;
        e.held = true;
        starting = true;
    }
    let unanswered = control.maybes().any(|(_, k)| k.test.is_some_and(named));
    if !(recorded || starting || unanswered) {
        return false;
    }
    *stops += 1;
    // Someone else's test on record (the page's) keeps its re-sends.
    let others = control.test.filter(|_| !recorded).map(|t| t.held_back);
    take_hold_starting(control, occurrence, synced, starting);
    if let (Some(held_back), Some(t)) = (others, control.test.as_mut()) {
        t.held_back = held_back;
    }
    true
}

/// The SM test run on record (its command id), for `cancel`.
#[cfg_attr(test, allow(dead_code))] // ProdWarm / ProdSources; the tests use fakes
pub(crate) fn sm_test_id() -> Option<sentryusb_carlink::encoding::Ulid> {
    sm_test_id_in(&lock(runtime()))
}

fn sm_test_id_in(rt: &Runtime) -> Option<sentryusb_carlink::encoding::Ulid> {
    let on_record = rt.control.test.filter(|_| rt.control.heating.is_some()).map(|t| t.from);
    let unanswered = rt.control.maybes().filter_map(|(_, k)| k.test);
    on_record.into_iter().chain(unanswered).find_map(|from| match from {
        TestFrom::Sm(id) => Some(id),
        TestFrom::PiPage | TestFrom::SmUnknown => None,
    })
}

/// A current reading positively says the car is unplugged.
pub(crate) fn positively_unplugged() -> bool {
    lock(runtime()).plugged_in == Some(false)
}

/// One pass: read the inputs, decide, send at most one command.
async fn tick(shared: &Shared) {
    let settings = lock(&shared.settings).clone();
    // Q116: "synced" is read once, before the time, and used for the whole
    // pass: a clock set between the reads (or during a send) then only waits
    // for the next pass, and nothing from an unsynced time is ever taken
    // for synced.
    let synced = clock_synced();
    let now_unix = unix_now();
    let gate = tokio::fs::read_to_string(crate::auto_update::GATE_PATH).await.ok();
    let now = mono_now();
    let local = local_now();
    let occurrence = settings.occurrence(local);
    // Warm once's bookkeeping only applies in that mode.
    let once_occurrence = occurrence.filter(|_| settings.mode == Mode::Once);
    // v1.3.2 (S.3 `warmup-test-stop`): a start counts as being sent from the
    // lock that decides it until its outcome is recorded below: a Stop taken
    // meanwhile takes the hold and waits for it, and never sees "nothing on
    // record" between the decision and the send. Declared before the turn
    // and the later runtime locks, so it is dropped after them.
    let (state, action, resynced, resend, flight) = {
        let mut rt = lock(runtime());
        // Q116: the first synced pass moves (or ends) a hold or a warm-once
        // "done" saved on an unsynced clock, before anything is decided.
        let resynced = resync_pass(&mut rt.control, synced, occurrence, now);
        let can_live = rt.readings.can_live(now);
        let car = car_state(&rt.readings, can_live, gate.as_deref(), now_unix);
        let inputs = Inputs {
            enabled: settings.enabled,
            configured: settings.configured(),
            method: settings.method,
            mode: settings.mode,
            low_dc: settings.low_dc,
            high_dc: settings.high_dc,
            target_dc: settings.target_dc,
            in_window: occurrence.is_some(),
            occurrence,
            min_c: rt.readings.min_c,
            can_live,
            plug: car.plug,
            out_of_park: car.out_of_park(),
            starts_blocked: crate::carlink::heat::starts_blocked(),
            now,
        };
        let (state, action) = decide(&inputs, &returned_control(&rt));
        // An off the owner asked for is on its way: no start now (the off's
        // return wakes the next pass).
        let off_out = rt.in_flight.iter().any(|e| e.off);
        let action = action.filter(|a| !(off_out && matches!(a, Action::Start(_))));
        // S.5 v1.3 (Q107): `plugged_in` is null unless the reading is current
        // enough for the warm-up to act on (a last-known plug is null).
        rt.plugged_in = match car.plug {
            Plug::Yes => Some(true),
            Plug::Unplugged => Some(false),
            Plug::LastKnown | Plug::Unknown => None,
        };
        rt.plugged_in_source = car.plug_source.filter(|_| rt.plugged_in.is_some());
        rt.gear = car.gear;
        rt.state = Some(if state == State::Heating && action.is_none() && rt.control.heating.is_none() { State::Waiting } else { state });
        if let Some(g) = gate.as_deref() {
            refresh_manual_precon_status(&mut rt, g);
        }
        if rt.gate_refused.is_some() && rt.gate_refused != occurrence {
            rt.gate_refused = None;
        }
        // A Park reading that needed no wake (Sentry Mate's DI_gear or the
        // gate file) lets the heating gate wake the car again (E.2, Q16).
        if matches!(car.gear, Some((Gear::Park, _))) {
            crate::carlink::heat::non_waking_gear(Some(sentryusb_carlink::park::Shift::P), crate::carlink::heat::mono_ms());
        }
        let flight = match action {
            Some(Action::Start(_)) => Some(Sending(begin_start(&mut rt, None))),
            Some(Action::Stop { .. }) => Some(Sending(begin_off(&mut rt, true))),
            Some(Action::MarkDone(_)) | None => None,
        };
        (state, action, resynced, rt.control.heating.is_some(), flight)
    };
    if let Some(saved) = resynced {
        tracing::info!("[winter-precondition] the clock is synced: a hold or warm-once day saved before it now follows the real time");
        write_saved(saved);
    }
    let Some(action) = action else { return };

    if let Action::MarkDone(_) = action {
        tracing::info!("[winter-precondition] the battery is already warm; done until the next window");
        let saved = {
            let mut rt = lock(runtime());
            let once_before = rt.control.once_done;
            after_action(&mut rt.control, action, Outcome::Ok, now);
            note_once_clock(&mut rt.control, once_before, synced);
            to_save(&rt.control, now)
        };
        write_saved(saved);
        return;
    }
    let Some(seq) = flight.as_ref().map(Sending::seq) else { return };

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
    // The turn can have taken a while: the run this was decided for must still
    // be the one on record. A safety stop always goes.
    if !action.is_safety_stop() && !still_wanted(&lock(runtime()), seq) {
        not_wanted(shared, action);
        return;
    }
    if let Some(cmd) = manual_command(action) {
        if !crate::battery_heat::manual_command_needed(cmd, crate::battery_heat::battery_heat_holds_manual()) {
            tracing::info!("[winter-precondition] {} not sent: a battery heat schedule holds manual battery preconditioning", action.verb());
            let mut rt = lock(runtime());
            let was_heating = rt.control.heating.is_some();
            let once_before = rt.control.once_done;
            record(&mut rt.control, action, Outcome::Ok, now, once_occurrence);
            note_once_clock(&mut rt.control, once_before, synced);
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
            let saved = to_save(&rt.control, now);
            drop(rt);
            write_saved(saved);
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
    let mut result = match action {
        Action::Start(m) => {
            use crate::carlink::heat::{HeatKey, StartKind};
            let kind = if resend { StartKind::Resend } else { StartKind::First };
            send_start(m, HeatKey::Window(occurrence.unwrap_or(0)), kind, &|| start_wanted(seq, m)).await
        }
        Action::Stop { method, why } => {
            count_off();
            send_stop(method, &|| why.is_safety() || still_wanted(&lock(runtime()), seq)).await
        }
        Action::MarkDone(_) => return,
    };
    // Neither accepted nor without a usable answer: the start certainly did
    // not run, so its "may be heating" goes again.
    if matches!(action, Action::Start(_)) && !matches!(result, Sent::Done(Ok(_) | Err((Outcome::Unknown, _)))) {
        start_not_run(seq);
    }
    // A re-send of a running heating that its own fresh reads refused (out
    // of Park, or no cable): the heating is still ours, so the safety stop
    // goes out now under the E.2 stop rule, instead of waiting for a slower
    // reading to say so.
    let mut action = action;
    let mut state = state;
    let mut off = None;
    let refused = {
        let mut rt = lock(runtime());
        let stop = refused_resend_stop(action, &result, &rt.control, mono_now());
        if stop.is_some() {
            off = Some(Sending(begin_off(&mut rt, true)));
        }
        stop
    };
    let after_held_start = refused.is_some();
    if let Some((stop @ Action::Stop { method, .. }, stop_state)) = refused {
        tracing::warn!("[winter-precondition] {} refused by its own reads while heating: sending {}", action.verb(), stop.verb());
        action = stop;
        state = stop_state;
        count_off();
        result = send_stop(method, &|| true).await;
    }
    let now = mono_now();
    let mut rt = lock(runtime());
    // An off that did not go well says nothing about heating that ended
    // meanwhile: no error, no rest.
    if let Action::Stop { method, .. } = action
        && matches!(result, Sent::Retry(_) | Sent::GaveUp(_) | Sent::Done(Err(_)))
        && !still_on_record(&rt, off.as_ref().map_or(seq, Sending::seq), method)
    {
        drop(rt);
        not_wanted(shared, action);
        return;
    }
    let mut gave_up = None;
    let result = match result {
        Sent::Done(r) => r,
        // E.2 v1.3.4: nothing is known of the car, so the heating stays on
        // record and the stop is sent again after RETRY_SECS, as any failed one.
        Sent::Retry(e) => Err((Outcome::Failed, e + RUNNER_TRIES_AGAIN)),
        Sent::GaveUp(e) => {
            if let Action::Stop { method, .. } = action {
                action = Action::Stop { method, why: StopWhy::GaveUp };
            }
            gave_up = Some(e);
            Ok(GAVE_UP.to_string())
        }
        Sent::NotWanted => {
            drop(rt);
            not_wanted(shared, action);
            return;
        }
        // A re-send: the reading has already ended every heating on record.
        Sent::Asleep if matches!(action, Action::Start(_)) => {
            tracing::info!("[winter-precondition] {} not sent again: the car is asleep, so the heating has ended", action.verb());
            return;
        }
        Sent::Asleep => {
            tracing::info!("[winter-precondition] {} not sent: the car is asleep, so it is not heating", action.verb());
            // Nothing else is heating either (E.2): an off for a start with no
            // answer can go out while another method's heating is on record.
            if let Action::Stop { method, .. } = action {
                ended_asleep_but(&mut rt.control, Some(method), now);
            }
            if state == State::Heating {
                state = State::Waiting;
            }
            Ok("asleep".to_string())
        }
        Sent::Released => {
            // E.2 stop rule: Climate or Max left on, no longer ours.
            tracing::warn!("[winter-precondition] {} not sent: the car is not in Park; the heating is released", action.verb());
            Ok("released".to_string())
        }
        Sent::Held(why) => {
            // Nothing went out: the gate refused, no wake was allowed, or the
            // BLE was busy. Not an error; tried again after RETRY_SECS.
            tracing::info!("[winter-precondition] {} not sent ({})", action.verb(), why.as_str());
            rt.control.hold_until = Some(now + RETRY_SECS);
            rt.state = Some(match why {
                NotSentWhy::NotInPark | NotSentWhy::GearUnknown => State::NotInPark,
                NotSentWhy::Unplugged => State::Unplugged,
                _ => State::Waiting,
            });
            rt.gate_refused = matches!(why, NotSentWhy::NotInPark | NotSentWhy::GearUnknown).then_some(occurrence).flatten();
            return;
        }
    };
    if matches!(action, Action::Stop { why: StopWhy::NotInPark | StopWhy::Unplugged, .. }) && rt.control.on_record() {
        // A safety stop that fails: no new start for a while.
        rt.control.hold_until = Some(now + RETRY_SECS);
    }
    if matches!(action, Action::Start(_)) {
        rt.gate_refused = None;
    }
    let was_heating = rt.control.heating.is_some();
    let outcome = match &result {
        Ok(_) => Outcome::Ok,
        Err((outcome, _)) => *outcome,
    };
    let once_before = rt.control.once_done;
    record(&mut rt.control, action, outcome, now, once_occurrence);
    if after_held_start {
        // The stop that followed a start its own reads refused: no new start
        // for a while, whatever came of the stop. The readings decided on may
        // still be the old ones, so the next pass would only be refused again.
        rt.control.hold_until = Some(now + RETRY_SECS);
    }
    if matches!((action, &result), (Action::Start(_), Err((_, e))) if e.ends_with(crate::carlink::heat::NOT_SAVED)) {
        // Only the Pi's storage is in the way: the next start waits, no stop.
        rt.control.unsaved_until = rt.control.hold_until.take();
    }
    note_once_clock(&mut rt.control, once_before, synced);
    publish_manual_hold(&rt.control);
    rt.last_action = Some(match &result {
        Ok(s) if s == "released" || s == "asleep" || s == GAVE_UP => s.clone(),
        _ => action.verb().to_string(),
    });
    rt.last_action_at = Some(unix_now());
    match &rt.control.heating {
        Some(_) if !was_heating => rt.heating_since_unix = Some(unix_now()),
        None => rt.heating_since_unix = None,
        _ => {}
    }
    let saved = to_save(&rt.control, now);
    let cooldown = matches!(action, Action::Stop { why, .. } if why.is_capped());
    match result {
        Ok(s) => {
            let method = match action {
                Action::Start(m) | Action::Stop { method: m, .. } if s != "asleep" => Some(m),
                _ => None,
            };
            settle_error(&mut rt, method);
            rt.state = Some(match action {
                Action::Start(_) => State::Heating,
                _ if cooldown => State::Cooldown,
                _ => state,
            });
            if let Some(e) = gave_up {
                note_failed(&mut rt, action, Outcome::Failed, e, now);
            }
            drop(rt);
            write_saved(saved);
            // After a stop the rules may want something else right away
            // (the new method after a method change).
            if matches!(action, Action::Stop { .. }) {
                shared.wake.notify_one();
            }
        }
        Err((outcome, e)) => {
            note_failed(&mut rt, action, outcome, e, now);
            if outcome == Outcome::Refused && matches!(action, Action::Stop { .. }) {
                // Counted as stopped: save that, and let the rules go on.
                rt.state = Some(if cooldown { State::Cooldown } else { state });
                drop(rt);
                write_saved(saved);
                shared.wake.notify_one();
            }
            // A failed stop (a safety stop included) stays on record and is
            // retried by a pass after RETRY_SECS; the 30 s tick guarantees one.
        }
    }
}

/// What the rules decide on: the record without the "may be heating" of starts
/// still on their way, which have not failed yet.
fn returned_control(rt: &Runtime) -> Control {
    let mut control = rt.control;
    for (method, _) in rt.in_flight.iter().filter_map(|e| e.marked) {
        *control.maybe_mut(method) = None;
    }
    control
}

/// A start re-sent while heating (or while an earlier start had no usable
/// answer) that its own fresh reads refused because the car is positively out
/// of Park or unplugged: the safety stop for that method (E.2 stop rule), and
/// the state to show. Not while the car's last refusal of that off keeps the
/// next one back ([`Maybe::off_after`]).
fn refused_resend_stop(action: Action, sent: &Sent, c: &Control, now: u64) -> Option<(Action, State)> {
    let (Action::Start(m), Sent::Held(why)) = (action, sent) else { return None };
    let unanswered = c.maybe(m).filter(|k| k.off_after.is_none_or(|t| now >= t));
    let method = c.heating.map(|h| h.method).or(unanswered.map(|_| m))?;
    match why {
        NotSentWhy::NotInPark => Some((Action::Stop { method, why: StopWhy::NotInPark }, State::NotInPark)),
        NotSentWhy::Unplugged => Some((Action::Stop { method, why: StopWhy::Unplugged }, State::Unplugged)),
        // Unknown gear, no wake, busy, blocked: nothing positive to act on.
        NotSentWhy::GearUnknown | NotSentWhy::NoWake | NotSentWhy::Busy | NotSentWhy::Blocked => None,
    }
}

/// A command whose reason is gone ([`still_wanted`], [`still_on_record`]):
/// nothing is wrong and nothing is recorded. The rules look again at once for a stop (the run on record
/// now may need its own).
fn not_wanted(shared: &Shared, action: Action) {
    tracing::info!("[winter-precondition] {}: no longer wanted", action.verb());
    {
        let mut rt = lock(runtime());
        if rt.state == Some(State::Heating) && rt.control.heating.is_none() {
            rt.state = Some(State::Waiting);
        }
    }
    if matches!(action, Action::Stop { .. }) {
        shared.wake.notify_one();
    }
}

/// Start the MQTT client and the control loop. Not used in --dev.
/// P4.4: an older config's float °F keys become deci-°C keys, written once
/// (idempotent: a restored backup migrates again at the next start).
fn migrate_config() {
    let path = sentryusb_config::find_config_path();
    let Ok((mut active, _)) = sentryusb_config::parse_file(path) else { return };
    if !Settings::needs_migration(&active) {
        return;
    }
    let s = Settings::from_config(&active);
    s.write_to(&mut active);
    // The config is on the read-only root: writable only for the write.
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
    match sentryusb_config::write_file(path, &active) {
        Ok(()) => tracing::info!("[winter-precondition] temperatures migrated to deci-°C"),
        Err(e) => tracing::warn!("[winter-precondition] could not migrate the temperatures: {e}"),
    }
}

pub fn spawn() {
    migrate_config();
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
/// The warm-up's live state for the signed status (S.5 `warmup`, P4.9), in
/// the Pi's own words; `carlink::warmup` maps it to the wire.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LiveWarm {
    /// The wire state (see `wire_state`).
    pub(crate) state: State,
    /// The method of heating that is ours (only while heating).
    pub(crate) how: Option<How>,
    /// Fixed text plus the car's own words, only with `State::Error`.
    pub(crate) msg: Option<String>,
    pub(crate) pack_min_c: Option<f64>,
    pub(crate) pack_max_c: Option<f64>,
    /// Seconds since the pack reading arrived.
    pub(crate) reading_age_s: Option<u64>,
    pub(crate) in_window: bool,
    pub(crate) plugged_in: Option<bool>,
    /// A tracked test run is going (S.5 `test`).
    pub(crate) test: bool,
    /// A Stop holds automatic heating back until the next window (S.5 `held`).
    pub(crate) held: bool,
}

impl State {
    /// The S.5 wire word (`not_in_park`, …).
    pub(crate) fn wire(self) -> &'static str {
        match self {
            State::NotConfigured => "not_configured",
            State::NoData => "no_data",
            State::NotInPark => "not_in_park",
            State::OutsideWindow => "outside_window",
            s => s.as_str(),
        }
    }
}

/// The state the page shows before errors (the last pass, corrected for a
/// settings change since).
fn base_state(rt: &Runtime, in_window: bool, done_for_today: bool) -> State {
    match rt.state.unwrap_or(State::NoData) {
        // Outside the window nothing starts; heating still on record
        // is being stopped, which the last pass already shows.
        _ if !in_window && rt.control.heating.is_none() => State::OutsideWindow,
        // The window was just widened: the next pass says what now.
        State::OutsideWindow if in_window => State::NoData,
        // A new occurrence (or a mode change) since the last pass.
        State::Done if !done_for_today && rt.control.heating.is_none() => State::NoData,
        s => s,
    }
}

/// Warm once is done for the window occurrence now (Q116: or a "done" saved
/// on an unsynced clock holds it until the clock syncs).
fn done_for_today(settings: &Settings, c: &Control, occurrence: Option<i32>) -> bool {
    settings.mode == Mode::Once && occurrence.is_some() && (c.once_unsynced || c.once_done == occurrence)
}

/// The S.5 rules (P4.9): `heating` whenever heating is ours; a broker that is
/// not usable is `not_configured` (the broker is never part of `wu`, S.3); a
/// start the E.2 gate refused shows `not_in_park` for that occurrence; `error`
/// only for a failed or refused heating command, with fixed text plus the
/// car's words (never helper output, the broker URL or a path). The error of a
/// stop that gave up goes before all but `heating` ([`gave_up_error`]).
fn wire_state(settings: &Settings, rt: &Runtime, now: u64, local: LocalTime) -> (State, Option<String>) {
    let occurrence = settings.occurrence(local);
    let in_window = occurrence.is_some();
    let done_for_today = done_for_today(settings, &rt.control, occurrence);
    if rt.control.heating.is_some() {
        return (State::Heating, None);
    }
    if let Some(e) = gave_up_error(rt, now) {
        return (State::Error, Some(e.to_string()));
    }
    if !settings.enabled {
        return (State::Off, None);
    }
    // S.5: `heating` only while heating is ours (it carries `how`); a pass
    // that has not run since the heating ended may still say Heating.
    let not_heating = |s: State| if s == State::Heating { State::Waiting } else { s };
    if !settings.configured() || rt.mqtt == MqttState::Error {
        return (State::NotConfigured, None);
    }
    if in_window && rt.gate_refused.is_some() && rt.gate_refused == occurrence {
        return (State::NotInPark, None);
    }
    if rt.failed_at.is_some_and(|t| now.saturating_sub(t) < ERROR_SHOWN_SECS) {
        let msg = match (rt.last_failed, &rt.last_error) {
            // "The car refused to <do it>: <the car's words>", built in `carlink::heat`.
            (Some((_, Outcome::Refused)), Some(e)) if e.starts_with("The car refused ") => e.clone(),
            // Not the car's doing: the owner has to free the Pi's storage.
            (Some((Action::Start(_), _)), Some(e)) if e.ends_with(crate::carlink::heat::NOT_SAVED) => e.clone(),
            (Some((Action::Start(m), o)), _) => m.ask(true).outcome(o),
            (Some((Action::Stop { method, .. }, o)), _) => method.ask(false).outcome(o),
            _ => "The car did not answer".to_string(),
        };
        let msg = sentryusb_carlink::encoding::sanitise_name(&msg, 200).unwrap_or_else(|| "The car did not answer".into());
        return (State::Error, Some(msg));
    }
    (not_heating(base_state(rt, in_window, done_for_today)), None)
}

/// The live warm-up for the status (`carlink::warmup`). Reads only memory.
pub(crate) fn live_warm() -> LiveWarm {
    let settings = match SHARED.get() {
        Some(sh) => lock(&sh.settings).clone(),
        None => Settings::default(),
    };
    let now = mono_now();
    let local = local_now();
    let rt = lock(runtime());
    let (state, msg) = wire_state(&settings, &rt, now, local);
    let can_live = rt.readings.can_live(now);
    LiveWarm {
        state,
        how: rt.control.heating.map(|h| h.method.how()).filter(|_| state == State::Heating),
        msg,
        pack_min_c: rt.readings.min_c.filter(|_| can_live),
        pack_max_c: rt.readings.max_c.filter(|_| can_live),
        reading_age_s: rt.readings.temp_at.filter(|_| can_live && rt.readings.min_c.is_some()).map(|t| now.saturating_sub(t)),
        in_window: settings.occurrence(local).is_some(),
        plugged_in: rt.plugged_in,
        test: rt.control.test.is_some() && rt.control.heating.is_some(),
        held: stop_holds(&rt.control, settings.occurrence(local)),
    }
}

fn status_body(settings: &Settings, rt: &Runtime, now: u64, local: LocalTime) -> serde_json::Value {
    let occurrence = settings.occurrence(local);
    let in_window = occurrence.is_some();
    let done_for_today = done_for_today(settings, &rt.control, occurrence);
    let state = if rt.control.heating.is_none() && gave_up_error(rt, now).is_some() {
        State::Error
    } else if !settings.enabled {
        State::Off
    } else if !settings.configured() {
        State::NotConfigured
    } else {
        // Only heating on record is shown as heating: a start on its way, or
        // one with no usable answer, is not.
        let base = match base_state(rt, in_window, done_for_today) {
            State::Heating if rt.control.heating.is_none() => State::Waiting,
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
        // P4.10: the tracked test run ("pi": the page's Test now, "sentry-mate").
        "test": rt.control.test.is_some() && rt.control.heating.is_some(),
        "testFrom": rt.control.test.map(|t| t.from.saved().0),
        // A start had no usable answer: the car may be heating with it. The
        // Pi tries again or sends the off itself.
        "maybeHeating": returned_control(rt).maybes().next().map(|(m, _)| m.as_str()),
        // Q111: "Stopped until the next window".
        "held": stop_holds(&rt.control, occurrence),
        // Q116: a hold taken on an unsynced clock lasts until it syncs.
        "heldUntilClockSet": rt.control.stopped_unsynced,
        "testEndsInSecs": rt.control.heating.zip(rt.control.test).map(|(h, t)| test_ends_at(h, t).saturating_sub(now)),
        "lastAction": rt.last_action,
        "lastActionAt": rt.last_action_at,
        "lastError": rt.last_error,
        // Car-reported manual battery preconditioning status (Idle /
        // Heating / KeepHot) from telemetry reads after the last manual
        // start, and when it was read (unix s).
        "manualPreconStatus": rt.manual_precon_status,
        "manualPreconStatusAt": rt.manual_precon_status_at,
    })
}

fn full_body(settings: &Settings) -> serde_json::Value {
    // Before the runtime's lock: the store's lock is always taken first.
    let sync = crate::carlink::sched_view();
    let rt = lock(runtime());
    json!({
        "settings": settings.body(),
        "status": status_body(settings, &rt, mono_now(), local_now()),
        // Piece 4: how the `wu` item is shared with Sentry Mate (P4.12).
        "sync": sync,
    })
}

/// GET /api/winter-precondition
pub async fn get() -> (StatusCode, Json<serde_json::Value>) {
    match tokio::task::spawn_blocking(load_settings).await {
        Ok(settings) => (StatusCode::OK, Json(full_body(&settings))),
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("config task failed: {e}")),
    }
}

const PLUG_IN_FIRST: &str = "Plug in the car first";

/// The page's Stop waits at most this long for a start that is being sent
/// (v1.3.2), and its Test now for an off (and the shared manual turn); then
/// they answer without sending anything.
const PAGE_WAIT: Duration = Duration::from_secs(45);
const START_STILL_SENDING: &str =
    "A start is still being sent to the car. Automatic heating is held back. Press Stop heating again in a moment.";
/// [`START_STILL_SENDING`] when no hold was taken (outside the window on a
/// synced clock there is no occurrence to hold).
const START_STILL_SENDING_NO_HOLD: &str = "A start is still being sent to the car. Press Stop heating again in a moment.";
const STOP_STILL_SENDING: &str = "A stop is still being sent to the car. Nothing was started. Try again in a moment.";
const HEAT_BUSY: &str = "Another heating command is still being sent to the car. Nothing was started. Try again in a moment.";
const NO_LONGER_WANTED: &str = "Not sent: the heating changed meanwhile";

/// A page start with no usable answer.
fn start_no_answer(m: Method) -> String {
    format!("{}. The Pi now sends a stop to be safe.", m.ask(true).outcome(Outcome::Unknown))
}

type Answer = (StatusCode, Json<serde_json::Value>);

/// POST /api/winter-precondition/test: the tracked test run (P4.10), the
/// same run as Sentry Mate's `warmup-test-start`/`-stop`. Body:
/// `{"action":"start"|"stop","method"?:"manual"|"climate"|"max"}` (method
/// defaults to the saved one). A start heats now whatever the window, mode,
/// temperature or the on switch, through the E.2 gate; it is tracked and
/// ends by the test's rules (stop temperature, 30 min, unplug, leaving P).
/// Stop ends the warm-up's own heating (test or automatic).
pub async fn test(
    axum::extract::State(state): axum::extract::State<crate::router::AppState>,
    Json(body): Json<serde_json::Value>,
) -> Answer {
    page_command(&body, async move { crate::schedules::ble_ready(&state).await }).await
}

/// [`test`] for its body. `ready`: the Bluetooth check.
async fn page_command(body: &serde_json::Value, ready: impl std::future::Future<Output = Result<(), Answer>> + Send + 'static) -> Answer {
    let (start, method) = match parse_test(body) {
        Ok(v) => v,
        Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &e),
    };
    detached(async move { if start { page_start(method, ready).await } else { page_stop(method, ready).await } }).await
}

/// Run a page command to its end whatever the client does. The server drops a
/// handler when its connection closes (a closed page, a lost Wi-Fi), and then
/// a Stop's off would never go out, or a start would lose its record after its
/// frame was written; a spawned task goes on.
async fn detached(work: impl std::future::Future<Output = Answer> + Send + 'static) -> Answer {
    match tokio::spawn(work).await {
        Ok(answer) => answer,
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("heating task failed: {e}")),
    }
}

fn page_ok(verb: &str, msg: &str, already: bool) -> Answer {
    (StatusCode::OK, Json(json!({ "ok": true, "verb": verb, "already": already, "message": msg })))
}

/// The page's Test now. `ready`: the Bluetooth check.
async fn page_start(method: Option<Method>, ready: impl std::future::Future<Output = Result<(), Answer>>) -> Answer {
    if let Err(e) = ready.await {
        return e;
    }
    // S.3 / I.9: a test start is refused when a current reading positively
    // says unplugged (the start's own GVD.Charge read checks again).
    if positively_unplugged() {
        return crate::json_error(StatusCode::CONFLICT, PLUG_IN_FIRST);
    }
    // v1.3.2: being sent from before the start is decided until its
    // outcome is recorded (a Stop meanwhile takes the hold and waits for
    // it); every path that sends nothing drops it on return.
    let sending = start_in_flight(TestFrom::PiPage);
    let seq = sending.seq();
    let until = tokio::time::Instant::now() + PAGE_WAIT;
    let left = || until.saturating_duration_since(tokio::time::Instant::now());
    // The shared manual turn: taken once the plan needs it, then the plan is
    // made again under it (battery heat may have begun or ended meanwhile).
    let mut turn = None;
    let (m, sent) = loop {
        // An off on its way goes first, or it would end the test it finds. The
        // turn is never held while waiting (that off may need it): with the
        // turn the plan looks, and `Wait` gives it back.
        if turn.is_none() && !wait_clear(seq, left()).await {
            return crate::json_error(StatusCode::CONFLICT, STOP_STILL_SENDING);
        }
        let plan = match tokio::task::spawn_blocking(move || plan_test_start(method, TestFrom::PiPage, seq, &|| false)).await {
            Ok(p) => p,
            Err(e) => return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("config task failed: {e}")),
        };
        match plan {
            TestPlan::AlreadyAuto => return page_ok("test", "The warm-up is already heating; it stays automatic", true),
            TestPlan::AdoptedHeld => {
                return page_ok("test", "Heating was already on, so nothing was sent. It now runs as a test and stops by itself within 30 minutes", true);
            }
            TestPlan::RestartedHeld => {
                return page_ok("test", "A test was already on, so nothing was sent. It starts over now and stops by itself within 30 minutes", true);
            }
            TestPlan::AlreadyTest => return page_ok("test", "A test is already running", true),
            TestPlan::Wait => turn = None,
            TestPlan::Cancelled => return crate::json_error(StatusCode::CONFLICT, NO_LONGER_WANTED),
            TestPlan::Join | TestPlan::Start(Method::Manual) if turn.is_none() => {
                turn = crate::battery_heat::try_manual_turn(left()).await;
                if turn.is_none() {
                    return crate::json_error(StatusCode::CONFLICT, HEAT_BUSY);
                }
            }
            TestPlan::Join => {
                test_started(TestFrom::PiPage, Method::Manual, true, Some(seq));
                return page_ok("test", "A battery heat schedule is already heating; the test joined it", true);
            }
            TestPlan::Start(m) => {
                // P4.11: the start passes the E.2 gate on fresh reads.
                use crate::carlink::heat::{HeatKey, StartKind};
                let sent = send_start(m, HeatKey::Test(0), StartKind::First, &|| start_wanted(seq, m)).await;
                if !matches!(sent, Sent::NotWanted) || left().is_zero() {
                    break (m, sent);
                }
                // Nothing went out: a cancel, or other heating went on record
                // since the plan. The plan made again says which.
                start_not_run(seq);
            }
        }
    };
    let answer = match sent {
        Sent::Done(Ok(_)) => {
            test_started(TestFrom::PiPage, m, false, Some(seq));
            test_reply(m, true, sent)
        }
        // It may be heating: the mark stays, and the runner sends the off once
        // this start is off the list.
        Sent::Done(Err((Outcome::Unknown, _))) => crate::json_error(StatusCode::BAD_GATEWAY, &start_no_answer(m)),
        _ => {
            start_not_run(seq);
            match sent {
                Sent::Held(NotSentWhy::Unplugged) => crate::json_error(StatusCode::CONFLICT, PLUG_IN_FIRST),
                sent => test_reply(m, true, sent),
            }
        }
    };
    drop(turn);
    drop(sending);
    answer
}

/// The page's Stop. `ready`: the Bluetooth check.
async fn page_stop(method: Option<Method>, ready: impl std::future::Future<Output = Result<(), Answer>>) -> Answer {
    // S.3 v1.3 (Q111): the hold of a Stop is taken at the click, before the
    // Bluetooth check and before anything is read or sent; it stays whatever
    // happens next. From here on the off counts as on its way, so a later
    // "Start heating" waits for it.
    let (off, held) = stop_in_flight();
    // v1.3.2: a start being sent (automatic or a test) is heating on
    // record: wait for it to return, then go on with the normal stop.
    if !wait_clear(off.seq(), PAGE_WAIT).await {
        return crate::json_error(StatusCode::CONFLICT, if held { START_STILL_SENDING } else { START_STILL_SENDING_NO_HOLD });
    }
    if let Err(e) = ready.await {
        return e;
    }
    let mut turn = None;
    let m = loop {
        match (plan_test_stop(), method) {
            // The shared-manual rule is looked at under the turn (the runners
            // take it too), then the plan is made again.
            (StopPlan::Shared(_) | StopPlan::Stop(Method::Manual), _) if turn.is_none() => {
                turn = Some(crate::battery_heat::manual_turn().await);
            }
            (StopPlan::Shared(m), _) => {
                stopped_by_request(m);
                return page_ok(m.stop_verb(), "Heating continues for a battery heat schedule", false);
            }
            (StopPlan::Stop(m), _) => break m,
            // Not the warm-up's heating: a stop by hand with the method picked
            // (as the page always could); nothing on record changes.
            (StopPlan::NotHeating, Some(m)) => {
                drop(turn);
                return test_reply(m, false, send_stop(m, &|| true).await);
            }
            (StopPlan::NotHeating, None) => return page_ok("test", "The warm-up is not heating", true),
        }
    };
    // P4.11: the stop follows `park::heat_stop` (never wakes the car).
    let sent = send_stop(m, &|| true).await;
    match sent {
        Sent::Done(Ok(_)) | Sent::Released => stopped_by_request(m),
        Sent::Done(Err((Outcome::Refused, _))) => stop_refused(m),
        Sent::Asleep => {
            heating_ended_asleep();
        }
        Sent::GaveUp(ref e) => ended_by_request(m, Some(e.clone())),
        // Not stopped (`Retry` included): the heating stays on record with all
        // its end rules, and the hold keeps automatic starts back.
        _ => {}
    }
    test_reply(m, false, sent)
}

fn test_reply(m: Method, on: bool, sent: Sent) -> (StatusCode, Json<serde_json::Value>) {
    let (verb, words) = (if on { m.start_verb() } else { m.stop_verb() }, m.ask(on).words());
    match sent {
        Sent::Done(Ok(_)) => (StatusCode::OK, Json(serde_json::json!({ "ok": true, "verb": verb, "message": format!("The car accepted the command to {words}") }))),
        Sent::Done(Err((outcome, msg))) => {
            let code = if outcome == Outcome::Refused { StatusCode::CONFLICT } else { StatusCode::BAD_GATEWAY };
            crate::json_error(code, &msg)
        }
        Sent::Asleep => (StatusCode::OK, Json(serde_json::json!({
            "ok": true, "verb": verb, "asleep": true,
            "message": "Nothing sent: the car is asleep, so it is not heating",
        }))),
        Sent::Released => (StatusCode::OK, Json(serde_json::json!({
            "ok": true, "verb": verb, "released": true,
            "message": "Not sent: the car is not in Park, so climate is left on (stop it in the car)",
        }))),
        Sent::Retry(e) => crate::json_error(StatusCode::BAD_GATEWAY, &(e + PRESS_AGAIN)),
        Sent::GaveUp(e) => crate::json_error(StatusCode::BAD_GATEWAY, &e),
        Sent::NotWanted => crate::json_error(StatusCode::CONFLICT, NO_LONGER_WANTED),
        Sent::Held(why) => crate::json_error(StatusCode::CONFLICT, &format!("The command to {words} was not sent: {}", why.as_str())),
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

/// Sentry Mate's `warmup-set` (S.3, P4.8), run by the schedule store under
/// its lock: the nine `wu` fields replace the saved ones (the broker settings
/// are kept), written to `sentryusb.conf` (fsync), then the running warm-up
/// follows. `Err`: nothing written.
#[cfg_attr(test, allow(dead_code))] // ProdWarm / ProdSources; the tests use fakes
pub(crate) fn apply_warmup_set(body: &sentryusb_carlink::payload::ItemBody) -> Result<(), String> {
    let path = sentryusb_config::find_config_path();
    let (mut active, _) = sentryusb_config::parse_file(path).map_err(|e| format!("{e}"))?;
    let (s, on) = warmup_set_settings(Settings::from_config(&active), body)?;
    s.write_to(&mut active);
    {
        // The config is on the read-only root: writable only for the write.
        let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
        sentryusb_config::write_file(path, &active).map_err(|e| format!("{e}"))?;
    }
    reconfigure(s);
    // Q120: `on:false` and then `on:true` ends what was saved on an
    // unsynced clock; a plain `warmup-set` that keeps it on does not.
    if on {
        warmup_switched_on();
    }
    Ok(())
}

/// The settings a `warmup-set` gives (the nine `wu` fields over `s`, checked),
/// and whether it switches the warm-up on (Q120, [`switched_on`]).
fn warmup_set_settings(mut s: Settings, body: &sentryusb_carlink::payload::ItemBody) -> Result<(Settings, bool), String> {
    use sentryusb_carlink::payload::{ItemBody, WarmupMode};
    let ItemBody::Warmup { on, mode, low_dc, high_dc, target_dc, how, start, end, days } = body else {
        return Err("not a warm-up item".into());
    };
    let was_on = s.enabled;
    s.enabled = *on;
    s.mode = match mode {
        WarmupMode::Range => Mode::Range,
        WarmupMode::Once => Mode::Once,
    };
    s.low_dc = *low_dc;
    s.high_dc = *high_dc;
    s.target_dc = *target_dc;
    s.method = Method::from_how(*how);
    s.window_start = *start;
    s.window_end = *end;
    s.window_days = *days;
    s.validate_wu()?;
    Ok((s, switched_on(was_on, *on)))
}

/// The settings a save of the Pi page gives, and whether it switches the
/// warm-up on (Q120, [`switched_on`]).
fn page_save_settings(before: Settings, update: SettingsUpdate) -> Result<(Settings, bool), String> {
    let was_on = before.enabled;
    let s = apply_update(before, update)?;
    let on = switched_on(was_on, s.enabled);
    Ok((s, on))
}

/// What a save answers: the page's data, and `holdLifted` when the save ended a
/// hold (Q122), so the page can say "Heating may start now".
fn saved_body(settings: &Settings, lifted: bool) -> serde_json::Value {
    let mut body = full_body(settings);
    body["holdLifted"] = json!(lifted);
    body
}

pub async fn put(Json(body): Json<serde_json::Value>) -> (StatusCode, Json<serde_json::Value>) {
    let update = match parse_update(body) {
        Ok(u) => u,
        Err(e) => return crate::json_error(StatusCode::BAD_REQUEST, &e),
    };
    let result = tokio::task::spawn_blocking(move || -> Result<(Settings, bool), (StatusCode, String)> {
        let write = || -> Result<(Settings, bool), (StatusCode, String)> {
            let path = sentryusb_config::find_config_path();
            let (mut active, _) = sentryusb_config::parse_file(path)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            let (settings, on) =
                page_save_settings(Settings::from_config(&active), update).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            settings.write_to(&mut active);
            {
                // The config is on the read-only root: writable only for the write.
                let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
                sentryusb_config::write_file(path, &active).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            }
            // The running warm-up (and the `wu` item the store reads) follow at once.
            reconfigure(settings.clone());
            // Q120: switching it off and then on ends what was saved on an
            // unsynced clock; a plain save (still on) does not.
            let lifted = on && warmup_switched_on();
            Ok((settings, lifted))
        };
        // Recorded at once as one `pi` version of the `wu` item (only when a
        // `wu` field changed: the broker settings are not part of it).
        match crate::carlink::sched_store() {
            Some(store) => store.pi_change(sentryusb_carlink::payload::Origin::Pi, crate::carlink::wall_ms(), write).map(|(s, _)| s),
            None => write(),
        }
    })
    .await;
    match result {
        Ok(Ok((settings, lifted))) => (StatusCode::OK, Json(saved_body(&settings, lifted))),
        Ok(Err((status, e))) => crate::json_error(status, &e),
        Err(e) => crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("config task failed: {e}")),
    }
}

/// The process-wide warm-up and battery-heat state for one test at a time,
/// empty, with a cold, plugged-in, parked car in the readings. Hold the guard
/// for the whole test.
#[cfg(test)]
pub(crate) async fn test_runtime() -> tokio::sync::MutexGuard<'static, ()> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let g = ONE.lock().await;
    let now = mono_now();
    let mut r = Readings::default();
    let mut say = |topic: &str, v: serde_json::Value, at: u64| {
        r.on_message("sentrymate", &format!("sentrymate/{topic}"), v.to_string().as_bytes(), at);
    };
    say("status", json!({"source": "mcu", "totalFrames": 100}), now - 10);
    say("status", json!({"source": "mcu", "totalFrames": 200}), now);
    say("json/BMSminPackTemperature", json!({"value": -5.0}), now);
    say("json/CP_chargeCablePresent", json!({"value": 1}), now);
    say("json/CP_chargeCableState", json!({"value": 2}), now);
    say("json/DI_gear", json!({"value": 1}), now);
    *lock(runtime()) = Runtime { readings: r, ..Runtime::default() };
    crate::battery_heat::set_winter_holds_manual(false);
    test_disk_full(false);
    g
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
            "enabled": false, "mode": "range", "lowF": 40, "highF": 70, "targetF": 60,
            "lowDc": 44, "highDc": 211, "targetDc": 156, "method": "manual",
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
        assert_eq!(c[K_LOW_DC], "17");
        assert_eq!(c[K_HIGH_DC], "186");
        // The °F keys stay readable by a build from before piece 4, and
        // convert back to exactly the same deci-°C.
        for (k, dc) in [(K_LOW, 17), (K_HIGH, 186)] {
            let f: f64 = c[k].parse().unwrap();
            assert_eq!(sentryusb_carlink::sched::dc_from_f_float(f), Some(dc), "{k}");
        }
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
        // Q10: the gap is 27 deci-°C (S.3), so 33/38 °F is accepted.
        assert!(!ok(json!({"lowF": 40, "highF": 44.5})));
        assert!(ok(json!({"lowF": 40, "highF": 44.9})));
        assert!(ok(json!({"lowF": 33, "highF": 38})));
        assert!(ok(json!({"lowDc": 0, "highDc": 27})));
        assert!(!ok(json!({"lowDc": 0, "highDc": 26})));
        assert!(!ok(json!({"lowDc": -290})) && !ok(json!({"highDc": 379})) && !ok(json!({"targetDc": -1})));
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
        assert_eq!((s.low_dc, s.method, s.window_days), (44, Method::Manual, 127));
        // A window that can't be (same start and end) turns it off.
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_WINDOW_START, "300"), (K_WINDOW_END, "300")]));
        assert!(!s.enabled);
        // An impossible combination turns the feature off instead of acting on it.
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_LOW, "60"), (K_HIGH, "62")]));
        assert!(!s.enabled);
        // No broker (or one that is not usable): the switch stays as saved,
        // shown as not configured, and nothing can heat (S.5, Q12).
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true")]));
        assert!(s.enabled && !s.configured());
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtt://plain")]));
        assert!(s.enabled && !s.configured());
    }

    /// `warmup-set` checks only the `wu` fields: a broker setting the current
    /// rules reject never refuses it (Q12: `on:false` is always accepted).
    #[test]
    fn warmup_set_checks_only_the_wu_fields() {
        let mut s = Settings::from_config(&conf(&[(K_URL, "mqtt://plain"), (K_PREFIX, "/bad/")]));
        assert!(s.validate().is_err(), "the page's save checks the broker");
        assert_eq!(s.validate_wu(), Ok(()));
        s.high_dc = s.low_dc + 26;
        assert!(s.validate_wu().is_err());
    }

    /// Q120 on both save paths: only a save that switches the warm-up on (it
    /// was off) counts as "off and then on"; a plain save does not.
    #[test]
    fn q120_only_a_save_that_switches_the_warm_up_on_counts() {
        use sentryusb_carlink::payload::{How, ItemBody, WarmupMode};
        let wu = |on| ItemBody::Warmup {
            on,
            mode: WarmupMode::Range,
            low_dc: 44,
            high_dc: 211,
            target_dc: 156,
            how: How::Climate,
            start: 300,
            end: 480,
            days: 127,
        };
        let off = Settings { mqtt_url: "mqtts://broker.lan".into(), ..Settings::default() };
        let on = Settings { enabled: true, ..off.clone() };
        // `warmup-set`: on:false then on:true counts; on:true again does not.
        let (s, switched) = warmup_set_settings(off.clone(), &wu(true)).unwrap();
        assert!(s.enabled && switched);
        assert!(!warmup_set_settings(on.clone(), &wu(true)).unwrap().1, "a plain warmup-set, still on");
        assert!(!warmup_set_settings(on.clone(), &wu(false)).unwrap().1);
        assert!(!warmup_set_settings(off.clone(), &wu(false)).unwrap().1);
        // The page's save: the same.
        let upd = |v: serde_json::Value| serde_json::from_value::<SettingsUpdate>(v).unwrap();
        let (s, switched) = page_save_settings(off.clone(), upd(json!({ "enabled": true }))).unwrap();
        assert!(s.enabled && switched);
        assert!(!page_save_settings(on.clone(), upd(json!({ "enabled": true, "method": "max" }))).unwrap().1, "a plain save");
        assert!(!page_save_settings(on.clone(), upd(json!({ "method": "max" }))).unwrap().1);
        assert!(!page_save_settings(on, upd(json!({ "enabled": false }))).unwrap().1);
        assert!(!page_save_settings(off, upd(json!({ "method": "max" }))).unwrap().1);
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
            low_dc: 44,
            high_dc: 211,
            target_dc: 156,
            in_window: true,
            occurrence: Some(OCC),
            min_c: Some(10.0),
            can_live: true,
            plug: Plug::Yes,
            out_of_park: false,
            starts_blocked: false,
            now,
        }
    }

    /// The hold of a Stop with no start being sent.
    fn take_hold(c: &mut Control, occurrence: Option<i32>, clock_synced: bool) -> bool {
        take_hold_starting(c, occurrence, clock_synced, false)
    }

    /// A Stop on a runtime of the test's own: its off begins, takes the hold,
    /// and is over.
    fn stop_on(rt: &mut Runtime, occurrence: Option<i32>, synced: bool) -> bool {
        let off = begin_off(rt, false);
        let held = hold_in(rt, off, occurrence, synced);
        end_sending(rt, off);
        held
    }

    fn held_while_sent(rt: &Runtime, seq: u64) -> bool {
        sending(rt, seq).is_some_and(|e| e.held)
    }

    const PAGE: Option<TestFrom> = Some(TestFrom::PiPage);
    const NO_CANCEL: &dyn Fn() -> bool = &|| false;
    /// No start of this number is on its way (plans that send nothing).
    const NO_SEQ: u64 = u64::MAX;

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

    /// P4.10: a test run heats whatever the window, mode or the on switch;
    /// it ends at the saved mode's stop temperature on a live reading, after
    /// 30 min, on unplug and on leaving P (those two by the safeguards), and
    /// when ended from outside. Its end clears the test.
    #[test]
    fn a_test_ends_at_high_dc_or_target_dc_after_30_min_on_unplug_on_leaving_p_and_from_outside() {
        let t0 = 10_000;
        let test = |ending| Control { test: Some(TestRun { since: t0, from: TestFrom::PiPage, ending, held_back: false }), ..heating(Method::Climate, t0, t0) };
        let end = stop(Method::Climate, StopWhy::TestEnd);
        // Outside the window and switched off: the test keeps heating.
        let off = Inputs { enabled: false, in_window: false, occurrence: None, ..inputs(t0 + 60) };
        assert_eq!(decide(&off, &test(false)), (State::Heating, None));
        // Range: high_dc (21.1 °C = 211 dc) on a live reading; once: target_dc.
        assert_eq!(decide(&Inputs { min_c: Some(21.1), ..off }, &test(false)).1, end);
        assert_eq!(decide(&Inputs { min_c: Some(21.0), ..off }, &test(false)).1, None);
        let once = Inputs { mode: Mode::Once, min_c: Some(15.6), ..off };
        assert_eq!(decide(&once, &test(false)).1, end);
        // Not a live reading: no end on temperature.
        assert_eq!(decide(&Inputs { min_c: Some(30.0), can_live: false, ..off }, &test(false)).1, None);
        // 30 min on the monotonic clock.
        assert_eq!(decide(&Inputs { now: t0 + TEST_SECS, ..off }, &test(false)).1, end);
        // Just before: not an end (the 20-min re-send is due by then, gated).
        assert_eq!(decide(&Inputs { now: t0 + TEST_SECS - 1, ..off }, &test(false)).1, Some(Action::Start(Method::Climate)));
        // Unplug and leaving P: the safeguards (stop sent / released by heat_stop).
        assert_eq!(decide(&Inputs { plug: Plug::Unplugged, ..off }, &test(false)).1, stop(Method::Climate, StopWhy::Unplugged));
        assert_eq!(decide(&Inputs { out_of_park: true, ..off }, &test(false)).1, stop(Method::Climate, StopWhy::NotInPark));
        // Ended from outside (master off, unpair, cancel, the stop flag).
        assert_eq!(decide(&off, &test(true)).1, end);
        let mut c = test(false);
        after_action(&mut c, Action::Stop { method: Method::Climate, why: StopWhy::TestEnd }, Outcome::Ok, t0 + 100);
        assert_eq!((c.heating, c.test), (None, None));
    }

    /// E.2 v1.3 (Q105, Q110): an ASLEEP reading ends the heating on record, a
    /// test run included, with nothing sent; in warm-once mode it does not end
    /// the occurrence (the battery may still be cold).
    #[test]
    fn an_asleep_reading_ends_the_heating_on_record() {
        let t0 = 5_000;
        let mut c = Control {
            heating: Some(Heating { method: Method::Manual, since: t0, last_sent: t0 }),
            test: Some(TestRun { since: t0, from: TestFrom::PiPage, ending: false, held_back: false }),
            ..Control::default()
        };
        record(&mut c, Action::Stop { method: Method::Manual, why: StopWhy::Asleep }, Outcome::Ok, t0 + 60, Some(OCC));
        assert_eq!((c.heating, c.test, c.once_done), (None, None, None));
        assert!(!StopWhy::Asleep.is_safety());
    }

    /// Q111 (v1.3): after a Stop no automatic start until the window's next
    /// occurrence; the next occurrence may.
    #[test]
    fn stopped_automatic_heating_waits_for_the_next_occurrence() {
        let cold = Inputs { min_c: Some(-5.0), ..inputs(1000) };
        let c = Control { stopped_occurrence: Some(OCC), ..Control::default() };
        assert_eq!(decide(&cold, &c), (State::Waiting, None));
        assert_eq!(decide(&Inputs { occurrence: Some(OCC + 1), ..cold }, &c), (State::Heating, START));
    }

    /// Q111 (v1.3, I.8): a Stop whose off failed leaves the state `heating`
    /// with the hold on: nothing is re-sent, and the heating still ends at
    /// its limits (here the 2-hour cap, the stop temperature and unplug).
    #[test]
    fn a_failed_stop_stays_heating_with_no_resend_and_keeps_its_end_rules() {
        let cold = Inputs { min_c: Some(-5.0), ..inputs(1000 + RESEND_SECS) };
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC), true));
        assert_eq!(decide(&cold, &c), (State::Heating, None), "no 20-min re-send while held");
        assert!(stop_holds(&c, Some(OCC)));
        let warm = Inputs { min_c: Some(30.0), ..cold };
        assert_eq!(decide(&warm, &c), (State::Waiting, STOP), "the stop temperature still ends it");
        let capped = Inputs { now: 1000 + MAX_HEAT_SECS, ..cold };
        assert!(matches!(decide(&capped, &c).1, Some(Action::Stop { why: StopWhy::Cap, .. })));
        let unplugged = Inputs { plug: Plug::Unplugged, ..cold };
        assert!(matches!(decide(&unplugged, &c).1, Some(Action::Stop { why: StopWhy::Unplugged, .. })));
        // The next occurrence: re-sends again.
        assert_eq!(decide(&Inputs { occurrence: Some(OCC + 1), ..cold }, &c), (State::Heating, START));
    }

    /// Q111: a test run on record when the Stop was taken gets no re-send;
    /// one started afterwards ("Start heating") is not held back.
    #[test]
    fn the_hold_stops_resends_of_a_held_test_but_not_of_a_later_one() {
        let i = Inputs { min_c: Some(-5.0), ..inputs(1000 + RESEND_SECS) };
        let mut c = Control { test: Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: false }), ..heating(Method::Climate, 1000, 1000) };
        assert_eq!(decide(&i, &c), (State::Heating, START), "a test re-sends normally");
        assert!(take_hold(&mut c, Some(OCC), true));
        assert_eq!(decide(&i, &c), (State::Heating, None));
        c.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: false });
        assert_eq!(decide(&i, &c), (State::Heating, START), "an explicit start after the hold");
    }

    /// Q111: a Stop with no warm-up heating on record, or outside the window,
    /// holds nothing back.
    #[test]
    fn a_hold_needs_heating_on_record_and_a_window_occurrence() {
        let mut idle = Control::default();
        assert!(!take_hold(&mut idle, Some(OCC), true));
        assert_eq!(idle.stopped_occurrence, None);
        let mut h = heating(Method::Manual, 1000, 1000);
        assert!(!take_hold(&mut h, None, true));
        assert_eq!(h.stopped_occurrence, None);
        assert!(!stop_holds(&Control { stopped_occurrence: Some(OCC), ..Control::default() }, None));
    }

    /// Q111: saves are numbered under the runtime lock; an older snapshot
    /// that reaches the writer after a newer one (say a tick's, after a
    /// Stop's hold) is skipped, so the file never loses the hold.
    #[test]
    fn an_older_snapshot_never_overwrites_a_newer_one() {
        let mut c = heating(Method::Climate, 1000, 1000);
        let tick = to_save(&c, 2000);
        assert!(take_hold(&mut c, Some(OCC), true));
        let hold = to_save(&c, 2000);
        assert!(hold.generation > tick.generation);
        assert_eq!(hold.saved.stopped_occurrence, Some(OCC));
        let mut written = 0;
        assert!(!write_newer(&mut written, hold.generation, || false), "a full disk");
        assert_eq!(written, 0, "a failed write does not count as written");
        assert!(write_newer(&mut written, hold.generation, || true));
        for old in [tick.generation, hold.generation] {
            assert!(write_newer(&mut written, old, || unreachable!("the older snapshot is skipped")), "the newer one is on disk");
        }
    }

    /// Q111: the hold survives a restart (saved with the run state).
    #[test]
    fn the_hold_survives_a_restart() {
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC), true));
        let saved: SavedControl = serde_json::from_str(&serde_json::to_string(&save_control(&c, 2000, 1_700_000_000)).unwrap()).unwrap();
        let r = restore_control(&saved, 1_000_000, 1_700_000_060);
        assert!(stop_holds(&r, Some(OCC)));
        let cold = Inputs { min_c: Some(-5.0), ..inputs(1_000_000 + RESEND_SECS) };
        assert_eq!(decide(&cold, &r).1, None, "no re-send after the restart");
    }

    /// Save and restore the run state, as a restart does (one minute later).
    fn restart(c: &Control) -> Control {
        restart_at(c, 2000)
    }
    /// The same, saved at monotonic time `now`.
    fn restart_at(c: &Control, now: u64) -> Control {
        let text = serde_json::to_string(&save_control(c, now, 1_700_000_000)).unwrap();
        restore_control(&serde_json::from_str(&text).unwrap(), 1_000_000, 1_700_000_060)
    }
    /// What a restart one minute later adds to a monotonic time.
    const RESTART_SHIFT: u64 = 1_000_000 - 2060;

    /// Q115 (answered by Sentry Mate): the hold does not apply to a test run
    /// started after it was taken (it re-sends under the normal checks); a
    /// test on record when the hold was taken gets no re-send. Both survive a
    /// restart.
    #[test]
    fn q115_a_test_started_after_the_hold_resends_and_an_earlier_one_never_does() {
        // The hold is taken; the off goes out; then "Start heating".
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC), true));
        after_action(&mut c, Action::Stop { method: Method::Climate, why: StopWhy::Requested }, Outcome::Ok, 1100);
        after_action(&mut c, Action::Start(Method::Climate), Outcome::Ok, 1200);
        c.test = Some(TestRun { since: 1200, from: TestFrom::PiPage, ending: false, held_back: false });
        let due = Inputs { min_c: Some(-5.0), ..inputs(1200 + RESEND_SECS) };
        assert_eq!(decide(&due, &c), (State::Heating, START), "the later test re-sends");
        // Each re-send still needs a current "plugged in", and never goes on
        // unplugged or out of Park.
        assert_eq!(decide(&Inputs { plug: Plug::LastKnown, ..due }, &c).1, None);
        assert!(matches!(decide(&Inputs { plug: Plug::Unplugged, ..due }, &c).1, Some(Action::Stop { why: StopWhy::Unplugged, .. })));
        assert!(matches!(decide(&Inputs { out_of_park: true, ..due }, &c).1, Some(Action::Stop { why: StopWhy::NotInPark, .. })));
        // After a restart: still not held back, the hold still on.
        let r = restart(&c);
        assert!(!r.test.unwrap().held_back);
        assert!(stop_holds(&r, Some(OCC)));
        let due_r = Inputs { now: 1200 + RESEND_SECS + RESTART_SHIFT, ..due };
        assert_eq!(decide(&due_r, &r), (State::Heating, START));
        // A test that was on record when the hold was taken: no re-send,
        // before or after a restart.
        let mut early = Control { test: Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: false }), ..heating(Method::Climate, 1000, 1000) };
        assert!(take_hold(&mut early, Some(OCC), true));
        let due = Inputs { min_c: Some(-5.0), ..inputs(1000 + RESEND_SECS) };
        assert_eq!(decide(&due, &early), (State::Heating, None));
        let r = restart(&early);
        assert!(r.test.unwrap().held_back);
        assert_eq!(decide(&Inputs { now: 1000 + RESEND_SECS + RESTART_SHIFT, ..due }, &r), (State::Heating, None));
    }

    /// Q116 (answered by Sentry Mate): a hold taken while the clock is not
    /// synced blocks every automatic start, whatever occurrence the clock
    /// names, until the clock syncs, across a restart too. A test started
    /// after it is not automatic and is not held back (Q115).
    #[test]
    fn q116_an_unsynced_hold_blocks_every_automatic_start_until_the_sync() {
        let mut c = heating(Method::Climate, 1000, 1000);
        // Unsynced, the hold is taken even where the clock says "no window".
        assert!(take_hold(&mut c, None, false));
        assert!(c.stopped_unsynced && c.stopped_occurrence.is_none());
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC), false));
        assert!(c.stopped_unsynced);
        let due = Inputs { min_c: Some(-5.0), ..inputs(1000 + RESEND_SECS) };
        assert_eq!(decide(&due, &c), (State::Heating, None), "no re-send");
        assert_eq!(decide(&Inputs { occurrence: Some(OCC + 3), ..due }, &c), (State::Heating, None), "any occurrence");
        after_action(&mut c, Action::Stop { method: Method::Climate, why: StopWhy::Requested }, Outcome::Ok, 1100);
        let cold = Inputs { min_c: Some(-5.0), ..inputs(2000) };
        for occ in [OCC - 1, OCC, OCC + 1, OCC + 5] {
            assert_eq!(decide(&Inputs { occurrence: Some(occ), ..cold }, &c), (State::Waiting, None), "{occ}");
        }
        // Across a restart.
        let r = restart(&c);
        assert!(r.stopped_unsynced);
        assert_eq!(decide(&Inputs { occurrence: Some(OCC + 2), now: 2000 + RESTART_SHIFT, ..cold }, &r), (State::Waiting, None));
        // A test started after it re-sends as usual.
        let mut t = r;
        after_action(&mut t, Action::Start(Method::Climate), Outcome::Ok, 1_000_000);
        t.test = Some(TestRun { since: 1_000_000, from: TestFrom::PiPage, ending: false, held_back: false });
        assert_eq!(decide(&Inputs { now: 1_000_000 + RESEND_SECS, ..cold }, &t), (State::Heating, START));
        // An old file without the flag restores as a synced hold.
        let old: SavedControl = serde_json::from_str(r#"{"stoppedOccurrence":740000}"#).unwrap();
        assert!(!restore_control(&old, 1_000_000, 1_700_000_000).stopped_unsynced);
    }

    /// Q116: at the first synced pass the hold moves to the window occurrence
    /// containing the synced time, or ends when that time is in no window.
    #[test]
    fn q116_at_the_sync_the_hold_moves_to_the_real_occurrence_or_ends() {
        let mut held = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut held, Some(OCC - 2), false));
        after_action(&mut held, Action::Stop { method: Method::Climate, why: StopWhy::Requested }, Outcome::Ok, 1100);
        let held = restart(&held);
        let cold = Inputs { min_c: Some(-5.0), ..inputs(1_000_000) };
        // The synced time is inside occurrence OCC: held for OCC only.
        let mut c = held;
        assert!(resync(&mut c, Some(OCC)));
        assert_eq!((c.stopped_unsynced, c.stopped_occurrence), (false, Some(OCC)));
        assert_eq!(decide(&cold, &c), (State::Waiting, None));
        assert_eq!(decide(&Inputs { occurrence: Some(OCC + 1), ..cold }, &c), (State::Heating, START), "the next occurrence starts");
        assert!(!resync(&mut c, Some(OCC + 1)), "only once: a synced hold is never moved");
        assert_eq!(c.stopped_occurrence, Some(OCC));
        // The synced time is in no window: the hold ends.
        let mut c = held;
        assert!(resync(&mut c, None));
        assert_eq!((c.stopped_unsynced, c.stopped_occurrence), (false, None));
        assert_eq!(decide(&Inputs { occurrence: Some(OCC - 2), ..cold }, &c), (State::Heating, START));
        assert_eq!(decide(&cold, &c), (State::Heating, START));
        // A hold taken on a synced clock is left alone by a sync.
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC), true));
        assert!(!resync(&mut c, Some(OCC + 1)));
        assert_eq!(c.stopped_occurrence, Some(OCC));
    }

    /// Q116: a warm-once "done" saved while the clock is not synced holds warm
    /// once for any occurrence until the sync (across a restart), then moves
    /// to the occurrence containing the synced time or is dropped.
    #[test]
    fn q116_a_once_done_saved_unsynced_is_moved_or_dropped_at_the_sync() {
        let mut c = Control::default();
        let before = c.once_done;
        after_action(&mut c, Action::MarkDone(OCC - 3), Outcome::Ok, 1000);
        note_once_clock(&mut c, before, false);
        assert!(c.once_unsynced);
        let r = restart(&c);
        assert!(r.once_unsynced);
        for occ in [OCC - 3, OCC, OCC + 4] {
            assert_eq!(decide(&Inputs { occurrence: Some(occ), ..once(1_000_000, -5.0) }, &r), (State::Done, None), "{occ}");
        }
        // Keep in range ignores warm once's "done".
        assert_eq!(decide(&Inputs { min_c: Some(-5.0), ..inputs(1_000_000) }, &r).1, START);
        // Synced inside OCC: done for OCC only.
        let mut m = r;
        assert!(resync(&mut m, Some(OCC)));
        assert_eq!((m.once_unsynced, m.once_done), (false, Some(OCC)));
        assert_eq!(decide(&once(1_000_000, -5.0), &m), (State::Done, None));
        assert_eq!(decide(&Inputs { occurrence: Some(OCC + 1), ..once(1_000_000, -5.0) }, &m).0, State::Heating);
        // Synced outside every window: dropped.
        let mut d = r;
        assert!(resync(&mut d, None));
        assert_eq!((d.once_unsynced, d.once_done), (false, None));
        assert_eq!(decide(&once(1_000_000, -5.0), &d).0, State::Heating);
        // Warm once ending at the target on an unsynced clock (`record`).
        let mut h = Control { heating: Some(Heating { method: Method::Manual, since: 1000, last_sent: 1000 }), ..Control::default() };
        let before = h.once_done;
        record(&mut h, Action::Stop { method: Method::Manual, why: StopWhy::Target }, Outcome::Ok, 1100, Some(OCC));
        note_once_clock(&mut h, before, false);
        assert_eq!((h.once_done, h.once_unsynced), (Some(OCC), true));
        // A "done" set on a synced clock is not marked (and clears the mark).
        let before = h.once_done;
        after_action(&mut h, Action::MarkDone(OCC + 1), Outcome::Ok, 1200);
        note_once_clock(&mut h, before, true);
        assert_eq!((h.once_done, h.once_unsynced), (Some(OCC + 1), false));
        // A pass that changes nothing leaves the mark as it is.
        let mut k = c;
        let same = k.once_done;
        note_once_clock(&mut k, same, true);
        assert!(k.once_unsynced);
    }

    /// Q117 (answered by Sentry Mate): "Start heating" while automatic heating
    /// is on record under a hold makes it the test run's: nothing sent now,
    /// its 30-min end starts now, its re-sends are allowed (normal checks).
    /// The hold stays for automatic heating.
    #[test]
    fn q117_start_heating_under_a_hold_makes_the_automatic_heating_the_tests() {
        // Not held, or no automatic heating: nothing adopted.
        let mut auto = heating(Method::Climate, 1000, 1000);
        assert!(!adopt_held_heating(&mut auto, Some(OCC), 1500, TestFrom::PiPage));
        assert!(!adopt_held_heating(&mut Control::default(), Some(OCC), 1500, TestFrom::PiPage));
        // A failed off: automatic heating on record, held, no re-sends.
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC), true));
        let due = Inputs { min_c: Some(-5.0), ..inputs(3000) };
        assert_eq!(decide(&due, &c), (State::Heating, None));
        // The hold of another occurrence is not "under a hold" now.
        assert!(!adopt_held_heating(&mut c.clone(), Some(OCC + 1), 3000, TestFrom::PiPage));
        assert!(adopt_held_heating(&mut c, Some(OCC), 3000, TestFrom::PiPage));
        assert_eq!(c.test, Some(TestRun { since: 3000, from: TestFrom::PiPage, ending: false, held_back: false }));
        // Nothing is sent; the adoption counts for the re-send timer
        // (Q118, answered in v1.3.2) and the run keeps its start (the 2 h cap).
        assert_eq!(c.heating, Some(Heating { method: Method::Climate, since: 1000, last_sent: 3000 }));
        assert_eq!(c.stopped_occurrence, Some(OCC), "the hold stays");
        assert!(!adopt_held_heating(&mut c, Some(OCC), 3100, TestFrom::PiPage), "a test already runs");
        // No re-send right after "nothing was sent"; 20 min later re-sends
        // are allowed, each with a current plug reading.
        assert_eq!(decide(&due, &c), (State::Heating, None));
        assert_eq!(decide(&Inputs { now: 3000 + RESEND_SECS - 1, ..due }, &c), (State::Heating, None));
        let resend = Inputs { now: 3000 + RESEND_SECS, ..due };
        assert_eq!(decide(&resend, &c), (State::Heating, START));
        assert_eq!(decide(&Inputs { plug: Plug::Unknown, ..resend }, &c).1, None);
        assert!(matches!(decide(&Inputs { plug: Plug::Unplugged, ..due }, &c).1, Some(Action::Stop { why: StopWhy::Unplugged, .. })));
        assert!(matches!(decide(&Inputs { out_of_park: true, ..due }, &c).1, Some(Action::Stop { why: StopWhy::NotInPark, .. })));
        // Its end is 30 min after the adoption, not after the first start.
        let test_end = Action::Stop { method: Method::Climate, why: StopWhy::TestEnd };
        let end = Some(test_end);
        let off_window = Inputs { in_window: false, occurrence: None, min_c: Some(-5.0), ..inputs(1000 + TEST_SECS) };
        assert_ne!(decide(&off_window, &c).1, end);
        assert_eq!(decide(&Inputs { now: 3000 + TEST_SECS, ..due }, &c).1, end);
        // It survives a restart as a test that is not held back.
        let r = restart_at(&c, 3500);
        assert_eq!(r.test, Some(TestRun { since: 1_000_000 - 560, from: TestFrom::PiPage, ending: false, held_back: false }));
        // When the test ends, automatic heating is still held this occurrence.
        after_action(&mut c, test_end, Outcome::Ok, 3000 + TEST_SECS);
        assert_eq!((c.heating, c.test), (None, None));
        assert_eq!(decide(&Inputs { now: 3000 + TEST_SECS + 60, ..due }, &c), (State::Waiting, None));
        assert_eq!(decide(&Inputs { occurrence: Some(OCC + 1), ..due }, &c), (State::Heating, START));
        // Under a hold taken on an unsynced clock too.
        let mut u = heating(Method::Manual, 1000, 1000);
        assert!(take_hold(&mut u, Some(OCC - 9), false));
        assert!(adopt_held_heating(&mut u, Some(OCC), 3000, TestFrom::PiPage));
    }

    /// The 2 h cap bounds the heating run even after Q117 made it a test:
    /// heating adopted 110 min into its run stops at 120 min (with the
    /// cooldown), before the test's own 30 min.
    #[test]
    fn q117_adopted_heating_still_stops_at_the_2h_cap() {
        let t0 = 1000;
        let adopted = t0 + 110 * 60;
        let mut c = heating(Method::Climate, t0, t0);
        assert!(take_hold(&mut c, Some(OCC), true));
        assert!(adopt_held_heating(&mut c, Some(OCC), adopted, TestFrom::PiPage));
        let (h, t) = (c.heating.unwrap(), c.test.unwrap());
        assert_eq!(test_ends_at(h, t), t0 + MAX_HEAT_SECS, "the cap comes first");
        let cold = |now| Inputs { min_c: Some(-5.0), ..inputs(now) };
        assert_eq!(decide(&cold(t0 + MAX_HEAT_SECS - 1), &c), (State::Heating, None));
        let cap = Action::Stop { method: Method::Climate, why: StopWhy::Cap };
        assert_eq!(decide(&cold(t0 + MAX_HEAT_SECS), &c), (State::Cooldown, Some(cap)));
        // Outside the window and with an old plug reading too.
        let off = Inputs { in_window: false, occurrence: None, plug: Plug::LastKnown, ..cold(t0 + MAX_HEAT_SECS) };
        assert_eq!(decide(&off, &c).1, Some(cap));
        after_action(&mut c, cap, Outcome::Ok, t0 + MAX_HEAT_SECS);
        assert_eq!((c.heating, c.test, c.cooldown_until), (None, None, Some(t0 + MAX_HEAT_SECS + COOLDOWN_SECS)));
        // A test started fresh still ends at its 30 min, long before the cap.
        let mut f = Control::default();
        after_action(&mut f, Action::Start(Method::Climate), Outcome::Ok, 50_000);
        f.test = Some(TestRun { since: 50_000, from: TestFrom::PiPage, ending: false, held_back: false });
        assert_eq!(test_ends_at(f.heating.unwrap(), f.test.unwrap()), 50_000 + TEST_SECS);
        let end = Action::Stop { method: Method::Climate, why: StopWhy::TestEnd };
        assert_eq!(decide(&cold(50_000 + TEST_SECS), &f).1, Some(end));
    }

    /// Q117 through the runtime: the plan adopts under the lock, names the
    /// job's id as the test's (so a `cancel` naming it ends it), and gives
    /// the snapshot to save; it restores as a test that is not held back.
    /// Without a hold nothing changes.
    #[test]
    fn q117_plan_test_start_adopts_on_the_runtime_and_saves_it() {
        let id = sentryusb_carlink::encoding::Ulid::parse("01JF3Q8V7Y5K2M9N4P6R8T0W2X").unwrap();
        let never = || -> bool { panic!("not asked while heating is on record") };
        // Automatic heating, no hold: already, stays automatic.
        let mut rt = Runtime { control: heating(Method::Climate, 1000, 1000), ..Runtime::default() };
        let (plan, saved) = plan_test_start_in(&mut rt, Method::Climate, TestFrom::Sm(id), Some(OCC), 3000, NO_SEQ, NO_CANCEL, never);
        assert_eq!((plan, saved.is_none(), rt.control.test, sm_test_id_in(&rt)), (TestPlan::AlreadyAuto, true, None, None));
        // Under a hold: adopted.
        assert!(take_hold(&mut rt.control, Some(OCC), true));
        let (plan, saved) = plan_test_start_in(&mut rt, Method::Climate, TestFrom::Sm(id), Some(OCC), 3000, NO_SEQ, NO_CANCEL, never);
        assert_eq!(plan, TestPlan::AdoptedHeld);
        assert_eq!(sm_test_id_in(&rt), Some(id));
        assert_eq!(rt.last_action.as_deref(), Some("test-adopted"));
        let saved = saved.expect("saved at once").saved;
        assert!(saved.test_since.is_some() && !saved.test_held_back);
        assert_eq!(saved.stopped_occurrence, Some(OCC));
        let r = restore_control(&saved, 1_000_000, unix_now());
        assert!(r.test.is_some_and(|t| !t.held_back) && stop_holds(&r, Some(OCC)));
        // A second Start: the test runs, already.
        let (plan, saved) = plan_test_start_in(&mut rt, Method::Climate, TestFrom::PiPage, Some(OCC), 3100, NO_SEQ, NO_CANCEL, never);
        assert_eq!((plan, saved.is_none(), sm_test_id_in(&rt)), (TestPlan::AlreadyTest, true, Some(id)));
        // Nothing on record: a start, or a join of a battery-heat run.
        let mut idle = Runtime::default();
        assert_eq!(plan_test_start_in(&mut idle, Method::Climate, TestFrom::PiPage, Some(OCC), 3000, NO_SEQ, NO_CANCEL, || true).0, TestPlan::Start(Method::Climate));
        assert_eq!(plan_test_start_in(&mut idle, Method::Manual, TestFrom::PiPage, Some(OCC), 3000, NO_SEQ, NO_CANCEL, || true).0, TestPlan::Join);
        assert_eq!(plan_test_start_in(&mut idle, Method::Manual, TestFrom::PiPage, Some(OCC), 3000, NO_SEQ, NO_CANCEL, || false).0, TestPlan::Start(Method::Manual));
    }

    /// Q119 (answered in v1.3.2): "Start heating" while a held-back test is
    /// on record makes it a test started now: nothing sent, its 30-min end
    /// from now, re-sends allowed (the first 20 min later, Q118), the 2 h cap
    /// from the heating's real start. Not for a test already ending.
    #[test]
    fn q119_start_heating_starts_a_held_back_test_over() {
        let cold = |now| Inputs { min_c: Some(-5.0), ..inputs(now) };
        let mut c = heating(Method::Climate, 1000, 1000);
        c.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: false });
        // A Stop whose off failed: the test on record is held back.
        assert!(take_hold(&mut c, Some(OCC), true));
        assert!(c.test.unwrap().held_back);
        assert_eq!(decide(&cold(1000 + RESEND_SECS), &c), (State::Heating, None), "no re-send while held back");
        assert!(restart_held_test(&mut c, 2000, TestFrom::PiPage));
        assert_eq!(c.test, Some(TestRun { since: 2000, from: TestFrom::PiPage, ending: false, held_back: false }));
        assert_eq!(c.heating, Some(Heating { method: Method::Climate, since: 1000, last_sent: 2000 }), "nothing sent; the cap keeps the real start");
        assert_eq!(c.stopped_occurrence, Some(OCC), "the hold stays for automatic heating");
        assert!(!restart_held_test(&mut c, 2100, TestFrom::PiPage), "no longer held back");
        // Q118's timer: no re-send right away, the first 20 min later, each
        // with a current plug reading; the safety stops as always.
        assert_eq!(decide(&cold(2000 + RESEND_SECS - 1), &c), (State::Heating, None));
        assert_eq!(decide(&cold(2000 + RESEND_SECS), &c), (State::Heating, START));
        assert_eq!(decide(&Inputs { plug: Plug::LastKnown, ..cold(2000 + RESEND_SECS) }, &c).1, None);
        assert!(matches!(decide(&Inputs { out_of_park: true, ..cold(2100) }, &c).1, Some(Action::Stop { why: StopWhy::NotInPark, .. })));
        assert!(matches!(decide(&Inputs { plug: Plug::Unplugged, ..cold(2100) }, &c).1, Some(Action::Stop { why: StopWhy::Unplugged, .. })));
        // Its 30-min end runs from the restart.
        let end = Some(Action::Stop { method: Method::Climate, why: StopWhy::TestEnd });
        assert_ne!(decide(&cold(1000 + TEST_SECS), &c).1, end);
        assert_eq!(decide(&cold(2000 + TEST_SECS), &c).1, end);
        // Started over late in the run: the 2 h cap comes first.
        let t0 = 10_000;
        let mut late = heating(Method::Max, t0, t0);
        late.test = Some(TestRun { since: t0, from: TestFrom::PiPage, ending: false, held_back: true });
        assert!(restart_held_test(&mut late, t0 + 100 * 60, TestFrom::PiPage));
        assert_eq!(test_ends_at(late.heating.unwrap(), late.test.unwrap()), t0 + MAX_HEAT_SECS);
        let cap = Action::Stop { method: Method::Max, why: StopWhy::Cap };
        assert_eq!(decide(&Inputs { min_c: Some(-5.0), ..inputs(t0 + MAX_HEAT_SECS) }, &late), (State::Cooldown, Some(cap)));
        // Not for a test already ending (a cancel or an off switch), nor for
        // one that is not held back, nor without heating on record.
        let mut ending = heating(Method::Climate, 1000, 1000);
        ending.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: true, held_back: true });
        let before = ending;
        assert!(!restart_held_test(&mut ending, 2000, TestFrom::PiPage));
        assert_eq!(ending, before);
        // Still not after a restart: `ending` is saved with the test.
        let back = restore_control(&save_control(&ending, 2000, 1_700_000_000), 1_000_000, 1_700_000_000);
        assert_eq!(back.test.map(|t| (t.ending, t.held_back)), Some((true, true)));
        let mut back = back;
        assert!(!restart_held_test(&mut back, 1_000_100, TestFrom::PiPage), "a cancelled test is not started over after a restart");
        assert!(decide(&cold(1_000_100), &back).1.is_some_and(|a| matches!(a, Action::Stop { .. })), "and it still stops");
        let mut free = heating(Method::Climate, 1000, 1000);
        free.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: false });
        assert!(!restart_held_test(&mut free, 2000, TestFrom::PiPage));
        let mut none = Control { test: Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: true }), ..Control::default() };
        assert!(!restart_held_test(&mut none, 2000, TestFrom::PiPage));
    }

    /// Q119 through the runtime: the plan starts the held-back test over
    /// under the lock, for the new command's id (so a `cancel` naming that id
    /// ends it), answers "already" and gives the snapshot to save at once; it
    /// restores as a test that is not held back. An ending test is left be.
    #[test]
    fn q119_plan_test_start_restarts_on_the_runtime_and_saves_it() {
        let old = sentryusb_carlink::encoding::Ulid::parse("01JF3Q8V7Y5K2M9N4P6R8T0W2X").unwrap();
        let new = sentryusb_carlink::encoding::Ulid::parse("01JF3Q8V7Y5K2M9N4P6R8T0W3Y").unwrap();
        let never = || -> bool { panic!("not asked while heating is on record") };
        let mut rt = Runtime { control: heating(Method::Climate, 1000, 1000), ..Runtime::default() };
        rt.control.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: false });
        rt.control.test.as_mut().unwrap().from = TestFrom::Sm(old);
        assert!(take_hold(&mut rt.control, Some(OCC), true));
        let (plan, saved) = plan_test_start_in(&mut rt, Method::Climate, TestFrom::Sm(new), Some(OCC), 3000, NO_SEQ, NO_CANCEL, never);
        assert_eq!(plan, TestPlan::RestartedHeld);
        assert_eq!(sm_test_id_in(&rt), Some(new), "it belongs to the new command");
        assert_eq!(rt.last_action.as_deref(), Some("test-restarted"));
        let saved = saved.expect("saved at once").saved;
        assert!(saved.test_since.is_some() && !saved.test_held_back);
        let r = restore_control(&saved, 1_000_000, unix_now());
        assert!(r.test.is_some_and(|t| !t.held_back) && stop_holds(&r, Some(OCC)));
        // A second Start: the test runs, already, nothing changes.
        let (plan, saved) = plan_test_start_in(&mut rt, Method::Climate, TestFrom::PiPage, Some(OCC), 3100, NO_SEQ, NO_CANCEL, never);
        assert_eq!((plan, saved.is_none(), sm_test_id_in(&rt)), (TestPlan::AlreadyTest, true, Some(new)));
        // The page's Test now does it too.
        let mut page = Runtime { control: heating(Method::Manual, 1000, 1000), ..Runtime::default() };
        page.control.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: true });
        assert_eq!(plan_test_start_in(&mut page, Method::Manual, TestFrom::PiPage, Some(OCC), 3000, NO_SEQ, NO_CANCEL, never).0, TestPlan::RestartedHeld);
        assert_eq!(page.control.test.map(|t| t.from), Some(TestFrom::PiPage));
        // A test ending because of a cancel or an off switch: already, as is.
        let mut ending = Runtime { control: heating(Method::Climate, 1000, 1000), ..Runtime::default() };
        ending.control.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: true, held_back: true });
        ending.control.test.as_mut().unwrap().from = TestFrom::Sm(old);
        let (plan, saved) = plan_test_start_in(&mut ending, Method::Climate, TestFrom::Sm(new), Some(OCC), 3000, NO_SEQ, NO_CANCEL, never);
        assert_eq!((plan, saved.is_none(), ending.control.test.map(|t| t.from)), (TestPlan::AlreadyTest, true, Some(TestFrom::Sm(old))));
        assert!(ending.control.test.unwrap().ending);
    }

    /// Q120 (answered in v1.3.2): switching the warm-up off and then on ends a
    /// hold taken on an unsynced clock and drops a warm-once "done" saved on
    /// one; a plain save does not, and a hold taken on a synced clock keeps
    /// its rules.
    #[test]
    fn q120_off_then_on_ends_what_was_saved_unsynced_only() {
        assert!(switched_on(false, true));
        assert!(!switched_on(true, true), "a plain save, still on");
        assert!(!switched_on(true, false), "switching off alone");
        assert!(!switched_on(false, false));
        let cold = |now| Inputs { min_c: Some(-5.0), ..inputs(now) };
        // An unsynced hold and an unsynced "done": both block until cleared.
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC - 3), false));
        after_action(&mut c, Action::Stop { method: Method::Climate, why: StopWhy::Requested }, Outcome::Ok, 1100);
        c.once_done = Some(OCC - 3);
        c.once_unsynced = true;
        assert_eq!(decide(&cold(5000), &c), (State::Waiting, None));
        assert_eq!(decide(&Inputs { mode: Mode::Once, ..cold(5000) }, &c), (State::Done, None));
        assert!(lift_unsynced(&mut c));
        assert_eq!((c.stopped_unsynced, c.stopped_occurrence, c.once_unsynced, c.once_done), (false, None, false, None));
        assert_eq!(decide(&cold(5000), &c), (State::Heating, START), "automatic starts again (gate and plug checks still apply)");
        assert!(!lift_unsynced(&mut c), "only once");
        // Saved so, and restored so.
        let r = restart_at(&c, 5000);
        assert_eq!((r.stopped_unsynced, r.stopped_occurrence, r.once_unsynced, r.once_done), (false, None, false, None));
        // A hold and a "done" saved on a synced clock are kept.
        let mut s = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut s, Some(OCC), true));
        s.once_done = Some(OCC);
        let before = s;
        assert!(!lift_unsynced(&mut s));
        assert_eq!(s, before);
        assert_eq!(decide(&Inputs { min_c: Some(-5.0), ..inputs(1000 + RESEND_SECS) }, &s), (State::Heating, None), "still held: no re-send");
        // The unsynced hold only: a synced "done" stays.
        let mut m = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut m, Some(OCC), false));
        m.once_done = Some(OCC);
        assert!(lift_unsynced(&mut m));
        assert_eq!((m.stopped_unsynced, m.stopped_occurrence, m.once_done), (false, None, Some(OCC)));
    }

    /// v1.3.2 (S.3 `warmup-test-stop`): a start being sent counts as heating
    /// on record: a Stop then takes the hold (inside the window, or on an
    /// unsynced clock), and the test that start records is held back.
    #[test]
    fn a_stop_while_a_start_is_being_sent_takes_the_hold() {
        // Nothing on record, nothing being sent: no hold.
        let mut idle = Runtime::default();
        assert!(!stop_on(&mut idle, Some(OCC), true));
        assert_eq!(idle.control.stopped_occurrence, None);
        // A start being sent: the hold, and that start is marked held.
        let mut rt = Runtime::default();
        let seq = begin_start(&mut rt, PAGE);
        assert!(stop_on(&mut rt, Some(OCC), true));
        assert_eq!((rt.control.stopped_occurrence, held_while_sent(&rt, seq)), (Some(OCC), true));
        // The automatic start that returns is held from then on.
        after_action(&mut rt.control, Action::Start(Method::Climate), Outcome::Ok, 1000);
        let due = Inputs { min_c: Some(-5.0), ..inputs(1000 + RESEND_SECS) };
        assert_eq!(decide(&due, &rt.control), (State::Heating, None));
        end_sending(&mut rt, seq);
        assert!(rt.in_flight.is_empty() && !held_while_sent(&rt, seq), "gone once it returned");
        // Outside the window on a synced clock there is no occurrence to hold.
        let mut out = Runtime::default();
        let seq = begin_start(&mut out, PAGE);
        assert!(!stop_on(&mut out, None, true));
        assert!(!held_while_sent(&out, seq));
        // On an unsynced clock it is taken wherever the clock puts it.
        assert!(stop_on(&mut out, None, false));
        assert!(out.control.stopped_unsynced && held_while_sent(&out, seq));
        // Two starts: each keeps its own mark until it returns.
        let mut two = Runtime::default();
        let a = begin_start(&mut two, PAGE);
        let b = begin_start(&mut two, PAGE);
        assert!(stop_on(&mut two, Some(OCC), true));
        end_sending(&mut two, a);
        assert!(held_while_sent(&two, b) && !two.in_flight.is_empty());
        end_sending(&mut two, b);
        assert!(two.in_flight.is_empty());
    }

    /// v1.3.2 with Q115: only a test whose start was out when the hold was
    /// taken is held back; a start that began after the hold (a page Test
    /// now while the held start is still out) gets its re-sends.
    #[test]
    fn only_a_start_out_when_the_hold_was_taken_is_held_back() {
        let mut rt = Runtime::default();
        let before = begin_start(&mut rt, PAGE);
        assert!(stop_on(&mut rt, Some(OCC), true));
        let after = begin_start(&mut rt, PAGE);
        assert!(held_while_sent(&rt, before) && !held_while_sent(&rt, after));
        // The later start records its test first: not held back.
        test_started_in(&mut rt, TestFrom::PiPage, Method::Climate, false, 1000, Some(after));
        assert!(!rt.control.test.unwrap().held_back, "started after the hold: it re-sends");
        // The same test, recorded by a start out when the hold was taken.
        let mut rt2 = Runtime::default();
        let seq = begin_start(&mut rt2, PAGE);
        assert!(stop_on(&mut rt2, Some(OCC), true));
        test_started_in(&mut rt2, TestFrom::PiPage, Method::Climate, false, 1000, Some(seq));
        assert!(rt2.control.test.unwrap().held_back, "on record when the hold was taken (Q115)");
        // No start number (nothing was in flight): not held back.
        let mut rt3 = Runtime::default();
        test_started_in(&mut rt3, TestFrom::PiPage, Method::Climate, false, 1000, None);
        assert!(!rt3.control.test.unwrap().held_back);
    }

    /// v1.3.2: the Stop's wait for a start being sent ends when it returns,
    /// or at its limit (then nothing may be sent).
    #[tokio::test(start_paused = true)]
    async fn the_wait_for_a_start_ends_when_it_returns_or_at_its_limit() {
        // A runtime of its own (not the process-wide one other tests may use).
        use std::sync::Arc;
        let rt = Arc::new(Mutex::new(Runtime::default()));
        let returned = Arc::new(Notify::new());
        let waits = Arc::new(Mutex::new(NO_SEQ));
        let sent = {
            let (rt, waits) = (Arc::clone(&rt), Arc::clone(&waits));
            move || in_the_way(&lock(&rt), *lock(&waits))
        };
        let off = begin_off(&mut lock(&rt), false);
        *lock(&waits) = off;
        assert!(wait_until_clear(&returned, &sent, Duration::from_secs(1)).await, "nothing being sent");
        end_sending(&mut lock(&rt), off);
        let seq = begin_start(&mut lock(&rt), PAGE);
        let off = begin_off(&mut lock(&rt), false);
        *lock(&waits) = off;
        assert!(sent());
        assert!(!wait_until_clear(&returned, &sent, Duration::from_secs(5)).await, "still being sent at the limit");
        let back = {
            let (rt, returned) = (Arc::clone(&rt), Arc::clone(&returned));
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                end_sending(&mut lock(&rt), seq);
                returned.notify_waiters();
            })
        };
        let t = tokio::time::Instant::now();
        assert!(wait_until_clear(&returned, &sent, PAGE_WAIT).await);
        assert_eq!(t.elapsed().as_secs(), 3, "as soon as it returned");
        back.await.unwrap();
        assert!(!sent());
    }

    /// Q116 in the pass: the move happens only on a synced reading, and the
    /// moved state is what gets saved (and what a restart then restores).
    #[test]
    fn q116_the_synced_pass_saves_the_moved_hold_and_once_done() {
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC - 2), false));
        after_action(&mut c, Action::MarkDone(OCC - 2), Outcome::Ok, 1000);
        c.once_unsynced = true;
        // Unsynced: nothing moves, nothing to save.
        assert!(resync_pass(&mut c, false, Some(OCC), 1100).is_none());
        assert!(c.stopped_unsynced && c.once_unsynced);
        // Synced: moved and saved.
        let saved = resync_pass(&mut c, true, Some(OCC), 1100).expect("saved").saved;
        assert_eq!((saved.stopped_occurrence, saved.stopped_unsynced), (Some(OCC), false));
        assert_eq!((saved.once_done, saved.once_unsynced), (Some(OCC), false));
        let r = restore_control(&saved, 1_000_000, unix_now());
        assert_eq!((r.stopped_occurrence, r.stopped_unsynced, r.once_done, r.once_unsynced), (Some(OCC), false, Some(OCC), false));
        // Only once.
        assert!(resync_pass(&mut c, true, Some(OCC + 1), 1200).is_none());
        // Synced outside every window: ended and dropped, and saved so.
        let mut c = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut c, Some(OCC), false));
        c.once_done = Some(OCC);
        c.once_unsynced = true;
        let saved = resync_pass(&mut c, true, None, 1100).expect("saved").saved;
        assert_eq!((saved.stopped_occurrence, saved.stopped_unsynced, saved.once_done, saved.once_unsynced), (None, false, None, false));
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
            unsaved_until: Some(1800),
            loaded: Some(Loaded { at: 900, offs: 7 }),
            safety_hold_until: Some(1800),
            start_refused: Some((Method::Manual, 1900)),
            once_done: Some(OCC),
            test: Some(TestRun { since: 1500, from: TestFrom::PiPage, ending: true, held_back: false }),
            stopped_occurrence: Some(OCC - 1),
            stopped_unsynced: false,
            once_unsynced: false,
            maybe: [None; 3],
            unread: [None; 3],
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
        assert_eq!((r.hold_until, r.unsaved_until, r.safety_hold_until, r.start_refused), (None, None, None, None));
        assert_eq!(r.loaded, Some(Loaded { at: 1_000_000, offs: 7 }));
        assert_eq!(r.once_done, Some(OCC));
        // P4.10: a test run keeps its start (so its 30-min end) and its
        // `ending` (a cancel before the restart still stops it, and Q119
        // still leaves it alone). Q111: a test started after the hold
        // (held_back false) still re-sends after a restart; a held-back test
        // stays held back.
        assert_eq!(r.test, Some(TestRun { since: 1500 + shift, from: TestFrom::PiPage, ending: true, held_back: false }));
        assert_eq!(r.stopped_occurrence, Some(OCC - 1));
        let held = Control { test: Some(TestRun { since: 1500, from: TestFrom::PiPage, ending: false, held_back: true }), ..c };
        let back: SavedControl = serde_json::from_str(&serde_json::to_string(&save_control(&held, 2000, 1_700_000_000)).unwrap()).unwrap();
        assert!(back.test_held_back && !back.test_ending);
        assert_eq!(restore_control(&back, 1_000_000, 1_700_000_600).test.map(|t| (t.held_back, t.ending)), Some((true, false)));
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
    fn a_refused_manual_start_backs_off_ten_minutes() {
        // `carlink::heat` answers Refused for the car's "no" (its own flags or
        // its reply); the rules then hold that method for 10 minutes.
        let mut c = Control::default();
        after_action(&mut c, Action::Start(Method::Manual), Outcome::Refused, 1000);
        assert_eq!(c.start_refused, Some((Method::Manual, 1000 + REFUSED_RETRY_SECS)));
        assert_eq!(c.heating, None);
    }

    #[test]
    fn the_manual_precon_status_after_a_start_is_shown_and_refreshed_by_later_reads() {
        let mut rt = Runtime::default();
        let gate = |status: &str, updated: i64, age: i64| format!("charging_state=Charging\nmanual_precon_status={status}\nmanual_precon_status_age_s={age}\nupdated={updated}\n");
        let shown = |rt: &Runtime| (rt.manual_precon_status.clone(), rt.manual_precon_status_at);
        // A reading before any start shows nothing.
        refresh_manual_precon_status(&mut rt, &gate("Heating", 2000, 0));
        assert_eq!(shown(&rt), (None, None));
        // A manual start at 1234: nothing yet; a reading from before it is ignored.
        set_heat_start(&mut rt, true, 1234);
        refresh_manual_precon_status(&mut rt, &gate("Idle", 1300, 100));
        assert_eq!(shown(&rt), (None, None));
        // The first reading after it shows, even when that read failed on the start's side.
        refresh_manual_precon_status(&mut rt, &gate("Heating", 1240, 2));
        let body = status_body(&Settings::default(), &rt, 0, at(1, 6, 0));
        assert_eq!(body["manualPreconStatus"], "Heating");
        assert_eq!(body["manualPreconStatusAt"], 1238);
        // An older, unknown or undated reading changes nothing; a newer one replaces it.
        refresh_manual_precon_status(&mut rt, &gate("Idle", 1237, 0));
        refresh_manual_precon_status(&mut rt, &gate("<b>", 2000, 0));
        refresh_manual_precon_status(&mut rt, "manual_precon_status=Idle\nupdated=2000\n");
        assert_eq!(shown(&rt), (Some("Heating".into()), Some(1238)));
        refresh_manual_precon_status(&mut rt, &gate("KeepHot", 2000, 60));
        assert_eq!(shown(&rt), (Some("KeepHot".into()), Some(1940)));
        // A newer manual start clears it until a reading after that start.
        set_heat_start(&mut rt, true, 3000);
        assert_eq!(shown(&rt), (None, None));
        refresh_manual_precon_status(&mut rt, &gate("KeepHot", 2000, 60));
        assert_eq!(shown(&rt), (None, None));
        // A Climate or Max start hides it, and later readings stay hidden.
        refresh_manual_precon_status(&mut rt, &gate("Heating", 3010, 0));
        assert_eq!(shown(&rt), (Some("Heating".into()), Some(3010)));
        set_heat_start(&mut rt, false, 4000);
        refresh_manual_precon_status(&mut rt, &gate("Heating", 4010, 0));
        assert_eq!(shown(&rt), (None, None));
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
        assert_eq!((s.mode, s.target_dc), (Mode::Once, 183));
        let mut c = conf(&[]);
        s.write_to(&mut c);
        assert_eq!((c[K_MODE].as_str(), c[K_TARGET_DC].as_str()), ("once", "183"));
        assert_eq!(Settings::from_config(&c), s);
        assert_eq!(s.body()["mode"], "once");
        assert_eq!(s.body()["targetF"], 65);
        assert_eq!(s.body()["targetDc"], 183);
        let ok = |v: serde_json::Value| update(v).is_ok();
        assert!(ok(json!({"targetF": 32})) && ok(json!({"targetF": 100})) && ok(json!({"targetF": 59.5})));
        assert!(!ok(json!({"targetF": 31.9})) && !ok(json!({"targetF": 100.2})) && !ok(json!({"targetF": "warm"})));
        assert!(ok(json!({"mode": "range"})) && ok(json!({"mode": "once"})));
        assert!(!ok(json!({"mode": "twice"})) && !ok(json!({"mode": 1})));
        // Hand-edited nonsense falls back, or turns the feature off.
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_MODE, "x"), (K_TARGET, "hot")]));
        assert!(s.enabled);
        assert_eq!((s.mode, s.target_dc), (Mode::Range, 156));
        let s = Settings::from_config(&conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_TARGET, "120")]));
        assert!(!s.enabled);
    }

    #[test]
    fn old_f_keys_migrate_to_dc_and_dc_keys_win() {
        // The old defaults, written as floats by an older build.
        let old = conf(&[(K_ENABLED, "true"), (K_URL, "mqtts://b"), (K_LOW, "40"), (K_HIGH, "70"), (K_TARGET, "60")]);
        assert!(Settings::needs_migration(&old));
        let s = Settings::from_config(&old);
        assert_eq!((s.low_dc, s.high_dc, s.target_dc, s.enabled), (44, 211, 156, true));
        let mut c = old.clone();
        s.write_to(&mut c);
        assert!(!Settings::needs_migration(&c));
        assert_eq!((c[K_LOW_DC].as_str(), c[K_HIGH_DC].as_str(), c[K_TARGET_DC].as_str()), ("44", "211", "156"));
        // Migrating again (a restored backup) gives the same.
        assert_eq!(Settings::from_config(&c), s);
        // Non-integer floats and the range ends.
        let s = Settings::from_config(&conf(&[(K_LOW, "-20"), (K_HIGH, "41.5"), (K_TARGET, "100")]));
        assert_eq!((s.low_dc, s.high_dc, s.target_dc), (-289, 53, 378));
        // Any _DC key wins; the _F keys are then ignored.
        let s = Settings::from_config(&conf(&[(K_LOW_DC, "10"), (K_LOW, "70"), (K_HIGH, "90")]));
        assert_eq!((s.low_dc, s.high_dc), (10, 211));
        // The same temperature heats the same before and after the migration.
        let i = |min_c: f64| Inputs { min_c: Some(min_c), low_dc: 44, ..inputs(1000) };
        assert_eq!(decide(&i(4.4), &Control::default()).0, State::Heating);
        assert_eq!(decide(&i(4.5), &Control::default()).0, State::Waiting);
    }

    #[test]
    fn an_old_page_sending_f_back_does_not_drift() {
        let s = Settings { low_dc: 45, ..Settings::default() };
        assert_eq!(s.body()["lowF"], 40);
        let u: SettingsUpdate = serde_json::from_value(json!({"lowF": 40, "highF": 70})).unwrap();
        let s2 = apply_update(s.clone(), u).unwrap();
        assert_eq!((s2.low_dc, s2.high_dc), (45, 211));
        let u: SettingsUpdate = serde_json::from_value(json!({"lowF": 41, "lowDc": 50})).unwrap();
        assert_eq!(apply_update(s, u).unwrap().low_dc, 50);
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
        // `CP_chargeCablePresent` alone saying "not present" is no reading
        // (it has been wrong on a car that was charging): the gate file
        // decides, and without one the plug is unknown, so nothing is stopped.
        let mut r = live_readings();
        // The gate file still says plugged in and Park (it lags).
        assert_eq!(car_state(&r, true, Some(GATE_PLUGGED), 1010).plug, Plug::Yes);
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 0, "label": "CABLE_NOT_PRESENT"}), 1011);
        let car = car_state(&r, true, Some(GATE_PLUGGED), 1011);
        assert_eq!((car.plug, car.plug_source), (Plug::Yes, Some(Source::Bluetooth)));
        assert_eq!(car_state(&r, true, None, 1011).plug, Plug::Unknown);
        let c = heating(Method::Climate, 900, 900);
        assert_eq!(decide(&Inputs { plug: Plug::Unknown, ..inputs(1011) }, &c), (State::Heating, None));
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
        // With the cable state unknown (SNA), the cable-present signal is the
        // fallback, but only when it says "present".
        sm(&mut r, "CP_chargeCableState", json!({"value": 0, "label": "CHARGE_CABLE_UNKNOWN_SNA"}), 1012);
        assert_eq!(car_state(&r, true, Some(GATE_PLUGGED), 1012).plug, Plug::Yes);
        assert_eq!(car_state(&r, true, None, 1012).plug, Plug::Unknown);
        sm(&mut r, "CP_chargeCablePresent", json!({"value": 1}), 1013);
        let car = car_state(&r, true, None, 1013);
        assert_eq!((car.plug, car.plug_source), (Plug::Yes, Some(Source::SentryMate)));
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

    /// Q116 on the status: a hold taken on an unsynced clock shows as held
    /// "until the clock syncs" whatever the time, and a warm-once "done"
    /// saved unsynced shows done in any window; both clear at the sync.
    #[test]
    fn status_shows_the_unsynced_hold_and_once_done() {
        let settings = Settings { enabled: true, mqtt_url: "mqtts://b".into(), mode: Mode::Once, ..Settings::default() };
        let mut rt = Runtime::default();
        rt.control.stopped_unsynced = true;
        rt.control.once_done = Some(OCC - 7);
        rt.control.once_unsynced = true;
        for local in [at(1, 6, 0), at(4, 6, 0), at(1, 12, 0)] {
            let body = status_body(&settings, &rt, 100, local);
            assert_eq!((body["held"].clone(), body["heldUntilClockSet"].clone()), (json!(true), json!(true)));
        }
        assert_eq!(status_body(&settings, &rt, 100, at(4, 6, 0))["doneForToday"], true);
        assert_eq!(status_body(&settings, &rt, 100, at(1, 12, 0))["doneForToday"], false, "outside the window");
        resync(&mut rt.control, Some(OCC + 1));
        let body = status_body(&settings, &rt, 100, at(1, 6, 0)); // day OCC + 1
        assert_eq!((body["held"].clone(), body["heldUntilClockSet"].clone(), body["doneForToday"].clone()), (json!(true), json!(false), json!(true)));
        let body = status_body(&settings, &rt, 100, at(2, 6, 0));
        assert_eq!((body["held"].clone(), body["doneForToday"].clone()), (json!(false), json!(false)));
        // The test's end: 30 min, or the run's 2 h cap when that comes first.
        rt.control.heating = Some(Heating { method: Method::Climate, since: 0, last_sent: 6000 });
        rt.control.test = Some(TestRun { since: 6000, from: TestFrom::PiPage, ending: false, held_back: false });
        assert_eq!(status_body(&settings, &rt, 6000, at(2, 6, 0))["testEndsInSecs"], MAX_HEAT_SECS - 6000);
        rt.control.heating = Some(Heating { method: Method::Climate, since: 6000, last_sent: 6000 });
        assert_eq!(status_body(&settings, &rt, 6000, at(2, 6, 0))["testEndsInSecs"], TEST_SECS);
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

    /// A 20-min re-send that its own fresh reads refuse (driven off, or the
    /// cable pulled) stops the heating on record at once; an unknown gear or
    /// a busy BLE does not.
    #[test]
    fn a_resend_refused_out_of_park_or_unplugged_sends_the_safety_stop() {
        let h = &heating(Method::Climate, 10, 10);
        let start = Action::Start(Method::Climate);
        assert_eq!(
            refused_resend_stop(start, &Sent::Held(NotSentWhy::NotInPark), h, 100),
            Some((Action::Stop { method: Method::Climate, why: StopWhy::NotInPark }, State::NotInPark))
        );
        assert_eq!(
            refused_resend_stop(start, &Sent::Held(NotSentWhy::Unplugged), h, 100),
            Some((Action::Stop { method: Method::Climate, why: StopWhy::Unplugged }, State::Unplugged))
        );
        assert!(Action::Stop { method: Method::Climate, why: StopWhy::NotInPark }.is_safety_stop());
        for why in [NotSentWhy::GearUnknown, NotSentWhy::NoWake, NotSentWhy::Busy, NotSentWhy::Blocked] {
            assert_eq!(refused_resend_stop(start, &Sent::Held(why), h, 100), None);
        }
        // Not heating (a first start), or not a start: nothing to stop.
        assert_eq!(refused_resend_stop(start, &Sent::Held(NotSentWhy::NotInPark), &Control::default(), 100), None);
        // "May be heating" with that method counts (item 1).
        let mut k = Control::default();
        *k.maybe_mut(Method::Climate) = Some(Maybe { since: 10, tried: 10, test: None, off_after: None });
        assert_eq!(refused_resend_stop(start, &Sent::Held(NotSentWhy::Unplugged), &k, 100).unwrap().1, State::Unplugged);
        let stop = Action::Stop { method: Method::Climate, why: StopWhy::Window };
        assert_eq!(refused_resend_stop(stop, &Sent::Held(NotSentWhy::NotInPark), h, 100), None);
    }

    #[test]
    fn range_mode_ignores_the_target_and_done() {
        let c = Control { once_done: Some(OCC), ..Control::default() };
        // 50 °F: between the marks, and below the (unused) target.
        let i = Inputs { min_c: Some(10.0), ..inputs(1000) };
        assert_eq!(decide(&i, &c), (State::Waiting, None));
        assert_eq!(decide(&Inputs { min_c: Some(0.0), ..i }, &c), (State::Heating, START));
    }

    // ---- a start with no usable answer (review item 1), and the races

    const SM_ID: &str = "01JF3Q8V7Y5K2M9N4P6R8T0W2X";
    const SM_ID2: &str = "01JF3Q8V7Y5K2M9N4P6R8T0W3Y";

    fn ulid(s: &str) -> sentryusb_carlink::encoding::Ulid {
        sentryusb_carlink::encoding::Ulid::parse(s).unwrap()
    }

    fn may_heat(method: Method, since: u64, test: Option<TestFrom>) -> Control {
        let mut c = Control::default();
        *c.maybe_mut(method) = Some(Maybe { since, tried: since, test, off_after: None });
        c
    }

    /// The automation's own retry resolves it; in every other case the runner
    /// sends the off, and it is never shown as heating.
    #[test]
    fn a_start_with_no_answer_is_retried_or_stopped() {
        let c = may_heat(Method::Climate, 1000, None);
        let cold = |now| Inputs { min_c: Some(-5.0), ..inputs(now) };
        let off = |why| stop(Method::Climate, why);
        // The same start is due: now, or after the short hold of a failure.
        assert_eq!(decide(&cold(1100), &c), (State::Heating, START));
        let held = Control { hold_until: Some(1060), ..c };
        assert_eq!(decide(&cold(1030), &held).1, None);
        assert_eq!(decide(&cold(1060), &held).1, START);
        // Everything else sends the off.
        for (what, i, want) in [
            ("outside the window", Inputs { in_window: false, occurrence: None, ..cold(1100) }, StopWhy::NoAnswer),
            ("switched off", Inputs { enabled: false, ..cold(1100) }, StopWhy::NoAnswer),
            ("not set up", Inputs { configured: false, ..cold(1100) }, StopWhy::NoAnswer),
            ("another method", Inputs { method: Method::Max, ..cold(1100) }, StopWhy::NoAnswer),
            ("warm enough", Inputs { min_c: Some(30.0), ..cold(1100) }, StopWhy::NoAnswer),
            ("unplugged", Inputs { plug: Plug::Unplugged, ..cold(1100) }, StopWhy::Unplugged),
            ("out of Park", Inputs { out_of_park: true, ..cold(1100) }, StopWhy::NotInPark),
            ("storage failure", Inputs { starts_blocked: true, ..cold(1100) }, StopWhy::NoAnswer),
            ("2 h", cold(1000 + MAX_HEAT_SECS), StopWhy::Cap),
            ("no data for long", Inputs { can_live: false, ..cold(1000 + MAYBE_NO_DATA_SECS) }, StopWhy::NoAnswer),
        ] {
            let (state, action) = decide(&i, &c);
            assert_eq!(action, off(want), "{what}");
            assert_ne!(state, State::Heating, "{what}");
        }
        assert_eq!(decide(&Inputs { can_live: false, ..cold(1100) }, &c), (State::NoData, None), "a short gap waits");
        // A Stop's hold, a refusal, a cooldown, a done morning, a test's start.
        for (what, c, i) in [
            ("held", Control { stopped_occurrence: Some(OCC), ..c }, cold(1100)),
            ("held, no data", Control { stopped_occurrence: Some(OCC), ..c }, Inputs { can_live: false, ..cold(1100) }),
            ("refused later", Control { start_refused: Some((Method::Climate, 9000)), ..c }, cold(1100)),
            ("cooldown", Control { cooldown_until: Some(9000), ..c }, cold(1100)),
            ("done", Control { once_done: Some(OCC), ..c }, Inputs { mode: Mode::Once, ..cold(1100) }),
        ] {
            assert_eq!(decide(&i, &c).1, off(StopWhy::NoAnswer), "{what}");
        }
        let test = may_heat(Method::Climate, 1000, PAGE);
        assert_eq!(decide(&cold(1100), &test).1, off(StopWhy::TestEnd));
        // A failed off is tried again a minute later, a refused one after ten;
        // only an accepted one ends it.
        let quiet = |now| Inputs { in_window: false, occurrence: None, ..cold(now) };
        for (o, retry) in [(Outcome::Failed, Some(RETRY_SECS)), (Outcome::Unknown, Some(RETRY_SECS)), (Outcome::Refused, Some(REFUSED_RETRY_SECS)), (Outcome::Ok, None)] {
            let mut t = test;
            after_action(&mut t, off(StopWhy::TestEnd).unwrap(), o, 1100);
            assert_eq!(t.on_record(), retry.is_some(), "{o:?}");
            if let Some(s) = retry {
                assert_eq!(decide(&quiet(1100 + s - 1), &t).1, None, "{o:?}");
                assert_eq!(decide(&quiet(1100 + s), &t).1, off(StopWhy::TestEnd), "{o:?}");
            }
        }
        // Heating on record with another method is stopped on its own.
        let mut two = may_heat(Method::Max, 1000, None);
        two.heating = heating(Method::Climate, 1000, 1000).heating;
        assert_eq!(decide(&cold(1100), &two), (State::Heating, stop(Method::Max, StopWhy::NoAnswer)));
        after_action(&mut two, stop(Method::Max, StopWhy::NoAnswer).unwrap(), Outcome::Ok, 1100);
        assert_eq!(two, heating(Method::Climate, 1000, 1000));
    }

    /// A refused off: the mark stays, holds back no start meanwhile, and goes
    /// on until the first refused off of the runner past the 2 h cap.
    #[test]
    fn a_refused_off_keeps_a_start_with_no_answer_until_the_cap() {
        let refuse = |c: &mut Control, why, now| after_action(c, stop(Method::Climate, why).unwrap(), Outcome::Refused, now);
        let cold = |now| Inputs { min_c: Some(-5.0), ..inputs(now) };
        let quiet = |now| Inputs { in_window: false, occurrence: None, ..cold(now) };

        // Normal starts go on: the same method, and another one.
        let mut c = may_heat(Method::Climate, 1000, PAGE);
        refuse(&mut c, StopWhy::TestEnd, 1100);
        assert_eq!((c.hold_until, c.start_refused, c.maybe(Method::Climate).unwrap().since), (None, None, 1000));
        assert_eq!(decide(&cold(1101), &c).1, START);
        assert_eq!(decide(&Inputs { method: Method::Max, ..cold(1101) }, &c).1, Some(Action::Start(Method::Max)));
        // One the car accepts ends it.
        after_action(&mut c, Action::Start(Method::Climate), Outcome::Ok, 1200);
        assert_eq!(c, heating(Method::Climate, 1000, 1200));

        // It never ends early, and does not go on for ever.
        let mut c = may_heat(Method::Climate, 1000, None);
        let (mut now, mut offs) = (1100, 0);
        while let Some(Action::Stop { why, .. }) = decide(&quiet(now), &c).1 {
            refuse(&mut c, why, now);
            offs += 1;
            assert_eq!(c.on_record(), now < 1000 + MAX_HEAT_SECS, "{now}");
            assert_eq!(why == StopWhy::Cap, now >= 1000 + MAX_HEAT_SECS, "{now}");
            now += REFUSED_RETRY_SECS;
        }
        assert_eq!(offs, 13);
        assert!(!c.on_record() && c.cooldown_until.is_some());
        // Unplugged, the same.
        let mut c = may_heat(Method::Climate, 1000, None);
        refuse(&mut c, StopWhy::Unplugged, 1000 + MAX_HEAT_SECS - 1);
        assert!(c.on_record());
        refuse(&mut c, StopWhy::Unplugged, 1000 + MAX_HEAT_SECS);
        assert!(!c.on_record());
        // The rest follows also then, plugged in again at once or not.
        let cap = 1000 + MAX_HEAT_SECS;
        for why in [StopWhy::Unplugged, StopWhy::NotInPark] {
            let mut c = may_heat(Method::Climate, 1000, None);
            refuse(&mut c, why, cap);
            assert_eq!((c.on_record(), c.cooldown_until), (false, Some(cap + COOLDOWN_SECS)), "{why:?}");
            assert_eq!(decide(&cold(cap + COOLDOWN_SECS - 1), &c), (State::Cooldown, None));
            assert_eq!(decide(&cold(cap + COOLDOWN_SECS), &c).1, START);
        }

        // A Stop of the owner never drops it. Until the runner's own cap off
        // is due nothing starts.
        let (cap, mut c) = (1000 + MAX_HEAT_SECS, may_heat(Method::Climate, 1000, None));
        refuse(&mut c, StopWhy::Requested, cap);
        assert_eq!(decide(&cold(cap + REFUSED_RETRY_SECS - 1), &c), (State::Cooldown, None));
        assert_eq!(decide(&cold(cap + REFUSED_RETRY_SECS), &c).1, stop(Method::Climate, StopWhy::Cap));

        // A refused off of confirmed heating ends it, as before, also when a
        // re-send had no answer.
        let mut c = may_heat(Method::Climate, 1000, None);
        c.heating = heating(Method::Climate, 1000, 1000).heating;
        refuse(&mut c, StopWhy::Window, 1100);
        assert!(!c.on_record());

        // A new start with no answer gets its off without that wait.
        let mut rt = Runtime { control: may_heat(Method::Climate, 1000, None), ..Runtime::default() };
        refuse(&mut rt.control, StopWhy::NoAnswer, 1100);
        let seq = begin_start(&mut rt, PAGE);
        assert!(start_wanted_in(&mut rt, seq, Method::Climate, 1200).0);
        assert_eq!(rt.control.maybe(Method::Climate).unwrap().off_after, None);
        // One that did not run leaves things as they were.
        start_not_run_in(&mut rt, seq, 1201);
        assert_eq!(rt.control.maybe(Method::Climate).unwrap().off_after, Some(1100 + REFUSED_RETRY_SECS));
        // A restart keeps the mark and may ask again at once.
        let back = restore_control(&save_control(&rt.control, 1300, 1_700_000_000), 5_000_000, 1_700_000_000);
        assert_eq!(back.maybe(Method::Climate).map(|k| (k.since, k.off_after)), Some((5_000_000 - 300, None)));
    }

    /// Later failures do not end it; an accepted start of the method does, and
    /// keeps its start time for the 2 h cap. Asleep ends it.
    #[test]
    fn what_ends_a_start_with_no_answer() {
        let start = Action::Start(Method::Climate);
        for o in [Outcome::Failed, Outcome::Refused, Outcome::Unknown] {
            let mut c = may_heat(Method::Climate, 1000, None);
            after_action(&mut c, start, o, 1100);
            assert!(c.maybe(Method::Climate).is_some() && c.heating.is_none(), "{o:?}");
        }
        let mut c = may_heat(Method::Climate, 1000, None);
        after_action(&mut c, start, Outcome::Ok, 1600);
        assert_eq!(c, heating(Method::Climate, 1000, 1600));
        let mut c = may_heat(Method::Climate, 1000, PAGE);
        ended_asleep(&mut c, 1100);
        assert!(!c.on_record());
        // A Stop finds it, with the shared-method rule.
        let mut rt = Runtime { control: may_heat(Method::Manual, 1000, None), ..Runtime::default() };
        assert_eq!(plan_test_stop_in(&rt, false), StopPlan::Stop(Method::Manual));
        assert_eq!(plan_test_stop_in(&rt, true), StopPlan::Shared(Method::Manual));
        assert!(stop_on(&mut rt, Some(OCC), true), "and takes the hold");
    }

    /// Item 5 and the marks: the owner and the command id are saved, and an
    /// older file's test is Sentry Mate's with an unknown id.
    #[test]
    fn the_owner_of_a_test_and_a_start_with_no_answer_survive_a_restart() {
        for from in [TestFrom::PiPage, TestFrom::Sm(ulid(SM_ID)), TestFrom::SmUnknown] {
            let mut c = heating(Method::Climate, 2000, 2000);
            c.test = Some(TestRun { since: 2000, from, ending: false, held_back: false });
            *c.maybe_mut(Method::Max) = Some(Maybe { since: 1900, tried: 1900, test: Some(from), off_after: None });
            *c.maybe_mut(Method::Manual) = Some(Maybe { since: 1800, tried: 1900, test: None, off_after: None });
            let r = restart_at(&c, 2000);
            assert_eq!(r.test.unwrap().from, from);
            let k = r.maybe(Method::Max).unwrap();
            assert_eq!((k.since, k.test), (1900 + RESTART_SHIFT, Some(from)));
            assert_eq!(r.maybe(Method::Manual).map(|k| (k.since, k.test)), Some((1800 + RESTART_SHIFT, None)));
        }
        // A file written by the version before: no owner.
        let old = r#"{"heatingMethod":"climate","heatingSince":1700000000,"heatingLastSent":1700000000,"testSince":1700000000}"#;
        let r = restore_control(&serde_json::from_str(old).unwrap(), 1_000_000, 1_700_000_060);
        assert_eq!(r.test.unwrap().from, TestFrom::SmUnknown);
        let mut rt = Runtime { control: r, ..Runtime::default() };
        assert!(!end_sm_tests_in(&mut rt, Some(&[ulid(SM_ID)]), Some(OCC), true), "a cancel names an id");
        assert!(end_sm_tests_in(&mut rt, None, Some(OCC), true), "cancel all, master off, unpair, the stop flag");
        assert!(rt.control.test.unwrap().ending);
        // The page's test is never ended by them, a restored one neither.
        let mut c = heating(Method::Climate, 2000, 2000);
        c.test = Some(TestRun { since: 2000, from: TestFrom::PiPage, ending: false, held_back: false });
        let mut rt = Runtime { control: restart_at(&c, 2000), ..Runtime::default() };
        assert!(!end_sm_tests_in(&mut rt, None, Some(OCC), true));
        assert!(!rt.control.test.unwrap().ending);
    }

    /// Item 2: a cancel (or an off switch) while the test's start is out: the
    /// test it records is ending and held back, so the next pass stops it. One
    /// that has not gone out yet does not go out.
    #[test]
    fn a_cancel_while_the_test_start_is_out_ends_the_test_it_records() {
        for ids in [None, Some(vec![ulid(SM_ID)])] {
            let mut rt = Runtime::default();
            let seq = begin_start(&mut rt, Some(TestFrom::Sm(ulid(SM_ID))));
            assert!(start_wanted_in(&mut rt, seq, Method::Climate, 1000).0);
            assert!(end_sm_tests_in(&mut rt, ids.as_deref(), Some(OCC), true));
            test_started_in(&mut rt, TestFrom::Sm(ulid(SM_ID)), Method::Climate, false, 1003, Some(seq));
            let t = rt.control.test.unwrap();
            assert!(t.ending && t.held_back);
            assert_eq!(rt.control.stopped_occurrence, Some(OCC), "and the automation does not start at once");
            assert_eq!(decide(&Inputs { min_c: Some(-5.0), ..inputs(1004) }, &rt.control).1, stop(Method::Climate, StopWhy::TestEnd));
            // Before the frame: nothing goes out.
            let mut rt = Runtime::default();
            let seq = begin_start(&mut rt, Some(TestFrom::Sm(ulid(SM_ID))));
            assert!(end_sm_tests_in(&mut rt, ids.as_deref(), Some(OCC), true));
            assert!(!start_wanted_in(&mut rt, seq, Method::Climate, 1000).0);
            assert!(!rt.control.on_record());
        }
        // Another command's id, or the page's own start: not ended.
        let mut rt = Runtime::default();
        let other = begin_start(&mut rt, Some(TestFrom::Sm(ulid(SM_ID2))));
        let page = begin_start(&mut rt, PAGE);
        assert!(!end_sm_tests_in(&mut rt, Some(&[ulid(SM_ID)]), Some(OCC), true));
        assert!(end_sm_tests_in(&mut rt, None, Some(OCC), true));
        assert!(sending(&rt, other).unwrap().ended && !sending(&rt, page).unwrap().ended);
        // A start with no answer still names the test a cancel can end.
        let rt = Runtime { control: may_heat(Method::Climate, 1000, Some(TestFrom::Sm(ulid(SM_ID)))), ..Runtime::default() };
        assert_eq!(sm_test_id_in(&rt), Some(ulid(SM_ID)));
    }

    /// Item 2: the cancel flag is asked under the lock that decides, before
    /// anything becomes the new command's test.
    #[test]
    fn a_cancelled_start_takes_nothing_over() {
        let sm = TestFrom::Sm(ulid(SM_ID));
        let mut held = heating(Method::Climate, 1000, 1000);
        assert!(take_hold(&mut held, Some(OCC), true));
        let mut held_test = held;
        held_test.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: true });
        for control in [held, held_test, Control::default()] {
            let mut rt = Runtime { control, ..Runtime::default() };
            let seq = begin_start(&mut rt, Some(sm));
            let (plan, saved) = plan_test_start_in(&mut rt, Method::Manual, sm, Some(OCC), 3000, seq, &|| true, || true);
            assert_eq!((plan, saved.is_none(), rt.control), (TestPlan::Cancelled, true, control));
            // The same when an off switch marked the start itself.
            rt.in_flight[0].ended = true;
            let (plan, _) = plan_test_start_in(&mut rt, Method::Manual, sm, Some(OCC), 3000, seq, NO_CANCEL, || true);
            assert_eq!((plan, rt.control), (TestPlan::Cancelled, control));
        }
    }

    /// Item 4: a held-back test gets no re-send, inside the window and outside.
    #[test]
    fn a_held_back_test_is_not_sent_again_outside_the_window_either() {
        let mut c = heating(Method::Climate, 1000, 1000);
        // Its 30 min are not over at the first re-send.
        c.test = Some(TestRun { since: 1300, from: TestFrom::PiPage, ending: false, held_back: true });
        let now = 1000 + RESEND_SECS;
        for (in_window, occurrence) in [(true, Some(OCC)), (false, None), (true, Some(OCC + 1))] {
            let i = Inputs { in_window, occurrence, min_c: Some(-5.0), ..inputs(now) };
            assert_eq!(decide(&i, &c), (State::Heating, None), "{occurrence:?}");
            let mut free = c;
            free.test.as_mut().unwrap().held_back = false;
            assert_eq!(decide(&i, &free).1, START, "{occurrence:?}");
        }
    }

    /// Item 6: an automatic start or re-send is not sent after a Stop, a cancel
    /// of its test or another run took its place; a stop only for its own run.
    #[test]
    fn the_runner_sends_nothing_decided_before_a_change() {
        let run = heating(Method::Climate, 1000, 1000);
        let on = |control| Runtime { control, ..Runtime::default() };
        // Nothing changed.
        for c in [Control::default(), run] {
            let mut rt = on(c);
            let seq = begin_start(&mut rt, None);
            assert!(start_wanted_in(&mut rt, seq, Method::Climate, 2200).0);
            assert!(start_wanted_in(&mut rt, seq, Method::Climate, 2201).0, "a second write of the same start");
        }
        // A Stop, in the window or out of it (where no hold is taken).
        for (c, occ) in [(Control::default(), Some(OCC)), (run, Some(OCC)), (Control::default(), None), (run, None)] {
            let mut rt = on(c);
            let seq = begin_start(&mut rt, None);
            let _ = stop_on(&mut rt, occ, true);
            assert!(!start_wanted_in(&mut rt, seq, Method::Climate, 2200).0);
            assert!(rt.control.maybe(Method::Climate).is_none());
        }
        // The run ended, or is another one (start, method, test).
        let mut test = run;
        test.test = Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: false, held_back: false });
        let mut other = test;
        other.test.as_mut().unwrap().from = TestFrom::Sm(ulid(SM_ID));
        for (decided, now) in [
            (run, Control::default()),
            (run, heating(Method::Climate, 1500, 1500)),
            (run, heating(Method::Max, 1000, 1000)),
            (test, other),
            (test, run),
        ] {
            for off in [false, true] {
                let mut rt = on(decided);
                let seq = if off { begin_off(&mut rt, true) } else { begin_start(&mut rt, None) };
                rt.control = now;
                assert!(!still_wanted(&rt, seq), "{decided:?} {now:?}");
            }
        }
        let mut rt = on(run);
        let off = begin_off(&mut rt, true);
        assert!(still_wanted(&rt, off));
    }

    /// Items 7 and 8: a start waits for offs taken before it and for the
    /// runner's; an off for starts before it; never both ways.
    #[test]
    fn a_start_and_an_off_never_wait_for_each_other() {
        let mut rt = Runtime::default();
        let start = begin_start(&mut rt, PAGE);
        let stop = begin_off(&mut rt, false);
        let late = begin_start(&mut rt, PAGE);
        let plan = |rt: &mut Runtime| plan_test_start_in(rt, Method::Climate, TestFrom::PiPage, None, 1, late, NO_CANCEL, || false).0;
        assert!(!in_the_way(&rt, start) && in_the_way(&rt, stop) && in_the_way(&rt, late));
        assert_eq!(plan(&mut rt), TestPlan::Wait);
        end_sending(&mut rt, start);
        assert!(!in_the_way(&rt, stop), "only starts from before it");
        end_sending(&mut rt, stop);
        assert!(!in_the_way(&rt, late));
        // The runner's off waits for nothing, so any test start waits for it.
        let runner = begin_off(&mut rt, true);
        assert_eq!(plan(&mut rt), TestPlan::Wait);
        end_sending(&mut rt, runner);
        assert_eq!(plan(&mut rt), TestPlan::Start(Method::Climate));
    }

    // ---- through the runner and the page, with a simulated car

    use crate::carlink::heat::{command, set_test_car, TestCar};
    use crate::carlink::sim::SimCar;
    use sentryusb_carlink::payload::How;
    use sentryusb_tesla_ble::carlink::lease::{CarReply, NotSent, SendOutcome, UnknownWhy};
    use sentryusb_tesla_ble::carlink::read::Sleep;

    fn sim_car() -> &'static TestCar {
        let env = std::sync::Arc::new(crate::carlink::env::FakeEnv::new(1_790_000_000_000));
        env.follow_tokio();
        set_test_car(SimCar::new(env.clone()), env)
    }

    /// What the page and the status say for all six commands: plain words,
    /// and "it may have happened" only for a frame with no usable answer.
    #[tokio::test(start_paused = true)]
    async fn the_page_and_the_status_never_name_a_helper_verb() {
        let clear = |text: &str| {
            for m in [Method::Manual, Method::Climate, Method::Max] {
                assert!(!text.contains(m.start_verb()) && !text.contains(m.stop_verb()), "{text}");
            }
        };
        for (m, on, words) in [
            (Method::Manual, true, "start battery heating"),
            (Method::Manual, false, "stop battery heating"),
            (Method::Climate, true, "turn climate on"),
            (Method::Climate, false, "turn climate off"),
            (Method::Max, true, "turn Max (Defrost) on"),
            (Method::Max, false, "turn Max (Defrost) off"),
        ] {
            for (what, o, may) in failures() {
                let _g = test_runtime().await;
                let (t, sh) = (sim_car(), automation());
                t.car.outcomes([o]);
                let sent = if on {
                    send_start(m, crate::carlink::heat::HeatKey::Test(0), crate::carlink::heat::StartKind::First, &|| Ready::Go).await
                } else {
                    send_stop(m, &|| true).await
                };
                let Sent::Done(Err((outcome, text))) = sent else { panic!("{what}") };
                // The page's reply to a button.
                let (_, reply) = test_reply(m, on, Sent::Done(Err((outcome, text.clone()))));
                assert!(reply.0.to_string().contains(&text), "{}", reply.0);
                let wire = match what {
                    "refused" => format!("The car refused to {words}: no"),
                    _ if may => format!("The car did not answer when asked to {words}; it may have happened"),
                    _ => format!("Could not {words}"),
                };
                assert!(text.starts_with(&wire), "{what}: {text}");
                assert_eq!(text.contains("it may have happened"), may, "{what}");
                clear(&text);
                // The status Sentry Mate gets, and the page's last error.
                let action = if on { Action::Start(m) } else { Action::Stop { method: m, why: StopWhy::Requested } };
                let mut rt = lock(runtime());
                rt.last_failed = Some((action, outcome));
                rt.last_error = Some(text.clone());
                rt.failed_at = Some(mono_now());
                rt.mqtt = MqttState::Connected;
                let settings = lock(&sh.settings).clone();
                assert_eq!(wire_state(&settings, &rt, mono_now(), local_now()), (State::Error, Some(wire)), "{what}");
                assert_eq!(status_body(&settings, &rt, mono_now(), local_now())["lastError"], json!(text));
            }
            // Accepted, and not sent at all.
            let (_, ok) = test_reply(m, on, Sent::Done(Ok(String::new())));
            assert_eq!(ok.0["message"], json!(format!("The car accepted the command to {words}")));
            assert_eq!(ok.0["verb"], json!(if on { m.start_verb() } else { m.stop_verb() }), "the reply's fields stay");
            let (_, held) = test_reply(m, on, Sent::Held(NotSentWhy::Busy));
            let held = held.0.to_string();
            assert!(held.contains(&format!("The command to {words} was not sent: Bluetooth is busy")), "{held}");
            clear(&held);
        }
    }

    /// The automation on, with a window around now.
    fn automation() -> Shared {
        let minute = local_now().minute;
        let settings = Settings {
            enabled: true,
            method: Method::Climate,
            mqtt_url: "mqtts://broker.lan".into(),
            window_start: (minute + 1440 - 120) % 1440,
            window_end: (minute + 120) % 1440,
            window_days: 127,
            ..Settings::default()
        };
        let mqtt = watch::channel(settings.mqtt_config()).0;
        Shared { settings: Mutex::new(settings), wake: Notify::new(), mqtt }
    }

    fn sent_cmds(t: &TestCar) -> Vec<sentryusb_tesla_ble::carlink::cmd::CarCmd> {
        t.car.sends().into_iter().filter_map(|e| e.cmd).collect()
    }

    fn control() -> Control {
        lock(runtime()).control
    }

    /// What can come back for a frame, and whether the car may be heating
    /// after it.
    fn failures() -> [(&'static str, SendOutcome, bool); 5] {
        [
            ("not written", SendOutcome::NotSent(NotSent::Connect("out of range".into())), false),
            ("not executed", SendOutcome::NotExecuted("busy".into()), false),
            ("refused", SendOutcome::Replied(CarReply::Refused("no".into())), false),
            ("written, no answer", SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "no answer".into() }, true),
            ("waiting for the key card", SendOutcome::WaitingForTap, true),
        ]
    }

    /// Whether the mark was on record each time a frame went out.
    fn mark_seen_at_send(t: &TestCar) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = std::sync::Arc::clone(&seen);
        *t.car.0.on_send.lock().unwrap() = Some(Box::new(move |_| {
            s.store(control().maybe(Method::Climate).is_some(), std::sync::atomic::Ordering::SeqCst);
        }));
        seen
    }

    #[tokio::test(start_paused = true)]
    async fn an_automatic_start_with_no_answer_is_stopped_once_it_is_not_wanted() {
        for (what, o, may) in failures() {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let seen = mark_seen_at_send(t);
            t.car.outcomes(vec![o; 4]);
            tick(&sh).await;
            let c = control();
            assert_eq!((c.heating, c.maybe(Method::Climate).is_some(), warmup_heating_on_record()), (None, may, may), "{what}");
            assert!(!may || seen.load(std::sync::atomic::Ordering::SeqCst), "{what}: marked before the frame");
            let body = status_body(&lock(&sh.settings), &lock(runtime()), mono_now(), local_now());
            assert_eq!((body["heating"].clone(), body["maybeHeating"].clone()), (json!(false), if may { json!("climate") } else { json!(null) }), "{what}");
            assert_ne!(body["state"], "heating", "{what}");
            assert_ne!(live_warm().state, State::Heating, "{what}");
            // Switched off: the off goes out only when the car may be heating.
            t.car.0.outcomes.lock().unwrap().clear();
            let before = sent_cmds(t).len();
            lock(&sh.settings).enabled = false;
            lock(runtime()).control.hold_until = None;
            tick(&sh).await;
            let want = if may { vec![command(How::Climate, false)] } else { vec![] };
            assert_eq!(sent_cmds(t)[before..], want, "{what}");
            assert!(!control().on_record(), "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_re_send_with_no_answer_keeps_the_run_and_its_start_time() {
        for (what, o, may) in failures() {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let since = mono_now() - RESEND_SECS;
            lock(runtime()).control = heating(Method::Climate, since, since);
            t.car.outcomes(vec![o; 4]);
            tick(&sh).await;
            let c = control();
            assert_eq!(c.heating, heating(Method::Climate, since, since).heating, "{what}: still on record");
            assert_eq!(c.maybe(Method::Climate).map(|k| k.since), may.then_some(since), "{what}");
            // One off ends both.
            t.car.0.outcomes.lock().unwrap().clear();
            let before = sent_cmds(t).len();
            lock(&sh.settings).enabled = false;
            lock(runtime()).control.hold_until = None;
            tick(&sh).await;
            assert_eq!(sent_cmds(t)[before..], [command(How::Climate, false)], "{what}");
            assert!(!control().on_record(), "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_test_with_no_answer_is_stopped_by_the_runner() {
        for (what, o, may) in failures() {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let seen = mark_seen_at_send(t);
            t.car.outcomes(vec![o; 4]);
            let (code, body) = page_start(Some(Method::Climate), async { Ok(()) }).await;
            assert!(!code.is_success(), "{what}");
            let c = control();
            assert_eq!((c.heating, c.test, c.maybe(Method::Climate).map(|k| k.test)), (None, None, may.then_some(PAGE)), "{what}");
            if may {
                assert!(body.0.to_string().contains("The car did not answer when asked to turn climate on; it may have happened. The Pi now sends a stop"), "{what}: {}", body.0);
                assert!(seen.load(std::sync::atomic::Ordering::SeqCst), "{what}");
            }
            // The automation is on and due, but a test's start is never retried.
            t.car.0.outcomes.lock().unwrap().clear();
            let before = sent_cmds(t).len();
            tick(&sh).await;
            assert_eq!(sent_cmds(t)[before..], [command(How::Climate, !may)], "{what}");
        }
    }

    /// A page Stop ends a start with no answer itself.
    #[tokio::test(start_paused = true)]
    async fn the_page_stop_ends_a_start_with_no_answer() {
        for refused in [false, true] {
            let _g = test_runtime().await;
            let t = sim_car();
            lock(runtime()).control = may_heat(Method::Climate, mono_now(), None);
            if refused {
                t.car.outcomes([SendOutcome::Replied(CarReply::Refused("no".into()))]);
            }
            let (code, _) = page_stop(None, async { Ok(()) }).await;
            assert_eq!(sent_cmds(t), [command(How::Climate, false)]);
            assert_eq!((code.is_success(), control().on_record()), (!refused, refused));
            if refused {
                // The runner waits, another Stop does not.
                let sh = automation();
                lock(&sh.settings).enabled = false;
                tick(&sh).await;
                assert_eq!(sent_cmds(t).len(), 1);
                let (code, _) = page_stop(None, async { Ok(()) }).await;
                assert_eq!(code, StatusCode::OK);
                assert_eq!(sent_cmds(t), [command(How::Climate, false), command(How::Climate, false)]);
                assert!(!control().on_record());
            }
        }
    }

    /// The readings still say plugged in, the car is unplugged and refuses the
    /// off: one off, then no start for RETRY_SECS and no second off before
    /// REFUSED_RETRY_SECS.
    #[tokio::test(start_paused = true)]
    async fn a_refused_off_after_a_held_start_does_not_loop() {
        for confirmed in [false, true] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let began = mono_now();
            lock(runtime()).control =
                if confirmed { heating(Method::Climate, began - RESEND_SECS, began - RESEND_SECS) } else { may_heat(Method::Climate, began, None) };
            t.car.set(|s| s.charge.plugged = Some(false));
            t.car.outcomes(vec![SendOutcome::Replied(CarReply::Refused("no".into())); 10]);
            let off = command(How::Climate, false);
            tick(&sh).await;
            assert_eq!(sent_cmds(t), std::slice::from_ref(&off), "{confirmed}");
            assert_eq!(control().maybe(Method::Climate).is_some(), !confirmed);
            let until = control().hold_until.unwrap();
            assert!(until >= began + RETRY_SECS);
            // The passes the refused off wakes: nothing is read or sent.
            let contact = t.car.ops().len();
            for _ in 0..3 {
                tick(&sh).await;
            }
            assert_eq!(t.car.ops().len(), contact, "{confirmed}");
            // The hold is over: the start is read and held again, no off yet.
            lock(runtime()).control.hold_until = None;
            tick(&sh).await;
            assert!(t.car.ops().len() > contact, "{confirmed}");
            assert!(control().hold_until.is_some(), "{confirmed}");
            assert_eq!(sent_cmds(t).len(), 1, "{confirmed}");
            if !confirmed {
                // The next off is due.
                {
                    let mut rt = lock(runtime());
                    rt.control.hold_until = None;
                    rt.control.maybe_mut(Method::Climate).as_mut().unwrap().off_after = Some(0);
                }
                tick(&sh).await;
                assert_eq!(sent_cmds(t), [off.clone(), off]);
            }
        }
    }

    /// "May be heating" cannot be saved: no start goes out, from the runner, its
    /// re-send or the page, nothing stays marked, and the owner reads why. Stops
    /// go out all the same.
    #[tokio::test(start_paused = true)]
    async fn a_full_disk_holds_back_every_start_and_no_stop() {
        const WHY: &str = "Could not turn climate on: the Pi could not save its state (storage full or read-only)";
        for what in ["automatic", "re-send", "page"] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let since = mono_now() - RESEND_SECS;
            let before = if what == "re-send" { heating(Method::Climate, since, since) } else { Control::default() };
            lock(runtime()).control = before;
            lock(runtime()).mqtt = MqttState::Connected;
            test_disk_full(true);
            if what == "page" {
                let (code, body) = page_start(Some(Method::Climate), async { Ok(()) }).await;
                assert!(!code.is_success() && body.0.to_string().contains(WHY), "{}", body.0);
            } else {
                tick(&sh).await;
                let c = control();
                assert!(c.unsaved_until.is_some() && c.hold_until.is_none(), "{what}: not again at once, and no stop waits");
                let rt = lock(runtime());
                let settings = lock(&sh.settings).clone();
                assert_eq!(status_body(&settings, &rt, mono_now(), local_now())["lastError"], json!(WHY));
                if what == "automatic" {
                    assert_eq!(wire_state(&settings, &rt, mono_now(), local_now()), (State::Error, Some(WHY.into())));
                }
            }
            assert!(t.car.events().is_empty(), "{what}: the car is left alone: {:?}", t.car.ops());
            assert_eq!((control().heating, control().maybe), (before.heating, [None; 3]), "{what}");
            // The page's Stop and the runner's.
            if what == "page" {
                lock(runtime()).control = heating(Method::Climate, since, since);
                assert_eq!(page_stop(None, async { Ok(()) }).await.0, StatusCode::OK);
            } else {
                lock(runtime()).control = heating(Method::Climate, since, since);
                lock(&sh.settings).enabled = false;
                tick(&sh).await;
            }
            assert_eq!(sent_cmds(t), [command(How::Climate, false)], "{what}");
            assert!(!control().on_record(), "{what}");
        }
    }

    /// The storage fails between that look and the frame: nothing goes out
    /// either. The next tries leave the car alone; with the storage back the
    /// automatic start comes by itself at the next one.
    #[tokio::test(start_paused = true)]
    async fn a_disk_that_fills_up_during_the_reads_holds_the_frame_back() {
        for what in ["automatic", "re-send"] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let since = mono_now() - RESEND_SECS;
            if what == "re-send" {
                lock(runtime()).control = heating(Method::Climate, since, since);
            }
            *t.car.0.read_ms.lock().unwrap() = 1000;
            let full = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                test_disk_fills_up();
            };
            tokio::join!(tick(&sh), full);
            assert!(sent_cmds(t).is_empty() && t.car.ops().contains(&"drive"), "{what}: {:?}", t.car.ops());
            assert_eq!(control().maybe, [None; 3], "{what}");
            let contact = t.car.ops().len();
            for _ in 0..3 {
                lock(runtime()).control.unsaved_until = None;
                tick(&sh).await;
            }
            assert_eq!(t.car.ops().len(), contact, "{what}");
            test_disk_full(false);
            assert!(control().unsaved_until.is_some_and(|u| u <= mono_now() + RETRY_SECS), "{what}");
            lock(runtime()).control.unsaved_until = None;
            tick(&sh).await;
            assert_eq!(sent_cmds(t), [command(How::Climate, true)], "{what}");
        }
    }

    /// A Climate test that has ended, so the runner stops it: on record, or a
    /// start with no usable answer.
    fn ending_test(on_record: bool, since: u64) -> Control {
        if !on_record {
            return may_heat(Method::Climate, since, PAGE);
        }
        let mut c = heating(Method::Climate, since, since);
        c.test = Some(TestRun { since, from: TestFrom::PiPage, ending: true, held_back: true });
        c
    }

    /// The service starts again with what is on file; 60 s have passed.
    fn restart_service() {
        let mut rt = lock(runtime());
        let saved = save_control(&rt.control, mono_now(), unix_now());
        rt.control = restore_control(&saved, mono_now(), unix_now());
    }

    /// The last restart is [`LOADED_TRY_SECS`] ago.
    fn loaded_long_ago() {
        let now = mono_now();
        lock(runtime()).control.loaded.as_mut().unwrap().at = now - LOADED_TRY_SECS;
    }

    /// The clock jumped 3 h ahead while heating ran for minutes, then the
    /// service restarted: the stop is tried for 30 min before it is given up
    /// (the gear can't be read), and a refused off does not end "may be heating"
    /// at once. Restarts begin those 30 min again, but not for ever.
    #[tokio::test(start_paused = true)]
    async fn heating_that_looks_hours_old_after_a_restart_is_not_given_up_at_once() {
        for on_record in [true, false] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            lock(runtime()).control = ending_test(on_record, mono_now() - 3 * 3600);
            t.car.set(|s| s.drive_fail = 10_000);
            let give_up_tries = |restart_every: usize| {
                let sh = &sh;
                async move {
                    for n in 1..=1000 {
                        tick(sh).await;
                        if !control().on_record() {
                            return n;
                        }
                        a_minute_later();
                        lock(runtime()).control.loaded.as_mut().unwrap().at -= RETRY_SECS;
                        if n % restart_every == 0 {
                            restart_service();
                        }
                    }
                    panic!("never given up");
                }
            };
            restart_service();
            assert_eq!(give_up_tries(usize::MAX).await, 31, "{on_record}: at 0, 1, ... 30 min");
            assert!(lock(runtime()).last_error.as_deref().is_some_and(|e| e.ends_with("Check the car.")));
            assert!(sent_cmds(t).is_empty() && control().loaded.is_none());
            // A restart every 10 min.
            lock(runtime()).control = ending_test(on_record, mono_now() - 3 * 3600);
            restart_service();
            assert_eq!(give_up_tries(10).await, LOADED_OFFS_MAX as usize, "{on_record}");
        }
        // The car refuses the off of a start with no answer.
        let now = 1_000_000;
        let cap = Action::Stop { method: Method::Climate, why: StopWhy::Cap };
        let mut c = may_heat(Method::Climate, now - 3 * 3600, None);
        c.loaded = Some(Loaded { at: now, offs: 1 });
        for (at, kept) in [(now, true), (now + LOADED_TRY_SECS - 1, true), (now + LOADED_TRY_SECS, false)] {
            after_action(&mut c, cap, Outcome::Refused, at);
            assert_eq!(c.on_record(), kept, "{at}");
        }
        assert!(c.cooldown_until.is_some() && c.loaded.is_none());
    }

    /// A start the Pi can't save delays no stop: neither the heating on record
    /// nor the off for a start with no answer waits for the next try.
    #[test]
    fn a_start_that_cannot_be_saved_delays_no_stop() {
        let now = 1_000_000;
        let held = |c: Control| Control { unsaved_until: Some(now + RETRY_SECS), ..c };
        let i = Inputs { min_c: Some(-5.0), ..inputs(now) };
        assert!(matches!(decide(&i, &Control::default()).1, Some(Action::Start(_))));
        assert_eq!(decide(&i, &held(Control::default())).1, None);
        assert!(matches!(decide(&Inputs { now: now + RETRY_SECS, ..i }, &held(Control::default())).1, Some(Action::Start(_))));
        let running = held(heating(i.method, now - 60, now - 60));
        assert!(matches!(decide(&Inputs { enabled: false, ..i }, &running).1, Some(Action::Stop { why: StopWhy::Off, .. })));
        let maybe = may_heat(i.method, now - 60, None);
        assert!(matches!(decide(&i, &maybe).1, Some(Action::Start(_))), "the next start resolves it");
        assert!(matches!(decide(&i, &held(maybe)).1, Some(Action::Stop { why: StopWhy::NoAnswer, .. })));
    }

    /// A save that worked lately is enough; after a failed one every start
    /// tries again.
    #[tokio::test]
    async fn the_storage_is_tested_before_a_start_but_not_every_time() {
        let _g = test_runtime().await;
        let tries = std::cell::Cell::new(0);
        let ask = || {
            savable("a-file-of-this-test", || {
                tries.set(tries.get() + 1);
                write_state("a-file-of-this-test", b"x").is_ok()
            })
        };
        assert!(ask() && ask());
        assert_eq!(tries.get(), 1);
        *lock(&WRITTEN_AT).get_mut("a-file-of-this-test").unwrap() -= SAVE_TRUSTED_SECS;
        assert!(ask());
        assert_eq!(tries.get(), 2, "long ago");
        test_disk_fills_up();
        assert!(write_state("a-file-of-this-test", b"x").is_err());
        assert!(!ask() && !ask());
        assert_eq!(tries.get(), 4);
        test_disk_full(false);
        assert!(ask());
    }

    /// The runner's next try is due: the pause after the last one is over.
    fn a_minute_later() {
        let mut rt = lock(runtime());
        rt.control.hold_until = None;
        for (first, last) in rt.control.unread.iter_mut().flatten() {
            (*first, *last) = (*first - RETRY_SECS, *last - RETRY_SECS);
        }
    }

    /// v1.3.4 (E.2): the gear can't be read once: nothing is sent, the heating
    /// stays on record, and the stop goes out a minute later (after a restart
    /// in between too). The passes in between neither read nor send.
    #[tokio::test(start_paused = true)]
    async fn a_stop_that_cannot_read_the_gear_is_sent_again_a_minute_later() {
        for (on_record, restarted) in [(true, false), (true, true), (false, false), (false, true)] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let since = mono_now() - 60;
            lock(runtime()).control = ending_test(on_record, since);
            t.car.set(|s| s.drive_fail = 1);
            let began = mono_now();
            tick(&sh).await;
            assert!(sent_cmds(t).is_empty());
            let c = control();
            assert!(c.on_record() && c.past_cap(Method::Climate, since + MAX_HEAT_SECS));
            assert!(c.hold_until.is_some_and(|h| h >= began + RETRY_SECS), "a minute's pause");
            assert_eq!(
                lock(runtime()).last_error.as_deref(),
                Some("Could not turn climate off: the gear could not be read. Nothing was sent. The Pi tries again every minute.")
            );
            let contact = t.car.ops().len();
            for _ in 0..3 {
                tick(&sh).await;
            }
            assert_eq!(t.car.ops().len(), contact, "no reads before the minute is over");
            if restarted {
                restart_service();
                assert!(control().on_record(), "a restart keeps it");
            } else {
                lock(runtime()).control.hold_until = None;
            }
            tick(&sh).await;
            assert_eq!(sent_cmds(t), [command(How::Climate, false)], "{on_record} {restarted}");
            assert!(!control().on_record());
            let rt = lock(runtime());
            assert_eq!((&rt.last_error, rt.failed_at), (&None, None), "no word of a stop still being tried");
        }
    }

    /// v1.3.4 (E.2): the gear can't be read until the 2 h cap, counted from the
    /// heating's (or the mark's) own start, across a restart: no off is ever
    /// sent, the heating ends as an error that says to check the car, and
    /// nothing starts in the cap's cooldown.
    #[tokio::test(start_paused = true)]
    async fn a_gear_that_cannot_be_read_until_the_cap_ends_in_an_error() {
        for on_record in [true, false] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            lock(runtime()).mqtt = MqttState::Connected;
            // Just before the cap: still tried again.
            lock(runtime()).control = ending_test(on_record, mono_now() - MAX_HEAT_SECS + 30);
            t.car.set(|s| s.drive_fail = 100);
            tick(&sh).await;
            assert!(control().on_record(), "{on_record}");
            // The same heating past the cap, after a restart: the tries are
            // counted again, with a pause in between.
            lock(runtime()).control = ending_test(on_record, mono_now() - MAX_HEAT_SECS);
            restart_service();
            loaded_long_ago();
            for _ in 0..2 {
                tick(&sh).await;
                assert!(control().on_record() && control().hold_until.is_some(), "{on_record}");
                a_minute_later();
            }
            tick(&sh).await;
            let c = control();
            assert!(sent_cmds(t).is_empty() && !t.car.ops().contains(&"wake"));
            assert!(!c.on_record() && c.test.is_none() && c.cooldown_until.is_some(), "{on_record}");
            const WHY: &str = "The Pi could not confirm that the heating stopped, so climate may still be on. Check the car.";
            {
                let rt = lock(runtime());
                let settings = lock(&sh.settings).clone();
                assert_eq!(wire_state(&settings, &rt, mono_now(), local_now()), (State::Error, Some(WHY.into())));
                let body = status_body(&settings, &rt, mono_now(), local_now());
                assert_eq!((body["state"].clone(), body["lastError"].clone(), body["lastAction"].clone()), (json!("error"), json!(WHY), json!("gave-up")));
            }
            let contact = t.car.ops().len();
            tick(&sh).await;
            assert_eq!(t.car.ops().len(), contact, "nothing starts, nothing is asked again");
            assert!(lock(runtime()).failed_at.is_some(), "the error stays");
        }
    }

    /// v1.3.4: the first stop at the cap meets a short Bluetooth failure (no
    /// connection, or a read that fails): it is tried again, and the off goes
    /// out. A Stop of the owner that failed long before does not count.
    #[tokio::test(start_paused = true)]
    async fn a_short_failure_at_the_cap_does_not_leave_the_heating_on() {
        for no_lease in [true, false] {
            for old_try in [true, false] {
                let _g = test_runtime().await;
                let (t, sh) = (sim_car(), automation());
                let mut c = ending_test(true, mono_now() - MAX_HEAT_SECS);
                let t0 = mono_now() - UNREAD_GAP_SECS;
                c.unread[Method::Climate as usize] = old_try.then_some((t0, t0));
                lock(runtime()).control = c;
                t.car.set(|s| if no_lease { s.lease_fail = true } else { s.drive_fail = 2 });
                for _ in 0..2 {
                    tick(&sh).await;
                    assert!(control().on_record() && sent_cmds(t).is_empty(), "{no_lease} {old_try}");
                    a_minute_later();
                }
                t.car.set(|s| s.lease_fail = false);
                tick(&sh).await;
                assert_eq!(sent_cmds(t), [command(How::Climate, false)], "{no_lease} {old_try}");
                assert!(!control().on_record());
            }
        }
    }

    /// The tries in a row are over with an off that was written, and with the
    /// heating; heating that is not on record has none.
    #[tokio::test(start_paused = true)]
    async fn only_failed_reads_in_a_row_count_towards_giving_up() {
        let _g = test_runtime().await;
        let (t, _sh) = (sim_car(), automation());
        let m = Method::Climate;
        t.car.set(|s| s.drive_fail = 2);
        assert!(matches!(send_stop(m, &|| true).await, Sent::Retry(_)));
        assert_eq!(control().unread, [None; 3]);
        lock(runtime()).control = ending_test(true, mono_now() - MAX_HEAT_SECS);
        assert!(matches!(send_stop(m, &|| true).await, Sent::Retry(_)));
        assert!(control().unread_since(m, mono_now()).is_some());
        assert!(matches!(send_stop(m, &|| true).await, Sent::Done(Ok(_))));
        assert_eq!(control().unread, [None; 3]);
        let mut c = ending_test(true, 0);
        c.note_unread(m, 100);
        c.note_unread(m, 160);
        assert_eq!(c.unread_since(m, 220), Some(100));
        assert!(!c.last_try(m, 220), "not past the cap");
        assert_eq!(c.unread_since(m, 160 + UNREAD_GAP_SECS), None);
        after_action(&mut c, Action::Stop { method: m, why: StopWhy::GaveUp }, Outcome::Ok, 220);
        assert_eq!(c.unread, [None; 3]);
    }

    /// v1.3.4 (E.2): "check the car" is shown whatever the state would be: a
    /// re-send the gate refused before, the warm-up switched off (a test's
    /// heating too), the broker not usable. Heating still goes first.
    #[tokio::test(start_paused = true)]
    async fn the_error_of_a_stop_that_gave_up_is_never_hidden() {
        for hidden_by in ["refused re-send", "off", "broker", "not set up"] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            {
                let mut rt = lock(runtime());
                rt.mqtt = if hidden_by == "broker" { MqttState::Error } else { MqttState::Connected };
                rt.control = ending_test(true, mono_now() - MAX_HEAT_SECS);
                let now = mono_now();
                rt.control.unread[Method::Climate as usize] = Some((now - GIVE_UP_AFTER_SECS, now - RETRY_SECS));
                let mut settings = lock(&sh.settings);
                match hidden_by {
                    "refused re-send" => rt.gate_refused = settings.occurrence(local_now()),
                    "off" => settings.enabled = false,
                    "not set up" => settings.mqtt_url.clear(),
                    _ => {}
                }
            }
            t.car.set(|s| s.drive_fail = 1);
            tick(&sh).await;
            assert!(!control().on_record() && sent_cmds(t).is_empty(), "{hidden_by}");
            let mut rt = lock(runtime());
            let settings = lock(&sh.settings).clone();
            let now = mono_now();
            let (state, msg) = wire_state(&settings, &rt, now, local_now());
            assert!(state == State::Error && msg.is_some_and(|m| m.ends_with("Check the car.")), "{hidden_by}");
            assert_eq!(status_body(&settings, &rt, now, local_now())["state"], json!("error"), "{hidden_by}");
            let later = now + ERROR_SHOWN_SECS;
            assert_ne!(wire_state(&settings, &rt, later, local_now()).0, State::Error, "{hidden_by}");
            // An off for another method does not take the error away; one for
            // this method, or a sleeping car, does.
            settle_error(&mut rt, Some(Method::Max));
            assert!(gave_up_error(&rt, now).is_some());
            settle_error(&mut rt, if hidden_by == "off" { None } else { Some(Method::Climate) });
            assert!(gave_up_error(&rt, now).is_none() && rt.last_error.is_none());
            rt.control = heating(Method::Climate, now, now);
            assert_eq!(wire_state(&settings, &rt, now, local_now()).0, State::Heating);
        }
    }

    /// v1.3.4: while the gear can't be read the car may fall asleep: the next
    /// try sees that, reads no gear, wakes nothing and ends the heating. A BCS
    /// read that fails reads no gear either. A good read of another gear
    /// releases, without an error.
    #[tokio::test(start_paused = true)]
    async fn after_a_failed_read_the_next_look_decides() {
        use sentryusb_tesla_ble::carlink::read::ShiftFull;
        for then in ["asleep", "no BCS", "driving"] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            lock(runtime()).control = ending_test(true, mono_now() - 60);
            t.car.set(|s| s.drive_fail = 1);
            tick(&sh).await;
            t.car.set(|s| match then {
                "asleep" => s.sleep = Sleep::Asleep,
                "no BCS" => s.bcs_fail = 1,
                _ => s.shift = Some(ShiftFull::D),
            });
            lock(runtime()).control.hold_until = None;
            let before = t.car.ops().len();
            tick(&sh).await;
            let ops = t.car.ops()[before..].to_vec();
            assert!(sent_cmds(t).is_empty() && !ops.contains(&"wake"), "{then}: {ops:?}");
            assert_eq!(ops.contains(&"drive"), then == "driving", "{then}: {ops:?}");
            assert_eq!(control().on_record(), then == "no BCS", "{then}");
            assert_eq!(lock(runtime()).failed_at.is_some(), then == "no BCS", "{then}");
        }
    }

    /// v1.3.4, the page's Stop: the gear can't be read. The answer says that
    /// nothing was sent; the heating stays on record with its end rules, which
    /// the runner goes on with. Past the cap the Stop ends it as an error.
    #[tokio::test(start_paused = true)]
    async fn the_page_stop_says_that_the_gear_could_not_be_read() {
        for on_record in [true, false] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let mut c = ending_test(on_record, mono_now() - 60);
            if let Some(t) = c.test.as_mut() {
                (t.ending, t.held_back) = (false, false);
            }
            lock(runtime()).control = c;
            t.car.set(|s| s.drive_fail = 1);
            let (code, body) = page_stop(None, async { Ok(()) }).await;
            let text = body.0.to_string();
            assert_eq!(code, StatusCode::BAD_GATEWAY);
            assert!(text.contains("the gear could not be read. Nothing was sent. Press Stop heating again in a moment."), "{text}");
            assert!(!text.contains("may have happened") && sent_cmds(t).is_empty() && control().on_record());
            // The test's 30 min are over (a start with no answer is due at once).
            if let Some(t) = lock(runtime()).control.test.as_mut() {
                t.since -= TEST_SECS;
            }
            tick(&sh).await;
            assert_eq!(sent_cmds(t), [command(How::Climate, false)], "{on_record}");
            assert!(!control().on_record());
            // Past the cap, and the runner could not read it either.
            let mut c = ending_test(on_record, mono_now() - MAX_HEAT_SECS);
            c.unread[Method::Climate as usize] = Some((mono_now() - GIVE_UP_AFTER_SECS, mono_now()));
            lock(runtime()).control = c;
            t.car.set(|s| s.drive_fail = 100);
            let (code, body) = page_stop(None, async { Ok(()) }).await;
            assert_eq!(code, StatusCode::BAD_GATEWAY);
            assert!(body.0.to_string().contains("could not confirm that the heating stopped"), "{}", body.0);
            assert!(!control().on_record() && control().cooldown_until.is_some());
            assert!(lock(runtime()).last_error.as_deref().is_some_and(|e| e.ends_with("Check the car.")));
            assert_eq!(sent_cmds(t).len(), 1);
        }
    }

    /// The runner's off at the cap is out when the owner's own Stop, which the
    /// car accepted, is recorded: whatever then becomes of the runner's off, the
    /// page shows no error and the warm-up takes no rest. Nor does it end newer
    /// heating that went on record meanwhile.
    #[tokio::test(start_paused = true)]
    async fn the_runners_off_records_nothing_once_the_heating_ended() {
        let failed = failures().into_iter().map(|(what, o, _)| (what, Some(o)));
        for (what, outcome) in [("gave up", None), ("retry", None)].into_iter().chain(failed) {
            for (on_record, newer) in [(true, false), (false, false), (true, true)] {
                let _g = test_runtime().await;
                let (t, sh) = (sim_car(), automation());
                let now = mono_now();
                lock(runtime()).control = ending_test(on_record, now - MAX_HEAT_SECS);
                if what == "gave up" {
                    lock(runtime()).control.unread[Method::Climate as usize] = Some((now - GIVE_UP_AFTER_SECS, now - RETRY_SECS));
                }
                let stopped = move || {
                    stopped_by_request(Method::Climate);
                    if newer {
                        lock(runtime()).control.heating = heating(Method::Climate, now, now).heating;
                    }
                };
                *t.car.0.read_ms.lock().unwrap() = 1000;
                if let Some(o) = outcome.clone() {
                    t.car.outcomes(vec![o; 4]);
                    *t.car.0.send_ms.lock().unwrap() = 500;
                } else {
                    t.car.set(|s| s.drive_fail = 100);
                }
                // While the runner reads the gear, or while its off is out.
                let at = if outcome.is_some() { 2200 } else { 500 };
                let stop = async {
                    tokio::time::sleep(Duration::from_millis(at)).await;
                    stopped();
                };
                tokio::join!(tick(&sh), stop);
                let what = format!("{what}, on record {on_record}, newer {newer}");
                assert_eq!(t.car.ops().contains(&"send"), outcome.is_some(), "{what}");
                let rt = lock(runtime());
                assert_eq!(rt.control.heating.map(|h| h.since), newer.then_some(now), "{what}");
                assert_eq!((rt.last_error.as_deref(), rt.failed_at, rt.control.cooldown_until), (None, None, None), "{what}");
                assert_eq!(rt.last_action.as_deref(), Some("climate-off"), "{what}");
            }
        }
    }

    /// Item 10 in the runner: a re-send that finds the car asleep ends the
    /// heating on record, sends nothing and does not wake the car.
    #[tokio::test(start_paused = true)]
    async fn a_re_send_to_a_sleeping_car_ends_the_heating() {
        let _g = test_runtime().await;
        let (t, sh) = (sim_car(), automation());
        let since = mono_now() - RESEND_SECS;
        lock(runtime()).control = heating(Method::Climate, since, since);
        t.car.set(|s| s.sleep = Sleep::Asleep);
        tick(&sh).await;
        assert!(sent_cmds(t).is_empty() && !t.car.ops().contains(&"wake"));
        assert!(!control().on_record());
        assert!(lock(runtime()).last_error.is_none());
    }

    /// Item 6 in the runner: a Stop taken while the gate reads: the automatic
    /// start (or re-send) does not go out, and no error is shown.
    #[tokio::test(start_paused = true)]
    async fn a_stop_during_the_gate_reads_keeps_the_automatic_start_back() {
        for running in [false, true] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let since = mono_now() - RESEND_SECS;
            if running {
                lock(runtime()).control = heating(Method::Climate, since, since);
            }
            *t.car.0.read_ms.lock().unwrap() = 1000;
            let stop = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                stop_in_flight().0
            };
            let ((), off) = tokio::join!(tick(&sh), stop);
            assert!(sent_cmds(t).is_empty(), "running {running}");
            {
                let rt = lock(runtime());
                assert_eq!((rt.last_error.clone(), rt.failed_at, rt.control.maybes().count()), (None, None, 0));
            }
            drop(off);
        }
    }

    /// Items 7 and 8 on the page: "Test now" waits for an off on its way, then
    /// plans again; one that does not return in time is a 409 in plain words.
    #[tokio::test(start_paused = true)]
    async fn the_page_start_waits_for_an_off_on_its_way() {
        let _g = test_runtime().await;
        let t = sim_car();
        lock(runtime()).control = heating(Method::Climate, mono_now(), mono_now());
        let off = Sending(begin_off(&mut lock(runtime()), true));
        let ends = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert!(t.car.events().is_empty(), "nothing read or sent meanwhile");
            stopped_by_request(Method::Climate);
            drop(off);
        };
        let at = tokio::time::Instant::now();
        let ((code, _), ()) = tokio::join!(page_start(Some(Method::Climate), async { Ok(()) }), ends);
        assert_eq!(code, StatusCode::OK);
        assert!(at.elapsed() >= Duration::from_secs(3) && at.elapsed() < Duration::from_secs(8));
        assert_eq!(sent_cmds(t), [command(How::Climate, true)], "a new start, not \"already\"");
        assert!(control().test.is_some());

        let _off = Sending(begin_off(&mut lock(runtime()), true));
        let at = tokio::time::Instant::now();
        let (code, body) = page_start(Some(Method::Climate), async { Ok(()) }).await;
        assert_eq!((code, at.elapsed().as_secs()), (StatusCode::CONFLICT, PAGE_WAIT.as_secs()));
        assert!(body.0.to_string().contains(STOP_STILL_SENDING));
        assert_eq!(sent_cmds(t).len(), 1);
    }

    /// v1.3.2, the page's Stop: it waits up to 45 s for a start being sent,
    /// then goes on; a start still out after that answers 409, nothing sent.
    #[tokio::test(start_paused = true)]
    async fn the_page_stop_waits_45_s_for_a_start_then_answers_409() {
        let _g = test_runtime().await;
        let t = sim_car();
        let start = Sending(begin_start(&mut lock(runtime()), PAGE));
        let seq = start.seq();
        let returns = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            test_started(TestFrom::PiPage, Method::Climate, false, Some(seq));
            drop(start);
        };
        let at = tokio::time::Instant::now();
        let ((code, _), ()) = tokio::join!(page_stop(None, async { Ok(()) }), returns);
        assert_eq!(code, StatusCode::OK);
        assert!(at.elapsed() >= Duration::from_secs(3) && at.elapsed() < Duration::from_secs(8));
        assert_eq!(sent_cmds(t), [command(How::Climate, false)]);
        assert!(!control().on_record());

        let _start = Sending(begin_start(&mut lock(runtime()), PAGE));
        let at = tokio::time::Instant::now();
        let (code, body) = page_stop(None, async { unreachable!("not asked before the start returned") }).await;
        assert_eq!((code, at.elapsed().as_secs()), (StatusCode::CONFLICT, 45));
        // "Held back" is only said when a hold was taken.
        let held = control().stopped_occurrence.is_some() || control().stopped_unsynced;
        assert!(body.0.to_string().contains(if held { START_STILL_SENDING } else { START_STILL_SENDING_NO_HOLD }));
        assert_eq!(sent_cmds(t).len(), 1);
    }

    /// Review: an automatic start is out (nothing on record yet) when "Test
    /// now" is pressed with another method. The automatic heating goes on
    /// record first, so the test's frame never goes out and the page is told.
    #[tokio::test(start_paused = true)]
    async fn a_test_start_never_takes_the_place_of_heating_recorded_meanwhile() {
        let _g = test_runtime().await;
        let (t, sh) = (sim_car(), automation());
        *t.car.0.read_ms.lock().unwrap() = 1000;
        let page = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(control().heating.is_none() && t.ble.try_lock().is_err(), "the automatic start is out");
            page_start(Some(Method::Max), async { Ok(()) }).await
        };
        let ((), (code, body)) = tokio::join!(tick(&sh), page);
        assert_eq!((code, body.0["already"].clone()), (StatusCode::OK, json!(true)));
        assert_eq!(sent_cmds(t), [command(How::Climate, true)]);
        let c = control();
        assert_eq!((c.heating.map(|h| h.method), c.test, c.maybes().count()), (Some(Method::Climate), None, 0));
    }

    /// Review: should two starts cross all the same, the heating that lost its
    /// place on record stays as "may be heating", and the runner sends its off.
    #[tokio::test(start_paused = true)]
    async fn heating_replaced_on_record_is_still_stopped() {
        for test in [None, Some(TestRun { since: 1000, from: TestFrom::PiPage, ending: true, held_back: true })] {
            let _g = test_runtime().await;
            let (t, sh) = (sim_car(), automation());
            let now = mono_now();
            let mut c = heating(Method::Climate, now - 5, now - 5);
            c.test = test;
            lock(runtime()).control = c;
            test_started(TestFrom::PiPage, Method::Max, false, None);
            let c = control();
            assert_eq!(c.heating.map(|h| h.method), Some(Method::Max));
            assert_eq!(c.maybe(Method::Climate).map(|k| (k.since, k.test)), Some((now - 5, test.map(|t| t.from))));
            assert!(c.test.is_some_and(|t| !t.ending && !t.held_back), "the new test is its own run");
            tick(&sh).await;
            assert_eq!(sent_cmds(t), [command(How::Climate, false)]);
            assert_eq!((control().heating.map(|h| h.method), control().maybes().count()), (Some(Method::Max), 0));
        }
    }

    /// Review: the page never waits for the runner's off while it holds the
    /// manual turn, which that off needs.
    #[tokio::test(start_paused = true)]
    async fn the_page_start_gives_the_turn_to_an_off_that_began_meanwhile() {
        let _g = test_runtime().await;
        let (t, sh) = (sim_car(), automation());
        lock(&sh.settings).enabled = false;
        // Battery heat holds the turn; the page queues for it, then the runner
        // decides the off for a start with no answer.
        let turn = crate::battery_heat::manual_turn().await;
        let runner = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            lock(runtime()).control = may_heat(Method::Manual, mono_now(), None);
            tick(&sh).await;
            assert_eq!(sent_cmds(t), [command(How::Manual, false)]);
        };
        let release = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(turn);
        };
        let at = tokio::time::Instant::now();
        let ((code, _), (), ()) = tokio::join!(page_start(Some(Method::Manual), async { Ok(()) }), runner, release);
        assert_eq!(code, StatusCode::OK);
        assert!(at.elapsed() < Duration::from_secs(10), "{:?}", at.elapsed());
        assert_eq!(sent_cmds(t), [command(How::Manual, false), command(How::Manual, true)], "then planned again");
        assert!(control().test.is_some());
    }

    /// Review: an off for a start with no answer that finds the car asleep ends
    /// the other heating on record too (E.2).
    #[tokio::test(start_paused = true)]
    async fn an_off_that_finds_the_car_asleep_ends_every_heating() {
        let _g = test_runtime().await;
        let (t, sh) = (sim_car(), automation());
        let now = mono_now();
        {
            let mut rt = lock(runtime());
            rt.control = may_heat(Method::Max, now, PAGE);
            rt.control.heating = heating(Method::Climate, now, now).heating;
            rt.control.test = Some(TestRun { since: now, from: TestFrom::PiPage, ending: false, held_back: false });
            rt.heating_since_unix = Some(unix_now());
        }
        t.car.set(|s| s.sleep = Sleep::Asleep);
        tick(&sh).await;
        assert!(sent_cmds(t).is_empty() && !t.car.ops().contains(&"wake"));
        assert!(!control().on_record() && control().test.is_none());
        let rt = lock(runtime());
        assert_eq!((rt.state, rt.heating_since_unix), (Some(State::Waiting), None));
    }

    /// Item 3 on the page's own command: its connection closes while the Stop
    /// waits for a start; the off still goes out once the start returned.
    #[tokio::test(start_paused = true)]
    async fn a_closed_page_does_not_drop_its_stop() {
        let _g = test_runtime().await;
        let t = sim_car();
        let start = Sending(begin_start(&mut lock(runtime()), PAGE));
        let seq = start.seq();
        let body = json!({ "action": "stop" });
        let page = page_command(&body, async { Ok(()) });
        assert!(tokio::time::timeout(Duration::from_secs(1), page).await.is_err(), "it waits for the start");
        test_started(TestFrom::PiPage, Method::Climate, false, Some(seq));
        drop(start);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(sent_cmds(t), [command(How::Climate, false)]);
        assert!(!control().on_record());
    }

    /// Item 3: the server drops a handler when its connection closes; the page
    /// command goes on to its end.
    #[tokio::test]
    async fn a_page_command_outlives_its_connection() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;
        let (began, plain, kept) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let work = |done: &Arc<AtomicBool>| {
            let (began, done) = (Arc::clone(&began), Arc::clone(done));
            move || {
                let (began, done) = (Arc::clone(&began), Arc::clone(&done));
                async move {
                    began.notify_one();
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    done.store(true, Ordering::SeqCst);
                    page_ok("test", "", false)
                }
            }
        };
        let (a, b) = (work(&plain), work(&kept));
        let app = axum::Router::new()
            .route("/plain", axum::routing::post(a))
            .route("/kept", axum::routing::post(move || detached(b())));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(l, app).await });
        for path in ["/plain", "/kept"] {
            let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
            c.write_all(format!("POST {path} HTTP/1.1\r\nhost: x\r\ncontent-length: 0\r\n\r\n").as_bytes()).await.unwrap();
            began.notified().await;
            drop(c);
        }
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(!plain.load(Ordering::SeqCst), "a plain handler is dropped with its connection");
        assert!(kept.load(Ordering::SeqCst), "the page command is not");
        server.abort();
    }

    /// Q122: a save tells the page when it ended a hold.
    #[tokio::test]
    async fn a_save_that_ends_a_hold_says_so() {
        let _g = test_runtime().await;
        assert!(!warmup_switched_on(), "nothing was held");
        lock(runtime()).control = Control { stopped_unsynced: true, ..Control::default() };
        let lifted = warmup_switched_on();
        assert!(lifted);
        let s = Settings::default();
        assert_eq!(saved_body(&s, lifted)["holdLifted"], true);
        assert_eq!(saved_body(&s, false)["holdLifted"], false);
    }
}
