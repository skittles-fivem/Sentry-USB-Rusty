//! In-band keep-awake for 24-hour footage, run by the sampler while
//! keep-awake is in effect (an archive, the web UI's Keep Awake, drive
//! processing) and BLE is the keep-awake method (`BLE_KEEP_AWAKE_ENABLED`).
//!
//! What it does, by `SENTRY_CASE`:
//!
//! * **1 / 2 (Sentry Mode)**, once `run/awake_start` has turned Sentry on
//!   over BLE and written the hold flag (`lock::SENTRY_HOLD_FLAG`): **hold
//!   Sentry Mode on.** The sampler reads Sentry every minute; whenever it
//!   reads Off, Sentry is turned back on and the car's reply is checked. A
//!   Sentry turned off from the car or the Tesla app is turned back on while
//!   keep-awake lasts. Turning it off through SentryUSB (Home Assistant, the
//!   dashboard) releases the hold until keep-awake starts again; so does
//!   awake_stop. Sentry Mode is what records, so this is the 24-hour method.
//! * **3 (no Sentry Mode)** and case 1/2 without the hold flag (another
//!   provider turned Sentry on, or the owner released it): no Sentry. The
//!   sampler's own Active polling is all that keeps the car up; if the polls
//!   fail, the car is checked over VCSEC and woken when it has fallen asleep.
//!   **This is best effort, not a guarantee**: field measurements put a
//!   polled, parked car's median stay-awake at about 12 minutes (car
//!   software 2026.14.3+), and by the time polls fail the car has already
//!   slept, so USB power has dropped and an archive in progress is cut
//!   short (a Pi powered from the car's USB is off too, so nothing can wake
//!   it). awake_start warns about this once when case 3 runs over BLE, and
//!   the setup wizard and Settings say so next to case 3; case 1/2 (the
//!   Sentry hold) is the reliable method.
//!
//! Never used for keep-awake: `charge-port-close` (it only kept the car up
//! as a side effect, recorded nothing, and shut the port on anyone about to
//! plug in) and Keep Accessory Power (that only keeps the Pi powered; see
//! `keep_accessory`).
//!
//! Recovery: a command that fails (not one the car refused) wakes the car,
//! waits for it to report AWAKE, and retries. The second failure in a row
//! also forces a BLE reconnect. Retries back off 30 s, 60 s, 120 s, up to
//! 5 min; the push notification goes out only from the third failure (wake
//! and retry included), at most once per 10 minutes. A refusal (low
//! battery, Camp/Dog mode, ...) is logged as a refusal and retried with a
//! growing wait (10, 20, 40, then every 60 minutes: such refusals tend to
//! last hours). It's notified once per distinct reason per keep-awake
//! session: the same reason again isn't re-sent until Sentry has been held
//! on again or keep-awake has ended.

use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};

use crate::sample::SentryMode;

/// Notification category shared with awake_start and the web UI.
pub const NOTIFY_CATEGORY: &str = "keep_awake_failure";

const REFUSED_RETRY: Duration = Duration::from_secs(600);
const REFUSED_RETRY_MAX: Duration = Duration::from_secs(3600);
const FAILURE_NOTIFY_EVERY: Duration = Duration::from_secs(600);
const FAILURES_BEFORE_NOTIFY: u32 = 3;
const RECONNECT_AT_FAILURE: u32 = 2;
const BACKOFF_FIRST: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(300);
/// After turning Sentry on, wait for a fresh closures read before judging
/// it again (main forces that read on the next tick).
const VERIFY_AFTER_ENABLE: Duration = Duration::from_secs(60);
const HELD_LOG_EVERY: Duration = Duration::from_secs(600);
/// A car found awake while the polls fail isn't checked again sooner.
const AWAKE_RECHECK: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Keep Sentry Mode on (SENTRY_CASE 1/2 with the hold flag).
    SentryHold,
    /// Keep the car awake without Sentry Mode.
    AwakeOnly,
}

/// Which keep-awake the sampler runs this tick, if any. `carlink_hold`: Sentry
/// Mate's car-control Sentry hold (a remote `sentry-off`,
/// `sentryusb_tesla_ble::carlink::carlink_sentry_hold_active`) is in effect, so
/// Sentry is never held on: the car is kept awake without it.
pub fn mode(
    keep_awake_active: bool,
    ble_keep_awake_enabled: bool,
    sentry_case: Option<u8>,
    hold_flag: bool,
    carlink_hold: bool,
) -> Option<Mode> {
    if !keep_awake_active || !ble_keep_awake_enabled {
        return None;
    }
    match sentry_case {
        Some(1 | 2) if hold_flag && !carlink_hold => Some(Mode::SentryHold),
        _ => Some(Mode::AwakeOnly),
    }
}

/// The decision for one tick. Pure; [`run`] carries it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Keep-awake isn't in effect: clear all state.
    Reset,
    /// Backing off after a failure or refusal, or waiting to verify.
    Wait,
    /// Sentry reads on: nothing to send.
    Held,
    /// Nothing to do this tick.
    Nothing,
    /// Sentry reads Off: turn it back on.
    EnableSentry,
    /// The polls failed: check whether the car fell asleep, wake it if so.
    CheckAwake,
}

#[derive(Debug, Default)]
pub struct State {
    failures: u32,
    next_try: Option<Instant>,
    refused_until: Option<Instant>,
    /// Refusals in a row (drives the refusal backoff).
    refusals: u32,
    last_failure_notify: Option<Instant>,
    /// The refusal reason last notified this keep-awake session.
    last_refusal_notify: Option<String>,
    last_held_log: Option<Instant>,
}

/// `sentry`: the latest fresh Sentry reading (None when unread or stale).
/// `polls_failed`: this tick's infotainment polls failed (the car may be
/// asleep or out of reach).
pub fn plan(
    mode: Option<Mode>,
    driving: bool,
    sentry: Option<SentryMode>,
    polls_failed: bool,
    now: Instant,
    st: &State,
) -> Step {
    let Some(mode) = mode else {
        return Step::Reset;
    };
    if driving {
        return Step::Nothing;
    }
    if st.next_try.is_some_and(|t| now < t) {
        return Step::Wait;
    }
    match (mode, sentry) {
        (Mode::SentryHold, Some(SentryMode::Off)) => {
            if st.refused_until.is_some_and(|t| now < t) {
                Step::Wait
            } else {
                Step::EnableSentry
            }
        }
        (Mode::SentryHold, Some(_)) => Step::Held,
        _ if polls_failed => Step::CheckAwake,
        _ => Step::Nothing,
    }
}

/// What the car end of keep-awake can do. The sampler implements it over
/// its `PersistentSession`; tests use a scripted fake.
pub(crate) trait Car {
    /// Confirm the car is awake, waking it and waiting for AWAKE if not.
    /// `Ok(true)` when it had to be woken.
    async fn ensure_awake(&self) -> Result<bool>;
    /// Turn Sentry Mode on, with the car's reply checked: a refusal is an
    /// error carrying `sentryusb_tesla_ble::command::Refused`.
    async fn sentry_on(&self) -> Result<()>;
    /// Drop and reopen the BLE connection.
    async fn reconnect(&self, reason: String);
    /// Push notification (`body`, `short` summary).
    fn notify(&self, body: &str, short: &str);
}

/// What a tick's keep-awake did (for main and tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    None,
    Held,
    /// Sentry was off and the car confirmed it's back on.
    SentryEnabled,
    /// The car was asleep and was woken.
    Woke,
    /// The car confirmed it is awake.
    Awake,
    /// The car refused, with its reason.
    Refused(String),
    /// A failure after the wake and retry.
    Failed(String),
}

pub(crate) async fn run<C: Car>(
    step: Step,
    mode: Option<Mode>,
    car: &C,
    st: &mut State,
    now: Instant,
) -> Outcome {
    match step {
        Step::Reset => {
            *st = State::default();
            Outcome::None
        }
        Step::Wait | Step::Nothing => Outcome::None,
        Step::Held => {
            st.failures = 0;
            sentry_held(st);
            if st
                .last_held_log
                .is_none_or(|t| now.duration_since(t) >= HELD_LOG_EVERY)
            {
                info!("keep-awake: Sentry Mode held on");
                st.last_held_log = Some(now);
            }
            Outcome::Held
        }
        Step::EnableSentry => enable_sentry(car, st, now).await,
        Step::CheckAwake => match car.ensure_awake().await {
            Ok(true) => {
                info!("keep-awake: car was asleep; woke it (car confirmed awake)");
                if mode == Some(Mode::SentryHold) && st.refused_until.is_some_and(|t| now < t) {
                    // The car refused Sentry-on not long ago: keep it awake,
                    // but leave Sentry for when the refusal backoff ends.
                    st.failures = 0;
                    st.next_try = None;
                    Outcome::Woke
                } else if mode == Some(Mode::SentryHold) {
                    // A car that slept has Sentry off.
                    match enable_sentry(car, st, now).await {
                        Outcome::SentryEnabled => Outcome::Woke,
                        other => other,
                    }
                } else {
                    succeeded(st);
                    Outcome::Woke
                }
            }
            Ok(false) => {
                // Awake: the polls are failing for another reason. Don't
                // re-check every tick.
                succeeded(st);
                st.next_try = Some(now + AWAKE_RECHECK);
                Outcome::Awake
            }
            Err(e) => failed(car, st, now, &format!("{e:#}")).await,
        },
    }
}

async fn enable_sentry<C: Car>(car: &C, st: &mut State, now: Instant) -> Outcome {
    let first = match car.sentry_on().await {
        Ok(()) => return sentry_enabled(st, now),
        Err(e) => e,
    };
    if let Some(reason) = refusal(&first) {
        return refused(car, st, now, reason);
    }
    warn!("keep-awake: turning Sentry Mode on failed ({first:#}); waking the car and retrying");
    if let Err(we) = car.ensure_awake().await {
        return failed(car, st, now, &format!("{first:#}; wake failed: {we:#}")).await;
    }
    match car.sentry_on().await {
        Ok(()) => sentry_enabled(st, now),
        Err(e) => match refusal(&e) {
            Some(reason) => refused(car, st, now, reason),
            None => failed(car, st, now, &format!("{e:#}")).await,
        },
    }
}

/// A refusal reason, unless the car only said it was asleep (that's a
/// failure to recover from by waking it, not a "no").
fn refusal(e: &anyhow::Error) -> Option<String> {
    sentryusb_tesla_ble::command::refusal_reason(e).filter(|r| {
        let r = r.to_ascii_lowercase();
        !(r.contains("asleep") || r.contains("sleep") || r.contains("offline"))
    })
}

fn sentry_enabled(st: &mut State, now: Instant) -> Outcome {
    info!("keep-awake: Sentry Mode was off; turned it back on (car confirmed)");
    succeeded(st);
    sentry_held(st);
    st.next_try = Some(now + VERIFY_AFTER_ENABLE);
    Outcome::SentryEnabled
}

/// Sentry is on: refusals are over, and a later refusal is news again.
fn sentry_held(st: &mut State) {
    st.refused_until = None;
    st.refusals = 0;
    st.last_refusal_notify = None;
}

/// The car did what was asked (or is awake). Leaves the refusal backoff
/// alone: only Sentry confirmed on ([`sentry_held`]) ends a refusal, so a
/// car merely found awake doesn't get the refused command again at once.
fn succeeded(st: &mut State) {
    st.failures = 0;
    st.next_try = None;
}

fn refused<C: Car>(car: &C, st: &mut State, now: Instant, reason: String) -> Outcome {
    st.refusals = st.refusals.saturating_add(1);
    let wait = REFUSED_RETRY
        .saturating_mul(1 << (st.refusals - 1).min(3))
        .min(REFUSED_RETRY_MAX);
    warn!(
        "keep-awake: car refused Sentry Mode on: {reason} (retrying in {} min)",
        wait.as_secs() / 60
    );
    st.failures = 0;
    st.refused_until = Some(now + wait);
    if st.last_refusal_notify.as_deref() != Some(reason.as_str()) {
        car.notify(
            &format!(
                "Tesla BLE: The car refused to turn Sentry Mode on: {reason}. Footage may not be recorded."
            ),
            "Tesla BLE: The car refused Sentry Mode. Footage may not be recorded.",
        );
        st.last_refusal_notify = Some(reason.clone());
    }
    Outcome::Refused(reason)
}

async fn failed<C: Car>(car: &C, st: &mut State, now: Instant, reason: &str) -> Outcome {
    st.failures = st.failures.saturating_add(1);
    let backoff = BACKOFF_FIRST
        .saturating_mul(1 << (st.failures - 1).min(4))
        .min(BACKOFF_MAX);
    warn!(
        "keep-awake: failed after waking the car and retrying ({} in a row, next try in {}s): {reason}",
        st.failures,
        backoff.as_secs()
    );
    if st.failures == RECONNECT_AT_FAILURE {
        car.reconnect(format!("keep-awake failure {}: {reason}", st.failures))
            .await;
    }
    if st.failures >= FAILURES_BEFORE_NOTIFY
        && st
            .last_failure_notify
            .is_none_or(|t| now.duration_since(t) >= FAILURE_NOTIFY_EVERY)
    {
        car.notify(
            &format!("Tesla BLE: Keep awake failed after waking the car and retrying. {reason}"),
            "Tesla BLE: Could not keep the car awake. Archiving may be interrupted.",
        );
        st.last_failure_notify = Some(now);
    }
    st.next_try = Some(now + backoff);
    Outcome::Failed(reason.to_string())
}

/// The only command keep-awake sends. Never `charge_port_close`.
pub fn sentry_on_action() -> sentryusb_tesla_ble::actions::ActionPayload {
    sentryusb_tesla_ble::actions::set_sentry_mode(true)
}

/// [`Car`] over the sampler's held `PersistentSession`.
pub(crate) struct SessionCar<'a> {
    pub session: &'a sentryusb_tesla_ble::manager::PersistentSession,
}

impl Car for SessionCar<'_> {
    async fn ensure_awake(&self) -> Result<bool> {
        self.session
            .ensure_awake(sentryusb_tesla_ble::command::KEEP_AWAKE_WAKE_WAIT)
            .await
    }

    async fn sentry_on(&self) -> Result<()> {
        // Waking send: a car that dozed off is woken before the command.
        sentryusb_tesla_ble::command::send_checked(self.session, sentry_on_action(), true).await
    }

    async fn reconnect(&self, reason: String) {
        match self.session.force_reconnect(reason).await {
            Ok(outcome) => info!("keep-awake: ForceReconnect outcome={outcome:?}"),
            Err(e) => warn!("keep-awake: ForceReconnect send failed: {e:#}"),
        }
    }

    fn notify(&self, body: &str, short: &str) {
        let title = std::env::var("NOTIFICATION_TITLE").unwrap_or_else(|_| "SentryUSB".into());
        let mut cmd = std::process::Command::new("/root/bin/send-push-message");
        cmd.args([&format!("{title}:"), body, "", NOTIFY_CATEGORY, short]);
        if let Err(e) = spawn_reaped(cmd) {
            warn!("keep-awake: could not send the push notification: {e}");
        }
    }
}

/// Start `cmd` without waiting for it, and reap it when it exits. A dropped
/// `std::process::Child` is never waited for, so in this long-running
/// daemon each one would stay a zombie until the daemon restarts.
fn spawn_reaped(mut cmd: std::process::Command) -> std::io::Result<std::thread::JoinHandle<()>> {
    let mut child = cmd.stdin(std::process::Stdio::null()).spawn()?;
    Ok(std::thread::spawn(move || {
        let _ = child.wait();
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentryusb_tesla_ble::command::Refused;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::Path;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        EnsureAwake,
        SentryOn,
        Reconnect,
        Notify(String),
    }

    enum Reply {
        Ok,
        Woke,
        Refuse(&'static str),
        Fail(&'static str),
    }

    #[derive(Default)]
    struct FakeCar {
        calls: RefCell<Vec<Call>>,
        sentry: RefCell<VecDeque<Reply>>,
        awake: RefCell<VecDeque<Reply>>,
    }

    impl FakeCar {
        fn sentry(self, r: Vec<Reply>) -> Self {
            *self.sentry.borrow_mut() = r.into();
            self
        }
        fn awake(self, r: Vec<Reply>) -> Self {
            *self.awake.borrow_mut() = r.into();
            self
        }
        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }
    }

    impl Car for FakeCar {
        async fn ensure_awake(&self) -> Result<bool> {
            self.calls.borrow_mut().push(Call::EnsureAwake);
            match self.awake.borrow_mut().pop_front().unwrap_or(Reply::Ok) {
                Reply::Ok => Ok(false),
                Reply::Woke => Ok(true),
                Reply::Refuse(r) => Err(Refused(r.into()).into()),
                Reply::Fail(e) => Err(anyhow::anyhow!(e)),
            }
        }
        async fn sentry_on(&self) -> Result<()> {
            self.calls.borrow_mut().push(Call::SentryOn);
            match self.sentry.borrow_mut().pop_front().unwrap_or(Reply::Ok) {
                Reply::Ok | Reply::Woke => Ok(()),
                Reply::Refuse(r) => {
                    Err(anyhow::Error::from(Refused(r.into())).context("sentry-on"))
                }
                Reply::Fail(e) => Err(anyhow::anyhow!(e)),
            }
        }
        async fn reconnect(&self, _reason: String) {
            self.calls.borrow_mut().push(Call::Reconnect);
        }
        fn notify(&self, body: &str, _short: &str) {
            self.calls.borrow_mut().push(Call::Notify(body.to_string()));
        }
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    /// One tick: plan, then run.
    fn tick(
        car: &FakeCar,
        st: &mut State,
        mode: Option<Mode>,
        sentry: Option<SentryMode>,
        polls_failed: bool,
        now: Instant,
    ) -> Outcome {
        let step = plan(mode, false, sentry, polls_failed, now, st);
        block_on(run(step, mode, car, st, now))
    }

    const HOLD: Option<Mode> = Some(Mode::SentryHold);

    #[test]
    fn mode_follows_sentry_case_hold_flag_and_switches() {
        assert_eq!(mode(false, true, Some(1), true, false), None);
        assert_eq!(mode(true, false, Some(1), true, false), None);
        assert_eq!(mode(true, true, Some(1), true, false), HOLD);
        assert_eq!(mode(true, true, Some(2), true, false), HOLD);
        // No hold flag (another provider, or the owner released it): no Sentry.
        assert_eq!(mode(true, true, Some(1), false, false), Some(Mode::AwakeOnly));
        // Case 3 never touches Sentry, flag or not.
        assert_eq!(mode(true, true, Some(3), true, false), Some(Mode::AwakeOnly));
        assert_eq!(mode(true, true, None, true, false), Some(Mode::AwakeOnly));
    }

    #[test]
    fn sentry_mates_hold_is_never_overridden_by_keep_awake() {
        // A remote sentry-off holds Sentry off: keep-awake still keeps the car
        // awake, but never plans EnableSentry.
        for case in [Some(1), Some(2), Some(3), None] {
            for flag in [false, true] {
                assert_eq!(mode(true, true, case, flag, true), Some(Mode::AwakeOnly), "{case:?} {flag}");
            }
        }
        assert_eq!(mode(false, true, Some(1), true, true), None);
        let st = State::default();
        let now = Instant::now();
        assert_ne!(
            plan(Some(Mode::AwakeOnly), false, Some(SentryMode::Off), false, now, &st),
            Step::EnableSentry
        );
    }

    #[test]
    fn sentry_hold_resends_when_off_and_not_when_on() {
        let now = Instant::now();
        let car = FakeCar::default();
        let mut st = State::default();
        assert_eq!(
            tick(&car, &mut st, HOLD, Some(SentryMode::Armed), false, now),
            Outcome::Held
        );
        assert_eq!(
            tick(&car, &mut st, HOLD, Some(SentryMode::Idle), false, now),
            Outcome::Held
        );
        assert!(car.calls().is_empty(), "nothing sent while Sentry is on");

        assert_eq!(
            tick(&car, &mut st, HOLD, Some(SentryMode::Off), false, now),
            Outcome::SentryEnabled
        );
        assert_eq!(car.calls(), vec![Call::SentryOn]);
        // The stale Off reading isn't acted on again before it's re-read.
        let soon = now + Duration::from_secs(15);
        assert_eq!(
            plan(HOLD, false, Some(SentryMode::Off), false, soon, &st),
            Step::Wait
        );
        let later = now + VERIFY_AFTER_ENABLE;
        assert_eq!(
            plan(HOLD, false, Some(SentryMode::Off), false, later, &st),
            Step::EnableSentry
        );
    }

    #[test]
    fn hold_is_off_for_case_3_driving_and_when_keep_awake_ends() {
        let now = Instant::now();
        let st = State::default();
        assert_eq!(
            plan(
                Some(Mode::AwakeOnly),
                false,
                Some(SentryMode::Off),
                false,
                now,
                &st
            ),
            Step::Nothing
        );
        assert_eq!(
            plan(HOLD, true, Some(SentryMode::Off), false, now, &st),
            Step::Nothing
        );
        assert_eq!(
            plan(None, false, Some(SentryMode::Off), false, now, &st),
            Step::Reset
        );
    }

    #[test]
    fn a_refusal_is_reported_as_a_refusal_not_success() {
        let now = Instant::now();
        let car = FakeCar::default().sentry(vec![Reply::Refuse("low battery")]);
        let mut st = State::default();
        let out = tick(&car, &mut st, HOLD, Some(SentryMode::Off), false, now);
        assert_eq!(out, Outcome::Refused("low battery".into()));
        // No wake/retry for a "no"; one notification naming the reason.
        assert_eq!(car.calls().len(), 2, "{:?}", car.calls());
        assert_eq!(car.calls()[0], Call::SentryOn);
        assert!(
            matches!(&car.calls()[1], Call::Notify(b) if b.contains("refused") && b.contains("low battery"))
        );
        // Backs off 10 minutes, then tries again; same reason isn't re-notified.
        assert_eq!(
            plan(
                HOLD,
                false,
                Some(SentryMode::Off),
                false,
                now + Duration::from_secs(300),
                &st
            ),
            Step::Wait
        );
        let car2 = FakeCar::default().sentry(vec![Reply::Refuse("low battery")]);
        tick(
            &car2,
            &mut st,
            HOLD,
            Some(SentryMode::Off),
            false,
            now + REFUSED_RETRY,
        );
        assert_eq!(car2.calls(), vec![Call::SentryOn]);
    }

    #[test]
    fn a_lasting_refusal_backs_off_and_is_notified_once_per_reason_per_session() {
        let mut now = Instant::now();
        let mut st = State::default();
        let mut waits = Vec::new();
        let mut notifies = 0;
        // Six hours of the same refusal.
        for _ in 0..8 {
            let car = FakeCar::default().sentry(vec![Reply::Refuse("camp mode")]);
            let out = tick(&car, &mut st, HOLD, Some(SentryMode::Off), false, now);
            assert_eq!(out, Outcome::Refused("camp mode".into()));
            notifies += car.calls().iter().filter(|c| matches!(c, Call::Notify(_))).count();
            let next = st.refused_until.unwrap();
            waits.push(next.duration_since(now).as_secs() / 60);
            now = next;
        }
        assert_eq!(waits, vec![10, 20, 40, 60, 60, 60, 60, 60]);
        assert_eq!(notifies, 1, "the same reason is notified once");
        // A different reason is news.
        let car = FakeCar::default().sentry(vec![Reply::Refuse("low battery")]);
        tick(&car, &mut st, HOLD, Some(SentryMode::Off), false, now);
        assert!(car.calls().iter().any(|c| matches!(c, Call::Notify(_))));
        // Once Sentry is held again, backoff and dedup start over.
        let car = FakeCar::default();
        assert_eq!(
            tick(&car, &mut st, HOLD, Some(SentryMode::Armed), false, now),
            Outcome::Held
        );
        let car = FakeCar::default().sentry(vec![Reply::Refuse("camp mode")]);
        tick(&car, &mut st, HOLD, Some(SentryMode::Off), false, now);
        assert!(car.calls().iter().any(|c| matches!(c, Call::Notify(_))));
        assert_eq!(st.refused_until.unwrap().duration_since(now), REFUSED_RETRY);
    }

    #[test]
    fn a_failed_command_wakes_the_car_then_retries() {
        let now = Instant::now();
        let car = FakeCar::default()
            .sentry(vec![Reply::Fail("query response timeout"), Reply::Ok])
            .awake(vec![Reply::Woke]);
        let mut st = State::default();
        let out = tick(&car, &mut st, HOLD, Some(SentryMode::Off), false, now);
        assert_eq!(out, Outcome::SentryEnabled);
        assert_eq!(
            car.calls(),
            vec![Call::SentryOn, Call::EnsureAwake, Call::SentryOn]
        );
    }

    #[test]
    fn notification_only_after_wake_and_retry_keep_failing() {
        let mut now = Instant::now();
        let mut st = State::default();
        let mut notified_at = Vec::new();
        for i in 1..=4u32 {
            let car = FakeCar::default()
                .sentry(vec![Reply::Fail("timeout"), Reply::Fail("timeout")])
                .awake(vec![Reply::Woke]);
            let out = tick(&car, &mut st, HOLD, Some(SentryMode::Off), false, now);
            assert!(matches!(out, Outcome::Failed(_)));
            let calls = car.calls();
            assert_eq!(
                &calls[..3],
                &[Call::SentryOn, Call::EnsureAwake, Call::SentryOn]
            );
            assert_eq!(
                calls.contains(&Call::Reconnect),
                i == RECONNECT_AT_FAILURE,
                "{i}: {calls:?}"
            );
            if calls.iter().any(|c| matches!(c, Call::Notify(_))) {
                notified_at.push(i);
            }
            now = st.next_try.unwrap();
        }
        assert_eq!(
            notified_at,
            vec![3],
            "third failure notifies, the fourth is deduped"
        );
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let now = Instant::now();
        let mut st = State::default();
        let car = FakeCar::default();
        let mut waits = Vec::new();
        for _ in 0..7 {
            block_on(failed(&car, &mut st, now, "x"));
            waits.push(st.next_try.unwrap().duration_since(now).as_secs());
        }
        assert_eq!(waits, vec![30, 60, 120, 240, 300, 300, 300]);
    }

    #[test]
    fn a_sleeping_car_is_woken_when_polls_fail() {
        let now = Instant::now();
        // Without Sentry: wake only.
        let car = FakeCar::default().awake(vec![Reply::Woke]);
        let mut st = State::default();
        assert_eq!(
            tick(&car, &mut st, Some(Mode::AwakeOnly), None, true, now),
            Outcome::Woke
        );
        assert_eq!(car.calls(), vec![Call::EnsureAwake]);
        // Found awake while polls fail: not re-checked on the next tick.
        let car = FakeCar::default();
        let mut st2 = State::default();
        assert_eq!(
            tick(&car, &mut st2, Some(Mode::AwakeOnly), None, true, now),
            Outcome::Awake
        );
        assert_eq!(
            plan(
                Some(Mode::AwakeOnly),
                false,
                None,
                true,
                now + Duration::from_secs(15),
                &st2
            ),
            Step::Wait
        );
        // Polls fine: no extra traffic.
        let car = FakeCar::default();
        assert_eq!(
            tick(&car, &mut st, Some(Mode::AwakeOnly), None, false, now),
            Outcome::None
        );
        assert!(car.calls().is_empty());
        // Holding Sentry: a car that slept has Sentry off, so turn it on.
        let car = FakeCar::default().awake(vec![Reply::Woke]);
        let mut st = State::default();
        assert_eq!(tick(&car, &mut st, HOLD, None, true, now), Outcome::Woke);
        assert_eq!(car.calls(), vec![Call::EnsureAwake, Call::SentryOn]);
    }

    // After a refusal the car falls asleep and the polls fail: the wake
    // must not re-send the refused Sentry-on, and finding the car awake
    // must not end the refusal backoff early.
    #[test]
    fn a_wake_does_not_bypass_the_refusal_backoff() {
        let now = Instant::now();
        let mut st = State::default();
        let car = FakeCar::default().sentry(vec![Reply::Refuse("low battery")]);
        assert_eq!(
            tick(&car, &mut st, HOLD, Some(SentryMode::Off), false, now),
            Outcome::Refused("low battery".into())
        );
        let until = st.refused_until.unwrap();

        // The car slept: woken, but no Sentry-on while refused.
        let t1 = now + Duration::from_secs(120);
        let car = FakeCar::default().awake(vec![Reply::Woke]);
        assert_eq!(tick(&car, &mut st, HOLD, None, true, t1), Outcome::Woke);
        assert_eq!(car.calls(), vec![Call::EnsureAwake]);
        assert_eq!(st.refused_until, Some(until));

        // Found awake on a later tick: the backoff still holds.
        let t2 = t1 + Duration::from_secs(60);
        let car = FakeCar::default();
        assert_eq!(tick(&car, &mut st, HOLD, None, true, t2), Outcome::Awake);
        assert_eq!(st.refused_until, Some(until));
        assert_eq!(
            plan(HOLD, false, Some(SentryMode::Off), false, t2 + AWAKE_RECHECK, &st),
            Step::Wait
        );

        // Once the backoff is over, a wake turns Sentry on again.
        let car = FakeCar::default().awake(vec![Reply::Woke]);
        assert_eq!(tick(&car, &mut st, HOLD, None, true, until), Outcome::Woke);
        assert_eq!(car.calls(), vec![Call::EnsureAwake, Call::SentryOn]);
        assert_eq!(st.refused_until, None);
    }

    // A notification's child process is waited for, so the daemon keeps
    // no zombie (`<defunct>`) behind.
    #[test]
    fn notification_child_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(format!("echo $$ > '{}'", pid_file.display()));
        spawn_reaped(cmd).unwrap().join().unwrap();
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let proc_dir = format!("/proc/{}", pid.trim());
        assert!(!Path::new(&proc_dir).exists(), "{proc_dir} still exists (zombie)");
    }

    #[test]
    fn keep_awake_never_sends_cpc() {
        use sentryusb_tesla_ble::actions;
        let a = sentry_on_action();
        assert_eq!(a.inner, actions::set_sentry_mode(true).inner);
        assert_ne!(a.inner, actions::charge_port_close().inner);
        // Source guard: neither the keep-awake module nor the sampler builds
        // a charge-port-close.
        let needle = concat!("charge_port", "_close(");
        for (name, src) in [
            ("keep_awake.rs", include_str!("keep_awake.rs")),
            ("main.rs", include_str!("main.rs")),
        ] {
            let hits = src.matches(needle).count();
            let allowed = if name == "keep_awake.rs" { 1 } else { 0 };
            assert_eq!(
                hits, allowed,
                "{name} must not send charge-port-close for keep-awake"
            );
        }
    }
}
