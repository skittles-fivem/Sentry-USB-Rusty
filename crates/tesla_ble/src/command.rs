//! Sending a command verb with the car's reply checked.
//!
//! Every command path (the `sentryusb-ble-action` CLI, the telemetry
//! daemon's IPC socket, the sampler's keep-awake) goes through
//! [`send_checked`], so a command the car turned down is never reported
//! as sent. A refusal is the typed [`Refused`] error whose text,
//! `car refused the command: <reason>`, is stable: the API
//! (`winter_precondition::command_error`) and the bash scripts key on it.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use thiserror::Error;
use tracing::{info, warn};

use crate::actions::{self, ActionPayload};
use crate::manager::PersistentSession;

/// Text every refusal starts with.
pub const REFUSED_PREFIX: &str = "car refused the command: ";

/// The car answered and said no, with its own reason.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("car refused the command: {0}")]
pub struct Refused(pub String);

/// The car's reason when `err` (or anything in its chain) is a refusal.
pub fn refusal_reason(err: &anyhow::Error) -> Option<String> {
    err.chain()
        .find_map(|c| c.downcast_ref::<Refused>())
        .map(|r| r.0.clone())
}

/// Keep-awake helper verbs. They are not car actions: each is a short,
/// checked sequence the bash fallback runs when the telemetry daemon (which
/// does the same in-band, see `tesla_telemetry::keep_awake`) isn't running.
///
/// * `wake-if-asleep`: confirm the car is awake (waking it and waiting for
///   AWAKE if not), then one infotainment read, which is what the sampler's
///   polling does to keep a parked car up. Prints `Awake` or `Woken`.
/// * `sentry-ensure`: the Sentry hold. Wake if needed, read Sentry Mode, and
///   if it's off turn it on with the reply checked. Prints `On` (already on)
///   or `Enabled`, or `Released` when the hold flag ([`SENTRY_HOLD_FLAG`])
///   was removed meanwhile (keep-awake ended, or the owner turned Sentry
///   off): then nothing is sent. While Sentry Mate's car-control hold is in
///   effect (`carlink::carlink_sentry_hold_active`, set by a remote
///   `sentry-off`) it sends nothing at all, not even a wake, and prints
///   `HeldOff`.
pub const WAKE_IF_ASLEEP: &str = "wake-if-asleep";
pub const SENTRY_ENSURE: &str = "sentry-ensure";

/// How long keep-awake waits for a woken car to report AWAKE.
pub const KEEP_AWAKE_WAKE_WAIT: Duration = Duration::from_secs(20);

/// While this flag exists and keep-awake is in effect, Sentry Mode is held
/// on (`tesla_telemetry::keep_awake`, and `sentry_hold_loop` in
/// run/awake_start without the daemon). Must match `SENTRY_HOLD_FLAG` in
/// crates/tesla_telemetry/src/lock.rs and run/awake_start / awake_stop.
pub const SENTRY_HOLD_FLAG: &str = "/tmp/keep_awake_sentry_hold";

/// The owner turned Sentry Mode off through SentryUSB (Home Assistant, the
/// dashboard, awake_stop): end the keep-awake Sentry hold so it isn't
/// turned straight back on. Every `sentry-off` runs this before it is sent,
/// whether it goes through the telemetry daemon or straight over BLE.
/// Returns true when a hold was released.
pub fn release_sentry_hold_at(flag: &Path) -> bool {
    match std::fs::remove_file(flag) {
        Ok(()) => {
            info!("sentry hold released: Sentry Mode turned off through SentryUSB");
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            warn!("could not remove {}: {e}", flag.display());
            false
        }
    }
}

pub fn is_keep_awake_verb(verb: &str) -> bool {
    matches!(verb, WAKE_IF_ASLEEP | SENTRY_ENSURE)
}

/// Send `action` and check the car's reply. With `wake_first`, a sleeping
/// car is woken before the command (`send_action_waking`).
pub async fn send_checked(
    session: &PersistentSession,
    action: ActionPayload,
    wake_first: bool,
) -> Result<()> {
    let domain = action.domain;
    let bytes = if wake_first {
        session.send_action_waking(action).await?
    } else {
        session.send_action(action).await?
    };
    match crate::responses::check_action_reply(domain, &bytes) {
        Some(reason) => Err(Refused(reason).into()),
        None => Ok(()),
    }
}

/// Run one action verb with its reply checked. Returns an optional payload
/// line for the caller to print (empty for most verbs).
///
/// `manual-precondition-start` first reads the car's charge state over the
/// same session (bounded to 10 s) and refuses locally when the car says it
/// doesn't support or doesn't allow manual battery preconditioning (see
/// `responses::manual_precon_gate`); a failed or slow read doesn't block
/// the start, the car's reply decides. Its payload is
/// `manual_precon_status=<token>`, the status read AFTER the car accepted
/// the start, when that read succeeded in time.
pub async fn run_action(
    session: &PersistentSession,
    verb: &str,
    action: ActionPayload,
) -> Result<String> {
    let wake_first = actions::wakes_car_first(verb);
    if verb != "manual-precondition-start" {
        send_checked(session, action, wake_first).await?;
        return Ok(String::new());
    }

    let started = Instant::now();
    // The capability read is bounded so it can't eat the caller's budget
    // (winter_precondition gives the whole helper run 70 s, the helper's
    // own limit is 60 s): on a timeout or a failed wake the start is sent
    // anyway and the car's reply decides.
    let capability = tokio::time::timeout(CAPABILITY_READ_TIMEOUT, async {
        session
            .wake_if_asleep()
            .await
            .map_err(|e| e.context("waking the car"))?;
        session.get_charge().await
    })
    .await;
    match capability {
        Ok(Ok(charge)) => {
            if let Err(why) = crate::responses::manual_precon_gate(&charge) {
                info!("manual-precondition-start: not sent, {why}");
                return Err(Refused(why).into());
            }
        }
        Ok(Err(e)) => warn!(
            "manual-precondition-start: could not read the car's manual preconditioning \
             flags ({e:#}); sending anyway, the car's reply decides"
        ),
        Err(_) => warn!(
            "manual-precondition-start: the capability read took over {}s; sending anyway, \
             the car's reply decides",
            CAPABILITY_READ_TIMEOUT.as_secs()
        ),
    }
    send_checked(session, action, wake_first).await?;

    // The status after the start (Heating / KeepHot once the car has begun),
    // read again best-effort and only while there's time left; nothing is
    // printed rather than the pre-start reading.
    let mut status = None;
    if started.elapsed() < STATUS_READ_DEADLINE {
        if let Ok(Ok(charge)) = tokio::time::timeout(STATUS_READ_TIMEOUT, session.get_charge()).await
        {
            status = crate::responses::manual_precon_status_token(&charge);
        }
    }
    Ok(status
        .map(|s| format!("manual_precon_status={s}"))
        .unwrap_or_default())
}

/// Upper bound on the wake + charge-state read before a manual
/// preconditioning start.
const CAPABILITY_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The post-start status read is skipped once the run is this old…
const STATUS_READ_DEADLINE: Duration = Duration::from_secs(35);
/// …and given at most this long.
const STATUS_READ_TIMEOUT: Duration = Duration::from_secs(6);

/// `sentry-ensure`'s decision at one check point, before anything is sent:
/// `Some(token)` stops with that token printed, `None` goes on. Sentry Mate's
/// hold (a remote `sentry-off`, P3.5) wins over everything: `HeldOff`. Then a
/// removed keep-awake flag: `Released`.
pub fn sentry_ensure_stop(carlink_hold: bool, keep_awake_flag: bool) -> Option<&'static str> {
    if carlink_hold {
        Some("HeldOff")
    } else if !keep_awake_flag {
        Some("Released")
    } else {
        None
    }
}

/// Run a keep-awake helper verb ([`WAKE_IF_ASLEEP`] / [`SENTRY_ENSURE`]).
pub async fn run_keep_awake_verb(session: &PersistentSession, verb: &str) -> Result<String> {
    if verb == SENTRY_ENSURE && crate::carlink::carlink_sentry_hold_active() {
        info!("sentry-ensure: Sentry Mate's Sentry hold is in effect; sending nothing");
        return Ok("HeldOff".to_string());
    }
    let woke = session.ensure_awake(KEEP_AWAKE_WAKE_WAIT).await?;
    match verb {
        WAKE_IF_ASLEEP => {
            // One infotainment read, like a sampler poll. Best-effort: the
            // car is confirmed awake either way.
            if let Err(e) = session.get_closures().await {
                warn!("wake-if-asleep: infotainment read failed: {e:#}");
            }
            Ok(if woke { "Woken" } else { "Awake" }.to_string())
        }
        SENTRY_ENSURE => {
            let token = match session.get_closures().await {
                Ok(c) => crate::responses::sentry_mode_token(&c),
                Err(e) => {
                    warn!("sentry-ensure: could not read Sentry Mode ({e:#}); sending sentry-on");
                    None
                }
            };
            if token == Some("On") {
                return Ok("On".to_string());
            }
            // The wake and read above can take a while: if keep-awake ended
            // (awake_stop), the owner turned Sentry off, or Sentry Mate set
            // its hold meanwhile, don't turn it back on.
            if let Some(stop) = sentry_ensure_stop(
                crate::carlink::carlink_sentry_hold_active(),
                Path::new(SENTRY_HOLD_FLAG).exists(),
            ) {
                info!("sentry-ensure: {stop} meanwhile; not sending");
                return Ok(stop.to_string());
            }
            send_checked(session, actions::set_sentry_mode(true), true).await?;
            Ok("Enabled".to_string())
        }
        other => anyhow::bail!("not a keep-awake verb: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_text_and_downcast_are_stable() {
        let e: anyhow::Error = Refused("low battery".into()).into();
        assert_eq!(e.to_string(), "car refused the command: low battery");
        assert!(e.to_string().starts_with(REFUSED_PREFIX));
        let wrapped = e.context("sentry-on");
        assert_eq!(refusal_reason(&wrapped).as_deref(), Some("low battery"));
        assert_eq!(refusal_reason(&anyhow::anyhow!("timeout")), None);
    }

    #[test]
    fn releasing_the_sentry_hold_removes_the_flag_once() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("keep_awake_sentry_hold");
        assert!(!release_sentry_hold_at(&flag), "no hold, nothing released");
        std::fs::write(&flag, b"").unwrap();
        assert!(release_sentry_hold_at(&flag));
        assert!(!flag.exists());
        assert!(!release_sentry_hold_at(&flag));
    }

    #[test]
    fn sentry_ensure_respects_the_carlink_hold_first() {
        assert_eq!(sentry_ensure_stop(true, true), Some("HeldOff"));
        assert_eq!(sentry_ensure_stop(true, false), Some("HeldOff"));
        assert_eq!(sentry_ensure_stop(false, false), Some("Released"));
        assert_eq!(sentry_ensure_stop(false, true), None);
    }

    #[test]
    fn keep_awake_verbs_are_not_car_actions() {
        for v in [WAKE_IF_ASLEEP, SENTRY_ENSURE] {
            assert!(is_keep_awake_verb(v));
            assert!(actions::parse_verb(v).is_err(), "{v}");
        }
        assert!(!is_keep_awake_verb("charge-port-close"));
    }
}
