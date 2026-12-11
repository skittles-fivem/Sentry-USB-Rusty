//! v1.2 conformance (groups C7 to C19): the core-level rules that changed
//! with spec v1.2. The executor's rules are in `tests_exec`.

use std::sync::Arc;

use sentryusb_carlink::json::Obj;
use sentryusb_carlink::payload::{LogKind, PairWhat, ResStatus};

use super::core::{Out, VIN_MISMATCH_MSG, totp_now};
use super::env::{Env as _, FakeEnv};
use super::tests::*;
use super::ui::*;
use super::Service;

fn all_on(pi: &mut Pi) {
    let groups = sentryusb_carlink::registry::Group::SWITCHABLE.iter().map(|g| (g.as_str().to_string(), true)).collect();
    let u = SettingsUpdate { master_on: Some(true), groups: Some(groups), ..SettingsUpdate::default() };
    pi.core.set_settings(&u, &*pi.env).unwrap();
}

/// C7 (I.1): while the BLE key's VIN gives another `vin_h`, every verb but
/// ping/cancel/log-sync is refused `control_off` with the VIN text, and the
/// status reports `control_on:false` while keeping the paired `vin_h`.
#[test]
fn a_ble_key_for_another_car_turns_control_off() {
    let mut pi = Pi::paired();
    all_on(&mut pi);
    let pk = pi.pi_pub();
    assert!(pi.up().control_on);
    *pi.env.vin.lock().unwrap() = Some("5YJ3E1EA4JF000002".into());
    let s = pi.up();
    assert!(!s.control_on);
    assert_eq!(s.vin_h, vin_h(), "the status keeps the paired vin_h");
    // The page keeps the master switch as set and shows the mismatch (D3).
    let v = pi.core.view(&*pi.env);
    let pv = v.paired.unwrap();
    assert!(v.control_on && !pv.vin_matches && pv.ble_key);

    let res = results(&pi.handle(&seal_req(&req(1, 1, "lock", Obj::new(), 0), &sm_key(), T0)), &pk);
    assert_eq!(res.len(), 1, "a refusal is only a final: {res:?}");
    assert_eq!((res[0].status, res[0].code.as_str()), (ResStatus::Refused, "control_off"));
    assert_eq!(res[0].msg.as_deref(), Some(VIN_MISMATCH_MSG));
    let res = results(&pi.handle(&seal_req(&req(2, 2, "ping", Obj::new(), 0), &sm_key(), T0)), &pk);
    assert_eq!(res.last().unwrap().status, ResStatus::Done, "ping still answers");

    // No VIN at all counts as a mismatch too (fail closed), with its own
    // text, and the page shows it the same way (no match, no BLE key).
    *pi.env.vin.lock().unwrap() = None;
    let res = results(&pi.handle(&seal_req(&req(3, 3, "lock", Obj::new(), 0), &sm_key(), T0)), &pk);
    assert_eq!(res[0].code, "control_off");
    assert_eq!(res[0].msg.as_deref(), Some(super::core::NO_BLE_KEY_MSG));
    assert!(!pi.up().control_on);
    let pv = pi.core.view(&*pi.env).paired.unwrap();
    assert!(!pv.vin_matches && !pv.ble_key, "the page matches the gate");
    // The right key again: control is back.
    *pi.env.vin.lock().unwrap() = Some("5YJ3E1EA4JF000001".into());
    assert!(pi.up().control_on);
}

/// C8 (B.2): the car slug typed must be the one in the login name.
#[test]
fn a_slug_that_differs_from_the_login_name_is_refused() {
    let mut pi = Pi::new();
    let mut r = pair_req(&sm_key());
    r.car = "c2".into();
    let e = pi.core.pair(&r, &*pi.env).unwrap_err();
    assert_eq!(e.status, 400);
    assert_eq!(e.message, "The car does not match the user name");
    assert!(pi.core.link_config().is_none());
    pi.core.pair(&pair_req(&sm_key()), &*pi.env).unwrap();
}

/// C9 (I.1, B.2): a repeat pairing is unpair then pair: car-code slots and
/// the car-code switch are wiped, and the log shows the unpair first.
#[test]
fn a_repeat_pairing_runs_the_full_unpair_wipe() {
    let mut pi = Pi::paired();
    pi.master(true);
    let (draft, _slot, _uri, _secret) = pi.core.cc_begin("Anna").unwrap();
    let code = totp_now(&draft.secret[..], T0);
    pi.core.cc_finish(&draft, &code, &*pi.env).unwrap();
    pi.core.cc_required(true, &*pi.env).unwrap();
    assert_eq!(pi.up().car_code_slots, 1);
    let head = pi.core.cmd_log().head().n;

    let mut r = pair_req(&sm_key());
    r.replace_confirm = true;
    r.replace_fingerprint = Some(sm_key().public().fingerprint());
    pi.core.pair(&r, &*pi.env).unwrap();
    let s = pi.up();
    assert_eq!(s.car_code_slots, 0, "slots are wiped (default chosen in I.1)");
    assert!(!s.car_code_required && !s.control_on);
    let page = pi.core.log_page(None, 10).unwrap();
    let new: Vec<_> = page.entries.iter().filter(|e| e.n > head).rev().collect();
    assert_eq!(new.len(), 2, "{new:?}");
    assert!(new[0].line.contains("\"unpaired\""), "{}", new[0].line);
    assert!(new[1].line.contains("\"paired\""), "{}", new[1].line);
}

/// C16 (D.8, answer Q29): one log-sync covers at most 200 entries, from
/// `from_n` (or the oldest kept entry).
#[test]
fn log_sync_covers_at_most_200_entries() {
    let mut pi = Pi::paired();
    // 230 pings at 7 s (under the I.4 cap): each logs its entry.
    for i in 1..=230u64 {
        pi.env.advance(7_000);
        let now = pi.env.now_ms();
        pi.handle(&seal_req(&req(i, i, "ping", Obj::new(), 0), &sm_key(), now));
    }
    let head = pi.core.cmd_log().head().n;
    assert!(head > 220, "{head}");
    assert_eq!(pi.core.log_sync_range(0), (1, 200));
    assert_eq!(pi.core.log_sync_range(5), (5, 204));
    assert_eq!(pi.core.log_sync_range(head - 10), (head - 10, head));
    pi.env.advance(7_000);
    let now = pi.env.now_ms();
    let outs = pi.handle(&seal_req(&req(500, 500, "log-sync", sentryusb_carlink::json::parse_object(br#"{"from_n":3}"#, &sentryusb_carlink::json::ParseOptions::PAYLOAD).unwrap(), 0), &sm_key(), now));
    let Some(Out::LogSync { from_n, upto_n }) = outs.last().cloned() else { panic!("{outs:?}") };
    assert_eq!((from_n, upto_n), (3, 202));
}

/// C17 (I.2, answer Q59): an `accepted` not yet acknowledged is published
/// again on a new connection; its PUBACK (`<id>.a`) clears it, and the
/// final replaces it.
#[test]
fn an_unacknowledged_accepted_goes_again_on_every_connection() {
    let mut pi = Pi::paired();
    all_on(&mut pi);
    let pk = pi.pi_pub();
    let outs = pi.handle(&seal_req(&req(1, 1, "lock", Obj::new(), 0), &sm_key(), T0));
    let Some(Out::Accepted { id, .. }) = outs.iter().find(|o| matches!(o, Out::Accepted { .. })).cloned() else { panic!("{outs:?}") };
    assert!(outs.iter().any(|o| matches!(o, Out::Run(_))));
    for _ in 0..2 {
        let again = pi.core.republish().unwrap();
        assert_eq!(again.len(), 1, "{again:?}");
        let Out::Accepted { dup, .. } = &again[0] else { panic!("{again:?}") };
        assert!(dup);
        assert_eq!(results(&again, &pk)[0].status, ResStatus::Accepted);
    }
    // A late PUBACK of a final's id does not clear an `accepted` (and vice versa).
    pi.core.res_acked(&format!("{}{}", id.as_str(), super::core::ACK_ACCEPTED));
    assert!(pi.core.republish().unwrap().is_empty());
}

/// C15 / C19 (I.1, answer Q64): the local reset removes the broker login,
/// the cached results, unacked marks, conn and every switch, keeps the log
/// and the Pi key, and logs `pair` `what:"reset"`.
#[test]
fn the_local_reset_logs_pair_reset_and_removes_what_i1_lists() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ctl");
    let env = Arc::new(FakeEnv::new(T0));
    {
        let svc = Service::for_tests(&root, env.clone());
        svc.pair(pair_req(&sm_key())).unwrap();
    }
    std::fs::create_dir_all(root.join("unacked")).unwrap();
    std::fs::write(root.join("unacked/x"), b"").unwrap();
    let key = std::fs::read(root.join("pi.key")).ok();
    std::fs::write(root.join("pairing.json"), b"{broken").unwrap();
    let svc = Service::for_tests(&root, env.clone());
    assert_eq!(svc.view().state, "failed");
    let v = svc.reset().unwrap();
    assert!(v.paired.is_none() && !v.control_on);
    assert!(!root.join("link.json").exists(), "the broker login goes");
    assert!(!root.join("pairing.json").exists());
    assert!(std::fs::read_dir(root.join("unacked")).map(|d| d.count() == 0).unwrap_or(true), "unacked marks go");
    if let Some(k) = key {
        assert_eq!(std::fs::read(root.join("pi.key")).unwrap(), k, "the Pi key stays");
    }
    let page = svc.log_page(None, 1).unwrap();
    assert_eq!(page.entries[0].kind, "pair");
    assert!(page.entries[0].line.contains("\"reset\""), "{}", page.entries[0].line);
    assert!(!page.entries[0].line.contains("\"unpaired\""));
    assert!(svc.log_verify().ok);
}

/// C10 (D.8): a kill lists at most 32 ids; the rest are counted in `more`,
/// and a kill never lists relock watches.
#[test]
fn master_off_kill_entry_lists_only_the_running_command() {
    let mut pi = Pi::paired();
    all_on(&mut pi);
    let pk = pi.pi_pub();
    let outs = pi.handle(&seal_req(&req(1, 1, "lock", Obj::new(), 0), &sm_key(), T0));
    let Some(Out::Accepted { id, .. }) = outs.iter().find(|o| matches!(o, Out::Accepted { .. })).cloned() else { panic!() };
    let outs = pi.core.set_settings(&SettingsUpdate { master_on: Some(false), ..Default::default() }, &*pi.env).unwrap();
    let l = logs(&outs, &pk);
    let kill = l.iter().find(|e| matches!(e.kind, LogKind::Kill { .. })).expect("a kill entry");
    let LogKind::Kill { ids, more, .. } = &kill.kind else { unreachable!() };
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0], id);
    assert_eq!(*more, 0);
    assert!(!l.iter().any(|e| matches!(e.kind, LogKind::Pair { what: PairWhat::Unpaired, .. })));
}
