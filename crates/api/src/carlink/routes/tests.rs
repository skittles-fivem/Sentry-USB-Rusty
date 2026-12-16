//! The local page's routes behind the real auth middleware (design P2.11 B2).

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sentryusb_carlink::keys::{KeyRole, PiKey};
use tower::ServiceExt;

use super::{Source, routes_from};
use crate::auth::AuthState;
use crate::carlink::Service;
use crate::carlink::core::totp_now;
use crate::carlink::env::FakeEnv;

const T0: u64 = 1_765_390_000_000;
const PASS: &str = "broker-pass-7f1c9e2a";
const SESSION_COOKIE: &str = "sentryusb_session";

fn app(auth: &AuthState, svc: Option<&'static Service>) -> Router {
    routes_from(svc.map(Source::Fixed).unwrap_or(Source::Running))
        .with_state(auth.clone())
        .layer(axum::middleware::from_fn_with_state(auth.clone(), crate::auth::auth_middleware))
}

struct Call {
    method: &'static str,
    path: String,
    cookie: Option<String>,
    body: Option<String>,
    content_type: Option<&'static str>,
    site: Option<&'static str>,
    peer: &'static str,
}

fn call(method: &'static str, path: &str) -> Call {
    Call {
        method,
        path: path.into(),
        cookie: None,
        body: None,
        content_type: None,
        site: None,
        peer: "192.168.50.2:5000",
    }
}

impl Call {
    fn session(mut self, token: &str) -> Self {
        self.cookie = Some(format!("{SESSION_COOKIE}={token}"));
        self
    }
    fn json(mut self, body: Value) -> Self {
        self.body = Some(body.to_string());
        self.content_type = Some("application/json");
        self
    }
    /// A settings change as the page sends it: with the revision it shows now.
    fn settings(self, pi: &Pi, mut body: Value) -> Self {
        body["settings_rev"] = json!(pi.svc.view().settings_rev);
        self.json(body)
    }
    fn raw(mut self, body: &str, content_type: Option<&'static str>) -> Self {
        self.body = Some(body.into());
        self.content_type = content_type;
        self
    }
    fn site(mut self, site: &'static str) -> Self {
        self.site = Some(site);
        self
    }
    fn peer(mut self, peer: &'static str) -> Self {
        self.peer = peer;
        self
    }

    async fn send(self, auth: &AuthState, svc: Option<&'static Service>) -> (StatusCode, Value, String) {
        let mut b = Request::builder().method(self.method).uri(&self.path);
        if let Some(c) = &self.cookie {
            b = b.header("cookie", c);
        }
        if let Some(t) = self.content_type {
            b = b.header("content-type", t);
        }
        if let Some(s) = self.site {
            b = b.header("sec-fetch-site", s);
        }
        let mut req = b.body(self.body.map(Body::from).unwrap_or_else(Body::empty)).unwrap();
        req.extensions_mut().insert(ConnectInfo::<std::net::SocketAddr>(self.peer.parse().unwrap()));
        let res = app(auth, svc).oneshot(req).await.unwrap();
        let status = res.status();
        let cache = res.headers().get("cache-control").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        // Every answer of these routes (errors included) is never cached. The
        // auth middleware's own 401 (before the routes) is the one exception.
        let from_middleware = status == StatusCode::UNAUTHORIZED && !text.contains("\"code\"");
        if status != StatusCode::METHOD_NOT_ALLOWED && !from_middleware {
            assert_eq!(cache, "no-store", "{} {}: {status} {text}", self.method, self.path);
        }
        // The broker password never comes back, whatever the route.
        assert!(!text.contains(PASS), "{} {} leaked the broker password", self.method, self.path);
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body, text)
    }
}

struct Pi {
    _dir: tempfile::TempDir,
    env: Arc<FakeEnv>,
    svc: &'static Service,
    auth: AuthState,
    token: String,
}

impl Pi {
    fn new() -> Pi {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(FakeEnv::new(T0));
        let svc = Service::for_tests(&dir.path().join("ctl"), env.clone());
        let auth = AuthState::for_tests("admin", "secret", false);
        let token = auth.create_session().unwrap();
        Pi { _dir: dir, env, svc, auth, token }
    }

    async fn send(&self, c: Call) -> (StatusCode, Value) {
        let (s, v, _) = c.session(&self.token).send(&self.auth, Some(self.svc)).await;
        (s, v)
    }
}

fn sm() -> PiKey {
    PiKey::from_seed(&[9; 32])
}

fn sm2() -> PiKey {
    PiKey::from_seed(&[10; 32])
}

fn pair_body(k: &PiKey) -> Value {
    let pk = k.public();
    json!({
        "broker_url": "mqtts://sm.example.com:443",
        "user": "carlink-c1-0123abcd",
        "pass": PASS,
        "car": "c1",
        "sm_key": pk.to_text(KeyRole::SentryMate),
        "fingerprint": pk.fingerprint(),
        "confirm": true,
    })
}

/// RFC 4648 base32 (upper case, no padding), as the enrolment shows it.
fn base32(s: &str) -> Vec<u8> {
    let mut bits = 0u32;
    let mut n = 0;
    let mut out = Vec::new();
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => panic!("not base32: {s}"),
        };
        bits = (bits << 5) | v as u32;
        n += 5;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
    }
    out
}

#[tokio::test]
async fn no_web_login_refuses_everything_with_login_required() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::for_tests(&dir.path().join("ctl"), Arc::new(FakeEnv::new(T0)));
    let auth = AuthState::for_tests("", "", false);
    for c in [
        call("GET", "/api/carlink"),
        call("POST", "/api/carlink/pair").json(pair_body(&sm())),
        call("PUT", "/api/carlink/settings").json(json!({"master_on": true})),
        call("GET", "/api/carlink/log"),
        call("GET", "/api/carlink/log?bad=1"),
        call("GET", "/api/carlink/sched"),
        call("POST", "/api/carlink/car-codes").json(json!({"label": "Anna"})).peer("127.0.0.1:4000"),
    ] {
        let (s, v, _) = c.send(&auth, Some(svc)).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert_eq!(v["code"], "login_required");
    }
    assert!(svc.view().paired.is_none(), "nothing was paired");
}

#[tokio::test]
async fn a_session_is_needed_even_from_loopback() {
    let pi = Pi::new();
    for peer in ["127.0.0.1:4000", "192.168.50.2:5000"] {
        let (s, v, _) = call("GET", "/api/carlink").peer(peer).send(&pi.auth, Some(pi.svc)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{peer}");
        assert!(v["error"].is_string());
        let (s, _, _) =
            call("POST", "/api/carlink/pair").json(pair_body(&sm())).peer(peer).send(&pi.auth, Some(pi.svc)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{peer}");
    }
    let (s, _, _) = call("GET", "/api/carlink").session("not-a-session").peer("127.0.0.1:1").send(&pi.auth, Some(pi.svc)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Signed in from loopback is fine.
    let (s, v) = pi.send(call("GET", "/api/carlink").peer("127.0.0.1:4000")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "ok");
    assert!(v["paired"].is_null());
    assert_eq!(v["control_on"], false);
    assert_eq!(v["verbs"], json!(crate::carlink::core::supported_verbs(&crate::carlink::verbs::CarFacts::default())));
    assert_eq!(v["relock_s"], 60);
    assert!(v["sentry_hold"].is_null());
    assert!(v["groups"].as_array().unwrap().iter().all(|g| g["on"] == false));
    // The Schedules page's sync state (P4.12): not paired, so not shared.
    let (s, v) = pi.send(call("GET", "/api/carlink/sched").peer("127.0.0.1:4000")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["paired"], false);
    assert_eq!(v["shared"], false);
    assert_eq!(v["notShared"], "unpaired");
    assert!(v["ver"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn changes_need_json_and_the_same_site() {
    let pi = Pi::new();
    let (s, v) = pi.send(call("PUT", "/api/carlink/settings").raw(r#"{"limits":{"opening_per_h":1}}"#, None)).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{v}");
    let (s, _) = pi.send(call("PUT", "/api/carlink/settings").raw(r#"{"limits":{"opening_per_h":1}}"#, Some("text/plain"))).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (s, v) = pi.send(call("PUT", "/api/carlink/settings").json(json!({"limits": {"opening_per_h": 1}})).site("cross-site")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, _) = pi.send(call("PUT", "/api/carlink/settings").settings(&pi, json!({"limits": {"opening_per_h": 1}})).site("same-origin")).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = pi
        .send(call("PUT", "/api/carlink/settings").raw(r#"{"groups":{"access":false}}"#, Some("application/json; charset=utf-8")))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // Unknown fields and broken JSON are refused.
    let (s, v) = pi.send(call("PUT", "/api/carlink/settings").json(json!({"master": true}))).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")));
    let (s, _) = pi.send(call("PUT", "/api/carlink/settings").raw("{", Some("application/json"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn without_the_service_every_route_is_not_running() {
    let auth = AuthState::for_tests("admin", "secret", false);
    let token = auth.create_session().unwrap();
    let (s, v, _) = call("GET", "/api/carlink").session(&token).send(&auth, None).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["code"], "not_running");
}

#[tokio::test]
async fn pairing_needs_the_tick_a_fresh_fingerprint_and_a_replace_tick() {
    let pi = Pi::new();
    // Preview: the fingerprint, kid and vin_h; a Pi key is refused.
    let (s, v) = pi
        .send(call("POST", "/api/carlink/pair/preview").json(json!({"sm_key": sm().public().to_text(KeyRole::SentryMate)})))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["fingerprint"], sm().public().fingerprint());
    assert_eq!(v["kid"], sm().public().kid());
    assert!(v["vin_h"].is_string());
    let (s, _) = pi
        .send(call("POST", "/api/carlink/pair/preview").json(json!({"sm_key": sm().public().to_text(KeyRole::Pi)})))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let mut b = pair_body(&sm());
    b["confirm"] = json!(false);
    let (s, v) = pi.send(call("POST", "/api/carlink/pair").json(b)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let mut b = pair_body(&sm());
    b["fingerprint"] = json!(sm2().public().fingerprint());
    let (s, _) = pi.send(call("POST", "/api/carlink/pair").json(b)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a stale fingerprint");
    let mut b = pair_body(&sm());
    b["extra"] = json!(1);
    let (s, _) = pi.send(call("POST", "/api/carlink/pair").json(b)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "unknown fields");
    assert!(pi.svc.view().paired.is_none());

    let (s, v) = pi.send(call("POST", "/api/carlink/pair").json(pair_body(&sm()))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["paired"]["car"], "c1");
    assert_eq!(v["paired"]["sm_fingerprint"], sm().public().fingerprint());
    assert!(v["paired"]["pi_key"].as_str().unwrap().starts_with("spk1:"));
    assert_eq!(v["link"]["user"], "carlink-c1-0123abcd");
    assert_eq!(v["control_on"], false, "pairing turns nothing on");

    // A re-pair without the replace tick is refused; with it, it goes.
    let (s, v) = pi.send(call("POST", "/api/carlink/pair").json(pair_body(&sm2()))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let mut b = pair_body(&sm2());
    b["replace_fingerprint"] = json!(sm().public().fingerprint());
    b["replace_confirm"] = json!(true);
    let (s, v) = pi.send(call("POST", "/api/carlink/pair").json(b)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["paired"]["sm_fingerprint"], sm2().public().fingerprint());

    // Link update, then unpair (needs its confirm).
    let (s, v) = pi.send(call("PUT", "/api/carlink/link").json(json!({"pass": "another-broker-pass"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _) = pi.send(call("POST", "/api/carlink/pi-key").json(json!({}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "New Pi key needs its confirm");
    let old = v["paired"]["pi_key"].clone();
    let (s, v) = pi.send(call("POST", "/api/carlink/pi-key").json(json!({"confirm": true}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(v["paired"]["pi_key"], old);
    let (s, _) = pi.send(call("DELETE", "/api/carlink/pair").json(json!({}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, v) = pi.send(call("DELETE", "/api/carlink/pair").json(json!({"confirm": true}))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["paired"].is_null());
    assert!(v["link"].is_null());
}

#[tokio::test]
async fn settings_round_trip_and_need_a_pairing_for_the_master_switch() {
    let pi = Pi::new();
    let (s, v) = pi.send(call("PUT", "/api/carlink/settings").settings(&pi, json!({"master_on": true}))).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::CONFLICT, Some("not_paired")));
    pi.send(call("POST", "/api/carlink/pair").json(pair_body(&sm()))).await;
    let (s, v) = pi
        .send(call("PUT", "/api/carlink/settings").settings(&pi, json!({
            "master_on": true, "groups": {"charging": true, "alerts": true}, "limits": {"opening_per_h": 2},
        })))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["control_on"], true);
    assert_eq!(v["limits"], json!({"opening_per_h": 2, "risky_per_h": null, "all_per_min": null}));
    let on: Vec<&str> = v["groups"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["on"] == true)
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(on, ["charging", "alerts"]);
    let (s, _) = pi.send(call("PUT", "/api/carlink/settings").settings(&pi, json!({"groups": {"basic": true}}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "only the switchable groups");
    let (_, v) = pi.send(call("PUT", "/api/carlink/settings").json(json!({"master_on": false}))).await;
    assert_eq!(v["control_on"], false);
    let (_, v) = pi.send(call("GET", "/api/carlink")).await;
    assert_eq!(v["limits"], json!({"opening_per_h": 2, "risky_per_h": null, "all_per_min": null}));
}

#[tokio::test]
async fn limits_are_off_until_set_and_checked() {
    let pi = Pi::new();
    let none = json!({"opening_per_h": null, "risky_per_h": null, "all_per_min": null});
    let (_, v) = pi.send(call("GET", "/api/carlink")).await;
    assert_eq!(v["limits"], none);
    let put = |b: serde_json::Value| call("PUT", "/api/carlink/settings").settings(&pi, b);
    // A limit that is not named stays; null takes it away.
    let (s, v) = pi.send(put(json!({"limits": {"opening_per_h": 0, "risky_per_h": 100}}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v) = pi.send(put(json!({"limits": {"all_per_min": 1}}))).await;
    assert_eq!(v["limits"], json!({"opening_per_h": 0, "risky_per_h": 100, "all_per_min": 1}));
    let (_, v) = pi.send(put(json!({"limits": {"risky_per_h": null, "all_per_min": null}}))).await;
    assert_eq!(v["limits"], json!({"opening_per_h": 0, "risky_per_h": null, "all_per_min": null}));
    for (bad, words) in [
        (json!({"opening_per_h": 101}), "Opening commands per hour: type a number from 0 to 100, or choose No limit"),
        (json!({"risky_per_h": 101}), "Risky commands per hour: type a number from 0 to 100, or choose No limit"),
        (json!({"all_per_min": 0}), "All commands per minute: type a number from 1 to 100, or choose No limit"),
        (json!({"all_per_min": 101}), "All commands per minute: type a number from 1 to 100, or choose No limit"),
        (json!({"opening_per_h": -1}), "The request was not understood"),
        (json!({"opening_per_h": 1.5}), "The request was not understood"),
        (json!({"opening_per_h": "5"}), "The request was not understood"),
        (json!({"other": 5}), "The request was not understood"),
    ] {
        let (s, v) = pi.send(put(json!({"limits": bad}))).await;
        assert_eq!((s, v["error"].as_str()), (StatusCode::BAD_REQUEST, Some(words)), "{bad}");
    }
    // A page of the old version: a clear answer, and nothing of it is saved.
    for n in 0..=3 {
        let (s, v) = pi.send(put(json!({"opening_per_h": n, "relock_s": 90}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "This page is from an older version. Reload it, then set the limit again");
    }
    let (_, v) = pi.send(call("GET", "/api/carlink")).await;
    assert_eq!(v["limits"], json!({"opening_per_h": 0, "risky_per_h": null, "all_per_min": null}));
    assert_eq!(v["relock_s"], 60);
}

#[tokio::test]
async fn relock_seconds_and_the_sentry_hold_release() {
    let pi = Pi::new();
    let (_, v) = pi.send(call("GET", "/api/carlink")).await;
    assert_eq!(v["relock_s"], 60);
    for (n, ok) in [(30, true), (300, true), (29, false), (301, false)] {
        let (s, v) = pi.send(call("PUT", "/api/carlink/settings").settings(&pi, json!({"relock_s": n}))).await;
        assert_eq!(s == StatusCode::OK, ok, "{n}: {v}");
        if ok {
            assert_eq!(v["relock_s"], n);
        }
    }
    let root = pi._dir.path().join("ctl");
    crate::carlink::sidefx::write_hold(&root, "01ARZ3NDEKTSV4RRFFQ69G5FAV", T0).unwrap();
    let (_, v) = pi.send(call("GET", "/api/carlink")).await;
    assert_eq!(v["sentry_hold"]["since_ms"], T0);
    let (s, _) = pi.send(call("POST", "/api/carlink/sentry-hold/release").json(json!({"confirm": false}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, v) = pi.send(call("POST", "/api/carlink/sentry-hold/release").json(json!({"confirm": true}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["sentry_hold"].is_null());
    assert!(!root.join("sentry-hold").exists());
}

#[tokio::test]
async fn car_codes_enrol_with_a_real_code_and_guard_the_last_slot() {
    let pi = Pi::new();
    let (s, start) = pi.send(call("POST", "/api/carlink/car-codes").json(json!({"label": "Anna"}))).await;
    assert_eq!(s, StatusCode::OK, "{start}");
    assert!(start["uri"].as_str().unwrap().starts_with("otpauth://totp/"));
    let svg = start["qr_svg"].as_str().unwrap();
    assert!(svg.starts_with("<svg ") && svg.contains("<path"));
    let secret_text = start["secret"].as_str().unwrap().to_string();
    let secret = base32(&secret_text);
    let token = start["token"].as_str().unwrap();
    let slot = start["slot"].as_str().unwrap().to_string();

    // Finishing needs a synced clock.
    pi.env.set_synced(false);
    let code = totp_now(&secret, T0);
    let (s, v) = pi.send(call("POST", "/api/carlink/car-codes/finish").json(json!({"token": token, "code": code}))).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::CONFLICT, Some("clock_unsynced")));
    pi.env.set_synced(true);
    let (s, v) = pi.send(call("POST", "/api/carlink/car-codes/finish").json(json!({"token": token, "code": code}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["car_codes"]["slots"][0]["id"], slot.as_str());
    assert_eq!(v["car_codes"]["slots"][0]["label"], "Anna");
    assert!(!v.to_string().contains(&secret_text), "the secret is shown once");

    let (s, v) = pi.send(call("PUT", "/api/carlink/car-codes/required").json(json!({"on": true}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["car_codes"]["required"], true);
    let (s, v) = pi.send(call("DELETE", &format!("/api/carlink/car-codes/{slot}")).json(json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    pi.send(call("PUT", "/api/carlink/car-codes/required").json(json!({"on": false}))).await;
    // No body at all is fine for a removal, but it still has to say JSON.
    let (s, _) = pi.send(call("DELETE", &format!("/api/carlink/car-codes/{slot}"))).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (s, v) = pi.send(call("DELETE", &format!("/api/carlink/car-codes/{slot}")).raw("", Some("application/json"))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["car_codes"]["slots"], json!([]));
}

#[tokio::test]
async fn the_log_pages_newest_first_and_verifies() {
    let pi = Pi::new();
    pi.send(call("POST", "/api/carlink/pair").json(pair_body(&sm()))).await;
    pi.send(call("PUT", "/api/carlink/settings").settings(&pi, json!({"master_on": true}))).await;
    pi.send(call("PUT", "/api/carlink/settings").json(json!({"master_on": false}))).await;
    let (s, v) = pi.send(call("GET", "/api/carlink/log")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let entries = v["entries"].as_array().unwrap();
    assert!(entries.len() >= 2);
    let head = v["head_n"].as_u64().unwrap();
    assert_eq!(entries[0]["n"].as_u64().unwrap(), head);
    assert_eq!(entries[0]["kind"], "kill");
    let (_, v) = pi.send(call("GET", &format!("/api/carlink/log?before={head}&limit=1"))).await;
    let page = v["entries"].as_array().unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0]["n"].as_u64().unwrap(), head - 1);
    for bad in ["?limit=x", "?before=-1", "?what=1", "?limit"] {
        let (s, _) = pi.send(call("GET", &format!("/api/carlink/log{bad}"))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
    let (s, v) = pi.send(call("GET", "/api/carlink/log/verify")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(v["entries"].as_u64().unwrap(), head);
}

#[tokio::test]
async fn enrolment_failures_lock_out_after_five_wrong_codes_and_tokens_must_match() {
    let pi = Pi::new();
    let (_, start) = pi.send(call("POST", "/api/carlink/car-codes").json(json!({"label": "Anna"}))).await;
    let token = start["token"].as_str().unwrap().to_string();
    let secret = base32(start["secret"].as_str().unwrap());
    // A wrong token never counts as the enrolment.
    let (s, _) = pi.send(call("POST", "/api/carlink/car-codes/finish").json(json!({"token": "0".repeat(32), "code": totp_now(&secret, T0)}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let right = totp_now(&secret, T0);
    let wrong = if right == "000000" { "111111" } else { "000000" };
    for i in 0..5 {
        let (s, v) = pi.send(call("POST", "/api/carlink/car-codes/finish").json(json!({"token": token, "code": wrong}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "try {i}: {v}");
    }
    // The fifth wrong code ended it: the right code is too late now.
    let (s, _) = pi.send(call("POST", "/api/carlink/car-codes/finish").json(json!({"token": token, "code": right}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    // A new enrolment expires after 10 minutes.
    let (_, start) = pi.send(call("POST", "/api/carlink/car-codes").json(json!({"label": "Ben"}))).await;
    let secret = base32(start["secret"].as_str().unwrap());
    pi.env.advance(10 * 60_000 + 1);
    let code = totp_now(&secret, T0 + 10 * 60_000 + 1);
    let (s, _) = pi.send(call("POST", "/api/carlink/car-codes/finish").json(json!({"token": start["token"], "code": code}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn unpair_new_pi_key_and_reset_need_confirm_true() {
    let pi = Pi::new();
    pi.send(call("POST", "/api/carlink/pair").json(pair_body(&sm()))).await;
    for path in ["/api/carlink/pi-key", "/api/carlink/reset"] {
        for body in [json!({}), json!({"confirm": false})] {
            let (s, _) = pi.send(call("POST", path).json(body.clone())).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{path} {body}");
        }
    }
    for body in [json!({}), json!({"confirm": false})] {
        let (s, _) = pi.send(call("DELETE", "/api/carlink/pair").json(body.clone())).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    }
    let (_, v) = pi.send(call("GET", "/api/carlink")).await;
    assert!(v["paired"].is_object(), "nothing changed");
    // Reset only while the state cannot be opened.
    let (s, v) = pi.send(call("POST", "/api/carlink/reset").json(json!({"confirm": true}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let (s, v) = pi.send(call("POST", "/api/carlink/pi-key").json(json!({"confirm": true}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = pi.send(call("DELETE", "/api/carlink/pair").json(json!({"confirm": true}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["paired"].is_null());
}

// ------------------------------------------------------------------ the settings revision

const SETTINGS: &str = "/api/carlink/settings";

/// `body` with the revision `view` showed.
fn on_view(view: &Value, mut body: Value) -> Call {
    assert!(view["settings_rev"].is_string(), "{view}");
    body["settings_rev"] = view["settings_rev"].clone();
    call("PUT", SETTINGS).json(body)
}

fn paired_pi() -> Pi {
    let pi = Pi::new();
    pi.svc.pair(serde_json::from_value(pair_body(&sm())).unwrap()).unwrap();
    pi
}

fn assert_stale(answer: &(StatusCode, Value), what: &str) {
    assert_eq!((answer.0, answer.1["code"].as_str()), (StatusCode::CONFLICT, Some("stale")), "{what}: {}", answer.1);
    assert_eq!(answer.1["error"], "The settings changed in the meantime. Check what this page shows now, then try again");
}

#[tokio::test]
async fn an_on_that_comes_after_a_newer_off_is_refused() {
    let pi = paired_pi();
    let (_, seen) = pi.send(call("GET", "/api/carlink")).await;
    // The page pressed on (its request hangs), then off: control is off
    // already, and still the late on is stale.
    let (s, off) = pi.send(call("PUT", SETTINGS).json(json!({"master_on": false}))).await;
    assert_eq!((s, &off["control_on"]), (StatusCode::OK, &json!(false)));
    let late = pi.send(on_view(&seen, json!({"master_on": true}))).await;
    assert_stale(&late, "late on");
    assert_eq!(pi.send(call("GET", "/api/carlink")).await.1["control_on"], false);
    // The next press uses the answer of the one before, as often as it likes.
    let mut view = off;
    for body in [json!({"master_on": true}), json!({"groups": {"access": true}}), json!({"relock_s": 90}), json!({"limits": {"all_per_min": 5}})] {
        let (s, v) = pi.send(on_view(&view, body.clone())).await;
        assert_eq!(s, StatusCode::OK, "{body}: {v}");
        assert_ne!(v["settings_rev"], view["settings_rev"], "{body}");
        view = v;
    }
    assert_eq!((&view["control_on"], &view["relock_s"]), (&json!(true), &json!(90)));
}

#[tokio::test]
async fn with_two_tabs_only_an_off_passes_on_old_settings() {
    let pi = paired_pi();
    let (_, first) = pi.send(call("GET", "/api/carlink")).await;
    let (s, _) = pi.send(on_view(&first, json!({"master_on": true, "groups": {"access": true, "media": true}}))).await;
    assert_eq!(s, StatusCode::OK);
    let before = pi.send(call("GET", "/api/carlink")).await.1;
    for body in [
        json!({"master_on": true}),
        json!({"groups": {"security": true}}),
        json!({"groups": {"access": false, "security": true}}),
        json!({"master_on": false, "relock_s": 90}),
        json!({"limits": {"all_per_min": null}}),
        json!({"limits": {"risky_per_h": 3}}),
        json!({"relock_s": 300}),
    ] {
        assert_stale(&pi.send(on_view(&first, body.clone())).await, &body.to_string());
    }
    let after = pi.send(call("GET", "/api/carlink")).await.1;
    assert_eq!(before, after, "a refused change saves nothing and does not move the revision");
    let (s, v) = pi.send(on_view(&first, json!({"groups": {"access": false}}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = pi.send(on_view(&first, json!({"master_on": false, "groups": {"media": false}}))).await;
    assert_eq!((s, &v["control_on"]), (StatusCode::OK, &json!(false)), "{v}");
    assert!(v["groups"].as_array().unwrap().iter().all(|g| g["on"] == false));
}

/// An "off" is taken on any revision, so its answer says which one it came on
/// top of: a page must not use the new one for an "on" from before another
/// page's change.
#[tokio::test]
async fn the_answer_to_a_change_names_the_revision_it_was_made_on_top_of() {
    let pi = paired_pi();
    let (_, phone) = pi.send(call("GET", "/api/carlink")).await;
    assert!(phone.get("settings_rev_was").is_none(), "only in the answer to a change");
    let (_, laptop) = pi.send(call("PUT", SETTINGS).json(json!({"master_on": false}))).await;
    assert_eq!(laptop["settings_rev_was"], phone["settings_rev"]);
    let (s, late) = pi.send(on_view(&phone, json!({"groups": {"access": false}}))).await;
    assert_eq!(s, StatusCode::OK, "{late}");
    assert_eq!(late["settings_rev_was"], laptop["settings_rev"], "not the one the phone showed");
    assert_ne!(late["settings_rev"], laptop["settings_rev"]);
    let (_, now) = pi.send(call("GET", "/api/carlink")).await;
    assert_eq!(now["settings_rev"], late["settings_rev"]);
    assert!(now.get("settings_rev_was").is_none());
}

#[tokio::test]
async fn a_page_without_a_revision_can_only_turn_things_off() {
    let pi = paired_pi();
    for body in [json!({"master_on": true}), json!({"groups": {"access": true}}), json!({"relock_s": 90}), json!({"limits": {"all_per_min": 5}})] {
        let (s, v) = pi.send(call("PUT", SETTINGS).json(body.clone())).await;
        assert_eq!((s, v["code"].as_str()), (StatusCode::CONFLICT, Some("stale")), "{body}");
        assert_eq!(v["error"], "This page is from an older version. Reload it, then try again");
    }
    let (s, _) = pi.send(call("PUT", SETTINGS).settings(&pi, json!({"master_on": true, "groups": {"access": true}}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = pi.send(call("PUT", SETTINGS).json(json!({"groups": {"access": false}}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = pi.send(call("PUT", SETTINGS).json(json!({"master_on": false}))).await;
    assert_eq!((s, &v["control_on"]), (StatusCode::OK, &json!(false)));
}

#[tokio::test]
async fn unpair_and_a_new_pairing_make_an_on_stale() {
    let pi = Pi::new();
    let (_, seen) = pi.send(call("GET", "/api/carlink")).await;
    let (_, paired) = pi.send(call("POST", "/api/carlink/pair").json(pair_body(&sm()))).await;
    assert_stale(&pi.send(on_view(&seen, json!({"master_on": true}))).await, "first pairing");
    let mut again = pair_body(&sm2());
    again["replace_fingerprint"] = json!(sm().public().fingerprint());
    again["replace_confirm"] = json!(true);
    let (s, new) = pi.send(call("POST", "/api/carlink/pair").json(again)).await;
    assert_eq!(s, StatusCode::OK, "{new}");
    assert_stale(&pi.send(on_view(&paired, json!({"master_on": true}))).await, "pairing again");
    let (_, none) = pi.send(call("DELETE", "/api/carlink/pair").json(json!({"confirm": true}))).await;
    assert_stale(&pi.send(on_view(&new, json!({"relock_s": 90}))).await, "unpair");
    assert_eq!(pi.send(on_view(&none, json!({"relock_s": 90}))).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_restart_makes_every_old_page_stale_and_never_repeats_a_revision() {
    let mut pi = paired_pi();
    let mut seen = std::collections::BTreeSet::new();
    let mut old = Vec::new();
    for _ in 0..20 {
        let (_, v) = pi.send(call("GET", "/api/carlink")).await;
        for (i, o) in old.iter().enumerate() {
            assert_stale(&pi.send(on_view(o, json!({"master_on": true}))).await, &format!("page {i}"));
        }
        assert!(seen.insert(v["settings_rev"].to_string()), "a revision came twice");
        old.push(v);
        // The same counter value after every restart: only the start differs.
        pi.svc = Service::for_tests(&pi._dir.path().join("ctl"), pi.env.clone());
    }
}

/// The answer's revision is the change's own: a newer "off" from another
/// page, made before the answer is written, is not hidden in it.
#[test]
fn an_answer_never_carries_the_revision_of_a_newer_off() {
    let pi = paired_pi();
    let n = |rev: &Option<String>| rev.as_ref().unwrap().rsplit_once('-').unwrap().1.parse::<u64>().unwrap();
    let off = || serde_json::from_value(json!({"master_on": false})).unwrap();
    std::thread::scope(|t| {
        for _ in 0..4 {
            t.spawn(|| {
                let mut last = 0;
                for _ in 0..100 {
                    let now = n(&pi.svc.set_settings(off()).unwrap().settings_rev);
                    assert!(now > last);
                    last = now;
                }
            });
        }
        let revs: Vec<_> = (0..2)
            .map(|_| t.spawn(|| (0..100).map(|_| n(&pi.svc.set_settings(off()).unwrap().settings_rev)).collect::<Vec<_>>()))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let distinct: std::collections::BTreeSet<_> = revs.iter().collect();
        assert_eq!(distinct.len(), revs.len(), "two changes answered with the same revision");
    });
}
