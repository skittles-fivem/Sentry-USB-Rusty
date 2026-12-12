//! The status `warmup` block (S.5, D.7, design P4.9): the warm-up's live
//! state on the wire. The core adds it to the status only while sharing.

use std::sync::Mutex;

use sentryusb_carlink::encoding::Ulid;
use sentryusb_carlink::payload::{How, WarmupLive, WarmupState};

use crate::winter_precondition::LiveWarm;

/// When the wire `state` last changed (Pi wall ms). Not persisted: a restart
/// restamps it.
#[derive(Debug, Default)]
pub(crate) struct Since {
    last: Mutex<Option<(WarmupState, u64)>>,
}

impl Since {
    fn stamp(&self, state: WarmupState, now_ms: u64) -> u64 {
        let mut g = self.last.lock().unwrap_or_else(|e| e.into_inner());
        match *g {
            Some((s, at)) if s == state => at,
            _ => {
                *g = Some((state, now_ms));
                now_ms
            }
        }
    }
}

/// The wire form of the warm-up's live state at `now_ms`.
pub(crate) fn to_wire(w: &LiveWarm, since: &Since, now_ms: u64) -> WarmupLive {
    let state = WarmupState::parse(w.state.wire()).unwrap_or(WarmupState::Error);
    // S.5: `how` is required exactly while `heating`; heating without a
    // method on record is not heating (never a status the schema refuses).
    let state = if state == WarmupState::Heating && w.how.is_none() { WarmupState::Waiting } else { state };
    let dc = |c: Option<f64>| c.and_then(sentryusb_carlink::sched::dc_from_c);
    WarmupLive {
        state,
        test: w.test,
        how: w.how.filter(|_| state == WarmupState::Heating),
        msg: w.msg.clone().filter(|_| state == WarmupState::Error),
        pack_min_dc: dc(w.pack_min_c),
        pack_max_dc: dc(w.pack_max_c),
        in_window: w.in_window,
        plugged_in: w.plugged_in,
        held: w.held,
        since_ms: since.stamp(state, now_ms),
        age_ms: w.reading_age_s.map(|s| s.saturating_mul(1000)),
    }
}

// ---------------------------------------------------------------- the test verbs

/// What `warmup-test-start` does (S.3, P4.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TestPlan {
    /// Automatic heating runs: `done`/`already`, it stays automatic.
    AlreadyAuto,
    /// Q117 (answered by Sentry Mate, to be in the next spec): automatic
    /// heating was on record under a Stop's hold and is now this job's test
    /// run (`done`/`already`, nothing sent; its 30-min end starts now and its
    /// re-sends are allowed). The hold stays for automatic heating.
    AdoptedHeld,
    /// A test runs: `done`/`already`, it keeps its end.
    AlreadyTest,
    /// A battery-heat run holds `manual` and the saved `how` is `manual`:
    /// the test joins it (`done`/`already`, nothing sent).
    Join,
    /// Send the start with this method.
    Start(How),
}

/// What `warmup-test-stop` does (S.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopPlan {
    /// Not the warm-up's heating: `done`/`already`.
    NotHeating,
    /// A battery-heat run still holds this method: the claim is released,
    /// nothing sent, `done`/`ok` "Heating continues for a battery-heat schedule".
    Shared(How),
    /// Send the off for this method.
    Stop(How),
}

/// The warm-up as the two test verbs and `cancel` see it. Production:
/// [`ProdWarm`] (the warm-up runner); the service tests use [`FakeWarm`].
pub(crate) trait WarmupCtl: Send + Sync {
    /// A current reading positively says unplugged.
    fn positively_unplugged(&self) -> bool;
    /// The warm-up has heating on record (automatic or a test run).
    fn warmup_heating_on_record(&self) -> bool;
    /// Any heating on record: the warm-up's or a battery-heat run's.
    fn heating_on_record(&self) -> bool;
    /// A BCS reading said ASLEEP (E.2 v1.3, Q105, Q110): every heating on
    /// record has ended, battery-heat runs included. Nothing is sent.
    fn asleep_ends_heating(&self);
    /// The start plan for job `id`; [`TestPlan::AdoptedHeld`] has already
    /// made the heating on record `id`'s test run.
    fn plan_test_start(&self, id: Ulid) -> TestPlan;
    /// The start was sent (or the test joined a battery-heat run).
    fn test_started(&self, id: Ulid, how: How, joined: bool);
    fn plan_test_stop(&self) -> StopPlan;
    /// S.3 v1.3 (Q111): a Stop was taken (right after `accepted`): hold the
    /// automatic heating back until the window's next occurrence, saved at
    /// once. Nothing when the warm-up has no heating on record.
    fn hold_automatic(&self);
    /// "Stop heating" ended the warm-up's heating.
    fn stopped(&self, how: How);
    /// End the SM test run (`ids` None: whichever SM test runs).
    fn end_sm_tests(&self, ids: Option<&[Ulid]>);
    /// The SM test run's command id, while it runs.
    fn sm_test_id(&self) -> Option<Ulid>;
    /// The S.5 `state` now (the `warmup_state` key of the results).
    fn wire_state(&self) -> &'static str;
    /// The shared manual turn (`battery_heat::manual_turn`), waited for at
    /// most `limit`: the executor already holds the BLE, so it never waits
    /// long for the runners, which take the turn before the BLE.
    fn turn(&self, limit: std::time::Duration) -> TurnFuture<'_>;
}

/// A held turn (dropped to release it), or None when not got in time.
pub(crate) type TurnFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<Box<dyn std::any::Any + Send>>> + Send + 'a>>;

/// The production warm-up.
#[cfg_attr(test, allow(dead_code))]
pub(crate) struct ProdWarm;

#[cfg_attr(test, allow(dead_code))]
fn method(how: How) -> crate::winter_precondition::Method {
    crate::winter_precondition::Method::from_how(how)
}

impl WarmupCtl for ProdWarm {
    fn positively_unplugged(&self) -> bool {
        crate::winter_precondition::positively_unplugged()
    }
    fn warmup_heating_on_record(&self) -> bool {
        crate::winter_precondition::warmup_heating_on_record()
    }
    fn heating_on_record(&self) -> bool {
        crate::winter_precondition::warmup_heating_on_record() || crate::battery_heat::battery_heat_holds_manual()
    }
    fn asleep_ends_heating(&self) {
        crate::carlink::heat::asleep_ends_all_heating();
    }
    fn plan_test_start(&self, id: Ulid) -> TestPlan {
        use crate::winter_precondition::TestPlan as P;
        match crate::winter_precondition::plan_test_start(None, crate::winter_precondition::TestFrom::Sm(id)) {
            P::AlreadyAuto => TestPlan::AlreadyAuto,
            P::AdoptedHeld => TestPlan::AdoptedHeld,
            P::AlreadyTest => TestPlan::AlreadyTest,
            P::Join => TestPlan::Join,
            P::Start(m) => TestPlan::Start(m.how()),
        }
    }
    fn test_started(&self, id: Ulid, how: How, joined: bool) {
        if !joined {
            // The car accepted this job's own start: the page's
            // preconditioning status follows from the next telemetry read.
            crate::winter_precondition::note_heat_start(how == How::Manual);
        }
        crate::winter_precondition::test_started(crate::winter_precondition::TestFrom::Sm(id), method(how), joined);
    }
    fn plan_test_stop(&self) -> StopPlan {
        use crate::winter_precondition::StopPlan as P;
        match crate::winter_precondition::plan_test_stop() {
            P::NotHeating => StopPlan::NotHeating,
            P::Shared(m) => StopPlan::Shared(m.how()),
            P::Stop(m) => StopPlan::Stop(m.how()),
        }
    }
    fn hold_automatic(&self) {
        crate::winter_precondition::hold_automatic();
    }
    fn stopped(&self, how: How) {
        crate::winter_precondition::stopped_by_request(method(how));
    }
    fn end_sm_tests(&self, ids: Option<&[Ulid]>) {
        crate::winter_precondition::end_sm_tests(ids);
    }
    fn sm_test_id(&self) -> Option<Ulid> {
        crate::winter_precondition::sm_test_id()
    }
    fn wire_state(&self) -> &'static str {
        crate::winter_precondition::live_warm().state.wire()
    }
    fn turn(&self, limit: std::time::Duration) -> TurnFuture<'_> {
        Box::pin(async move {
            crate::battery_heat::try_manual_turn(limit).await.map(|g| Box::new(g) as Box<dyn std::any::Any + Send>)
        })
    }
}

/// A warm-up for the service tests: what the test verbs plan and record.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct FakeWarm {
    pub st: Mutex<FakeWarmState>,
    /// The test's own manual turn (a runner holding it, in a test).
    pub turn: std::sync::Arc<tokio::sync::Mutex<()>>,
}

#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct FakeWarmState {
    pub unplugged: bool,
    /// The saved `how` (None: manual).
    pub how: Option<How>,
    pub heating: Option<How>,
    pub test: Option<Ulid>,
    pub test_from_pi: bool,
    pub ending: bool,
    pub bh_holds_manual: bool,
    pub joined: bool,
    pub stops: u32,
    /// How often an ASLEEP reading ended the heating on record.
    pub asleep_ends: u32,
    /// The Stop's hold (Q111): taken while the warm-up had heating on record.
    pub held: bool,
    /// How often a "Start heating" made held automatic heating a test (Q117).
    pub adopted: u32,
    /// The test on record was on record when the hold was taken (Q115): the
    /// warm-up gives it no re-send. A test started after the hold is not.
    pub test_held_back: bool,
}

#[cfg(test)]
impl WarmupCtl for FakeWarm {
    fn positively_unplugged(&self) -> bool {
        self.st.lock().unwrap().unplugged
    }
    fn warmup_heating_on_record(&self) -> bool {
        self.st.lock().unwrap().heating.is_some()
    }
    fn heating_on_record(&self) -> bool {
        let s = self.st.lock().unwrap();
        s.heating.is_some() || s.bh_holds_manual
    }
    fn asleep_ends_heating(&self) {
        let mut s = self.st.lock().unwrap();
        s.heating = None;
        s.test = None;
        s.bh_holds_manual = false;
        s.asleep_ends += 1;
    }
    fn plan_test_start(&self, id: Ulid) -> TestPlan {
        let mut s = self.st.lock().unwrap();
        let how = s.how.unwrap_or(How::Manual);
        if s.heating.is_some() && s.test.is_none() && !s.test_from_pi && s.held {
            // Q117: the held automatic heating becomes this job's test run.
            s.test = Some(id);
            s.adopted += 1;
            return TestPlan::AdoptedHeld;
        }
        match (s.heating, s.test.is_some() || s.test_from_pi) {
            (Some(_), true) => TestPlan::AlreadyTest,
            (Some(_), false) => TestPlan::AlreadyAuto,
            (None, _) if how == How::Manual && s.bh_holds_manual => TestPlan::Join,
            (None, _) => TestPlan::Start(how),
        }
    }
    fn test_started(&self, id: Ulid, how: How, joined: bool) {
        let mut s = self.st.lock().unwrap();
        s.heating = Some(how);
        s.test = Some(id);
        s.joined = joined;
        s.test_held_back = false;
    }
    fn plan_test_stop(&self) -> StopPlan {
        let s = self.st.lock().unwrap();
        match s.heating {
            None => StopPlan::NotHeating,
            Some(How::Manual) if s.bh_holds_manual => StopPlan::Shared(How::Manual),
            Some(h) => StopPlan::Stop(h),
        }
    }
    fn hold_automatic(&self) {
        let mut s = self.st.lock().unwrap();
        if s.heating.is_some() {
            s.held = true;
            s.test_held_back = s.test.is_some() || s.test_from_pi;
        }
    }
    fn stopped(&self, _: How) {
        let mut s = self.st.lock().unwrap();
        s.heating = None;
        s.test = None;
        s.stops += 1;
    }
    fn end_sm_tests(&self, ids: Option<&[Ulid]>) {
        let mut s = self.st.lock().unwrap();
        if let Some(id) = s.test
            && ids.is_none_or(|ids| ids.contains(&id))
        {
            s.ending = true;
            s.held = true;
        }
    }
    fn sm_test_id(&self) -> Option<Ulid> {
        self.st.lock().unwrap().test
    }
    fn wire_state(&self) -> &'static str {
        if self.st.lock().unwrap().heating.is_some() { "heating" } else { "off" }
    }
    fn turn(&self, limit: std::time::Duration) -> TurnFuture<'_> {
        let turn = std::sync::Arc::clone(&self.turn);
        Box::pin(async move {
            tokio::time::timeout(limit, turn.lock_owned()).await.ok().map(|g| Box::new(g) as Box<dyn std::any::Any + Send>)
        })
    }
}

/// The live block now (production).
pub(crate) fn live(since: &Since, now_ms: u64) -> WarmupLive {
    to_wire(&crate::winter_precondition::live_warm(), since, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::winter_precondition::State;

    fn w(state: State) -> LiveWarm {
        LiveWarm {
            state,
            how: Some(How::Climate),
            msg: Some("The car did not answer".into()),
            pack_min_c: Some(-3.25),
            pack_max_c: None,
            reading_age_s: Some(4),
            in_window: true,
            plugged_in: None,
            test: false,
            held: false,
        }
    }

    #[test]
    fn all_11_states_map_with_underscores_and_how_only_while_heating() {
        use State::*;
        let since = Since::default();
        for (s, want) in [
            (Off, "off"),
            (NotConfigured, "not_configured"),
            (NoData, "no_data"),
            (Unplugged, "unplugged"),
            (NotInPark, "not_in_park"),
            (OutsideWindow, "outside_window"),
            (Waiting, "waiting"),
            (Heating, "heating"),
            (Cooldown, "cooldown"),
            (Done, "done"),
            (Error, "error"),
        ] {
            let x = to_wire(&w(s), &since, 5);
            assert_eq!(x.state.as_str(), want);
            assert_eq!(x.how.is_some(), s == Heating, "{want}");
            assert_eq!(x.msg.is_some(), s == Error, "{want}");
        }
        let x = to_wire(&w(Heating), &since, 5);
        assert_eq!((x.pack_min_dc, x.pack_max_dc, x.age_ms, x.plugged_in), (Some(-33), None, Some(4000), None));
        assert!(!x.held);
        // Q111: `held` in any state, heating included (a failed Stop).
        let held = LiveWarm { held: true, ..w(Heating) };
        let x = to_wire(&held, &since, 5);
        assert!(x.held);
        assert_eq!(x.state.as_str(), "heating");
    }

    #[test]
    fn since_follows_the_wire_state_only() {
        let since = Since::default();
        assert_eq!(to_wire(&w(State::Waiting), &since, 100).since_ms, 100);
        let mut x = w(State::Waiting);
        x.pack_min_c = Some(10.0);
        assert_eq!(to_wire(&x, &since, 200).since_ms, 100, "a temperature alone is no state change");
        assert_eq!(to_wire(&w(State::Heating), &since, 300).since_ms, 300);
    }
}
