//! The car's state for Sentry Mate's status: which reads the daemon adds to
//! the ones it makes anyway, and the file that hands all of them to the API
//! (`sentryusb_tesla_ble::carlink::readings`).
//!
//! The session keeps every body controller, climate, charge and closures
//! reading (`PersistentSession::readings`), so those need no traffic of their
//! own. Two things no poll asks for: the media volume and the software update.
//! [`ExtraReads`] decides when they are read, one at a time, as their own turn
//! of the main loop. They go to the infotainment computer, so they must never
//! wake the car or keep it awake.

use std::path::PathBuf;
use std::time::Duration;

use sentryusb_tesla_ble::carlink::lease::{ErrKind, LeaseCar, mono_ms};
use sentryusb_tesla_ble::carlink::read::{ChargingState, ReadWhat, Sleep};
use sentryusb_tesla_ble::carlink::readings::{At, Readings};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// How old the body controller reading may be that says AWAKE before a media
/// or software update read, and so how often it is read when nothing else
/// does. The Quiet poll (30 s) and the idle keepalive (8 s) normally keep it
/// younger; only while driving is the link never idle.
const BCS_MAX_AGE_MS: u64 = 60_000;

/// From one round (media, then software update) to the next, while someone is
/// in the car, it charges or the climate is on.
const ROUND_EVERY_MS: u64 = 5 * 60_000;

/// A charge or climate reading older than this does not count as "it charges"
/// or "the climate is on". The slowest refresh of an awake car is 3 min.
const IN_USE_MAX_AGE_MS: u64 = 5 * 60_000;

/// No extra read for this long after a car-control lease or an action: the
/// next step of a heating start, or a retry, often follows it.
const AFTER_COMMAND_MS: u64 = 30_000;

/// No extra read for this long when the link was found down. The polls
/// reconnect; an extra read never scans for the car.
const LINK_DOWN_MS: u64 = 15_000;

/// How long the main loop stays idle before an extra read, so a poll, a lease
/// or an action that is about to come goes first.
pub const PAUSE: Duration = Duration::from_secs(1);

/// One read the polls do not make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extra {
    /// Never wakes the car.
    BodyController,
    Media,
    SoftwareUpdate,
}

/// When the extra reads are due. All times are `mono_ms`; nothing here reads a
/// clock or the car, so a whole night can be simulated.
#[derive(Debug, Clone, Default)]
pub struct ExtraReads {
    /// Start of the last round since the car was last seen asleep.
    round_at: Option<u64>,
    /// The second read of the round is still to come.
    second_left: bool,
    bcs_tried_at: Option<u64>,
    not_before: u64,
}

impl ExtraReads {
    /// The read to make now, if any. `asleep_at` is when the car last said
    /// ASLEEP (`PersistentSession::asleep_at`): a sleep since the last round
    /// allows the next one. It is a time, not the newest reading, because
    /// nobody asks here while the car sleeps: the poll that reads ASLEEP
    /// releases the radio, and the next one that keeps it has read AWAKE.
    pub fn next(&mut self, now: u64, r: &Readings, asleep_at: Option<u64>) -> Option<Extra> {
        if self.round_at.is_some_and(|round| asleep_at.is_some_and(|slept| slept > round)) {
            self.round_at = None;
            self.second_left = false;
        }
        self.due(now, r)
    }

    fn due(&self, now: u64, r: &Readings) -> Option<Extra> {
        if now < self.not_before {
            return None;
        }
        let Some(bcs) = fresh(&r.bcs, now, BCS_MAX_AGE_MS) else {
            let wait = self.bcs_tried_at.is_some_and(|t| now.saturating_sub(t) < BCS_MAX_AGE_MS);
            return (!wait).then_some(Extra::BodyController);
        };
        // "Unknown" is not "awake".
        if bcs.sleep != Sleep::Awake {
            return None;
        }
        if self.second_left {
            return Some(Extra::SoftwareUpdate);
        }
        let round_due = match self.round_at {
            None => true,
            Some(t) => {
                let in_use = bcs.user_present == Some(true)
                    || fresh(&r.charge, now, IN_USE_MAX_AGE_MS)
                        .is_some_and(|c| c.charging_state.and_then(ChargingState::charging) == Some(true))
                    || fresh(&r.climate, now, IN_USE_MAX_AGE_MS).is_some_and(|c| c.is_climate_on == Some(true));
                in_use && now.saturating_sub(t) >= ROUND_EVERY_MS
            }
        };
        round_due.then_some(Extra::Media)
    }

    /// `what` is about to be read. Counted before the answer, so a read that
    /// fails waits for its next time like one that worked.
    fn started(&mut self, what: Extra, now: u64) {
        match what {
            Extra::BodyController => self.bcs_tried_at = Some(now),
            Extra::Media => {
                self.round_at = Some(now);
                self.second_left = true;
            }
            Extra::SoftwareUpdate => self.second_left = false,
        }
    }

    /// The car was not reachable: the rest of the round is not made.
    fn connect_failed(&mut self) {
        self.second_left = false;
    }

    /// A lease or an action just used the link.
    pub fn after_command(&mut self, now: u64) {
        self.not_before = now.saturating_add(AFTER_COMMAND_MS);
    }

    /// The link is down, so nothing was read.
    pub fn link_down(&mut self, now: u64) {
        self.not_before = now.saturating_add(LINK_DOWN_MS);
    }
}

/// The reading, if it is at most `max_age` old and not from the future.
fn fresh<T: Copy>(r: &Option<At<T>>, now: u64, max_age: u64) -> Option<T> {
    r.as_ref().filter(|a| now.checked_sub(a.at_mono).is_some_and(|age| age <= max_age)).map(|a| a.s)
}

/// No lease and no action waits for the link.
pub fn nobody_waits<A, L>(actions: &mpsc::Receiver<A>, leases: &mpsc::Receiver<L>) -> bool {
    actions.is_empty() && leases.is_empty()
}

/// Make one extra read. The session keeps the reading; a failed one changes
/// nothing and is not repeated.
pub async fn read_one<C: LeaseCar>(car: &C, what: Extra, extras: &mut ExtraReads) {
    extras.started(what, mono_ms());
    let result = match what {
        Extra::BodyController => car.bcs().await.map(drop),
        Extra::Media => car.read(ReadWhat::Media).await.map(drop),
        Extra::SoftwareUpdate => car.read(ReadWhat::SwUpdate).await.map(drop),
    };
    match result {
        Ok(()) => info!("state-poll: {what:?}=ok (for the car state)"),
        Err(e) => {
            if e.kind == ErrKind::Connect {
                extras.connect_failed();
            }
            warn!("state-poll: {what:?} failed, not repeated before its next time: {}", e.msg);
        }
    }
}

// ---------------------------------------------------------------- the file

/// The body controller is read every few seconds. The same answer again is
/// written only this long after the last one, to move its time.
const BCS_REWRITE_MS: u64 = 30_000;

/// Readings that arrive together (one poll asks for several) share one write.
const SETTLE: Duration = Duration::from_secs(1);

/// Whether `now` says something the file (`written`) does not.
fn worth_writing(written: Option<&Readings>, now: &Readings) -> bool {
    let Some(old) = written else { return true };
    let bcs_new = match (&old.bcs, &now.bcs) {
        (Some(o), Some(n)) => o.s != n.s || n.at_mono.saturating_sub(o.at_mono) >= BCS_REWRITE_MS,
        (o, n) => o != n,
    };
    bcs_new
        || old.vin_h != now.vin_h
        || old.charge != now.charge
        || old.climate != now.climate
        || old.closures != now.closures
        || old.media != now.media
        || old.software_update != now.software_update
}

/// The task that writes the file. It ends when this is dropped, so a session
/// for another VIN never shares the file with the old one.
pub struct Writer(JoinHandle<()>);

impl Drop for Writer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Write the session's readings to `path` when something new came in. A task
/// of its own: the keepalive's readings arrive while the main loop waits.
/// `written` is what the file holds already.
pub fn spawn_writer(mut rx: watch::Receiver<Readings>, path: PathBuf, mut written: Option<Readings>) -> Writer {
    Writer(tokio::spawn(async move {
        let mut failing = false;
        while rx.changed().await.is_ok() {
            tokio::time::sleep(SETTLE).await;
            let now = rx.borrow_and_update().clone();
            if !worth_writing(written.as_ref(), &now) {
                continue;
            }
            match now.store(&path) {
                Ok(()) => {
                    written = Some(now);
                    failing = false;
                }
                Err(e) if !failing => {
                    warn!("could not write {}: {e}", path.display());
                    failing = true;
                }
                Err(_) => {}
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use sentryusb_tesla_ble::actions::ActionPayload;
    use sentryusb_tesla_ble::carlink::lease::{OpErr, SendOutcome};
    use sentryusb_tesla_ble::carlink::read::{
        Bcs, ChargeSnap, ClimateSnap, MediaSnap, Snap, SwUpdateSnap, WhitelistEntry,
    };
    use sentryusb_tesla_ble::manager::SendGuard;
    use sentryusb_tesla_ble::proto::{car_server, vcsec};

    use super::*;

    const SEC: u64 = 1000;
    const MIN: u64 = 60 * SEC;
    const HOUR: u64 = 60 * MIN;

    fn bcs(sleep: Sleep, present: bool) -> Bcs {
        let sleep = match sleep {
            Sleep::Awake => 1,
            Sleep::Asleep => 2,
            Sleep::Unknown => 0,
        };
        Bcs::from_proto(&vcsec::VehicleStatus {
            vehicle_sleep_status: sleep,
            user_presence: if present { 2 } else { 1 },
            ..Default::default()
        })
    }

    fn climate(on: bool) -> ClimateSnap {
        let mut c = ClimateSnap::from_proto(&car_server::ClimateState::default());
        c.is_climate_on = Some(on);
        c
    }

    fn charge(s: ChargingState) -> ChargeSnap {
        let mut c = ChargeSnap::from_proto(&car_server::ChargeState::default());
        c.charging_state = Some(s);
        c
    }

    /// What the car is doing at one moment.
    #[derive(Clone, Copy)]
    struct Car {
        sleep: Sleep,
        present: bool,
        charging: bool,
        climate: bool,
        /// How often something else reads the body controller; `None` while
        /// driving, when the link is never idle.
        bcs_every: Option<u64>,
        /// Clips were written in the last minutes: the radio is then held even
        /// when the body controller does not say AWAKE.
        clips: bool,
    }

    const EMPTY: Car = Car {
        sleep: Sleep::Awake,
        present: false,
        charging: false,
        climate: false,
        bcs_every: Some(30 * SEC),
        clips: false,
    };

    /// Run the clock for `hours` in 1 s steps: the daemon's own polls as they
    /// are (body controller, and climate + charge every 3 min of an awake
    /// car), every due read made at once. As in the main loop, a poll that does
    /// not read AWAKE releases the radio when no clips are written, and nothing
    /// is asked or read without it. Returns each read and its time.
    fn simulate(hours: u64, car: impl Fn(u64) -> Car) -> Vec<(u64, Extra)> {
        let mut x = ExtraReads::default();
        let mut r = Readings::new("ab".into());
        let mut made = Vec::new();
        let (mut held_radio, mut asleep_at) = (true, None);
        for now in (0..hours * HOUR).step_by(SEC as usize) {
            let c = car(now);
            if c.bcs_every.is_some_and(|every| now % every == 0) {
                r.bcs = Some(At { at_mono: now, s: bcs(c.sleep, c.present) });
                held_radio = c.clips || c.sleep == Sleep::Awake;
                if c.sleep == Sleep::Asleep {
                    asleep_at = Some(now);
                }
            }
            if c.sleep == Sleep::Awake && now % (3 * MIN) == 0 {
                let state = if c.charging { ChargingState::Charging } else { ChargingState::Complete };
                r.charge = Some(At { at_mono: now, s: charge(state) });
                r.climate = Some(At { at_mono: now, s: climate(c.climate) });
            }
            if !held_radio {
                continue;
            }
            if let Some(what) = x.next(now, &r, asleep_at) {
                x.started(what, now);
                if what == Extra::BodyController {
                    if c.sleep == Sleep::Asleep {
                        asleep_at = Some(now);
                    }
                    r.bcs = Some(At { at_mono: now, s: bcs(c.sleep, c.present) });
                } else {
                    let seen = r.bcs.expect("a body controller reading");
                    assert!(seen.s.sleep == Sleep::Awake && now - seen.at_mono <= MIN, "{what:?} at {now}");
                }
                made.push((now, what));
            }
        }
        made
    }

    fn times(made: &[(u64, Extra)], what: Extra) -> Vec<u64> {
        made.iter().filter(|(_, w)| *w == what).map(|(t, _)| *t).collect()
    }

    #[test]
    fn a_sleeping_or_unknown_car_gets_no_infotainment_read_all_night() {
        for sleep in [Sleep::Asleep, Sleep::Unknown] {
            // Even when an old reading said someone was in it or it charged.
            for clips in [false, true] {
                let car = Car { sleep, present: true, charging: true, climate: true, clips, ..EMPTY };
                assert_eq!(simulate(10, |_| car), []);
            }
            // With no other body controller read, that one is made, once a minute.
            let made = simulate(10, |_| Car { sleep, bcs_every: None, ..EMPTY });
            assert!(made.iter().all(|(_, w)| *w == Extra::BodyController));
            assert!((580..=600).contains(&made.len()), "{}", made.len());
        }
    }

    #[test]
    fn an_empty_car_is_read_once_per_wake() {
        let made = simulate(10, |_| EMPTY);
        assert_eq!(made, [(0, Extra::Media), (SEC, Extra::SoftwareUpdate)]);
        // Asleep from 2 h to 5 h and from 6 h to 7 h; "unknown" in between is
        // neither a sleep nor a wake. The radio is released in the sleep, or
        // kept because clips are still written.
        for clips in [false, true] {
            let made = simulate(10, |t| Car {
                sleep: match t / HOUR {
                    2..=4 | 6 => Sleep::Asleep,
                    8 => Sleep::Unknown,
                    _ => Sleep::Awake,
                },
                clips,
                ..EMPTY
            });
            for what in [Extra::Media, Extra::SoftwareUpdate] {
                let hours: Vec<u64> = times(&made, what).iter().map(|t| t / HOUR).collect();
                assert_eq!(hours, [0, 5, 7], "{what:?}, clips: {clips}");
            }
            assert_eq!(made.len(), 6);
        }
    }

    /// A sleep that ended before anyone looked again counts, once; one from
    /// before the round does not.
    #[test]
    fn a_sleep_between_two_looks_allows_one_round() {
        let mut x = ExtraReads::default();
        let mut r = Readings::new("ab".into());
        let mut round = |now, asleep_at| {
            r.bcs = Some(At { at_mono: now, s: bcs(Sleep::Awake, false) });
            let mut made = Vec::new();
            while let Some(what) = x.next(now, &r, asleep_at) {
                x.started(what, now);
                made.push(what);
            }
            made
        };
        let both = [Extra::Media, Extra::SoftwareUpdate];
        assert_eq!(round(HOUR, Some(MIN)), both);
        assert_eq!(round(2 * HOUR, Some(MIN)), []);
        assert_eq!(round(3 * HOUR, Some(2 * HOUR + MIN)), both);
        assert_eq!(round(4 * HOUR, Some(2 * HOUR + MIN)), []);
    }

    #[test]
    fn a_car_in_use_is_read_about_every_five_minutes() {
        for car in [
            Car { present: true, ..EMPTY },
            Car { charging: true, ..EMPTY },
            Car { climate: true, ..EMPTY },
            Car { present: true, bcs_every: None, ..EMPTY },
        ] {
            let made = simulate(5, |_| car);
            for what in [Extra::Media, Extra::SoftwareUpdate] {
                let t = times(&made, what);
                assert!((58..=60).contains(&t.len()), "{what:?}: {}", t.len());
                // A body controller read between the two moves the second by a second.
                assert!(t.windows(2).all(|w| (5 * MIN - 2 * SEC..6 * MIN).contains(&(w[1] - w[0]))), "{what:?}: {t:?}");
            }
        }
    }

    #[test]
    fn the_reads_stop_when_the_car_is_no_longer_in_use() {
        // Charging for the first hour, then empty and awake (Sentry on).
        let made = simulate(8, |t| Car { charging: t < HOUR, ..EMPTY });
        let last = made.last().unwrap().0;
        assert!((55 * MIN..HOUR + 5 * MIN).contains(&last), "{last}");
        // In use again later: one round then, not a burst for the time missed.
        let made = simulate(8, |t| Car { present: t / HOUR == 6, ..EMPTY });
        let media = times(&made, Extra::Media);
        assert_eq!(media[..2], [0, 6 * HOUR]);
        assert_eq!(media.len(), 13);
    }

    #[test]
    fn driving_keeps_a_body_controller_reading_of_a_minute() {
        let made = simulate(1, |_| Car { present: true, bcs_every: None, ..EMPTY });
        let t = times(&made, Extra::BodyController);
        assert!(t.windows(2).all(|w| (MIN..=MIN + 2 * SEC).contains(&(w[1] - w[0]))), "{t:?}");
        assert!((58..=60).contains(&t.len()));
        // Nothing extra when the polls and the keepalive read it anyway.
        let made = simulate(10, |_| Car { present: true, ..EMPTY });
        assert!(times(&made, Extra::BodyController).is_empty());
    }

    #[test]
    fn a_body_controller_reading_from_the_future_or_too_old_allows_nothing() {
        let mut r = Readings::new("ab".into());
        let mut x = ExtraReads::default();
        r.bcs = Some(At { at_mono: 100 * SEC, s: bcs(Sleep::Awake, true) });
        assert_eq!(x.next(99 * SEC, &r, None), Some(Extra::BodyController));
        assert_eq!(x.next(160 * SEC, &r, None), Some(Extra::Media));
        assert_eq!(x.next(161 * SEC, &r, None), Some(Extra::BodyController));
    }

    /// A car that answers (or fails) each read and can let a command arrive
    /// while a read is out. A send of any kind, a wake included, is a bug.
    struct FakeCar<F: Fn() + Sync> {
        fail: Option<ErrKind>,
        log: Mutex<Vec<ReadWhat>>,
        during: F,
    }

    impl<F: Fn() + Sync> LeaseCar for FakeCar<F> {
        async fn bcs(&self) -> Result<Bcs, OpErr> {
            Ok(bcs(Sleep::Awake, false))
        }
        async fn read(&self, what: ReadWhat) -> Result<Snap, OpErr> {
            self.log.lock().unwrap().push(what);
            (self.during)();
            if let Some(kind) = self.fail {
                return Err(OpErr { kind, msg: "no answer".into() });
            }
            Ok(match what {
                ReadWhat::Media => Snap::Media(MediaSnap { volume: Some(2.0) }),
                _ => Snap::SwUpdate(SwUpdateSnap { status: None }),
            })
        }
        async fn whitelist(&self) -> Result<Vec<WhitelistEntry>, OpErr> {
            unreachable!("no whitelist read")
        }
        async fn send_once(&self, _: ActionPayload, _: SendGuard) -> SendOutcome {
            unreachable!("an extra read never sends, so it never wakes the car")
        }
        async fn domain_sessions(&self) -> (bool, bool) {
            (true, true)
        }
        fn own_public_key(&self) -> Vec<u8> {
            vec![]
        }
    }

    fn awake_now(present: bool) -> Readings {
        let mut r = Readings::new("ab".into());
        r.bcs = Some(At { at_mono: mono_ms(), s: bcs(Sleep::Awake, present) });
        r
    }

    /// A heating start or stop, and every other car command, comes as a lease;
    /// the keep-awake and warm-up verbs come as actions.
    #[tokio::test]
    async fn a_command_waits_for_one_read_at_most() {
        for as_lease in [true, false] {
            let (action_tx, mut actions) = mpsc::channel::<()>(8);
            let (lease_tx, mut leases) = mpsc::channel::<()>(2);
            let car = FakeCar {
                fail: None,
                log: Mutex::default(),
                during: || if as_lease { &lease_tx } else { &action_tx }.try_send(()).unwrap(),
            };
            let mut x = ExtraReads::default();
            let r = awake_now(true);
            assert!(nobody_waits(&actions, &leases));
            let what = x.next(mono_ms(), &r, None).unwrap();
            read_one(&car, what, &mut x).await;
            // The command is there: the main loop makes no second read.
            assert!(!nobody_waits(&actions, &leases));
            if as_lease { leases.recv().await } else { actions.recv().await }.unwrap();
            let done = mono_ms();
            x.after_command(done);
            assert_eq!(*car.log.lock().unwrap(), [ReadWhat::Media]);
            // Nor right behind the command; the other read comes later.
            assert_eq!(x.next(done + 29 * SEC, &r, None), None);
            assert_eq!(x.next(done + 30 * SEC, &r, None), Some(Extra::SoftwareUpdate));
        }
    }

    #[tokio::test]
    async fn a_failed_read_waits_for_its_next_time() {
        let car = FakeCar { fail: Some(ErrKind::Timeout), log: Mutex::default(), during: || {} };
        let mut x = ExtraReads::default();
        let r = awake_now(false);
        let before = r.clone();
        while let Some(what) = x.next(mono_ms(), &r, None) {
            read_one(&car, what, &mut x).await;
        }
        assert_eq!(*car.log.lock().unwrap(), [ReadWhat::Media, ReadWhat::SwUpdate], "each once");
        assert_eq!(r, before);
        // An empty car: not again while it stays awake.
        let mut later = r.clone();
        for m in 1..600 {
            let now = r.bcs.unwrap().at_mono + m * MIN;
            later.bcs = Some(At { at_mono: now, s: bcs(Sleep::Awake, false) });
            assert_eq!(x.next(now, &later, None), None);
        }
    }

    #[tokio::test]
    async fn a_failed_connect_ends_the_round() {
        let car = FakeCar { fail: Some(ErrKind::Connect), log: Mutex::default(), during: || {} };
        let mut x = ExtraReads::default();
        let mut r = awake_now(true);
        read_one(&car, x.next(mono_ms(), &r, None).unwrap(), &mut x).await;
        assert_eq!(x.next(mono_ms(), &r, None), None);
        let next = mono_ms() + ROUND_EVERY_MS;
        r.bcs = Some(At { at_mono: next, s: bcs(Sleep::Awake, true) });
        assert_eq!(x.next(next, &r, None), Some(Extra::Media), "a new round from its start");
        // A link that is down spends nothing: the same read a little later.
        x.link_down(next);
        assert_eq!(x.next(next + 14 * SEC, &r, None), None);
        assert_eq!(x.next(next + 15 * SEC, &r, None), Some(Extra::Media));
    }

    #[test]
    fn the_file_is_written_only_for_something_new() {
        let mut old = Readings::new("ab".into());
        old.bcs = Some(At { at_mono: 100 * SEC, s: bcs(Sleep::Awake, false) });
        assert!(worth_writing(None, &old));
        assert!(!worth_writing(Some(&old), &old));
        let with_bcs = |at_mono, s| {
            let mut r = old.clone();
            r.bcs = Some(At { at_mono, s });
            r
        };
        assert!(!worth_writing(Some(&old), &with_bcs(108 * SEC, bcs(Sleep::Awake, false))), "the same answer again");
        assert!(worth_writing(Some(&old), &with_bcs(130 * SEC, bcs(Sleep::Awake, false))));
        assert!(worth_writing(Some(&old), &with_bcs(108 * SEC, bcs(Sleep::Awake, true))), "a changed answer");
        let with_media = |at_mono| {
            let mut r = old.clone();
            r.media = Some(At { at_mono, s: MediaSnap { volume: Some(2.0) } });
            r
        };
        let (a, b) = (with_media(1), with_media(2));
        let mut other_car = Readings::new("cd".into());
        other_car.bcs = old.bcs;
        assert!(worth_writing(Some(&old), &other_car));
        assert!(worth_writing(Some(&old), &a) && worth_writing(Some(&a), &b), "the time is news too");
    }

    #[tokio::test(start_paused = true)]
    async fn the_writer_writes_what_came_in_and_ends_with_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.json");
        let tx = watch::Sender::new(Readings::new("ab".into()));
        let writer = spawn_writer(tx.subscribe(), path.clone(), None);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!path.exists(), "nothing read yet");
        tx.send_modify(|r| r.climate = Some(At { at_mono: 5, s: climate(true) }));
        tx.send_modify(|r| r.media = Some(At { at_mono: 6, s: MediaSnap { volume: Some(2.5) } }));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(Readings::load(&path).as_ref(), Some(&*tx.borrow()));
        drop(writer);
        tx.send_modify(|r| r.media = None);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(Readings::load(&path).unwrap().media.is_some(), "the old session no longer writes");
    }
}
