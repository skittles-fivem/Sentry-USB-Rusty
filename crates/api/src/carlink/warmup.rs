//! The status `warmup` block (S.5, D.7, design P4.9): the warm-up's live
//! state on the wire. The core adds it to the status only while sharing.

use std::sync::Mutex;

use sentryusb_carlink::encoding::Ulid;
use sentryusb_carlink::payload::{How, WarmupLive, WarmupState};

use super::heat::Ready;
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
    /// Q117 (answered in v1.3.2): automatic heating was on record under a
    /// Stop's hold and is now this job's test run (`done`/`already`, nothing
    /// sent; its 30-min end starts now and its re-sends are allowed). The
    /// hold stays for automatic heating.
    AdoptedHeld,
    /// Q119 (answered in v1.3.2): a held-back test was on record (it was on
    /// record when a hold was taken) and is now this job's test started now
    /// (`done`/`already`, nothing sent; its 30-min end starts now and its
    /// re-sends are allowed). Not for a test ending because of a cancel or
    /// an off switch.
    RestartedHeld,
    /// A test runs: `done`/`already`, it keeps its end.
    AlreadyTest,
    /// A battery-heat run holds `manual` and the saved `how` is `manual`:
    /// the test joins it (`done`/`already`, nothing sent).
    Join,
    /// Send the start with this method.
    Start(How),
    /// An off is on its way ([`WarmupCtl::must_wait`]): give the BLE and the
    /// turn back, wait, then plan again.
    Wait,
    /// This job was cancelled (or an off switch came) meanwhile: nothing
    /// changed.
    Cancelled,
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
    /// The warm-up has heating on record (automatic or a test run), or a start
    /// with no usable answer, which may be heating. A start still being sent
    /// is not in it: a Stop waits for that one first.
    fn warmup_heating_on_record(&self) -> bool;
    /// Any of that, the warm-up's or a battery-heat run's.
    fn heating_on_record(&self) -> bool;
    /// A BCS reading said ASLEEP (E.2 v1.3, Q105, Q110): every heating on
    /// record has ended, battery-heat runs included. Nothing is sent.
    fn asleep_ends_heating(&self);
    /// The start plan for job `id`, whose start is number `seq`;
    /// [`TestPlan::AdoptedHeld`] has already made the heating on record `id`'s
    /// test run. `cancelled` is asked under the lock that decides.
    fn plan_test_start(&self, id: Ulid, seq: u64, cancelled: &dyn Fn() -> bool) -> TestPlan;
    /// Whether the warm-up's state can be saved now: asked before the car is
    /// contacted for a start.
    fn can_save(&self) -> bool;
    /// The gate passed and the start's frame goes out next: "may be heating" is
    /// saved now. Otherwise: no longer wanted (a cancel or an off switch came, other
    /// heating went on record since the plan, or starts are blocked), or the
    /// mark could not be saved: nothing may be sent.
    fn before_start(&self, seq: u64, how: How) -> Ready;
    /// The start certainly did not run: its "may be heating" goes again.
    fn start_not_run(&self, seq: u64);
    /// The start was sent (or the test joined a battery-heat run). `by`: the
    /// number of this job's start being sent ([`SendGuard::seq`]): its test
    /// is held back only when a Stop's hold was taken while it was out.
    fn test_started(&self, id: Ulid, how: How, joined: bool, by: Option<u64>);
    fn plan_test_stop(&self) -> StopPlan;
    /// "Stop heating" ended the warm-up's heating.
    fn stopped(&self, how: How);
    /// The car refused the off: nothing on record ends. For a start with no
    /// usable answer the warm-up sends its next off only after a while.
    fn stop_refused(&self, how: How);
    /// End the SM test run (`ids` None: whichever SM test runs), one whose
    /// start is still being sent included.
    fn end_sm_tests(&self, ids: Option<&[Ulid]>);
    /// The SM test run's command id, while it runs.
    fn sm_test_id(&self) -> Option<Ulid>;
    /// v1.3.2 (S.3 `warmup-test-stop`): the start of job `id` is being sent; it
    /// counts as heating on record for a Stop until the guard is dropped (after
    /// the outcome is recorded).
    fn start_in_flight(&self, id: Ulid) -> Sending<'_>;
    /// S.3 v1.3 (Q111): a Stop was taken (right after `accepted`): its off is
    /// on its way until the guard is dropped, so a later "Start heating" waits
    /// for it, and the automatic heating is held back until the window's next
    /// occurrence, saved at once (nothing is held when the warm-up has no
    /// heating on record and no start being sent).
    fn stop_in_flight(&self) -> Sending<'_>;
    /// Whether `seq` has to wait now: an off for a start that began before it,
    /// a start for an off.
    fn must_wait(&self, seq: u64) -> bool;
    /// Wait at most `limit` until it need not; true when so.
    fn wait_clear(&self, seq: u64, limit: std::time::Duration) -> WaitFuture<'_>;
    /// D.3: the service stopped on a storage failure: no heating start of any
    /// kind until its state opens again. Stops still go out.
    fn block_starts(&self, blocked: bool);
    /// The S.5 `state` now (the `warmup_state` key of the results).
    fn wire_state(&self) -> &'static str;
    /// The shared manual turn (`battery_heat::manual_turn`), waited for at
    /// most `limit`. Like the runners, the caller takes it before the BLE.
    fn turn(&self, limit: std::time::Duration) -> TurnFuture<'_>;
}

/// A start or off being sent (dropped once its outcome is recorded).
pub(crate) type Sending<'a> = Box<dyn SendGuard + 'a>;

/// A start or off being sent: its number.
pub(crate) trait SendGuard: Send {
    fn seq(&self) -> u64;
}

impl SendGuard for crate::winter_precondition::Sending {
    fn seq(&self) -> u64 {
        crate::winter_precondition::Sending::seq(self)
    }
}

/// Whether nothing is in the way any more.
pub(crate) type WaitFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>;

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
        crate::winter_precondition::warmup_heating_on_record()
            || crate::battery_heat::battery_heat_holds_manual()
            || crate::battery_heat::may_be_heating()
    }
    fn asleep_ends_heating(&self) {
        crate::carlink::heat::asleep_ends_all_heating();
    }
    fn plan_test_start(&self, id: Ulid, seq: u64, cancelled: &dyn Fn() -> bool) -> TestPlan {
        use crate::winter_precondition::TestPlan as P;
        match crate::winter_precondition::plan_test_start(None, crate::winter_precondition::TestFrom::Sm(id), seq, cancelled) {
            P::AlreadyAuto => TestPlan::AlreadyAuto,
            P::AdoptedHeld => TestPlan::AdoptedHeld,
            P::RestartedHeld => TestPlan::RestartedHeld,
            P::AlreadyTest => TestPlan::AlreadyTest,
            P::Join => TestPlan::Join,
            P::Start(m) => TestPlan::Start(m.how()),
            P::Wait => TestPlan::Wait,
            P::Cancelled => TestPlan::Cancelled,
        }
    }
    fn can_save(&self) -> bool {
        crate::winter_precondition::can_save()
    }
    fn before_start(&self, seq: u64, how: How) -> Ready {
        if crate::carlink::heat::starts_blocked() {
            return Ready::NotWanted;
        }
        crate::winter_precondition::start_wanted(seq, method(how))
    }
    fn start_not_run(&self, seq: u64) {
        crate::winter_precondition::start_not_run(seq);
    }
    fn test_started(&self, id: Ulid, how: How, joined: bool, by: Option<u64>) {
        if !joined {
            // The car accepted this job's own start: the page's
            // preconditioning status follows from the next telemetry read.
            crate::winter_precondition::note_heat_start(how == How::Manual);
        }
        crate::winter_precondition::test_started(crate::winter_precondition::TestFrom::Sm(id), method(how), joined, by);
    }
    fn plan_test_stop(&self) -> StopPlan {
        use crate::winter_precondition::StopPlan as P;
        match crate::winter_precondition::plan_test_stop() {
            P::NotHeating => StopPlan::NotHeating,
            P::Shared(m) => StopPlan::Shared(m.how()),
            P::Stop(m) => StopPlan::Stop(m.how()),
        }
    }
    fn stopped(&self, how: How) {
        crate::winter_precondition::stopped_by_request(method(how));
    }
    fn stop_refused(&self, how: How) {
        crate::winter_precondition::stop_refused(method(how));
    }
    fn end_sm_tests(&self, ids: Option<&[Ulid]>) {
        crate::winter_precondition::end_sm_tests(ids);
    }
    fn sm_test_id(&self) -> Option<Ulid> {
        crate::winter_precondition::sm_test_id()
    }
    fn start_in_flight(&self, id: Ulid) -> Sending<'_> {
        Box::new(crate::winter_precondition::start_in_flight(crate::winter_precondition::TestFrom::Sm(id)))
    }
    fn stop_in_flight(&self) -> Sending<'_> {
        Box::new(crate::winter_precondition::stop_in_flight().0)
    }
    fn must_wait(&self, seq: u64) -> bool {
        crate::winter_precondition::must_wait(seq)
    }
    fn wait_clear(&self, seq: u64, limit: std::time::Duration) -> WaitFuture<'_> {
        Box::pin(crate::winter_precondition::wait_clear(seq, limit))
    }
    fn block_starts(&self, blocked: bool) {
        crate::carlink::heat::block_starts(blocked);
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
#[derive(Default)]
pub(crate) struct FakeWarm {
    pub st: Mutex<FakeWarmState>,
    /// Called with every [`WarmupCtl::block_starts`].
    #[allow(clippy::type_complexity)]
    pub on_block: Mutex<Option<Box<dyn Fn(bool) + Send>>>,
    /// Called with every [`WarmupCtl::end_sm_tests`].
    #[allow(clippy::type_complexity)]
    pub on_end: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// The test's own manual turn (a runner holding it, in a test).
    pub turn: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Woken when a start or off stops being sent.
    pub returned: tokio::sync::Notify,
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
    /// How often the car refused the off of a Stop.
    pub stops_refused: u32,
    /// How often an ASLEEP reading ended the heating on record.
    pub asleep_ends: u32,
    /// The Stop's hold (Q111): taken while the warm-up had heating on record.
    pub held: bool,
    /// How often a "Start heating" made held automatic heating a test (Q117).
    pub adopted: u32,
    /// The test on record was on record when the hold was taken (Q115): the
    /// warm-up gives it no re-send. A test started after the hold is not.
    pub test_held_back: bool,
    /// How often a "Start heating" started a held-back test over (Q119).
    pub restarted: u32,
    /// Slow starts that gave up because the BLE was busy (nothing recorded).
    pub busy_starts: u32,
    /// Every start and off being sent now.
    pub in_flight: Vec<FakeFlight>,
    pub next_seq: u64,
    /// A start with no usable answer: its method, and the test job it was.
    pub maybe: Option<(How, Option<Ulid>)>,
    /// D.3: no heating start of any kind.
    pub blocked: bool,
    /// "May be heating" cannot be saved.
    pub disk_full: bool,
    /// The same, from after the check before the car is contacted.
    pub disk_fills_up: bool,
    /// How often SM tests were ended (a cancel of everything included).
    pub end_calls: u32,
}

/// A start or off being sent, as the warm-up's own record has it.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct FakeFlight {
    pub seq: u64,
    pub off: bool,
    pub runner: bool,
    /// The test job it is the start of.
    pub owner: Option<Ulid>,
    /// A Stop's hold was taken while it was out (its test is held back).
    pub held: bool,
    /// A cancel or an off switch came while it was out.
    pub ended: bool,
    /// It saved "may be heating": what was there before.
    #[allow(clippy::type_complexity)]
    pub marked: Option<Option<(How, Option<Ulid>)>>,
}

#[cfg(test)]
impl FakeWarmState {
    fn sent(&self, by: Option<u64>) -> FakeFlight {
        self.in_flight.iter().find(|e| Some(e.seq) == by).cloned().unwrap_or_default()
    }
    /// Starts being sent now.
    pub fn starting(&self) -> usize {
        self.in_flight.iter().filter(|e| !e.off).count()
    }
    fn begin(&mut self, off: bool, runner: bool, owner: Option<Ulid>) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.in_flight.push(FakeFlight { seq, off, runner, owner, ..FakeFlight::default() });
        seq
    }
    fn in_the_way(&self, seq: u64) -> bool {
        let off = self.sent(Some(seq)).off;
        self.in_flight.iter().any(|e| if off { !e.off && e.seq < seq } else { e.off && (e.runner || e.seq < seq) })
    }
}

#[cfg(test)]
impl FakeWarm {
    /// v1.3.2: a slow start of the warm-up (automatic, or a test with
    /// `test_from_pi`): it is being sent for `took`, then recorded as heating
    /// with `how`. Returns once it is marked as being sent. Like every real
    /// start it sends while holding the BLE (`ble`, the rig's lock), waiting
    /// at most 5 s for it (`heat::START_SLOT_WAIT`) and giving up with
    /// nothing recorded when it is busy.
    pub fn slow_start_ble(
        &'static self,
        how: How,
        took: std::time::Duration,
        test_from_pi: bool,
        ble: Option<std::sync::Arc<tokio::sync::Mutex<()>>>,
    ) -> tokio::task::JoinHandle<()> {
        let sending = self.start();
        tokio::spawn(async move {
            let _ble = match ble {
                Some(m) => match tokio::time::timeout(std::time::Duration::from_secs(5), m.lock_owned()).await {
                    Ok(g) => Some(g),
                    Err(_) => {
                        self.st.lock().unwrap().busy_starts += 1;
                        return drop(sending);
                    }
                },
                None => None,
            };
            tokio::time::sleep(took).await;
            {
                let mut s = self.st.lock().unwrap();
                s.heating = Some(how);
                if test_from_pi {
                    s.test_from_pi = true;
                    s.test_held_back = s.sent(Some(sending.seq())).held;
                }
            }
            drop(sending);
        })
    }

    /// A start of the warm-up itself, or of the page's Test now.
    pub fn start(&self) -> Sending<'_> {
        let seq = self.st.lock().unwrap().begin(false, false, None);
        Box::new(FakeSending(self, seq))
    }

    /// An off of the warm-up's own rules.
    pub fn runner_off(&self) -> Sending<'_> {
        let seq = self.st.lock().unwrap().begin(true, true, None);
        Box::new(FakeSending(self, seq))
    }
}

#[cfg(test)]
struct FakeSending<'a>(&'a FakeWarm, u64);

#[cfg(test)]
impl SendGuard for FakeSending<'_> {
    fn seq(&self) -> u64 {
        self.1
    }
}

#[cfg(test)]
impl Drop for FakeSending<'_> {
    fn drop(&mut self) {
        {
            let mut s = self.0.st.lock().unwrap();
            let seq = self.1;
            s.in_flight.retain(|e| e.seq != seq);
        }
        self.0.returned.notify_waiters();
    }
}

#[cfg(test)]
impl WarmupCtl for FakeWarm {
    fn positively_unplugged(&self) -> bool {
        self.st.lock().unwrap().unplugged
    }
    fn warmup_heating_on_record(&self) -> bool {
        let s = self.st.lock().unwrap();
        s.heating.is_some() || s.maybe.is_some()
    }
    fn heating_on_record(&self) -> bool {
        let s = self.st.lock().unwrap();
        s.heating.is_some() || s.maybe.is_some() || s.bh_holds_manual
    }
    fn asleep_ends_heating(&self) {
        let mut s = self.st.lock().unwrap();
        s.heating = None;
        s.maybe = None;
        s.test = None;
        s.bh_holds_manual = false;
        s.asleep_ends += 1;
    }
    fn plan_test_start(&self, id: Ulid, seq: u64, cancelled: &dyn Fn() -> bool) -> TestPlan {
        let mut s = self.st.lock().unwrap();
        if cancelled() || s.sent(Some(seq)).ended {
            return TestPlan::Cancelled;
        }
        if s.in_the_way(seq) {
            return TestPlan::Wait;
        }
        let how = s.how.unwrap_or(How::Manual);
        if s.heating.is_some() && s.test.is_none() && !s.test_from_pi && s.held {
            // Q117: the held automatic heating becomes this job's test run.
            s.test = Some(id);
            s.adopted += 1;
            return TestPlan::AdoptedHeld;
        }
        if s.heating.is_some() && (s.test.is_some() || s.test_from_pi) && s.test_held_back && !s.ending {
            // Q119: the held-back test becomes this job's test started now.
            s.test = Some(id);
            s.test_from_pi = false;
            s.test_held_back = false;
            s.restarted += 1;
            return TestPlan::RestartedHeld;
        }
        match (s.heating, s.test.is_some() || s.test_from_pi) {
            (Some(_), true) => TestPlan::AlreadyTest,
            (Some(_), false) => TestPlan::AlreadyAuto,
            (None, _) if how == How::Manual && s.bh_holds_manual => TestPlan::Join,
            (None, _) => TestPlan::Start(how),
        }
    }
    fn can_save(&self) -> bool {
        !self.st.lock().unwrap().disk_full
    }
    fn before_start(&self, seq: u64, how: How) -> Ready {
        let mut s = self.st.lock().unwrap();
        if s.blocked || s.heating.is_some() {
            return Ready::NotWanted;
        }
        if s.disk_full || s.disk_fills_up {
            return Ready::NotSaved;
        }
        let before = s.maybe;
        let Some(e) = s.in_flight.iter_mut().find(|e| e.seq == seq && !e.ended) else { return Ready::NotWanted };
        e.marked = Some(before);
        let owner = e.owner;
        s.maybe = Some((how, owner));
        Ready::Go
    }
    fn start_not_run(&self, seq: u64) {
        let mut s = self.st.lock().unwrap();
        if let Some(before) = s.sent(Some(seq)).marked {
            s.maybe = before;
        }
    }
    fn test_started(&self, id: Ulid, how: How, joined: bool, by: Option<u64>) {
        let mut s = self.st.lock().unwrap();
        let sent = s.sent(by);
        s.heating = Some(how);
        s.maybe = None;
        s.test = Some(id);
        s.joined = joined;
        s.ending |= sent.ended;
        s.test_held_back = sent.held;
    }
    fn plan_test_stop(&self) -> StopPlan {
        let s = self.st.lock().unwrap();
        match s.heating.or(s.maybe.map(|(how, _)| how)) {
            None => StopPlan::NotHeating,
            Some(How::Manual) if s.bh_holds_manual => StopPlan::Shared(How::Manual),
            Some(h) => StopPlan::Stop(h),
        }
    }
    fn stopped(&self, _: How) {
        let mut s = self.st.lock().unwrap();
        s.heating = None;
        s.maybe = None;
        s.test = None;
        s.stops += 1;
    }
    fn stop_refused(&self, _: How) {
        self.st.lock().unwrap().stops_refused += 1;
    }
    fn end_sm_tests(&self, ids: Option<&[Ulid]>) {
        if let Some(f) = &*self.on_end.lock().unwrap() {
            f();
        }
        let mut s = self.st.lock().unwrap();
        if let Some(id) = s.test
            && ids.is_none_or(|ids| ids.contains(&id))
        {
            s.ending = true;
            s.held = true;
        }
        let mut held = false;
        for e in s.in_flight.iter_mut().filter(|e| !e.off && e.owner.is_some_and(|id| ids.is_none_or(|ids| ids.contains(&id)))) {
            e.ended = true;
            e.held = true;
            held = true;
        }
        s.held |= held;
        s.end_calls += 1;
    }
    fn sm_test_id(&self) -> Option<Ulid> {
        let s = self.st.lock().unwrap();
        s.test.or(s.maybe.and_then(|(_, id)| id))
    }
    fn start_in_flight(&self, id: Ulid) -> Sending<'_> {
        let seq = self.st.lock().unwrap().begin(false, false, Some(id));
        Box::new(FakeSending(self, seq))
    }
    fn stop_in_flight(&self) -> Sending<'_> {
        let mut s = self.st.lock().unwrap();
        let seq = s.begin(true, false, None);
        if s.heating.is_some() || s.maybe.is_some() || s.starting() > 0 {
            s.held = true;
            s.test_held_back = s.test.is_some() || s.test_from_pi;
            for e in s.in_flight.iter_mut().filter(|e| !e.off) {
                e.held = true;
            }
        }
        Box::new(FakeSending(self, seq))
    }
    fn must_wait(&self, seq: u64) -> bool {
        self.st.lock().unwrap().in_the_way(seq)
    }
    fn wait_clear(&self, seq: u64, limit: std::time::Duration) -> WaitFuture<'_> {
        Box::pin(async move {
            let until = tokio::time::Instant::now() + limit;
            loop {
                let notified = self.returned.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.must_wait(seq) {
                    return true;
                }
                if tokio::time::timeout_at(until, notified).await.is_err() {
                    return !self.must_wait(seq);
                }
            }
        })
    }
    fn block_starts(&self, blocked: bool) {
        self.st.lock().unwrap().blocked = blocked;
        if let Some(f) = &*self.on_block.lock().unwrap() {
            f(blocked);
        }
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
