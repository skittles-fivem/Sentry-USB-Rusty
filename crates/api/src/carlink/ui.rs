//! The types the local page's routes use (design P2.8, P2.9). A `View` never
//! carries the broker password or a car-code secret.

use std::collections::BTreeMap;

use sentryusb_carlink::caps::{ALL_LIMIT_MIN, LIMIT_MAX, Limits};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// An answer the page can show. `status` is the HTTP status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl UiError {
    pub(crate) fn bad(message: impl Into<String>) -> Self {
        UiError { status: 400, code: "bad_request", message: message.into() }
    }
    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        UiError { status: 409, code: "conflict", message: message.into() }
    }
    /// A change made on settings that are not the current ones.
    pub(crate) fn stale(message: impl Into<String>) -> Self {
        UiError { status: 409, code: "stale", message: message.into() }
    }
    pub(crate) fn not_paired() -> Self {
        UiError { status: 409, code: "not_paired", message: "Pair with Sentry Mate first".into() }
    }
    pub(crate) fn clock_unsynced() -> Self {
        UiError {
            status: 409,
            code: "clock_unsynced",
            message: "The Pi's clock is not synced yet. Try again once it is".into(),
        }
    }
    pub(crate) fn internal(message: impl Into<String>) -> Self {
        UiError { status: 500, code: "internal", message: message.into() }
    }
    pub(crate) fn not_running(message: impl Into<String>) -> Self {
        UiError { status: 503, code: "not_running", message: message.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct View {
    /// `ok` or `failed`.
    pub state: &'static str,
    pub error: Option<String>,
    pub paired: Option<PairedView>,
    pub link: Option<LinkView>,
    pub connection: ConnectionView,
    pub clock_synced: bool,
    pub control_on: bool,
    pub groups: Vec<GroupView>,
    /// The owner's I.4 limits; null is "No limit".
    pub limits: LimitsView,
    pub car_codes: CarCodesView,
    pub verbs: Vec<String>,
    pub drops: DropsView,
    pub log: LogHeadView,
    pub vin_configured: bool,
    /// I.6 auto-relock window, seconds (30..=300).
    pub relock_s: u32,
    /// The I.6 Sentry hold, while it is in effect.
    pub sentry_hold: Option<SentryHoldView>,
    /// The car command running now.
    pub busy: Option<BusyView>,
    /// I.6 relock watches running now (master off and unpair drop them).
    pub relock_watches: u32,
    /// The revision of `control_on`, `groups`, `limits` and `relock_s`, sent
    /// back with a change of them. None while the service is stopped.
    pub settings_rev: Option<String>,
    /// Only in the answer to a settings change: the revision it was made on
    /// top of. The page can then tell its own changes from another page's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_rev_was: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SentryHoldView {
    /// When the hold was set (epoch ms); None when the file does not say.
    pub since_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct BusyView {
    pub id: String,
    pub verb: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PairedView {
    pub car: String,
    pub vin_h: String,
    pub sm_kid: String,
    pub sm_fingerprint: String,
    pub pi_key: String,
    pub pi_kid: String,
    pub pi_fingerprint: String,
    /// False while the gate keeps control off (answer Q43): the BLE car
    /// key's VIN gives another `vin_h`, or there is no BLE VIN at all.
    pub vin_matches: bool,
    /// The Pi has a BLE car key (a VIN) at all.
    pub ble_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LinkView {
    pub broker_url: String,
    pub user: String,
    pub spki_pin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ConnectionView {
    /// `off` | `connecting` | `connected` | `error`.
    pub state: &'static str,
    pub detail: Option<String>,
    pub since_ms: Option<u64>,
    pub retry_in_ms: Option<u64>,
    pub last_status_ms: Option<u64>,
    pub last_req_ms: Option<u64>,
    pub last_ping_ms: Option<u64>,
    pub outbox: usize,
    pub outbox_dropped: u64,
}

impl Default for ConnectionView {
    fn default() -> Self {
        ConnectionView {
            state: "off",
            detail: None,
            since_ms: None,
            retry_in_ms: None,
            last_status_ms: None,
            last_req_ms: None,
            last_ping_ms: None,
            outbox: 0,
            outbox_dropped: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct GroupView {
    pub name: &'static str,
    pub on: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct LimitsView {
    pub opening_per_h: Option<u32>,
    pub risky_per_h: Option<u32>,
    pub all_per_min: Option<u32>,
}

impl LimitsView {
    pub(crate) fn of(l: &Limits) -> Self {
        LimitsView { opening_per_h: l.opening_per_h, risky_per_h: l.risky_per_h, all_per_min: l.all_per_min }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CarCodesView {
    pub required: bool,
    pub slots: Vec<SlotView>,
    pub max: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SlotView {
    pub id: String,
    pub label: String,
    pub locked_until_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct DropsView {
    pub count: u64,
    pub reasons: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct LogHeadView {
    pub head_n: u64,
}

/// `POST /api/carlink/pair/preview` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct KeyPreview {
    pub fingerprint: String,
    pub kid: String,
    /// The configured VIN's `vin_h` (None without one).
    pub vin_h: Option<String>,
}

fn zstring<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(d).map(Zeroizing::new)
}

fn zstring_opt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Zeroizing<String>>, D::Error> {
    Option::<String>::deserialize(d).map(|o| o.map(Zeroizing::new))
}

/// B.2 step 2. `fingerprint` is the one the page showed for `sm_key`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PairRequest {
    pub broker_url: String,
    pub user: String,
    #[serde(deserialize_with = "zstring")]
    pub pass: Zeroizing<String>,
    pub car: String,
    pub sm_key: String,
    #[serde(default)]
    pub spki_pin: Option<String>,
    pub fingerprint: String,
    pub confirm: bool,
    #[serde(default)]
    pub replace_fingerprint: Option<String>,
    #[serde(default)]
    pub replace_confirm: bool,
}

impl std::fmt::Debug for PairRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PairRequest({}, {})", self.broker_url, self.car)
    }
}

/// B.3 broker password rotation (and URL, user, pin). `spki_pin: ""` removes the pin.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkUpdate {
    #[serde(default)]
    pub broker_url: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default, deserialize_with = "zstring_opt")]
    pub pass: Option<Zeroizing<String>>,
    #[serde(default)]
    pub spki_pin: Option<String>,
}

impl std::fmt::Debug for LinkUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LinkUpdate({:?})", self.broker_url)
    }
}

/// I.4: a limit that is not named stays; `null` is "No limit".
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LimitsUpdate {
    #[serde(default, deserialize_with = "named")]
    pub opening_per_h: Option<Option<u32>>,
    #[serde(default, deserialize_with = "named")]
    pub risky_per_h: Option<Option<u32>>,
    #[serde(default, deserialize_with = "named")]
    pub all_per_min: Option<Option<u32>>,
}

/// A field that is there, `null` included.
fn named<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<u32>>, D::Error> {
    Option::<u32>::deserialize(d).map(Some)
}

impl LimitsUpdate {
    pub(crate) fn apply(&self, l: &mut Limits) -> Result<(), UiError> {
        for (new, cur, min, what) in [
            (self.opening_per_h, &mut l.opening_per_h, 0, "Opening commands per hour"),
            (self.risky_per_h, &mut l.risky_per_h, 0, "Risky commands per hour"),
            (self.all_per_min, &mut l.all_per_min, ALL_LIMIT_MIN, "All commands per minute"),
        ] {
            let Some(v) = new else { continue };
            if v.is_some_and(|n| !(min..=LIMIT_MAX).contains(&n)) {
                return Err(UiError::bad(format!("{what}: type a number from {min} to {LIMIT_MAX}, or choose No limit")));
            }
            *cur = v;
        }
        Ok(())
    }
}

/// I.7 switches.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsUpdate {
    #[serde(default)]
    pub master_on: Option<bool>,
    #[serde(default)]
    pub groups: Option<BTreeMap<String, bool>>,
    #[serde(default)]
    pub limits: Option<LimitsUpdate>,
    /// Sent only by a page of test.61 or older: refused with a clear answer.
    #[serde(default)]
    pub opening_per_h: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    pub relock_s: Option<u32>,
    /// The `settings_rev` of the view the change was made on. Not needed to
    /// turn the master switch or a group off.
    #[serde(default)]
    pub settings_rev: Option<String>,
}

/// A car-code enrolment, shown once.
pub(crate) struct EnrolStart {
    pub token: String,
    pub slot: String,
    pub uri: Zeroizing<String>,
    pub secret: Zeroizing<String>,
}

impl std::fmt::Debug for EnrolStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EnrolStart({})", self.slot)
    }
}

impl Serialize for EnrolStart {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let mut st = s.serialize_struct("EnrolStart", 4)?;
        st.serialize_field("token", &self.token)?;
        st.serialize_field("slot", &self.slot)?;
        st.serialize_field("uri", self.uri.as_str())?;
        st.serialize_field("secret", self.secret.as_str())?;
        st.end()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LogLine {
    pub n: u64,
    pub at_ms: u64,
    pub kind: &'static str,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LogPage {
    pub head_n: u64,
    pub entries: Vec<LogLine>,
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LogVerify {
    pub ok: bool,
    pub entries: u64,
    pub error: Option<String>,
}
