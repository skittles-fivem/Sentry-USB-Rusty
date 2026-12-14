//! The local page's routes (design P2.8): `/api/carlink/*`, behind the Pi's
//! own web login. Pairing, keys, car codes and every control switch change
//! only here, never over MQTT.
//!
//! Every route:
//! - answers 403 `login_required` while the Pi has no web login (B.2);
//! - needs a valid session cookie, even from loopback (the Bluetooth bridge
//!   relays phone requests through loopback; the Home Assistant access key
//!   never counts);
//! - for a change (POST, PUT, DELETE): refuses a cross-site request and
//!   needs a JSON body;
//! - runs the blocking `Service` call off the async workers;
//! - answers `Cache-Control: no-store`.

use axum::body::Bytes;
use axum::extract::{FromRef, Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Extension, Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::Service;
use super::ui::{EnrolStart, LinkUpdate, PairRequest, SettingsUpdate, UiError};
use crate::auth::AuthState;

/// The largest request body any of these routes takes.
const BODY_LIMIT: usize = 16 * 1024;
/// Log entries per page when the page names no limit.
const LOG_PAGE: usize = 50;

/// Where the routes find the service: the running one (None in `--dev`), or
/// a fixed one (the route tests).
#[derive(Clone, Copy)]
pub(crate) enum Source {
    Running,
    #[cfg_attr(not(test), allow(dead_code))]
    Fixed(&'static Service),
}

impl Source {
    fn get(self) -> Option<&'static Service> {
        match self {
            Source::Running => super::service(),
            Source::Fixed(s) => Some(s),
        }
    }
}

/// The routes, served from the running service.
pub fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthState: FromRef<S>,
{
    routes_from(Source::Running)
}

pub(crate) fn routes_from<S>(source: Source) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthState: FromRef<S>,
{
    Router::new()
        .route("/api/carlink", get(get_view))
        .route("/api/carlink/pair/preview", post(preview))
        .route("/api/carlink/pair", post(pair).delete(unpair))
        .route("/api/carlink/link", put(set_link))
        .route("/api/carlink/pi-key", post(new_pi_key))
        .route("/api/carlink/reset", post(reset))
        .route("/api/carlink/settings", put(set_settings))
        .route("/api/carlink/sentry-hold/release", post(release_hold))
        .route("/api/carlink/car-codes", post(cc_begin))
        .route("/api/carlink/car-codes/finish", post(cc_finish))
        .route("/api/carlink/car-codes/required", put(cc_required))
        .route("/api/carlink/car-codes/{slot}", delete(cc_remove))
        .route("/api/carlink/log", get(log_page))
        .route("/api/carlink/log/verify", get(log_verify))
        .route("/api/carlink/sched", get(get_sched))
        .layer(Extension(source))
}

// ------------------------------------------------------------------ answers

fn no_store(mut r: Response) -> Response {
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn error(status: u16, code: &str, message: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    no_store((status, Json(serde_json::json!({ "error": message, "code": code }))).into_response())
}

fn ui_error(e: UiError) -> Response {
    error(e.status, e.code, &e.message)
}

fn ok<T: Serialize>(value: &T) -> Response {
    no_store(Json(value).into_response())
}

fn answer<T: Serialize>(r: Result<T, UiError>) -> Response {
    match r {
        Ok(v) => ok(&v),
        Err(e) => ui_error(e),
    }
}

fn bad_request() -> Response {
    error(400, "bad_request", "The request was not understood")
}

// ------------------------------------------------------------------ the gate

/// The checks every route makes before it touches the service. A change
/// (`write`) also hands back its body.
async fn gate(auth: &AuthState, source: Source, req: Request, write: bool) -> Result<(&'static Service, Bytes), Response> {
    if !auth.auth_required() {
        return Err(error(
            403,
            "login_required",
            "Set a web login first (Security & Privacy). Sentry Mate control can only be set up by someone signed in to this Sentry USB.",
        ));
    }
    if !crate::auth::has_session(auth, &req) {
        return Err(error(401, "unauthorized", "Authentication required"));
    }
    let mut body = Bytes::new();
    if write {
        let headers = req.headers();
        let cross_site = headers
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("cross-site"));
        if cross_site {
            return Err(error(403, "cross_site", "Requests from other sites are refused"));
        }
        let json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
        if !json {
            return Err(error(415, "unsupported_media_type", "Send the request as JSON"));
        }
        body = axum::body::to_bytes(req.into_body(), BODY_LIMIT).await.map_err(|_| bad_request())?;
    }
    let Some(svc) = source.get() else {
        return Err(error(503, "not_running", "Sentry Mate control is not running on this Sentry USB"));
    };
    Ok((svc, body))
}

/// A body parsed into `T` (`deny_unknown_fields` on every request type). An
/// empty body reads as `{}`.
fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    let body: &[u8] = if body.iter().all(u8::is_ascii_whitespace) { b"{}" } else { body };
    serde_json::from_slice(body).map_err(|_| bad_request())
}

/// The blocking service call, off the async workers.
async fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Response> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| error(500, "internal", "Sentry Mate control failed. Try again"))
}

macro_rules! gate {
    ($auth:expr, $src:expr, $req:expr, $write:expr) => {
        match gate(&$auth, $src, $req, $write).await {
            Ok(v) => v,
            Err(r) => return r,
        }
    };
}

macro_rules! body {
    ($ty:ty, $bytes:expr) => {
        match parse::<$ty>(&$bytes) {
            Ok(v) => v,
            Err(r) => return r,
        }
    };
}

macro_rules! call {
    ($f:expr) => {
        match run($f).await {
            Ok(v) => v,
            Err(r) => return r,
        }
    };
}

// ------------------------------------------------------------------ request bodies

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewBody {
    sm_key: String,
}

/// Unpair and New Pi key: the page's confirm dialog was answered yes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmBody {
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LabelBody {
    label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishBody {
    token: String,
    code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OnBody {
    on: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyBody {}

/// `POST /api/carlink/car-codes`: the enrolment plus its QR, shown once.
#[derive(Serialize)]
struct EnrolAnswer<'a> {
    #[serde(flatten)]
    start: &'a EnrolStart,
    qr_svg: String,
}

// ------------------------------------------------------------------ handlers

async fn get_view(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, _) = gate!(auth, src, req, false);
    ok(&call!(move || svc.view()))
}

/// `GET /api/carlink/sched`: the schedule store's sync state for the Pi's
/// Schedules page (list `ver`, publish counter, sharing, origins).
async fn get_sched(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, _) = gate!(auth, src, req, false);
    ok(&call!(move || svc.sched_view()))
}

async fn preview(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    let b = body!(PreviewBody, bytes);
    answer(call!(move || svc.preview_sm_key(&b.sm_key)))
}

async fn pair(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    let b = body!(PairRequest, bytes);
    answer(call!(move || svc.pair(b)))
}

async fn unpair(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    if !body!(ConfirmBody, bytes).confirm {
        return error(400, "bad_request", "Confirm the unpairing first");
    }
    answer(call!(move || svc.unpair()))
}

async fn set_link(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    let b = body!(LinkUpdate, bytes);
    answer(call!(move || svc.set_link(b)))
}

async fn new_pi_key(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    if !body!(ConfirmBody, bytes).confirm {
        return error(400, "bad_request", "Confirm the new Pi key first");
    }
    answer(call!(move || svc.new_pi_key()))
}

/// SPEC-Q64: only while the state cannot be opened (the page offers it then).
async fn reset(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    if !body!(ConfirmBody, bytes).confirm {
        return error(400, "bad_request", "Confirm the reset first");
    }
    answer(call!(move || svc.reset()))
}

async fn set_settings(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    let b = body!(SettingsUpdate, bytes);
    answer(call!(move || svc.set_settings(b)))
}

/// P3.5: the owner releases the Sentry hold (keep-awake may turn Sentry on again).
async fn release_hold(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    if !body!(ConfirmBody, bytes).confirm {
        return error(400, "bad_request", "Confirm the release first");
    }
    answer(call!(move || svc.release_hold()))
}

async fn cc_begin(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    let b = body!(LabelBody, bytes);
    let start = match call!(move || svc.cc_begin(&b.label)) {
        Ok(s) => s,
        Err(e) => return ui_error(e),
    };
    let Some(qr_svg) = super::qr::svg(&start.uri) else {
        return error(500, "internal", "Could not draw the QR code");
    };
    ok(&EnrolAnswer { start: &start, qr_svg })
}

async fn cc_finish(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    let b = body!(FinishBody, bytes);
    answer(call!(move || svc.cc_finish(&b.token, &b.code)))
}

async fn cc_remove(
    State(auth): State<AuthState>,
    Extension(src): Extension<Source>,
    Path(slot): Path<String>,
    req: Request,
) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    body!(EmptyBody, bytes);
    answer(call!(move || svc.cc_remove(&slot)))
}

async fn cc_required(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, bytes) = gate!(auth, src, req, true);
    let b = body!(OnBody, bytes);
    answer(call!(move || svc.cc_required(b.on)))
}

/// `?before=<n>&limit=<k>`; anything else in the query is refused.
fn log_query(query: Option<&str>) -> Option<(Option<u64>, usize)> {
    let mut before = None;
    let mut limit = LOG_PAGE;
    for part in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=')?;
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        match k {
            "before" => before = Some(v.parse().ok()?),
            "limit" => limit = v.parse().ok()?,
            _ => return None,
        }
    }
    Some((before, limit))
}

async fn log_page(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let Some((before, limit)) = log_query(req.uri().query()) else {
        // Still behind the gate: an unsigned caller learns nothing.
        let _ = gate!(auth, src, req, false);
        return bad_request();
    };
    let (svc, _) = gate!(auth, src, req, false);
    answer(call!(move || svc.log_page(before, limit)))
}

async fn log_verify(State(auth): State<AuthState>, Extension(src): Extension<Source>, req: Request) -> Response {
    let (svc, _) = gate!(auth, src, req, false);
    ok(&call!(move || svc.log_verify()))
}

#[cfg(test)]
mod tests;
